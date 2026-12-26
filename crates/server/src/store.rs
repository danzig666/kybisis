//! One cell: a SQLite database with the vaults of one storage area (plan, section 12).
//!
//! Everything here is a plain function over a connection. The caller provides time, randomness and
//! the transaction, so the simulator can drive the same code the service runs.

use std::fmt;
use std::path::Path;

use kybisis_core::control::{
    Activate, Departure, Escrow, MAX_ESCROW, MAX_ROSTER, Note, Replace, StoredRoster, Successor,
    Transition,
};
use kybisis_core::ids::{OpId, SnapshotId, VaultId};
use kybisis_core::moving::Destination;
use kybisis_core::pages::{PageKind, page_digest};
use kybisis_core::quota::{
    QuotaError, ServerPolicy, VaultPolicy, admit_compaction, admit_growth, allowance_from_mib,
};
use kybisis_core::sync::Cursor;
use kybisis_core::wire::{
    Append, Code, Commit, Create, Failure, Page, SealedEntry, Snapshot, Upload, Usage,
};
use rusqlite::types::FromSql;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, Row, params};
use sha2::{Digest, Sha256};

/// Database layout this build reads and writes.
const SCHEMA: i64 = 3;
/// Older versions can corrupt a WAL database that is reset while it is being checkpointed.
const OLDEST_SQLITE: i32 = 3_051_003;

pub const PIN_MS: u64 = 10 * 60 * 1000;
const UPLOAD_MS: u64 = 60 * 60 * 1000;
/// After this a repeated append is stored again. That costs space and changes nothing, because
/// merging the same edit twice gives the same result.
const RECEIPT_MS: u64 = 30 * 24 * 60 * 60 * 1000;
/// Superseded snapshots kept for readers that pinned them.
const MAX_RETAINED: i64 = 4;
const MAX_UPLOADS: i64 = 4;
/// How long a prepared successor waits for its administrator.
const PENDING_MS: u64 = 24 * 60 * 60 * 1000;
/// Prepared successors of one vault.
const MAX_PENDING: i64 = 4;
/// Pages deleted in one transaction.
const DELETE_AT_ONCE: i64 = 32;

#[derive(Debug)]
pub enum StoreError {
    /// A definite answer for the client.
    Refused(Failure),
    Sqlite(rusqlite::Error),
    /// The database is not what this build expects.
    Unusable(String),
}

impl StoreError {
    pub fn code(&self) -> Code {
        match self {
            StoreError::Refused(failure) => failure.code,
            _ => Code::Internal,
        }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Refused(failure) => write!(f, "refused: {}", failure.code.name()),
            StoreError::Sqlite(error) => write!(f, "database: {error}"),
            StoreError::Unusable(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> StoreError {
        match error.sqlite_error_code() {
            Some(ErrorCode::DiskFull) => Code::HostDiskFull.into(),
            Some(ErrorCode::DatabaseBusy) => Code::Busy.into(),
            _ => StoreError::Sqlite(error),
        }
    }
}

impl From<Code> for StoreError {
    fn from(code: Code) -> StoreError {
        StoreError::Refused(code.into())
    }
}

impl From<QuotaError> for StoreError {
    fn from(error: QuotaError) -> StoreError {
        let space = match error {
            QuotaError::Exceeded { needed, limit } => Some((needed, limit)),
            QuotaError::Overflow | QuotaError::Invalid => None,
        };
        StoreError::Refused(Failure {
            space,
            ..Code::VaultQuota.into()
        })
    }
}

type Result<T> = std::result::Result<T, StoreError>;

/// Bounds of single requests and of what all vaults share. None of them caps the size of a vault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Largest sealed batch or manifest.
    pub fragment: u64,
    pub snapshot_page: u64,
    /// Entries and bytes in one answer. There is always room for one entry.
    pub read_entries: u64,
    pub read_bytes: u64,
    pub tail_entries: u64,
    /// Reserved by all unfinished uploads together.
    pub staging_pool: u64,
    /// Nobody needs a link to create a vault while there are fewer than this.
    pub open_vaults: u64,
}

pub fn cursor(seq: u64, tag: [u8; 8]) -> Cursor {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&seq.to_be_bytes());
    bytes[8..].copy_from_slice(&tag);
    Cursor(bytes)
}

fn parts(cursor: Cursor) -> (u64, [u8; 8]) {
    let (seq, tag) = cursor.0.split_at(8);
    (
        u64::from_be_bytes(seq.try_into().expect("eight bytes")),
        tag.try_into().expect("eight bytes"),
    )
}

// Opening ------------------------------------------------------------------------------------

/// What a new database starts with.
#[derive(Clone, Copy, Debug)]
pub struct Identity {
    pub cell: u32,
    pub service: [u8; 16],
    pub restore_id: u64,
}

fn check_sqlite() -> Result<()> {
    if rusqlite::version_number() < OLDEST_SQLITE {
        return Err(StoreError::Unusable(format!(
            "SQLite {} is too old",
            rusqlite::version()
        )));
    }
    Ok(())
}

/// Opens the one connection that writes. A new database gets `new`; an existing one keeps what it
/// has.
pub fn open_writer(path: &Path, new: Identity) -> Result<Connection> {
    check_sqlite()?;
    let mut db = Connection::open(path)?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    db.set_prepared_statement_cache_capacity(64);
    db.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         PRAGMA foreign_keys = ON;
         PRAGMA journal_size_limit = 67108864;",
    )?;
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    match version {
        0 => {
            let tx = db.transaction()?;
            tx.execute_batch(include_str!("schema.sql"))?;
            tx.execute_batch(include_str!("moves.sql"))?;
            let mut set = tx.prepare("INSERT INTO meta VALUES (?, ?)")?;
            set.execute(params!["cell", new.cell])?;
            set.execute(params!["service", new.service])?;
            set.execute(params!["restore_id", new.restore_id.to_be_bytes()])?;
            set.execute(params!["default_bytes", kybisis_core::quota::MIB])?;
            set.execute(params!["policy_rev", 0])?;
            drop(set);
            tx.pragma_update(None, "user_version", SCHEMA)?;
            tx.commit()?;
        }
        2 => {
            let tx = db.transaction()?;
            tx.execute_batch(include_str!("moves.sql"))?;
            tx.pragma_update(None, "user_version", SCHEMA)?;
            tx.commit()?;
        }
        SCHEMA => {}
        other => {
            return Err(StoreError::Unusable(format!(
                "the database has layout {other} and this version of kybisis knows only {SCHEMA}{}",
                if other < SCHEMA {
                    ". It is from a preview that cannot be carried over"
                } else {
                    ""
                }
            )));
        }
    }
    Ok(db)
}

pub fn open_reader(path: &Path) -> Result<Connection> {
    check_sqlite()?;
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    db.set_prepared_statement_cache_capacity(64);
    Ok(db)
}

pub fn identity(db: &Connection) -> Result<Identity> {
    Ok(Identity {
        cell: meta(db, "cell")?,
        service: meta(db, "service")?,
        restore_id: u64::from_be_bytes(meta(db, "restore_id")?),
    })
}

fn meta<T: FromSql>(db: &Connection, key: &str) -> Result<T> {
    Ok(db
        .prepare_cached("SELECT value FROM meta WHERE key = ?")?
        .query_row([key], |r| r.get(0))?)
}

// Vaults -------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Keys {
    pub member: [u8; 32],
    pub admin: [u8; 32],
}

/// The keys of a vault that is here, or that a transition names.
pub fn keys(db: &Connection, vault: VaultId) -> Result<Keys> {
    db.prepare_cached(
        "SELECT member_pub, admin_pub FROM vaults WHERE id = ?1
         UNION ALL SELECT member_pub, admin_pub FROM transitions WHERE successor_id = ?1
         UNION ALL SELECT member_pub, admin_pub FROM arrivals WHERE id = ?1 LIMIT 1",
    )?
    .query_row([vault.0], |r| {
        Ok(Keys {
            member: r.get(0)?,
            admin: r.get(1)?,
        })
    })
    .optional()?
    .ok_or_else(|| Code::UnknownVault.into())
}

#[derive(Clone, Copy, Debug)]
struct Vault {
    vid: i64,
    pending: bool,
    source: Option<VaultId>,
    generation: u64,
    roster_rev: u64,
    held: bool,
    /// It is on its way to another service.
    frozen: bool,
    head: Cursor,
    policy: VaultPolicy,
    snapshot_bytes: u64,
    tail_bytes: u64,
    tail_count: u64,
}

impl Vault {
    fn used(&self) -> u64 {
        self.snapshot_bytes + self.tail_bytes
    }

    fn check_writable(&self) -> Result<()> {
        if self.held || self.frozen {
            return Err(Code::ReadOnly.into());
        }
        Ok(())
    }

    /// A successor takes over what its source holds, also if that is over the allowance.
    fn limit(&self, db: &Connection) -> Result<u64> {
        let limit = self.policy.limit(&server_policy(db)?);
        let Some(source) = self.source.filter(|_| self.pending) else {
            return Ok(limit);
        };
        let used: Option<u64> = db
            .prepare_cached("SELECT snapshot_bytes + tail_bytes FROM vaults WHERE id = ?")?
            .query_row([source.0], |r| r.get(0))
            .optional()?;
        Ok(limit.max(used.unwrap_or(0)))
    }
}

fn closed(note: Note) -> StoreError {
    StoreError::Refused(Failure {
        note: Some(Box::new((note.body, note.signature))),
        ..Code::Closed.into()
    })
}

/// A vault that is open or being prepared. The refusal for a replaced one has the transition.
fn vault(db: &Connection, id: VaultId) -> Result<Vault> {
    if let Some(vault) = open_vault(db, id)? {
        return Ok(vault);
    }
    Err(match transition(db, id)? {
        Some(note) => closed(note),
        None => Code::UnknownVault.into(),
    })
}

fn open_vault(db: &Connection, id: VaultId) -> Result<Option<Vault>> {
    Ok(db.prepare_cached(
        "SELECT vid, held, seq, tag, quota_bytes, policy_rev, snapshot_bytes, tail_bytes, tail_count,
                state = 'pending', source_id, generation, roster_rev,
                EXISTS (SELECT 1 FROM moves WHERE source_id = vaults.id AND NOT finished)
         FROM vaults WHERE id = ? AND state IN ('active','pending')",
    )?
    .query_row([id.0], |r| {
        Ok(Vault {
            vid: r.get(0)?,
            held: r.get(1)?,
            head: cursor(r.get(2)?, r.get(3)?),
            policy: VaultPolicy::from_stored(
                r.get(4)?,
                r.get(5)?,
            ),
            snapshot_bytes: r.get(6)?,
            tail_bytes: r.get(7)?,
            tail_count: r.get(8)?,
            pending: r.get(9)?,
            source: r.get::<_, Option<[u8; 16]>>(10)?.map(VaultId),
            generation: r.get(11)?,
            roster_rev: r.get(12)?,
            frozen: r.get(13)?,
        })
    })
    .optional()?)
}

#[derive(Clone, Copy, Debug)]
struct Image {
    iid: i64,
    id: SnapshotId,
    through: Cursor,
}

fn active(db: &Connection, vid: i64) -> Result<Image> {
    Ok(db
        .prepare_cached(
            "SELECT iid, image_id, through_seq, through_tag FROM images
             WHERE vid = ? AND phase = 'active'",
        )?
        .query_row([vid], |r| {
            Ok(Image {
                iid: r.get(0)?,
                id: SnapshotId(r.get(1)?),
                through: cursor(r.get(2)?, r.get(3)?),
            })
        })?)
}

/// Whether the position is one this vault's current history went through and still has.
fn recognizes(db: &Connection, vid: i64, at: Cursor) -> Result<bool> {
    let (seq, tag) = parts(at);
    if i64::try_from(seq).is_err() {
        return Ok(false);
    }
    // The entries after a retained snapshot are kept, so its position stays valid.
    Ok(db
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM log WHERE vid = ?1 AND seq = ?2 AND tag = ?3)
                 OR EXISTS (SELECT 1 FROM images WHERE vid = ?1 AND through_seq = ?2
                            AND through_tag = ?3 AND phase IN ('active','retained'))",
        )?
        .query_row(params![vid, seq, tag], |r| r.get(0))?)
}

fn check_size(bytes: &[u8], max: u64) -> Result<()> {
    if bytes.is_empty() {
        return Err(Code::BadRequest.into());
    }
    if bytes.len() as u64 > max {
        return Err(Code::TooLarge.into());
    }
    Ok(())
}

// Creating -----------------------------------------------------------------------------------

/// Allows one vault to be created with this secret until `expires_at`.
pub fn authorize(db: &Connection, token: [u8; 16], expires_at: u64) -> Result<()> {
    db.execute(
        "INSERT INTO authorizations VALUES (?, ?)",
        params![token_digest(token), expires_at],
    )?;
    Ok(())
}

fn token_digest(token: [u8; 16]) -> [u8; 32] {
    Sha256::digest(token).into()
}

/// Repeating the same creation succeeds without another permission, so a lost answer is harmless.
pub fn create(
    db: &Connection,
    limits: &Limits,
    id: VaultId,
    request: &Create,
    now: u64,
) -> Result<()> {
    if arrival(db, id).is_ok() {
        // Also one that was withdrawn. Its ID is used up.
        return Err(Code::Conflict.into());
    }
    let digest = create_digest(request);
    let existing: Option<[u8; 32]> = db
        .prepare_cached("SELECT create_digest FROM vaults WHERE id = ?")?
        .query_row([id.0], |r| r.get(0))
        .optional()?;
    if let Some(existing) = existing {
        return if existing == digest {
            Ok(())
        } else {
            Err(Code::Conflict.into())
        };
    }
    check_size(&request.roster, MAX_ROSTER as u64)?;
    check_new(db, limits, id, request)?;
    permit(db, limits, request, now)?;
    insert(db, limits, id, request, &Origin::default())
}

/// Uses up the permission in the request, if a permission is needed.
fn permit(db: &Connection, limits: &Limits, request: &Create, now: u64) -> Result<()> {
    let allowed = match request.authorization {
        Some(token) => {
            let used = db.execute(
                "DELETE FROM authorizations WHERE token_digest = ? AND expires_at > ?",
                params![token_digest(token), now],
            )?;
            used > 0
        }
        None => has_room(db, limits)?,
    };
    if !allowed {
        return Err(Code::NotAllowed.into());
    }
    Ok(())
}

/// Whether a vault can be created without a link.
pub fn has_room(db: &Connection, limits: &Limits) -> Result<bool> {
    if limits.open_vaults == 0 {
        return Ok(false);
    }
    let sql = "SELECT count(*) FROM (SELECT 1 FROM vaults
         WHERE state = 'active' OR (state = 'pending' AND source_id IS NULL) LIMIT ?)";
    let vaults: u64 = db.query_row(sql, [limits.open_vaults], |r| r.get(0))?;
    Ok(vaults < limits.open_vaults)
}

pub fn exists(db: &Connection, id: VaultId) -> Result<bool> {
    let sql = "SELECT EXISTS (SELECT 1 FROM vaults WHERE id = ?)";
    Ok(db.query_row(sql, [id.0], |r| r.get(0))?)
}

fn create_digest(request: &Create) -> [u8; 32] {
    Sha256::new()
        .chain_update(request.admin_pub)
        .chain_update(request.member_pub)
        .chain_update(request.cursor.0)
        .chain_update(request.snapshot.0)
        .chain_update(Sha256::digest(&request.manifest))
        .chain_update(&request.roster)
        .finalize()
        .into()
}

/// Where a vault comes from. The default is nowhere.
#[derive(Default)]
struct Origin {
    source: Option<VaultId>,
    generation: u64,
    policy: VaultPolicy,
    expires_at: Option<u64>,
}

fn check_new(db: &Connection, limits: &Limits, id: VaultId, request: &Create) -> Result<()> {
    check_size(&request.manifest, limits.fragment)?;
    if parts(request.cursor).0 != 0 || id.cell() != meta::<u32>(db, "cell")? {
        return Err(Code::BadRequest.into());
    }
    Ok(())
}

fn insert(
    db: &Connection,
    limits: &Limits,
    id: VaultId,
    request: &Create,
    origin: &Origin,
) -> Result<()> {
    check_new(db, limits, id, request)?;
    let (_, tag) = parts(request.cursor);
    let bytes = request.manifest.len() as u64;
    admit_growth(0, bytes, origin.policy.limit(&server_policy(db)?))?;
    db.execute(
        "INSERT INTO vaults (id, state, member_pub, admin_pub, create_digest, seq, tag,
             snapshot_bytes, source_id, generation, expires_at, roster_rev, roster,
             quota_bytes, policy_rev)
         VALUES (?, ?, ?, ?, ?, 0, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            id.0,
            if origin.expires_at.is_some() {
                "pending"
            } else {
                "active"
            },
            request.member_pub,
            request.admin_pub,
            create_digest(request),
            tag,
            bytes,
            origin.source.map(|s| s.0),
            origin.generation,
            origin.expires_at,
            u64::from(!request.roster.is_empty()),
            request.roster,
            origin.policy.override_bytes(),
            origin.policy.revision(),
        ],
    )?;
    let vid = db.last_insert_rowid();
    db.execute(
        "INSERT INTO images (vid, image_id, phase, through_seq, through_tag, manifest, stored_bytes)
         VALUES (?, ?, 'active', 0, ?, ?, ?)",
        params![vid, request.snapshot.0, tag, request.manifest, bytes],
    )
    .map_err(taken_is_conflict)?;
    Ok(())
}

fn taken_is_conflict(error: rusqlite::Error) -> StoreError {
    match error.sqlite_error_code() {
        Some(ErrorCode::ConstraintViolation) => Code::Conflict.into(),
        _ => error.into(),
    }
}

// Replacing ----------------------------------------------------------------------------------

/// What took the place of `source`.
pub fn transition(db: &Connection, source: VaultId) -> Result<Option<Note>> {
    Ok(db
        .prepare_cached(
            "SELECT note, signature FROM transitions WHERE source_id = ?1 UNION ALL
             SELECT note, signature FROM moves WHERE source_id = ?1 AND finished",
        )?
        .query_row([source.0], |r| {
            Ok(Note {
                body: r.get(0)?,
                signature: r.get(1)?,
            })
        })
        .optional()?)
}

/// The transition `back` steps before the vault, 0 being the one that led to it.
pub fn history(db: &Connection, id: VaultId, back: u32) -> Result<Option<Note>> {
    if open_vault(db, id)?.is_none() {
        return Err(Code::UnknownVault.into());
    }
    let mut earlier =
        db.prepare_cached("SELECT source_id FROM transitions WHERE successor_id = ?")?;
    let mut vault = id;
    for _ in 0..back {
        let source = earlier.query_row([vault.0], |r| r.get(0)).optional()?;
        match source {
            Some(source) => vault = VaultId(source),
            None => return Ok(None),
        }
    }
    let source = earlier.query_row([vault.0], |r| r.get(0)).optional()?;
    source.map_or(Ok(None), |source| transition(db, VaultId(source)))
}

/// Every transition, in an order in which they can be handed over.
pub fn transitions(db: &Connection) -> Result<Vec<Note>> {
    let sql = "SELECT note, signature FROM transitions ORDER BY generation";
    let mut notes = notes(db, sql)?;
    // A restore also looks at databases as they are, and an older one has no such table.
    if db.table_exists(None, "moves")? {
        let sql = "SELECT note, signature FROM moves WHERE finished";
        notes.extend(self::notes(db, sql)?);
    }
    Ok(notes)
}

fn notes(db: &Connection, sql: &str) -> Result<Vec<Note>> {
    Ok(db
        .prepare(sql)?
        .query_map([], |r| {
            Ok(Note {
                body: r.get(0)?,
                signature: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// The generation of a vault whose content is gone and that only a transition names.
fn lost_generation(db: &Connection, id: VaultId) -> Result<u64> {
    db.prepare_cached("SELECT generation FROM transitions WHERE successor_id = ?")?
        .query_row([id.0], |r| r.get(0))
        .optional()?
        .ok_or_else(|| Code::UnknownVault.into())
}

/// Prepares the vault that may replace `source`. It needs no permission from the operator: it adds
/// nothing that lasts beyond what `source` may use anyway. Repeating the request extends its time.
///
/// The caller has checked that the administrator of `source` sent this.
pub fn prepare_successor(
    db: &Connection,
    limits: &Limits,
    source: VaultId,
    request: &Successor,
    now: u64,
) -> Result<()> {
    if let Some(note) = transition(db, source)? {
        return Err(closed(note));
    }
    let create = &request.create;
    let fits = create.roster.is_empty() && create.authorization.is_none();
    if !fits || !request.is_proven(source) {
        return Err(Code::BadRequest.into());
    }
    let present = open_vault(db, source)?;
    let origin = match &present {
        Some(vault) if vault.pending => return Err(Code::Conflict.into()),
        Some(vault) if vault.frozen => return Err(Code::ReadOnly.into()),
        Some(vault) => Origin {
            source: Some(source),
            generation: vault.generation + 1,
            policy: vault.policy.for_successor(),
            expires_at: Some(now + PENDING_MS),
        },
        None => Origin {
            source: Some(source),
            generation: lost_generation(db, source)? + 1,
            expires_at: Some(now + PENDING_MS),
            ..Origin::default()
        },
    };
    let existing: Option<([u8; 32], String, Option<[u8; 16]>)> = db
        .prepare_cached("SELECT create_digest, state, source_id FROM vaults WHERE id = ?")?
        .query_row([request.vault.0], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    if let Some((digest, state, from)) = existing {
        if state == "dropped" {
            // Its remains are being deleted. Then there is room for a new one.
            return Err(Code::Busy.into());
        }
        if digest != create_digest(create) || state != "pending" || from != Some(source.0) {
            return Err(Code::Conflict.into());
        }
        db.execute(
            "UPDATE vaults SET expires_at = ? WHERE id = ?",
            params![origin.expires_at, request.vault.0],
        )?;
        return Ok(());
    }
    let others: i64 = db.query_row(
        "SELECT count(*) FROM vaults WHERE state <> 'active' AND state = 'pending' AND source_id = ?",
        [source.0],
        |r| r.get(0),
    )?;
    if others >= MAX_PENDING {
        return Err(Code::StagingCapacity.into());
    }
    insert(db, limits, request.vault, create, &origin)
}

/// Closes `source` and opens the successor its administrator prepared, in one step. Repeating the
/// same replacement succeeds, whatever happened to the successor since.
pub fn replace(db: &Connection, source: VaultId, request: &Replace) -> Result<()> {
    let keys = keys(db, source)?;
    let note = request
        .note
        .verified(&keys.admin)
        .filter(|note| note.source == source && note.origin.is_none())
        .ok_or(Code::BadRequest)?;
    if let Some(done) = transition(db, source)? {
        return if done == request.note {
            Ok(())
        } else {
            Err(closed(done))
        };
    }
    check_size(&request.roster, MAX_ROSTER as u64)?;
    let present = open_vault(db, source)?;
    let generation = match (&present, request.head) {
        (Some(vault), Some(head)) => {
            vault.check_writable()?;
            if vault.pending || vault.head != head || vault.roster_rev != request.roster_rev {
                return Err(Code::Conflict.into());
            }
            vault.generation
        }
        // Somebody believes the vault is lost, and it is here.
        (Some(_), None) => return Err(Code::Conflict.into()),
        (None, None) => lost_generation(db, source)?,
        (None, Some(_)) => return Err(Code::UnknownVault.into()),
    };
    if note.generation != generation + 1 {
        return Err(Code::BadRequest.into());
    }
    let next = open_vault(db, note.successor)?.ok_or(Code::Conflict)?;
    let named = Keys {
        member: note.member_pub,
        admin: note.admin_pub,
    };
    if !next.pending
        || next.source != Some(source)
        || self::keys(db, note.successor)? != named
        || active(db, next.vid)?.id != request.snapshot
    {
        return Err(Code::Conflict.into());
    }
    record(db, &note, &request.note)?;
    db.execute(
        "UPDATE vaults SET state = 'active', expires_at = NULL, roster_rev = ?, roster = ?
         WHERE vid = ?",
        params![request.roster_rev + 1, request.roster, next.vid],
    )?;
    set_recovery(db, next.vid, request.recovery.as_ref())
}

/// Stores a transition and closes its source, whose content is deleted in small steps later.
fn record(db: &Connection, transition: &Transition, note: &Note) -> Result<()> {
    db.execute(
        "INSERT INTO transitions VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            transition.source.0,
            transition.successor.0,
            transition.op_id.0,
            transition.generation,
            transition.admin_pub,
            transition.member_pub,
            note.body,
            note.signature,
        ],
    )
    .map_err(taken_is_conflict)?;
    close(db, transition.source, Some(transition.successor))
}

/// Closes a vault that something else took the place of, and gives up other plans for it.
fn close(db: &Connection, source: VaultId, successor: Option<VaultId>) -> Result<()> {
    let vid: Option<i64> = db
        .query_row("SELECT vid FROM vaults WHERE id = ?", [source.0], |r| {
            r.get(0)
        })
        .optional()?;
    if let Some(vid) = vid {
        retire(db, vid, "closed")?;
    }
    let mut others = db.prepare_cached(
        "SELECT vid FROM vaults WHERE state <> 'active' AND state = 'pending'
             AND source_id = ? AND id IS NOT ?",
    )?;
    let others = others
        .query_map(params![source.0, successor.map(|s| s.0)], |r| {
            r.get::<_, i64>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for vid in others {
        retire(db, vid, "dropped")?;
    }
    Ok(())
}

/// Takes a vault out of use. [`sweep`] deletes its content.
fn retire(db: &Connection, vid: i64, state: &str) -> Result<()> {
    db.execute(
        "UPDATE arrivals SET state = 'withdrawn'
         WHERE state = 'waiting' AND id = (SELECT id FROM vaults WHERE vid = ?)",
        [vid],
    )?;
    db.execute(
        "UPDATE vaults SET state = ?, expires_at = NULL, held = 0, snapshot_bytes = 0,
                tail_bytes = 0, tail_count = 0 WHERE vid = ?",
        params![state, vid],
    )?;
    db.execute(
        "UPDATE images SET phase = 'dropped', reserved_bytes = 0 WHERE vid = ?",
        [vid],
    )?;
    set_recovery(db, vid, None)
}

/// Learns after a restore which vaults were replaced since the backup. Each note has to be signed
/// by the administrator of its source, whose key is here already or comes from the note before.
///
/// Returns how many were new. Vaults that take writes are left alone: they are either newer than
/// the notes, or an administrator has confirmed them.
pub fn hand_over(db: &Connection, notes: &[Note]) -> Result<usize> {
    let mut new = 0;
    for note in notes {
        // Read once without trusting it, to find the key to check it with.
        let source = Transition::decode(&note.body)
            .map_err(|_| Code::BadRequest)?
            .source;
        let known = keys(db, source)?;
        let content = note.verified(&known.admin).ok_or(Code::BadRequest)?;
        if let Some(stored) = transition(db, source)? {
            if stored == *note {
                continue;
            }
            return Err(Code::Conflict.into());
        }
        let generation = match open_vault(db, source)? {
            Some(vault) if vault.pending || !vault.held => return Err(Code::Conflict.into()),
            Some(vault) => vault.generation,
            None => lost_generation(db, source)?,
        };
        if !content.follows(source, generation) {
            return Err(Code::BadRequest.into());
        }
        if content.origin.is_some() {
            db.execute(
                "INSERT OR REPLACE INTO moves VALUES (?, ?, 1, ?, ?, x'')",
                params![source.0, content.op_id.0, note.body, note.signature],
            )?;
            close(db, source, None)?;
        } else if content.successor.cell() == meta::<u32>(db, "cell")? {
            record(db, &content, note)?;
        } else {
            return Err(Code::BadRequest.into());
        }
        new += 1;
    }
    Ok(new)
}

// Leaving for another service ----------------------------------------------------------------

fn departure(db: &Connection, source: VaultId) -> Result<Option<(SnapshotId, Departure)>> {
    Ok(db
        .prepare_cached(
            "SELECT attempt, note, signature, roster FROM moves
             WHERE source_id = ? AND NOT finished",
        )?
        .query_row([source.0], |r| {
            let departure = Departure {
                position: None,
                note: Note {
                    body: r.get(1)?,
                    signature: r.get(2)?,
                },
                roster: r.get(3)?,
            };
            Ok((SnapshotId(r.get(0)?), departure))
        })
        .optional()?)
}

/// What an administrator needs to go on with a move.
pub fn departing(db: &Connection, source: VaultId) -> Result<Departure> {
    vault(db, source)?;
    let departure = departure(db, source)?.ok_or(Code::NotFound)?;
    Ok(departure.1)
}

/// Freezes a vault whose content is complete at another service. Repeating the request succeeds.
///
/// The caller has checked that an administrator sent this.
pub fn depart(db: &Connection, source: VaultId, request: &Departure) -> Result<()> {
    let vault = vault(db, source)?;
    let note = request
        .note
        .verified(&keys(db, source)?.admin)
        .filter(|note| note.origin.is_some() && note.follows(source, vault.generation))
        .ok_or(Code::BadRequest)?;
    check_size(&request.roster, MAX_ROSTER as u64)?;
    let (head, roster_rev) = request.position.ok_or(Code::BadRequest)?;
    if let Some((_, present)) = departure(db, source)? {
        return if present.note == request.note {
            Ok(())
        } else {
            Err(Code::Conflict.into())
        };
    }
    vault.check_writable()?;
    if vault.pending || vault.head != head || vault.roster_rev != roster_rev {
        return Err(Code::Conflict.into());
    }
    db.execute(
        "INSERT INTO moves VALUES (?, ?, 0, ?, ?, ?)",
        params![
            source.0,
            note.op_id.0,
            request.note.body,
            request.note.signature,
            request.roster
        ],
    )?;
    Ok(())
}

/// Lets a vault take writes again, because the new one at the other service was withdrawn.
pub fn stay(db: &Connection, source: VaultId, attempt: SnapshotId) -> Result<()> {
    vault(db, source)?;
    match departure(db, source)? {
        // The answer to an earlier request was lost.
        None => Ok(()),
        Some((present, _)) if present == attempt => {
            db.execute("DELETE FROM moves WHERE source_id = ?", [source.0])?;
            Ok(())
        }
        Some(_) => Err(Code::Conflict.into()),
    }
}

/// Closes a vault that takes writes at the other service now. Returns the note that says so.
///
/// If a backup from before the vault was frozen was restored, only the administrator has the note, and
/// gives it. The caller has checked that an administrator sent this.
pub fn finish(
    db: &Connection,
    source: VaultId,
    attempt: SnapshotId,
    given: Option<&Note>,
) -> Result<Note> {
    if let Some(note) = transition(db, source)? {
        let done = Transition::decode(&note.body).map_err(|_| Code::Internal)?;
        return if done.origin.is_some() && done.op_id.0 == attempt.0 {
            Ok(note)
        } else {
            Err(closed(note))
        };
    }
    let vault = vault(db, source)?;
    let note = match (departure(db, source)?, given) {
        (Some((present, departure)), _) if present == attempt => departure.note,
        (None, Some(note)) if !vault.pending => {
            note.verified(&keys(db, source)?.admin)
                .filter(|t| t.origin.is_some() && t.follows(source, vault.generation))
                .filter(|t| t.op_id.0 == attempt.0)
                .ok_or(Code::BadRequest)?;
            note.clone()
        }
        _ => return Err(Code::Conflict.into()),
    };
    db.execute(
        "INSERT OR REPLACE INTO moves VALUES (?, ?, 1, ?, ?, x'')",
        params![source.0, attempt.0, note.body, note.signature],
    )?;
    close(db, source, None)?;
    Ok(note)
}

// Coming from another service ----------------------------------------------------------------

/// Announces a vault from another service. It can be filled, and takes writes once it is
/// activated. Repeating the request gives it more time.
pub fn announce(
    db: &Connection,
    limits: &Limits,
    id: VaultId,
    request: &Create,
    now: u64,
) -> Result<()> {
    if !request.roster.is_empty() {
        return Err(Code::BadRequest.into());
    }
    let expires_at = now + PENDING_MS;
    match arrival(db, id) {
        Ok(Destination::Waiting(_)) => {
            let same = db.execute(
                "UPDATE vaults SET expires_at = ? WHERE id = ? AND create_digest = ?",
                params![expires_at, id.0, create_digest(request)],
            )?;
            return if same == 1 {
                Ok(())
            } else {
                Err(Code::Conflict.into())
            };
        }
        Ok(_) => return Err(Code::Conflict.into()),
        Err(error) if error.code() == Code::UnknownVault => {}
        Err(error) => return Err(error),
    }
    if exists(db, id)? {
        return Err(Code::Conflict.into());
    }
    check_new(db, limits, id, request)?;
    permit(db, limits, request, now)?;
    let origin = Origin {
        expires_at: Some(expires_at),
        ..Origin::default()
    };
    insert(db, limits, id, request, &origin)?;
    db.execute(
        "INSERT INTO arrivals VALUES (?, ?, ?, 'waiting', NULL)",
        params![id.0, request.member_pub, request.admin_pub],
    )?;
    Ok(())
}

/// How far a vault from another service is.
pub fn arrival(db: &Connection, id: VaultId) -> Result<Destination> {
    let stored: Option<(String, Option<[u8; 16]>)> = db
        .prepare_cached("SELECT state, snapshot_id FROM arrivals WHERE id = ?")?
        .query_row([id.0], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    match stored.ok_or(Code::UnknownVault)? {
        (_, Some(snapshot)) => Ok(Destination::Active(SnapshotId(snapshot))),
        (state, None) if state == "waiting" => {
            let vid = vault(db, id)?.vid;
            Ok(Destination::Waiting(active(db, vid)?.id))
        }
        _ => Ok(Destination::Absent),
    }
}

/// Lets it take writes, if its content is the snapshot that the administrator means.
pub fn activate(db: &Connection, id: VaultId, request: &Activate) -> Result<()> {
    check_size(&request.roster, MAX_ROSTER as u64)?;
    match arrival(db, id)? {
        Destination::Active(snapshot) if snapshot == request.snapshot => return Ok(()),
        Destination::Waiting(snapshot) if snapshot == request.snapshot => {}
        _ => return Err(Code::Conflict.into()),
    }
    let vid = vault(db, id)?.vid;
    db.execute(
        "UPDATE vaults SET state = 'active', expires_at = NULL, roster_rev = 1, roster = ?
         WHERE vid = ?",
        params![request.roster, vid],
    )?;
    // A late upload must not take the place of what the devices build on now.
    db.execute(
        "UPDATE images SET phase = 'dropped', reserved_bytes = 0
         WHERE vid = ? AND phase = 'staging'",
        [vid],
    )?;
    db.execute(
        "UPDATE arrivals SET state = 'active', snapshot_id = ? WHERE id = ?",
        params![request.snapshot.0, id.0],
    )?;
    Ok(())
}

/// Gives it up for good, unless it takes writes already.
pub fn withdraw(db: &Connection, id: VaultId) -> Result<()> {
    match arrival(db, id)? {
        Destination::Absent => Ok(()),
        Destination::Active(_) => Err(Code::Conflict.into()),
        Destination::Waiting(_) => retire(db, vault(db, id)?.vid, "dropped"),
    }
}

// Device list --------------------------------------------------------------------------------

pub fn roster(db: &Connection, id: VaultId) -> Result<StoredRoster> {
    let vid = vault(db, id)?.vid;
    Ok(db
        .prepare_cached("SELECT roster_rev, roster FROM vaults WHERE vid = ?")?
        .query_row([vid], |r| {
            Ok(StoredRoster {
                revision: r.get(0)?,
                roster: r.get(1)?,
                recovery: None,
            })
        })?)
}

/// Replaces the list if nobody else did since the administrator read it. After a restore the
/// administrator may know a much later revision, which is welcome as long as nothing else is
/// written.
pub fn set_roster(db: &Connection, id: VaultId, request: &StoredRoster) -> Result<()> {
    check_size(&request.roster, MAX_ROSTER as u64)?;
    let vault = vault(db, id)?;
    if vault.pending {
        return Err(Code::Conflict.into());
    }
    if vault.frozen {
        return Err(Code::ReadOnly.into());
    }
    let next = if vault.held {
        request.revision > vault.roster_rev
    } else {
        request.revision == vault.roster_rev + 1
    };
    if !next {
        return Err(Code::Conflict.into());
    }
    db.execute(
        "UPDATE vaults SET roster_rev = ?, roster = ? WHERE vid = ?",
        params![request.revision, request.roster, vault.vid],
    )?;
    set_recovery(db, vault.vid, request.recovery.as_ref())
}

/// Keeps what the vault's present recovery sheet opens, and forgets any earlier one.
fn set_recovery(db: &Connection, vid: i64, escrow: Option<&Escrow>) -> Result<()> {
    db.execute("DELETE FROM recovery WHERE vid = ?", [vid])?;
    if let Some(escrow) = escrow {
        check_size(&escrow.note, MAX_ESCROW as u64)?;
        db.execute(
            "INSERT INTO recovery VALUES (?, ?, ?)",
            params![vid, escrow.lookup, escrow.note],
        )
        .map_err(taken_is_conflict)?;
    }
    Ok(())
}

/// What is kept for the sheet with this ID.
pub fn recovery(db: &Connection, cell: u32, lookup: [u8; 16]) -> Result<Vec<u8>> {
    if cell != meta::<u32>(db, "cell")? {
        return Err(Code::NotFound.into());
    }
    db.prepare_cached("SELECT note FROM recovery WHERE lookup = ?")?
        .query_row([lookup], |r| r.get(0))
        .optional()?
        .ok_or_else(|| Code::NotFound.into())
}

// Ordinary sync ------------------------------------------------------------------------------

fn full_required(db: &Connection, vid: i64) -> Result<StoreError> {
    Ok(StoreError::Refused(Failure {
        snapshot: Some(active(db, vid)?.id),
        ..Code::FullRequired.into()
    }))
}

/// The entries after a position the vault recognizes.
fn after(
    db: &Connection,
    limits: &Limits,
    vault: &Vault,
    at: Cursor,
    receipt: Option<OpId>,
) -> Result<Page> {
    let mut entries: Vec<SealedEntry> = Vec::new();
    let mut statement = db.prepare_cached(
        "SELECT seq, tag, op_id, length(body), body FROM log
         WHERE vid = ? AND seq > ? ORDER BY seq LIMIT ?",
    )?;
    let mut rows = statement.query(params![vault.vid, parts(at).0, limits.read_entries])?;
    let mut bytes = 0;
    while let Some(row) = rows.next()? {
        bytes += row.get::<_, u64>(3)?;
        if bytes > limits.read_bytes && !entries.is_empty() {
            break;
        }
        entries.push(SealedEntry {
            cursor: cursor(row.get(0)?, row.get(1)?),
            op_id: OpId(row.get(2)?),
            batch: row.get(4)?,
        });
    }
    Ok(Page {
        through: entries.last().map_or(at, |e| e.cursor),
        entries,
        head: vault.head,
        snapshot: active(db, vault.vid)?.id,
        read_only: vault.held || vault.frozen,
        moving: vault.frozen,
        roster_rev: vault.roster_rev,
        receipt,
        tail_count: vault.tail_count,
        tail_bytes: vault.tail_bytes,
        snapshot_bytes: vault.snapshot_bytes,
    })
}

/// Call this inside a transaction, so that the parts of the answer belong together.
pub fn read(db: &Connection, limits: &Limits, id: VaultId, at: Option<Cursor>) -> Result<Page> {
    let vault = vault(db, id)?;
    match at {
        Some(at) if recognizes(db, vault.vid, at)? => after(db, limits, &vault, at, None),
        _ => Err(full_required(db, vault.vid)?),
    }
}

pub fn append(
    db: &Connection,
    limits: &Limits,
    id: VaultId,
    request: &Append,
    tag: [u8; 8],
    now: u64,
) -> Result<Page> {
    let vault_before = vault(db, id)?;
    let vid = vault_before.vid;
    let digest: [u8; 32] = Sha256::digest(&request.batch).into();
    let stored: Option<[u8; 32]> = db
        .prepare_cached("SELECT body_digest FROM receipts WHERE vid = ? AND op_id = ?")?
        .query_row(params![vid, request.op_id.0], |r| r.get(0))
        .optional()?;
    if let Some(stored) = stored {
        if stored != digest {
            return Err(Code::OperationReused.into());
        }
        // The position may have moved on since the first attempt. Only the content counts.
        if !recognizes(db, vid, request.after)? {
            return Err(full_required(db, vid)?);
        }
        return after(
            db,
            limits,
            &vault_before,
            request.after,
            Some(request.op_id),
        );
    }
    check_size(&request.batch, limits.fragment)?;
    vault_before.check_writable()?;
    if vault_before.pending {
        return Err(Code::Conflict.into());
    }
    if !recognizes(db, vid, request.after)? {
        return Err(full_required(db, vid)?);
    }
    if vault_before.tail_count >= limits.tail_entries {
        return Err(Code::CompactionRequired.into());
    }
    let bytes = request.batch.len() as u64;
    let limit = vault_before.limit(db)?;
    admit_growth(vault_before.used(), bytes, limit)?;

    let seq = parts(vault_before.head).0 + 1;
    db.prepare_cached("INSERT INTO log (vid, seq, tag, op_id, body) VALUES (?, ?, ?, ?, ?)")?
        .execute(params![vid, seq, tag, request.op_id.0, request.batch])?;
    db.prepare_cached("INSERT INTO receipts VALUES (?, ?, ?, ?)")?
        .execute(params![vid, request.op_id.0, digest, now + RECEIPT_MS])?;
    db.prepare_cached(
        "UPDATE vaults SET seq = ?, tag = ?, tail_bytes = tail_bytes + ?, tail_count = tail_count + 1
         WHERE vid = ?",
    )?
    .execute(params![seq, tag, bytes, vid])?;
    after(
        db,
        limits,
        &vault(db, id)?,
        request.after,
        Some(request.op_id),
    )
}

/// An administrator confirms that a restored vault is the latest generation.
pub fn confirm(db: &Connection, id: VaultId) -> Result<()> {
    let vault = vault(db, id)?;
    if vault.pending {
        return Err(Code::Conflict.into());
    }
    db.execute("UPDATE vaults SET held = 0 WHERE vid = ?", [vault.vid])?;
    Ok(())
}

// Snapshots ----------------------------------------------------------------------------------

const READABLE: &str = "phase IN ('active','retained')";

pub fn snapshot(db: &Connection, id: VaultId, snapshot: SnapshotId) -> Result<Snapshot> {
    let vid = vault(db, id)?.vid;
    db.prepare_cached(&format!(
        "SELECT through_seq, through_tag, data_pages, index_pages, stored_bytes, manifest
         FROM images WHERE vid = ? AND image_id = ? AND {READABLE}"
    ))?
    .query_row(params![vid, snapshot.0], |r| {
        Ok(Snapshot {
            through: cursor(r.get(0)?, r.get(1)?),
            data_pages: r.get(2)?,
            index_pages: r.get(3)?,
            bytes: r.get(4)?,
            manifest: r.get(5)?,
            pinned_until: None,
        })
    })
    .optional()?
    .ok_or_else(|| Code::SnapshotGone.into())
}

/// Keeps the snapshot and the log after it for a reader.
pub fn pin(db: &Connection, id: VaultId, snap: SnapshotId, now: u64) -> Result<Snapshot> {
    let found = snapshot(db, id, snap)?;
    let until = now + PIN_MS;
    db.prepare_cached("UPDATE images SET expires_at = max(expires_at, ?) WHERE image_id = ?")?
        .execute(params![until, snap.0])?;
    Ok(Snapshot {
        pinned_until: Some(until),
        ..found
    })
}

pub fn page(
    db: &Connection,
    id: VaultId,
    snapshot: SnapshotId,
    kind: PageKind,
    number: u32,
) -> Result<Vec<u8>> {
    let vid = vault(db, id)?.vid;
    db.prepare_cached(&format!(
        "SELECT body FROM pages WHERE kind = ? AND page_no = ? AND iid =
             (SELECT iid FROM images WHERE vid = ? AND image_id = ? AND {READABLE})"
    ))?
    .query_row(params![kind.code(), number, vid, snapshot.0], |r| r.get(0))
    .optional()?
    .ok_or_else(|| Code::SnapshotGone.into())
}

// Uploading ----------------------------------------------------------------------------------

/// The log a snapshot through `through` leaves: bytes and entries.
fn tail_after(db: &Connection, vid: i64, through: Cursor) -> Result<(u64, u64)> {
    Ok(db
        .prepare_cached(
            "SELECT coalesce(sum(length(body)), 0), count(*) FROM log WHERE vid = ? AND seq > ?",
        )?
        .query_row(params![vid, parts(through).0], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?)
}

/// Whether a snapshot that replaces `previous` and covers `through` may be published now.
fn check_basis(
    db: &Connection,
    vault: &Vault,
    previous: SnapshotId,
    through: Cursor,
) -> Result<Image> {
    vault.check_writable()?;
    let active = active(db, vault.vid)?;
    if active.id != previous
        || parts(through).0 < parts(active.through).0
        || !recognizes(db, vault.vid, through)?
    {
        return Err(Code::Conflict.into());
    }
    Ok(active)
}

/// Starts an upload, or continues the same one.
pub fn begin_upload(
    db: &Connection,
    limits: &Limits,
    id: VaultId,
    request: &Upload,
    now: u64,
) -> Result<()> {
    let vault = vault(db, id)?;
    check_basis(db, &vault, request.previous, request.through)?;
    let (tail, _) = tail_after(db, vault.vid, request.through)?;
    let total = request
        .bytes
        .checked_add(tail)
        .ok_or(QuotaError::Overflow)?;
    admit_compaction(vault.used(), total, vault.limit(db)?)?;
    let (seq, tag) = parts(request.through);
    let renewed = db.execute(
        "UPDATE images SET expires_at = ? WHERE vid = ? AND image_id = ? AND phase = 'staging'
             AND previous_id = ? AND through_seq = ? AND through_tag = ? AND reserved_bytes = ?",
        params![
            now + UPLOAD_MS,
            vault.vid,
            request.snapshot.0,
            request.previous.0,
            seq,
            tag,
            request.bytes
        ],
    )?;
    if renewed > 0 {
        return Ok(());
    }
    let (reserved, own): (u64, i64) = db.query_row(
        "SELECT coalesce(sum(reserved_bytes), 0), count(*) FILTER (WHERE vid = ?)
         FROM images WHERE phase <> 'active' AND phase = 'staging'",
        [vault.vid],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let fits = reserved
        .checked_add(request.bytes)
        .is_some_and(|sum| sum <= limits.staging_pool);
    if own >= MAX_UPLOADS || !fits {
        return Err(Code::StagingCapacity.into());
    }
    db.execute(
        "INSERT INTO images (vid, image_id, phase, previous_id, through_seq, through_tag,
                             reserved_bytes, expires_at)
         VALUES (?, ?, 'staging', ?, ?, ?, ?, ?)",
        params![
            vault.vid,
            request.snapshot.0,
            request.previous.0,
            seq,
            tag,
            request.bytes,
            now + UPLOAD_MS
        ],
    )
    .map_err(taken_is_conflict)?;
    Ok(())
}

#[derive(Debug)]
struct Staged {
    iid: i64,
    previous: SnapshotId,
    through: Cursor,
    stored: u64,
    reserved: u64,
}

fn staged(db: &Connection, vid: i64, snapshot: SnapshotId) -> Result<Staged> {
    db.prepare_cached(
        "SELECT iid, previous_id, through_seq, through_tag, stored_bytes, reserved_bytes
         FROM images WHERE vid = ? AND image_id = ? AND phase = 'staging'",
    )?
    .query_row(params![vid, snapshot.0], |r| {
        Ok(Staged {
            iid: r.get(0)?,
            previous: SnapshotId(r.get(1)?),
            through: cursor(r.get(2)?, r.get(3)?),
            stored: r.get(4)?,
            reserved: r.get(5)?,
        })
    })
    .optional()?
    .ok_or_else(|| Code::NotFound.into())
}

/// Stores one page. The same page may be sent again.
pub fn put_page(
    db: &Connection,
    limits: &Limits,
    id: VaultId,
    snapshot: SnapshotId,
    (kind, number): (PageKind, u32),
    body: &[u8],
) -> Result<()> {
    check_size(body, limits.snapshot_page)?;
    let staged = staged(db, vault(db, id)?.vid, snapshot)?;
    let kind = kind.code();
    let digest = page_digest(body);
    let old: Option<([u8; 32], u64)> = db
        .prepare_cached(
            "SELECT digest, length(body) FROM pages WHERE iid = ? AND kind = ? AND page_no = ?",
        )?
        .query_row(params![staged.iid, kind, number], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    if old.as_ref().is_some_and(|(d, _)| *d == digest) {
        return Ok(());
    }
    let stored = staged.stored - old.map_or(0, |(_, n)| n) + body.len() as u64;
    if stored > staged.reserved {
        return Err(Code::TooLarge.into());
    }
    db.prepare_cached(
        "INSERT OR REPLACE INTO pages (iid, kind, page_no, digest, body) VALUES (?, ?, ?, ?, ?)",
    )?
    .execute(params![staged.iid, kind, number, digest, body])?;
    db.prepare_cached("UPDATE images SET stored_bytes = ? WHERE iid = ?")?
        .execute(params![stored, staged.iid])?;
    Ok(())
}

/// Digest over the pages of one image, which must be numbered without gaps.
fn stored_root(db: &Connection, iid: i64, counts: [u32; 2]) -> Result<Option<[u8; 32]>> {
    let mut digests = [Vec::new(), Vec::new()];
    let mut statement = db.prepare_cached(
        "SELECT kind, page_no, digest FROM pages WHERE iid = ? ORDER BY kind, page_no",
    )?;
    let mut rows = statement.query([iid])?;
    while let Some(row) = rows.next()? {
        let list = &mut digests[usize::from(row.get::<_, u8>(0)?)];
        if row.get::<_, u64>(1)? != list.len() as u64 {
            return Ok(None);
        }
        list.push(row.get::<_, [u8; 32]>(2)?);
    }
    let [data, index] = &digests;
    let complete = data.len() == counts[0] as usize && index.len() == counts[1] as usize;
    Ok(complete.then(|| kybisis_core::pages::pages_root(data, index)))
}

/// Makes an uploaded snapshot the active one, in one step.
pub fn commit_upload(
    db: &Connection,
    limits: &Limits,
    id: VaultId,
    snapshot: SnapshotId,
    request: &Commit,
    now: u64,
) -> Result<()> {
    let vault = vault(db, id)?;
    let staged = staged(db, vault.vid, snapshot)?;
    let old = check_basis(db, &vault, staged.previous, staged.through)?;
    check_size(&request.manifest, limits.fragment)?;
    let counts = [request.data_pages, request.index_pages];
    if stored_root(db, staged.iid, counts)? != Some(request.pages_root) {
        return Err(Code::BadRequest.into());
    }
    let bytes = staged.stored + request.manifest.len() as u64;
    if bytes > staged.reserved {
        return Err(Code::TooLarge.into());
    }
    let (tail_bytes, tail_count) = tail_after(db, vault.vid, staged.through)?;
    admit_compaction(vault.used(), bytes + tail_bytes, vault.limit(db)?)?;

    // The old one first: only one image may be active.
    db.execute(
        "UPDATE images SET phase = 'retained' WHERE iid = ?",
        [old.iid],
    )?;
    db.execute(
        "UPDATE images SET phase = 'active', manifest = ?, data_pages = ?, index_pages = ?,
                stored_bytes = ?, reserved_bytes = 0, expires_at = 0 WHERE iid = ?",
        params![
            request.manifest,
            request.data_pages,
            request.index_pages,
            bytes,
            staged.iid
        ],
    )?;
    db.execute(
        "UPDATE vaults SET snapshot_bytes = ?, tail_bytes = ?, tail_count = ? WHERE vid = ?",
        params![bytes, tail_bytes, tail_count, vault.vid],
    )?;
    reclaim(db, vault.vid, now)
}

pub fn discard_upload(db: &Connection, id: VaultId, snapshot: SnapshotId) -> Result<()> {
    let staged = staged(db, vault(db, id)?.vid, snapshot)?;
    db.execute(DROP_IMAGE, [staged.iid])?;
    Ok(())
}

// Making room --------------------------------------------------------------------------------

const DROP_IMAGE: &str = "UPDATE images SET phase = 'dropped', reserved_bytes = 0 WHERE iid = ?";

/// Lets go of superseded snapshots whose readers are done, and of the log nobody can need.
fn reclaim(db: &Connection, vid: i64, now: u64) -> Result<()> {
    db.prepare_cached(
        "UPDATE images SET phase = 'dropped' WHERE vid = ?1 AND phase = 'retained'
         AND (expires_at <= ?2 OR iid NOT IN (SELECT iid FROM images
              WHERE vid = ?1 AND phase = 'retained' ORDER BY through_seq DESC, iid DESC LIMIT ?3))",
    )?
    .execute(params![vid, now, MAX_RETAINED])?;
    db.prepare_cached(&format!(
        "DELETE FROM log WHERE vid = ?1 AND seq <=
             (SELECT min(through_seq) FROM images WHERE vid = ?1 AND {READABLE})"
    ))?
    .execute([vid])?;
    Ok(())
}

/// Housekeeping in small steps. Returns whether there is more to do right away.
///
/// It runs often and on the only thread that writes, so nothing in it may look at every vault. That is
/// what `<> 'active'` is for: SQLite uses a partial index only if the query repeats its condition.
pub fn sweep(db: &Connection, now: u64) -> Result<bool> {
    db.execute(
        "UPDATE images SET phase = 'dropped', reserved_bytes = 0
         WHERE phase <> 'active' AND phase = 'staging' AND expires_at <= ?",
        [now],
    )?;
    let vaults: Vec<i64> = db
        .prepare_cached(
            "SELECT DISTINCT vid FROM images WHERE phase <> 'active' AND phase = 'retained'
             AND expires_at <= ? LIMIT 100",
        )?
        .query_map([now], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for vid in &vaults {
        reclaim(db, *vid, now)?;
    }
    let mut more = vaults.len() == 100;
    // Not in one statement, for which SQLite goes through all receipts.
    let receipts = db
        .prepare_cached("SELECT vid, op_id FROM receipts WHERE expires_at <= ? LIMIT 1000")?
        .query_map([now], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(i64, [u8; 16])>>>()?;
    for receipt in &receipts {
        db.prepare_cached("DELETE FROM receipts WHERE vid = ? AND op_id = ?")?
            .execute(params![receipt.0, receipt.1])?;
    }
    more |= receipts.len() == 1000;
    db.execute("DELETE FROM authorizations WHERE expires_at <= ?", [now])?;
    let expired = db
        .prepare_cached(
            "SELECT vid FROM vaults WHERE state <> 'active' AND state = 'pending'
             AND expires_at <= ? LIMIT 100",
        )?
        .query_map([now], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for vid in expired {
        retire(db, vid, "dropped")?;
    }
    more |= DELETE_AT_ONCE as usize
        == db.execute(
            "DELETE FROM log WHERE n IN (SELECT n FROM log WHERE vid IN
                 (SELECT vid FROM vaults WHERE state <> 'active' AND state IN ('closed','dropped'))
                 LIMIT ?)",
            [DELETE_AT_ONCE],
        )?;
    let dropped: Option<i64> = db
        .query_row(
            "SELECT iid FROM images WHERE phase <> 'active' AND phase = 'dropped' LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(iid) = dropped {
        more = true;
        let deleted = db.execute(
            "DELETE FROM pages WHERE pid IN (SELECT pid FROM pages WHERE iid = ? LIMIT ?)",
            params![iid, DELETE_AT_ONCE],
        )?;
        if (deleted as i64) < DELETE_AT_ONCE {
            db.execute("DELETE FROM images WHERE iid = ?", [iid])?;
        }
    } else {
        // Never used, so nobody will ask what became of it.
        db.execute(
            "DELETE FROM vaults WHERE state <> 'active' AND state = 'dropped'",
            [],
        )?;
    }
    Ok(more)
}

/// Bytes inside the database file that new data can use before the file grows.
pub fn reusable_bytes(db: &Connection) -> Result<u64> {
    let pages: u64 = db.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
    let size: u64 = db.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    Ok(pages * size)
}

// Allowances ---------------------------------------------------------------------------------

pub fn server_policy(db: &Connection) -> Result<ServerPolicy> {
    Ok(ServerPolicy::from_stored(
        meta(db, "default_bytes")?,
        meta(db, "policy_rev")?,
    ))
}

/// Applies the configured default. Returns whether it changed.
pub fn set_default(db: &Connection, mib: i64) -> Result<bool> {
    let mut policy = server_policy(db)?;
    if policy.default_bytes() == allowance_from_mib(mib)? {
        return Ok(false);
    }
    policy.set_default(mib)?;
    let mut set = db.prepare_cached("UPDATE meta SET value = ? WHERE key = ?")?;
    set.execute(params![policy.default_bytes(), "default_bytes"])?;
    set.execute(params![policy.revision(), "policy_rev"])?;
    Ok(true)
}

/// Sets a vault's own allowance, or with `None` returns it to the default.
pub fn set_quota(db: &Connection, id: VaultId, mib: Option<i64>) -> Result<Usage> {
    let mut vault = vault(db, id)?;
    match mib {
        Some(mib) => vault.policy.set(mib)?,
        None => vault.policy.clear(),
    }
    db.execute(
        "UPDATE vaults SET quota_bytes = ?, policy_rev = ? WHERE vid = ?",
        params![
            vault.policy.override_bytes(),
            vault.policy.revision(),
            vault.vid
        ],
    )?;
    usage(db, id)
}

pub fn usage(db: &Connection, id: VaultId) -> Result<Usage> {
    let vault = vault(db, id)?;
    let usage = vault.policy.usage(&server_policy(db)?, vault.used());
    Ok(Usage {
        limit_bytes: usage.limit_bytes,
        used_bytes: usage.used_bytes,
        remaining_bytes: usage.remaining_bytes,
        over_quota: usage.over_quota,
        inherited: usage.inherited,
        policy_revision: usage.policy_revision,
    })
}

pub fn vaults(db: &Connection) -> Result<Vec<VaultId>> {
    Ok(db
        .prepare("SELECT id FROM vaults WHERE state = 'active' ORDER BY vid")?
        .query_map([], |r| r.get(0).map(VaultId))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Numbers for the operator.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub vaults: u64,
    /// Waiting for an administrator's confirmation after a restore.
    pub held: u64,
    /// Following the server default.
    pub inheriting: u64,
    /// Inheriting vaults that already hold more than the default.
    pub inheriting_over: u64,
    pub charged_bytes: u64,
    pub staging_bytes: u64,
}

/// `default_bytes` is the allowance to count [`Totals::inheriting_over`] against.
pub fn totals(db: &Connection, default_bytes: u64) -> Result<Totals> {
    let get = |r: &Row<'_>, n| r.get::<_, u64>(n);
    let mut totals = db.query_row(
        "SELECT count(*), coalesce(sum(held), 0), count(*) FILTER (WHERE quota_bytes IS NULL),
                count(*) FILTER (WHERE quota_bytes IS NULL AND snapshot_bytes + tail_bytes > ?),
                coalesce(sum(snapshot_bytes + tail_bytes), 0) FROM vaults WHERE state = 'active'",
        [default_bytes],
        |r| {
            Ok(Totals {
                vaults: get(r, 0)?,
                held: get(r, 1)?,
                inheriting: get(r, 2)?,
                inheriting_over: get(r, 3)?,
                charged_bytes: get(r, 4)?,
                staging_bytes: 0,
            })
        },
    )?;
    totals.staging_bytes = db.query_row(
        "SELECT coalesce(sum(reserved_bytes), 0) FROM images
         WHERE phase <> 'active' AND phase = 'staging'",
        [],
        |r| get(r, 0),
    )?;
    Ok(totals)
}

// Checking and restoring ---------------------------------------------------------------------

/// Compares the running totals and digests with what is stored. Returns a line per problem.
pub fn audit(db: &Connection) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    let check: String = db.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    if check != "ok" {
        problems.push(format!("SQLite: {check}"));
    }
    if db.prepare("PRAGMA foreign_key_check")?.exists([])? {
        problems.push("rows without an owner".to_owned());
    }
    let mut wrong = |what: &str, sql: &str| -> Result<()> {
        let mut statement = db.prepare(sql)?;
        let ids = statement.query_map([], |r| r.get::<_, [u8; 16]>(0))?;
        for id in ids {
            let id = kybisis_core::wire::to_text(&id?);
            problems.push(format!("vault {id}: {what}"));
        }
        Ok(())
    };
    wrong(
        "the counted snapshot size is wrong",
        "SELECT v.id FROM vaults v LEFT JOIN images i ON i.vid = v.vid AND i.phase = 'active'
         WHERE v.state IN ('active','pending') AND (i.iid IS NULL OR v.snapshot_bytes <> i.stored_bytes OR i.stored_bytes <>
             length(i.manifest) + (SELECT coalesce(sum(length(body)), 0) FROM pages p WHERE p.iid = i.iid))",
    )?;
    wrong(
        "the counted log size is wrong",
        "SELECT v.id FROM vaults v JOIN images i ON i.vid = v.vid AND i.phase = 'active'
         LEFT JOIN log l ON l.vid = v.vid AND l.seq > i.through_seq GROUP BY v.vid
         HAVING v.tail_count <> count(l.n) OR v.tail_bytes <> coalesce(sum(length(l.body)), 0)
             OR v.seq <> i.through_seq + count(l.n)",
    )?;
    wrong(
        "it is closed and nothing says what replaced it, or the other way round",
        "SELECT id FROM vaults v WHERE (state = 'closed') <>
             EXISTS (SELECT source_id FROM transitions t WHERE t.source_id = v.id UNION ALL
                     SELECT source_id FROM moves m WHERE m.source_id = v.id AND m.finished)",
    )?;
    wrong(
        "it waits for its content from another service, and nothing says so, or the other way round",
        "SELECT id FROM vaults v WHERE state = 'pending' AND source_id IS NULL AND
             NOT EXISTS (SELECT 1 FROM arrivals a WHERE a.id = v.id AND a.state = 'waiting')
         UNION ALL SELECT id FROM arrivals a WHERE state = 'waiting' AND
             NOT EXISTS (SELECT 1 FROM vaults v WHERE v.id = a.id AND v.state = 'pending')",
    )?;
    Ok(problems)
}

/// Turns a copy of the database into the start of a new history: a new restore ID, and no writes
/// until each vault's administrator confirms it.
pub fn mark_restored(db: &Connection, restore_id: u64) -> Result<()> {
    db.execute(
        "UPDATE meta SET value = ? WHERE key = 'restore_id'",
        [restore_id.to_be_bytes()],
    )?;
    db.execute("UPDATE vaults SET held = 1 WHERE state = 'active'", [])?;
    let pending = db
        .prepare("SELECT vid FROM vaults WHERE state <> 'active' AND state = 'pending'")?
        .query_map([], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for vid in pending {
        // Its administrator starts again, from what the vault holds now.
        retire(db, vid, "dropped")?;
    }
    db.execute("DELETE FROM authorizations", [])?;
    Ok(())
}
