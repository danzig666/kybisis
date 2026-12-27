//! The local copy: one SQLite file per vault. It also holds the vault's secrets, so it has to be
//! readable by its owner only.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use kybisis_core::cbor;
use kybisis_core::ids::{OpId, SnapshotId};
use kybisis_core::replica::{Change, Pending, Phase, RecordKey, View};
use kybisis_core::sync::{Client, Cursor, StoredDownload};
use kybisis_core::wire::{decode_changes, encode_changes};
use rusqlite::{Connection, OptionalExtension, params};

use crate::history::{self, Why};
use crate::http::{Error, wall_ms};
use crate::steps::{self, Note};

/// 2: with restore points. 3: with recent changes.
const SCHEMA: i64 = 3;

/// Which confirmed records a step may have changed.
#[derive(Debug)]
pub enum Touched {
    Keys(BTreeSet<RecordKey>),
    All,
}

#[derive(Debug)]
pub struct Local {
    db: Connection,
    /// The next step begins a restore point for this reason, if there is anything to restore.
    marked: Option<Why>,
    /// What the next step does to the list of recent changes.
    note: Option<Note>,
    /// Instead of the device's clock.
    #[cfg(test)]
    pub now_ms: Option<u64>,
    /// The outbox as stored, to write only differences.
    outbox: HashMap<OpId, Pending>,
    held: Vec<Change>,
}

fn phase_code(phase: Phase) -> u8 {
    match phase {
        Phase::Draft => 0,
        Phase::Sent => 1,
        Phase::Accepted => 2,
    }
}

impl Local {
    /// Creates the file. Fails if there is one already.
    pub fn create(path: &Path) -> Result<Local, Error> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options
            .open(path)
            .map_err(|e| Error::Local(format!("{}: {e}", path.display())))?;
        let local = Local::connect(path)?;
        local.lay_out()?;
        Ok(local)
    }

    /// Nothing is kept when the program ends.
    pub fn in_memory() -> Result<Local, Error> {
        let local = Local::with(Connection::open_in_memory()?);
        local.lay_out()?;
        Ok(local)
    }

    fn lay_out(&self) -> Result<(), Error> {
        self.db.execute_batch(&format!(
            "BEGIN;
             CREATE TABLE meta (key TEXT PRIMARY KEY, value BLOB NOT NULL) STRICT, WITHOUT ROWID;
             CREATE TABLE records (collection TEXT NOT NULL, id TEXT NOT NULL,
                 change BLOB NOT NULL, PRIMARY KEY (collection, id)) STRICT, WITHOUT ROWID;
             CREATE TABLE held (n INTEGER PRIMARY KEY, change BLOB NOT NULL) STRICT;
             CREATE TABLE outbox (n INTEGER PRIMARY KEY, op_id BLOB NOT NULL UNIQUE,
                 phase INTEGER NOT NULL, change BLOB NOT NULL) STRICT;
             CREATE TABLE pages (n INTEGER PRIMARY KEY, digest BLOB, changes BLOB) STRICT;
             {}
             {}
             PRAGMA user_version = {SCHEMA};
             COMMIT;",
            history::TABLES,
            steps::TABLES
        ))?;
        Ok(())
    }

    pub fn open(path: &Path) -> Result<Local, Error> {
        if !path.is_file() {
            return Err(Error::Local(format!("{} does not exist", path.display())));
        }
        let local = Local::connect(path)?;
        let version: i64 = local
            .db
            .query_row("PRAGMA user_version", [], |r| r.get(0))?;
        let missing = match version {
            1 => [history::TABLES, steps::TABLES].concat(),
            2 => steps::TABLES.to_owned(),
            SCHEMA => return Ok(local),
            _ => return Err(Error::Local(format!("unknown layout {version}"))),
        };
        local.db.execute_batch(&format!(
            "BEGIN; {missing} PRAGMA user_version = {SCHEMA}; COMMIT;"
        ))?;
        Ok(local)
    }

    fn connect(path: &Path) -> Result<Local, Error> {
        let db = Connection::open(path)?;
        // One process per device. Two would send different content under one identity.
        db.execute_batch(
            "PRAGMA locking_mode = EXCLUSIVE;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             BEGIN IMMEDIATE; COMMIT;",
        )
        .map_err(|e| match e.sqlite_error_code() {
            Some(rusqlite::ErrorCode::DatabaseBusy) => {
                Error::Local("another program is using it".to_owned())
            }
            _ => e.into(),
        })?;
        Ok(Local::with(db))
    }

    fn with(db: Connection) -> Local {
        Local {
            db,
            marked: None,
            note: None,
            #[cfg(test)]
            now_ms: None,
            outbox: HashMap::new(),
            held: Vec::new(),
        }
    }

    pub fn db(&self) -> &Connection {
        &self.db
    }

    /// Begins a restore point with the next step, whether or not that changes anything.
    pub fn mark(&mut self, why: Option<Why>) {
        self.marked = why;
    }

    /// Changes the list of recent changes together with the next step.
    pub fn note(&mut self, note: Note) {
        self.note = Some(note);
    }

    fn now_ms(&self) -> u64 {
        #[cfg(test)]
        if let Some(now_ms) = self.now_ms {
            return now_ms;
        }
        wall_ms()
    }

    pub fn get(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        Ok(self
            .db
            .prepare_cached("SELECT value FROM meta WHERE key = ?")?
            .query_row([key], |r| r.get(0))
            .optional()?)
    }

    pub fn set(&self, key: &str, value: &[u8]) -> Result<(), Error> {
        self.db
            .prepare_cached("INSERT OR REPLACE INTO meta VALUES (?, ?)")?
            .execute(params![key, value])?;
        Ok(())
    }

    pub fn remove(&self, key: &str) -> Result<(), Error> {
        self.db.execute("DELETE FROM meta WHERE key = ?", [key])?;
        Ok(())
    }

    /// Stores the access to a successor and forgets what belongs to the vault before it. `elsewhere` says
    /// that it is at another service, which ends every move that was begun here.
    pub fn enter(&self, identity: &[u8], elsewhere: bool) -> Result<(), Error> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO meta VALUES ('identity', ?)",
            [identity],
        )?;
        tx.execute(
            "DELETE FROM meta WHERE key IN ('roster', 'decision', 'batch', 'pages_root')",
            [],
        )?;
        if elsewhere {
            tx.execute("DELETE FROM meta WHERE key = 'move'", [])?;
        }
        Ok(tx.commit()?)
    }

    /// Stores what a step changed, all of it or none. `meta` has other entries to write, or to
    /// remove.
    pub fn save(
        &mut self,
        client: &Client,
        touched: &Touched,
        meta: &[(&str, Option<&[u8]>)],
    ) -> Result<(), Error> {
        let marked = self.marked.take();
        let note = self.note.take();
        let tx = self.db.unchecked_transaction()?;
        // While the file still has what was there before.
        history::keep(&tx, &self.outbox, client, touched, marked, self.now_ms())?;
        if let Some(note) = note {
            steps::note(&tx, note, self.now_ms())?;
        }
        for (key, value) in meta {
            match value {
                Some(value) => tx.execute(
                    "INSERT OR REPLACE INTO meta VALUES (?, ?)",
                    params![key, value],
                )?,
                None => tx.execute("DELETE FROM meta WHERE key = ?", [key])?,
            };
        }
        let confirmed = client.replica.confirmed();
        {
            let mut put = tx.prepare_cached("INSERT OR REPLACE INTO records VALUES (?, ?, ?)")?;
            let mut write = |key: &RecordKey| -> Result<(), Error> {
                if let Some(state) = confirmed.records.get(key) {
                    let change = Change {
                        key: key.clone(),
                        state: state.clone(),
                    };
                    put.execute(params![key.collection, key.id, change.encode()?])?;
                }
                Ok(())
            };
            match touched {
                Touched::Keys(keys) => keys.iter().try_for_each(&mut write)?,
                Touched::All => {
                    tx.execute("DELETE FROM records", [])?;
                    confirmed.records.keys().try_for_each(&mut write)?;
                }
            }
        }
        if self.held != confirmed.held {
            tx.execute("DELETE FROM held", [])?;
            for change in &confirmed.held {
                tx.execute("INSERT INTO held (change) VALUES (?)", [change.encode()?])?;
            }
        }
        let outbox: HashMap<OpId, Pending> = client
            .replica
            .outbox()
            .iter()
            .map(|p| (p.op_id, p.clone()))
            .collect();
        {
            let mut remove = tx.prepare_cached("DELETE FROM outbox WHERE op_id = ?")?;
            for op_id in self.outbox.keys().filter(|id| !outbox.contains_key(id)) {
                remove.execute([op_id.0])?;
            }
            // An entry keeps its place when it changes.
            let mut put = tx.prepare_cached(
                "INSERT INTO outbox (op_id, phase, change) VALUES (?, ?, ?)
                 ON CONFLICT (op_id) DO UPDATE SET phase = excluded.phase, change = excluded.change",
            )?;
            for pending in client.replica.outbox() {
                if self.outbox.get(&pending.op_id) != Some(pending) {
                    let change = pending.change.encode()?;
                    put.execute(params![pending.op_id.0, phase_code(pending.phase), change])?;
                }
            }
        }
        let state = cbor::encode(&client.small_state())?;
        tx.prepare_cached("INSERT OR REPLACE INTO meta VALUES ('state', ?)")?
            .execute([state])?;
        save_download(&tx, client)?;
        tx.commit()?;
        self.outbox = outbox;
        self.held.clone_from(&confirmed.held);
        Ok(())
    }

    /// Keeps a page of the copy in progress, with the digest its manifest vouches for.
    pub fn save_page(&self, n: u32, digest: [u8; 32], changes: &[Change]) -> Result<(), Error> {
        self.db
            .prepare_cached("UPDATE pages SET digest = ?, changes = ? WHERE n = ?")?
            .execute(params![digest, encode_changes(changes)?, n])?;
        Ok(())
    }

    /// Digests of the pages stored so far, in order.
    pub fn page_digests(&self) -> Result<Vec<Option<[u8; 32]>>, Error> {
        Ok(self
            .db
            .prepare_cached("SELECT digest FROM pages ORDER BY n")?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?)
    }

    pub fn load(&mut self) -> Result<Client, Error> {
        // They were for a step that was not stored.
        (self.marked, self.note) = (None, None);
        let mut confirmed = View::default();
        let decode = |bytes: Vec<u8>| Change::decode(&bytes).map_err(Error::from);
        for change in column(&self.db, "SELECT change FROM records")? {
            let Change { key, state } = decode(change)?;
            confirmed.records.insert(key, state);
        }
        for change in column(&self.db, "SELECT change FROM held ORDER BY n")? {
            confirmed.held.push(decode(change)?);
        }
        let mut statement = self
            .db
            .prepare("SELECT op_id, phase, change FROM outbox ORDER BY n")?;
        let rows = statement.query_map([], |r| {
            Ok((r.get(0)?, r.get::<_, u8>(1)?, r.get::<_, Vec<u8>>(2)?))
        })?;
        let mut outbox = Vec::new();
        for row in rows {
            let (op_id, phase, change) = row?;
            outbox.push(Pending {
                op_id: OpId(op_id),
                phase: match phase {
                    0 => Phase::Draft,
                    1 => Phase::Sent,
                    _ => Phase::Accepted,
                },
                change: decode(change)?,
            });
        }
        let missing = || Error::Local("it is incomplete".to_owned());
        let state = cbor::decode(&self.get("state")?.ok_or_else(missing)?)?;
        let download = self.load_download()?;
        self.outbox = outbox.iter().map(|p| (p.op_id, p.clone())).collect();
        self.held.clone_from(&confirmed.held);
        Ok(Client::from_stored(&state, confirmed, outbox, download)?)
    }

    fn load_download(&self) -> Result<Option<StoredDownload>, Error> {
        let Some(head) = self.get("download")? else {
            return Ok(None);
        };
        let damaged = || Error::Local("the copy in progress is damaged".to_owned());
        let id = |bytes: &[u8]| <[u8; 16]>::try_from(bytes).map_err(|_| damaged());
        let snapshot = SnapshotId(id(head.get(..16).ok_or_else(damaged)?)?);
        if head.len() == 16 {
            return Ok(Some(StoredDownload {
                snapshot,
                through: None,
                pages: None,
            }));
        }
        let mut pages = Vec::new();
        let mut statement = self.db.prepare("SELECT changes FROM pages ORDER BY n")?;
        for page in statement.query_map([], |r| r.get::<_, Option<Vec<u8>>>(0))? {
            pages.push(page?.map(|bytes| decode_changes(&bytes)).transpose()?);
        }
        Ok(Some(StoredDownload {
            snapshot,
            through: Some(Cursor(id(&head[16..])?)),
            pages: Some(pages),
        }))
    }
}

/// Follows the start and the end of a copy. [`Local::save_page`] stores the pages in between.
fn save_download(tx: &Connection, client: &Client) -> Result<(), Error> {
    let head = client.download_head().map(|(snapshot, through, _)| {
        let mut head = snapshot.0.to_vec();
        head.extend(through.map(|c| c.0).unwrap_or_default());
        head.truncate(if through.is_some() { 32 } else { 16 });
        head
    });
    let stored: Option<Vec<u8>> = tx
        .prepare_cached("SELECT value FROM meta WHERE key = 'download'")?
        .query_row([], |r| r.get(0))
        .optional()?;
    if head == stored {
        return Ok(());
    }
    tx.execute("DELETE FROM pages", [])?;
    tx.execute("DELETE FROM meta WHERE key = 'download'", [])?;
    if let (Some(head), Some((_, _, pages))) = (head, client.download_head()) {
        tx.execute("INSERT INTO meta VALUES ('download', ?)", [head])?;
        let mut add = tx.prepare("INSERT INTO pages (n) VALUES (?)")?;
        for n in 0..pages {
            add.execute([n as i64])?;
        }
    }
    Ok(())
}

fn column(db: &Connection, sql: &str) -> Result<Vec<Vec<u8>>, Error> {
    Ok(db
        .prepare(sql)?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}
