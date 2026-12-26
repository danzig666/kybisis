//! Copies of the database, and starting again from one.

use std::fs;
use std::path::{Path, PathBuf};

use kybisis_core::control::{Note, Transition, decode_notes, encode_notes};
use kybisis_core::ids::VaultId;
use kybisis_core::wire::Code;
use rusqlite::{Connection, OpenFlags};

use crate::files::{lock, private_dir, same_owner, stamp, write_private};
use crate::http::now_ms;
use crate::store::{self, StoreError};

const PREFIX: &str = "kybisis-";
const DATABASE: &str = "cell-0.db";
const CONFIG: &str = "kybisis.toml";

/// Copies a database that may be in use into a new directory below `into`, checks the copy and
/// returns its path. An unfinished copy never has a valid name.
pub fn create(database: &Path, config: &Path, into: &Path) -> Result<PathBuf, String> {
    let at = |path: &Path| {
        let path = path.display().to_string();
        move |e: std::io::Error| format!("{path}: {e}")
    };
    let sql = |e: rusqlite::Error| format!("backup: {e}");
    private_dir(into).map_err(at(into))?;
    let name = format!("{PREFIX}{}", stamp(now_ms()));
    let done = into.join(&name);
    let partial = into.join(format!("partial-{name}"));
    if done.exists() {
        return Err(format!("{} exists already", done.display()));
    }
    private_dir(&partial).map_err(at(&partial))?;
    let copy = || -> Result<(), String> {
        let target = partial.join(DATABASE);
        let source = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(|e| format!("{}: {e}", database.display()))?;
        source
            .backup("main", &target, None::<fn(rusqlite::backup::Progress)>)
            .map_err(sql)?;
        let copied = Connection::open(&target).map_err(sql)?;
        // One self-contained file.
        copied
            .pragma_update(None, "journal_mode", "DELETE")
            .map_err(sql)?;
        let problems = store::audit(&copied).map_err(|e| e.to_string())?;
        drop(copied);
        if !problems.is_empty() {
            return Err(format!("the copy is damaged: {}", problems.join("; ")));
        }
        fs::copy(config, partial.join(CONFIG)).map_err(at(config))?;
        for file in [DATABASE, CONFIG] {
            let path = partial.join(file);
            fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .and_then(|f| f.sync_all())
                .map_err(at(&path))?;
        }
        fs::rename(&partial, &done).map_err(at(&done))
    };
    copy().inspect_err(|_| {
        let _ = fs::remove_dir_all(&partial);
    })?;
    Ok(done)
}

/// Finished backups, oldest first.
pub fn list(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(PREFIX))
        })
        .collect();
    found.sort();
    found
}

/// Deletes the oldest until `keep` are left.
pub fn prune(dir: &Path, keep: usize) -> std::io::Result<()> {
    let backups = list(dir);
    for old in &backups[..backups.len().saturating_sub(keep)] {
        fs::remove_dir_all(old)?;
    }
    Ok(())
}

// Transitions --------------------------------------------------------------------------------
//
// A backup is a day old when it is needed. A vault replaced since then would come back to life with
// the devices that were removed from it, so what replaced what is also kept next to the backups,
// from the moment it happens. Copying the directory off the machine copies both.

/// Where the transitions are, given the directory of the backups.
pub fn notes_dir(backups: &Path) -> PathBuf {
    backups.join("transitions")
}

fn note_path(dir: &Path, source: VaultId) -> PathBuf {
    // Not in base64: some file systems ignore case.
    let name: String = source.0.iter().map(|b| format!("{b:02x}")).collect();
    dir.join(name).with_extension("note")
}

pub fn keep_note(dir: &Path, note: &Note) -> Result<(), String> {
    let transition = Transition::decode(&note.body).map_err(|e| format!("{e:?}"))?;
    let path = note_path(dir, transition.source);
    if path.exists() {
        return Ok(());
    }
    let content = encode_notes(std::slice::from_ref(note)).map_err(|e| format!("{e:?}"))?;
    private_dir(dir)
        .and_then(|()| write_private(&path, &content))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Keeps the transitions that were stored without getting that far.
pub fn keep_notes(db: &Connection, dir: &Path) -> Result<(), String> {
    for note in store::transitions(db).map_err(|e| e.to_string())? {
        keep_note(dir, &note)?;
    }
    Ok(())
}

fn read_notes(dir: &Path, into: &mut Vec<Note>) -> Result<(), String> {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "note") {
            let content = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            into.extend(
                decode_notes(&content).map_err(|_| format!("{} is damaged", path.display()))?,
            );
        }
    }
    Ok(())
}

/// Applies what is known to have happened after the backup. Returns how many vaults it closed and
/// how many notes contradict the backup.
fn catch_up(db: &Connection, notes: Vec<Note>) -> Result<(usize, usize), StoreError> {
    // What left for another service did so last.
    let order = |t: Transition| (t.origin.is_some(), t.generation);
    let mut notes: Vec<((bool, u64), Note)> = notes
        .into_iter()
        .filter_map(|note| Some((order(Transition::decode(&note.body).ok()?), note)))
        .collect();
    notes.sort_by_key(|(order, _)| *order);
    let (mut closed, mut wrong) = (0, 0);
    for (_, note) in notes {
        match store::hand_over(db, &[note]) {
            Ok(new) => closed += new,
            // About a vault created after the backup.
            Err(e) if e.code() == Code::UnknownVault => {}
            Err(StoreError::Refused(_)) => wrong += 1,
            Err(other) => return Err(other),
        }
    }
    Ok((closed, wrong))
}

#[derive(Debug)]
pub struct Restored {
    pub vaults: u64,
    /// Vaults in the backup that had been replaced since.
    pub closed: usize,
    /// Transitions that do not fit the backup.
    pub wrong: usize,
    /// Where the previous database is.
    pub old: PathBuf,
}

/// Puts a backup in place of the database. The present one is kept beside it. Every vault stays
/// closed to writes until its administrator confirms it.
pub fn restore(from: &Path, data_dir: &Path, database: &Path) -> Result<Restored, String> {
    let source = if from.is_dir() {
        from.join(DATABASE)
    } else {
        from.to_owned()
    };
    if !source.is_file() {
        return Err(format!("{} is not a backup", from.display()));
    }
    private_dir(data_dir).map_err(|e| format!("{}: {e}", data_dir.display()))?;
    let _lock = lock(data_dir)?;
    let mut notes = Vec::new();
    read_notes(&notes_dir(&data_dir.join("backups")), &mut notes)?;
    if let Some(beside) = source.parent().and_then(Path::parent) {
        read_notes(&notes_dir(beside), &mut notes)?;
    }
    // Damage may be the reason for the restore, so this one only helps if it can.
    if database.exists()
        && let Ok(db) = Connection::open(database)
    {
        notes.extend(store::transitions(&db).unwrap_or_default());
    }
    let fresh = database.with_extension("restoring");
    let failed = |e: &dyn std::fmt::Display| format!("{}: {e}", fresh.display());
    let _ = fs::remove_file(&fresh);
    fs::copy(&source, &fresh).map_err(|e| failed(&e))?;
    let prepare = || -> Result<(u64, usize, usize), String> {
        let identity = store::Identity {
            cell: 0,
            service: [0; 16],
            restore_id: 0,
        };
        // An empty or foreign file would otherwise become a new, empty service.
        let check = Connection::open(&fresh).map_err(|e| failed(&e))?;
        store::identity(&check).map_err(|_| format!("{} is not a backup", source.display()))?;
        drop(check);
        let db = store::open_writer(&fresh, identity).map_err(|e| failed(&e))?;
        let problems = store::audit(&db).map_err(|e| failed(&e))?;
        if !problems.is_empty() {
            return Err(format!("the backup is damaged: {}", problems.join("; ")));
        }
        store::mark_restored(&db, u64::from_be_bytes(crate::http::random()))
            .map_err(|e| failed(&e))?;
        let (closed, wrong) = catch_up(&db, notes).map_err(|e| failed(&e))?;
        let vaults = store::totals(&db, 1).map_err(|e| failed(&e))?.vaults;
        // Back to a single file, so that renaming it moves everything.
        db.pragma_update(None, "journal_mode", "DELETE")
            .map_err(|e| failed(&e))?;
        Ok((vaults, closed, wrong))
    };
    let (vaults, closed, wrong) = prepare().inspect_err(|_| {
        let _ = fs::remove_file(&fresh);
    })?;
    same_owner(&fresh, data_dir).map_err(|e| failed(&e))?;
    let old = database.with_extension(format!("before-{}", stamp(now_ms())));
    if database.exists() {
        // Folds the log of the old database into it before it moves.
        if let Ok(db) = Connection::open(database) {
            let _ = db.pragma_update(None, "journal_mode", "DELETE");
        }
        for suffix in ["-wal", "-shm"] {
            let mut side = database.as_os_str().to_owned();
            side.push(suffix);
            let mut kept = old.as_os_str().to_owned();
            kept.push(suffix);
            if Path::new(&side).exists() {
                fs::rename(&side, &kept).map_err(|e| failed(&e))?;
            }
        }
        fs::rename(database, &old).map_err(|e| failed(&e))?;
    }
    fs::rename(&fresh, database).map_err(|e| failed(&e))?;
    Ok(Restored {
        vaults,
        closed,
        wrong,
        old,
    })
}
