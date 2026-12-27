//! Copies of the database, and starting again from one.

use std::fs;
use std::path::{Path, PathBuf};

use kybisis_core::control::{Note, Transition, decode_notes, encode_notes};
use kybisis_core::ids::VaultId;
use kybisis_core::wire::Code;
use rusqlite::{Connection, OpenFlags};

use crate::files::{is_stamp, lock, private_dir, same_owner, stamp, sync_dir, write_private};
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
        fs::rename(&partial, &done).map_err(at(&done))?;
        sync_dir(into).map_err(at(into))
    };
    copy().inspect_err(|_| {
        let _ = fs::remove_dir_all(&partial);
    })?;
    Ok(done)
}

/// When finished backups were made, as in their names, oldest first. Anything else in the directory is not
/// ours, however similar its name is: it neither counts as a backup nor is it ever deleted.
pub fn list(dir: &Path) -> Vec<String> {
    let mut found: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        // A link is no directory here.
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|entry| {
            [DATABASE, CONFIG]
                .iter()
                .all(|file| entry.path().join(file).is_file())
        })
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let made = name.strip_prefix(PREFIX)?;
            is_stamp(made).then(|| made.to_owned())
        })
        .collect();
    found.sort();
    found
}

/// Whether there is a backup from the last day. One from the future, made with a wrong clock, is none.
pub fn is_recent(dir: &Path, now_ms: u64) -> bool {
    let yesterday = stamp(now_ms.saturating_sub(24 * 3600 * 1000));
    let now = stamp(now_ms);
    list(dir)
        .iter()
        .any(|made| yesterday < *made && *made <= now)
}

/// Deletes the oldest until `keep` are left.
pub fn prune(dir: &Path, keep: usize) -> std::io::Result<()> {
    let backups = list(dir);
    for old in &backups[..backups.len().saturating_sub(keep)] {
        fs::remove_dir_all(dir.join(format!("{PREFIX}{old}")))?;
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

// A restore that is interrupted -----------------------------------------------------------------
//
// Up to one point nothing has happened. That point is the moment the finished copy gets the name
// `cell-0.ready-<time>`. From then on the restore counts, and whoever opens the database next finishes
// it. Without that, the service would find no database between two steps, and begin an empty one.

const READY: &str = "ready-";

/// Finishes a restore that was interrupted, if there is one. Returns where the database that it replaced
/// is. Call it before opening the database, with the data directory locked.
pub fn finish_restore(database: &Path) -> Result<Option<PathBuf>, String> {
    let failed = |e: std::io::Error| format!("{}: {e}", database.display());
    let (Some(dir), Some(stem)) = (database.parent(), database.file_stem()) else {
        return Ok(None);
    };
    let start = format!("{}.{READY}", stem.to_string_lossy());
    let ready = fs::read_dir(dir).map_err(failed)?.flatten().find_map(|e| {
        let name = e.file_name().into_string().ok()?;
        let made = name.strip_prefix(&start)?;
        is_stamp(made).then(|| (e.path(), made.to_owned()))
    });
    let Some((ready, made)) = ready else {
        return Ok(None);
    };
    let old = database.with_extension(format!("before-{made}"));
    // The log goes first. The new database must never be beside the log of the old one.
    for suffix in ["-wal", "-shm", ""] {
        let named = |path: &Path| {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            PathBuf::from(name)
        };
        if named(database).exists() {
            fs::rename(named(database), named(&old)).map_err(failed)?;
        }
    }
    sync_dir(dir).map_err(failed)?;
    fs::rename(&ready, database).map_err(failed)?;
    sync_dir(dir).map_err(failed)?;
    Ok(Some(old))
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
    finish_restore(database)?;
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
    if database.exists() {
        // Folds the log of the old database into it before it moves.
        if let Ok(db) = Connection::open(database) {
            let _ = db.pragma_update(None, "journal_mode", "DELETE");
        }
    }
    fs::OpenOptions::new()
        .write(true)
        .open(&fresh)
        .and_then(|f| f.sync_all())
        .map_err(|e| failed(&e))?;
    let ready = database.with_extension(format!("{READY}{}", stamp(now_ms())));
    fs::rename(&fresh, &ready).map_err(|e| failed(&e))?;
    let old = finish_restore(database)?.ok_or_else(|| failed(&"it is gone"))?;
    Ok(Restored {
        vaults,
        closed,
        wrong,
        old,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000_000;
    const HOUR: u64 = 3_600_000;

    fn made(dir: &Path, name: &str, files: &[&str]) {
        fs::create_dir_all(dir.join(name)).unwrap();
        for file in files {
            fs::write(dir.join(name).join(file), "content").unwrap();
        }
    }

    #[test]
    fn only_backups_count_and_only_they_are_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        assert!(list(dir).is_empty() && list(&dir.join("none")).is_empty());
        let both = [DATABASE, CONFIG];
        let others = [
            "kybisis-20200101T000000Z-before-the-move",
            "kybisis-old",
            "kybisis-20200231T000000Z",
            "partial-kybisis-20200101T000000Z",
            "transitions",
            "kybisis-zzz",
        ];
        for name in others {
            made(dir, name, &both);
        }
        // Not whole, or no directory.
        made(dir, "kybisis-20200102T000000Z", &[CONFIG]);
        made(dir, "kybisis-20200103T000000Z", &[DATABASE]);
        fs::write(dir.join("kybisis-20200104T000000Z"), "a file").unwrap();
        #[cfg(unix)]
        {
            made(dir, "elsewhere", &both);
            let link = dir.join("kybisis-20200105T000000Z");
            std::os::unix::fs::symlink(dir.join("elsewhere"), link).unwrap();
        }
        assert!(list(dir).is_empty() && !is_recent(dir, NOW));
        let count = || fs::read_dir(dir).unwrap().count();
        let strangers = count();

        let times: Vec<_> = (0..5).map(|n| stamp(NOW - n * 30 * HOUR)).collect();
        for time in &times {
            made(dir, &format!("{PREFIX}{time}"), &both);
        }
        prune(dir, 9).unwrap();
        assert_eq!(list(dir).len(), 5);
        prune(dir, 2).unwrap();
        assert_eq!(list(dir), [times[1].clone(), times[0].clone()]);
        assert_eq!(count(), strangers + 2);
        prune(dir, 0).unwrap();
        assert_eq!(count(), strangers);
    }

    #[test]
    fn a_backup_from_the_future_does_not_stop_the_daily_ones() {
        let dir = tempfile::tempdir().unwrap();
        let add = |ms| {
            made(
                dir.path(),
                &format!("{PREFIX}{}", stamp(ms)),
                &[DATABASE, CONFIG],
            )
        };
        add(NOW + 1000 * HOUR);
        add(NOW - 25 * HOUR);
        assert!(!is_recent(dir.path(), NOW));
        add(NOW - 23 * HOUR);
        assert!(is_recent(dir.path(), NOW));
    }

    /// Wherever it is interrupted, the next start finds one of the two databases, and never none.
    #[test]
    fn an_interrupted_restore_is_finished() {
        let made = stamp(NOW);
        let ready = format!("cell-0.ready-{made}");
        let old = format!("cell-0.before-{made}");
        // As many of the four renames as had been done.
        for done in 0..=4 {
            let dir = tempfile::tempdir().unwrap();
            let at = |name: &str| dir.path().join(name);
            let database = at(DATABASE);
            for (name, content) in [
                (DATABASE, "old"),
                ("cell-0.db-wal", "log"),
                ("cell-0.db-shm", "shared"),
                (&ready, "new"),
                // Of a copy that was not finished.
                ("cell-0.restoring", "half"),
                ("cell-0.ready-made", "a stranger's"),
            ] {
                fs::write(at(name), content).unwrap();
            }
            let moves = [
                ("cell-0.db-wal", format!("{old}-wal")),
                ("cell-0.db-shm", format!("{old}-shm")),
                (DATABASE, old.clone()),
                (&ready, DATABASE.to_owned()),
            ];
            for (from, to) in &moves[..done] {
                fs::rename(at(from), at(to)).unwrap();
            }
            let finished = finish_restore(&database).unwrap();
            assert_eq!(finished, (done < 4).then(|| at(&old)));
            assert_eq!(finish_restore(&database).unwrap(), None);
            let read = |name: &str| fs::read_to_string(at(name)).unwrap();
            assert_eq!((read(DATABASE), read(&old)), ("new".into(), "old".into()));
            assert_eq!(read(&format!("{old}-wal")), "log");
            assert!(!at("cell-0.db-wal").exists() && !at("cell-0.db-shm").exists());
        }
    }
}
