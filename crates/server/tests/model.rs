//! The simulator's schedules, replayed against SQLite. Every answer has to be the one the model
//! gave, because the model is what the sync rules were tested with.

use kybisis_core::ids::{SnapshotId, VaultId};
use kybisis_core::pages::{PageKind, page_digest, pages_root};
use kybisis_core::quota::MIB;
use kybisis_core::sync::{Batch, Changes, Cursor, Entry, Reply, Request};
use kybisis_core::wire::{
    Append, Code, Commit, Create, Page, Upload, decode_changes, encode_changes,
};
use kybisis_server::store::{self, Identity, Limits, StoreError};
use kybisis_sim::scenario::Scenario;
use kybisis_sim::server::{MAX_TAIL, Message, PIN_MS, READ_LIMIT};
use kybisis_sim::world::{Event, World};
use rusqlite::Connection;

const LIMITS: Limits = Limits {
    fragment: MIB,
    snapshot_page: MIB,
    read_entries: READ_LIMIT as u64,
    read_bytes: MIB,
    tail_entries: MAX_TAIL as u64,
    staging_pool: MIB,
};
const NO_PROGRESS: Option<fn(rusqlite::backup::Progress)> = None;
const MANIFEST: [u8; 1] = [1];

struct Real {
    db: Connection,
    dir: tempfile::TempDir,
    first: SnapshotId,
}

impl Real {
    /// The simulator's first three identifiers make the first vault.
    fn new() -> Real {
        let id = |n: u64| {
            let mut id = [0; 16];
            id[8..].copy_from_slice(&n.to_be_bytes());
            id
        };
        let dir = tempfile::tempdir().unwrap();
        let identity = Identity {
            cell: 0,
            service: [0; 16],
            restore_id: 1,
        };
        let db = store::open_writer(&dir.path().join("cell.db"), identity).unwrap();
        // The schedules cut no power, and waiting for the disk would only make them slower.
        db.execute_batch("PRAGMA synchronous = OFF").unwrap();
        store::authorize(&db, [7; 16], u64::MAX >> 1).unwrap();
        let create = Create {
            admin_pub: [1; 32],
            member_pub: [2; 32],
            cursor: store::cursor(0, 3u64.to_be_bytes()),
            snapshot: SnapshotId(id(2)),
            manifest: MANIFEST.to_vec(),
            authorization: Some([7; 16]),
        };
        store::create(&db, &LIMITS, VaultId(id(1)), &create, 0).unwrap();
        Real {
            db,
            dir,
            first: SnapshotId(id(2)),
        }
    }

    fn sync(&mut self, request: &Request, tag: [u8; 8], now: u64) -> Result<Reply, StoreError> {
        let tx = self.db.transaction()?;
        let reply = match request {
            Request::Read { vault, after } => changes(store::read(&tx, &LIMITS, *vault, *after)?),
            Request::Append {
                vault,
                after,
                batch,
            } => {
                let append = Append {
                    after: *after,
                    op_id: batch.op_id,
                    batch: encode_changes(&batch.changes).unwrap(),
                };
                changes(store::append(&tx, &LIMITS, *vault, &append, tag, now)?)
            }
            Request::Pin { vault, snapshot } => {
                let found = store::pin(&tx, *vault, *snapshot, now)?;
                Reply::Manifest {
                    through: found.through,
                    // The model starts with an empty page, the service with none.
                    pages: found.data_pages + u32::from(*snapshot == self.first),
                }
            }
            Request::Page {
                vault,
                snapshot,
                page,
            } => {
                let changes = if *snapshot == self.first {
                    store::snapshot(&tx, *vault, *snapshot)?;
                    Vec::new()
                } else {
                    let body = store::page(&tx, *vault, *snapshot, PageKind::Data, *page)?;
                    decode_changes(&body).unwrap()
                };
                Reply::Page { changes }
            }
            Request::Publish {
                vault,
                previous,
                snapshot,
                through,
                pages,
            } => {
                let bodies: Vec<Vec<u8>> =
                    pages.iter().map(|p| encode_changes(p).unwrap()).collect();
                let bytes = bodies.iter().map(Vec::len).sum::<usize>() + MANIFEST.len();
                let upload = Upload {
                    snapshot: *snapshot,
                    previous: *previous,
                    through: *through,
                    bytes: bytes as u64,
                };
                store::begin_upload(&tx, &LIMITS, *vault, &upload, now)?;
                // Out of order, and some twice.
                for (n, body) in bodies.iter().enumerate().rev().chain([(0, &bodies[0])]) {
                    let page = (PageKind::Data, n as u32);
                    store::put_page(&tx, &LIMITS, *vault, *snapshot, page, body)?;
                }
                let digests: Vec<_> = bodies.iter().map(|b| page_digest(b)).collect();
                let commit = Commit {
                    data_pages: bodies.len() as u32,
                    index_pages: 0,
                    pages_root: pages_root(&digests, &[]),
                    manifest: MANIFEST.to_vec(),
                };
                store::commit_upload(&tx, &LIMITS, *vault, *snapshot, &commit, now)?;
                Reply::Published
            }
        };
        tx.commit()?;
        Ok(reply)
    }

    fn answer(&mut self, message: &Message, tag: [u8; 8], now: u64) -> Reply {
        let result = match message {
            Message::Sync(request) => self.sync(request, tag, now),
            Message::Confirm(vault) => store::confirm(&self.db, *vault).and_then(|()| {
                let (head, ..) = self.db.query_row("SELECT seq, tag FROM vaults", [], |r| {
                    Ok((store::cursor(r.get::<_, i64>(0)? as u64, r.get(1)?), ()))
                })?;
                Ok(changes(store::read(&self.db, &LIMITS, *vault, Some(head))?))
            }),
            other => panic!("not part of these schedules: {other:?}"),
        };
        match result {
            Ok(reply) => reply,
            Err(StoreError::Refused(failure)) => match failure.code {
                Code::FullRequired => Reply::FullRequired {
                    snapshot: failure.snapshot.unwrap(),
                },
                Code::Conflict => Reply::Conflict,
                Code::CompactionRequired => Reply::CompactionRequired,
                Code::SnapshotGone => Reply::SnapshotGone,
                Code::ReadOnly => Reply::ReadOnly,
                Code::UnknownVault => Reply::Unknown,
                other => panic!("{other:?}"),
            },
            Err(other) => panic!("{other}"),
        }
    }

    fn backup(&self) {
        let path = self.dir.path().join("backup.db");
        let _ = std::fs::remove_file(&path);
        self.db.backup("main", &path, NO_PROGRESS).unwrap();
    }

    fn restore(&mut self) {
        let path = self.dir.path().join("backup.db");
        self.db.restore("main", &path, NO_PROGRESS).unwrap();
        store::mark_restored(&self.db, 9).unwrap();
    }
}

fn changes(page: Page) -> Reply {
    let entries = page.entries.into_iter().map(|e| Entry {
        cursor: e.cursor,
        batch: Batch {
            op_id: e.op_id,
            changes: decode_changes(&e.batch).unwrap(),
        },
    });
    Reply::Changes {
        changes: Changes {
            entries: entries.collect(),
            through: page.through,
            head: page.head,
            snapshot: page.snapshot,
            read_only: page.read_only,
        },
        receipt: page.receipt,
    }
}

/// Returns how many answers of each interesting kind were compared.
fn replay(scenario: &str, seeds: std::ops::Range<u64>) -> [usize; 6] {
    let scenario = Scenario::named(scenario).unwrap();
    let mut seen = [0; 6];
    for seed in seeds {
        let mut world = World::new(scenario, None);
        world.tape = Some(Vec::new());
        for action in scenario.generate(seed) {
            world.step(action).unwrap();
        }
        let mut real = Real::new();
        for event in world.tape.take().unwrap() {
            match event {
                Event::Reclaim { now } => while store::sweep(&real.db, now).unwrap() {},
                Event::Backup => real.backup(),
                Event::Restore => real.restore(),
                Event::Handled {
                    now,
                    tag,
                    message,
                    response,
                } => {
                    let reply = real.answer(&message, tag, now);
                    assert_eq!(
                        reply, response.reply,
                        "{} seed {seed}: {message:?}",
                        scenario.name
                    );
                    let kind = match reply {
                        Reply::Changes { receipt, .. } => usize::from(receipt.is_some()),
                        Reply::FullRequired { .. } => 2,
                        Reply::Published => 3,
                        Reply::ReadOnly => 4,
                        _ => 5,
                    };
                    seen[kind] += 1;
                }
            }
        }
        assert_eq!(store::audit(&real.db).unwrap(), Vec::<String>::new());
    }
    seen
}

/// More with `KYBISIS_SEEDS=2000`.
fn seeds() -> u64 {
    std::env::var("KYBISIS_SEEDS").map_or(60, |n| n.parse().expect("a number"))
}

#[test]
fn faults() {
    let seen = replay("faults", 0..seeds());
    assert!(seen[..4].iter().all(|n| *n > 0), "{seen:?}");
}

#[test]
fn clocks_and_clones() {
    replay("clocks", 0..seeds() / 2);
    replay("clones", 0..seeds() / 2);
}

#[test]
fn restores() {
    let seen = replay("restore", 0..seeds());
    assert!(seen.iter().all(|n| *n > 0), "{seen:?}");
}

#[test]
fn a_position_from_nowhere_is_not_recognized() {
    let real = Real::new();
    let vault = store::vaults(&real.db).unwrap()[0];
    for at in [[0xff; 16], [0; 16]] {
        let error = store::read(&real.db, &LIMITS, vault, Some(Cursor(at))).unwrap_err();
        assert_eq!(error.code(), Code::FullRequired);
    }
    assert_eq!(PIN_MS, store::PIN_MS);
}
