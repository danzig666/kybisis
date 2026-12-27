//! Allowances, uploads and transactions (plan, section 17: Q01 to Q07 and Q09, S02, D01).

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use kybisis_core::ids::{OpId, SnapshotId, VaultId};
use kybisis_core::pages::{PageKind, page_digest, pages_root};
use kybisis_core::quota::MIB;
use kybisis_core::sync::Cursor;
use kybisis_core::wire::{Append, Code, Commit, Create, Page, Upload};
use kybisis_server::config::Creation;
use kybisis_server::store::{self, Identity, Limits, PIN_MS, StoreError};
use kybisis_server::writer::{Changed, Live, Shared, Writer};
use rusqlite::Connection;
use rusqlite::trace::{TraceEvent, TraceEventCodes};

const KIB: usize = 1024;
const LIMITS: Limits = Limits {
    fragment: 256 * KIB as u64,
    snapshot_page: 256 * KIB as u64,
    read_entries: 256,
    read_bytes: MIB,
    tail_entries: 1024,
    staging_pool: 64 * MIB,
    open_vaults: 0,
    password: None,
};
const CELL: u32 = 5;
const MANIFEST: usize = 100;

struct Bench {
    db: Connection,
    next: u8,
    // Deleted after the database is closed.
    _dir: tempfile::TempDir,
}

fn open(path: &Path) -> Connection {
    let identity = Identity {
        cell: CELL,
        service: [1; 16],
        restore_id: 77,
    };
    let db = store::open_writer(path, identity).unwrap();
    db.execute_batch("PRAGMA synchronous = OFF").unwrap();
    db
}

fn creation(n: u8) -> (VaultId, Create) {
    let mut id = [n; 16];
    id[..4].copy_from_slice(&CELL.to_be_bytes());
    let create = Create {
        admin_pub: [n; 32],
        member_pub: [n + 100; 32],
        cursor: store::cursor(0, [n; 8]),
        snapshot: SnapshotId([n; 16]),
        manifest: vec![1; MANIFEST],
        roster: vec![1; 10],
        authorization: Some([n; 16]),
    };
    (VaultId(id), create)
}

fn code<T: std::fmt::Debug>(result: Result<T, StoreError>) -> Code {
    result.expect_err("should be refused").code()
}

impl Bench {
    fn new() -> Bench {
        let dir = tempfile::tempdir().unwrap();
        Bench {
            db: open(&dir.path().join("cell.db")),
            next: 0,
            _dir: dir,
        }
    }

    fn vault(&mut self) -> VaultId {
        self.next += 1;
        let (id, create) = creation(self.next);
        store::authorize(&self.db, create.authorization.unwrap(), 10).unwrap();
        store::create(&self.db, &LIMITS, id, &create, 0).unwrap();
        id
    }

    fn page(&self, id: VaultId) -> Page {
        // Any position will do; the refusal names the active snapshot.
        let Err(StoreError::Refused(failure)) = store::read(&self.db, &LIMITS, id, None) else {
            panic!("no position, no page");
        };
        let snapshot = store::snapshot(&self.db, id, failure.snapshot.unwrap()).unwrap();
        store::read(&self.db, &LIMITS, id, Some(snapshot.through)).unwrap()
    }

    fn append(&mut self, id: VaultId, size: usize) -> Result<Page, StoreError> {
        self.next += 1;
        self.send(id, self.page(id).head, [self.next; 16], &vec![1; size])
    }

    fn send(
        &self,
        id: VaultId,
        after: Cursor,
        op: [u8; 16],
        batch: &[u8],
    ) -> Result<Page, StoreError> {
        let append = Append {
            after,
            op_id: OpId(op),
            batch: batch.to_vec(),
        };
        store::append(&self.db, &LIMITS, id, &append, [op[0]; 8], 0)
    }

    fn begin(&mut self, id: VaultId, bytes: usize) -> Result<SnapshotId, StoreError> {
        let page = self.page(id);
        self.next += 1;
        let snapshot = SnapshotId([self.next; 16]);
        let upload = Upload {
            snapshot,
            previous: page.snapshot,
            through: page.head,
            bytes: bytes as u64,
        };
        store::begin_upload(&self.db, &LIMITS, id, &upload, 0).map(|()| snapshot)
    }

    fn put(
        &self,
        id: VaultId,
        snapshot: SnapshotId,
        n: u32,
        body: &[u8],
    ) -> Result<(), StoreError> {
        store::put_page(&self.db, &LIMITS, id, snapshot, (PageKind::Data, n), body)
    }

    fn commit(&self, id: VaultId, snapshot: SnapshotId, pages: &[&[u8]]) -> Result<(), StoreError> {
        let digests: Vec<_> = pages.iter().map(|p| page_digest(p)).collect();
        let commit = Commit {
            data_pages: pages.len() as u32,
            index_pages: 0,
            pages_root: pages_root(&digests, &[]),
            manifest: vec![1; MANIFEST],
        };
        store::commit_upload(&self.db, &LIMITS, id, snapshot, &commit, 0)
    }

    /// Replaces everything with one page, so the vault holds `size` bytes in the end.
    fn compact(&mut self, id: VaultId, size: usize) -> Result<SnapshotId, StoreError> {
        let snapshot = self.begin(id, size)?;
        let body = vec![2; size - MANIFEST];
        self.put(id, snapshot, 0, &body)?;
        self.commit(id, snapshot, &[&body])?;
        Ok(snapshot)
    }

    fn used(&self, id: VaultId) -> usize {
        store::usage(&self.db, id).unwrap().used_bytes as usize
    }

    fn clean(self) {
        assert_eq!(store::audit(&self.db).unwrap(), Vec::<String>::new());
    }
}

#[test]
fn creating_needs_a_permission_once_and_can_be_repeated() {
    let bench = Bench::new();
    let (id, create) = creation(1);
    let attempt = |id, create: &Create, now| store::create(&bench.db, &LIMITS, id, create, now);
    assert_eq!(code(attempt(id, &create, 0)), Code::NotAllowed);
    store::authorize(&bench.db, [1; 16], 10).unwrap();
    assert_eq!(code(attempt(id, &create, 10)), Code::NotAllowed, "expired");
    let foreign = VaultId([9; 16]);
    assert_eq!(code(attempt(foreign, &create, 0)), Code::BadRequest);
    attempt(id, &create, 0).unwrap();
    // The answer was lost, and the permission is used up.
    attempt(id, &create, 99).unwrap();
    let (other_id, _) = creation(2);
    assert_eq!(code(attempt(other_id, &create, 0)), Code::NotAllowed);
    let changed = Create {
        member_pub: [3; 32],
        ..create
    };
    assert_eq!(code(attempt(id, &changed, 0)), Code::Conflict);
    bench.clean();
}

#[test]
fn q01_the_last_byte_fits_and_the_next_does_not() {
    let mut bench = Bench::new();
    let id = bench.vault();
    for _ in 0..4 {
        bench.append(id, 200 * KIB).unwrap();
    }
    let rest = MIB as usize - bench.used(id);
    let Err(StoreError::Refused(failure)) = bench.append(id, rest + 1) else {
        panic!("one byte too many");
    };
    assert_eq!(failure.code, Code::VaultQuota);
    assert_eq!(failure.space, Some((MIB + 1, MIB)));
    bench.append(id, rest).unwrap();
    assert_eq!(bench.used(id) as u64, MIB);
    assert_eq!(code(bench.append(id, 1)), Code::VaultQuota);
    bench.clean();
}

#[test]
fn q02_q03_allowances_follow_the_default_or_the_override() {
    let mut bench = Bench::new();
    let (a, b) = (bench.vault(), bench.vault());
    let limit = |db: &Connection, id| store::usage(db, id).unwrap().limit_bytes / MIB;
    store::set_quota(&bench.db, b, Some(64)).unwrap();
    assert_eq!((limit(&bench.db, a), limit(&bench.db, b)), (1, 64));
    let before = store::usage(&bench.db, a).unwrap().policy_revision;
    assert!(store::set_default(&bench.db, 8).unwrap());
    assert!(!store::set_default(&bench.db, 8).unwrap(), "no change");
    assert_ne!(store::usage(&bench.db, a).unwrap().policy_revision, before);
    assert_eq!((limit(&bench.db, a), limit(&bench.db, b)), (8, 64));
    let usage = store::set_quota(&bench.db, b, None).unwrap();
    assert!(usage.inherited);
    assert_eq!(usage.limit_bytes, 8 * MIB);
    bench.clean();
}

#[test]
fn q04_a_vault_over_its_allowance_can_shrink_and_be_read() {
    let mut bench = Bench::new();
    let id = bench.vault();
    store::set_quota(&bench.db, id, Some(64)).unwrap();
    for _ in 0..10 {
        bench.append(id, 250 * KIB).unwrap();
    }
    store::set_quota(&bench.db, id, None).unwrap();
    let used = bench.used(id);
    let totals = store::totals(&bench.db, MIB).unwrap();
    assert_eq!((totals.inheriting, totals.inheriting_over), (1, 1));
    assert!(store::usage(&bench.db, id).unwrap().over_quota);
    assert_eq!(bench.page(id).entries.len(), 4, "a megabyte at a time");
    assert_eq!(code(bench.append(id, 1)), Code::VaultQuota);
    assert_eq!(code(bench.begin(id, used)), Code::VaultQuota, "not smaller");
    // Smaller, and still more than the allowance.
    let snapshot = bench.begin(id, used - 1).unwrap();
    let body = vec![3; 256 * KIB];
    let pages: Vec<&[u8]> = vec![&body; 5];
    for (n, page) in pages.iter().enumerate() {
        bench.put(id, snapshot, n as u32, page).unwrap();
    }
    bench.commit(id, snapshot, &pages).unwrap();
    assert!(bench.used(id) as u64 > MIB);
    assert_eq!(code(bench.append(id, 1)), Code::VaultQuota);
    bench.clean();
}

#[test]
fn q06_an_accepted_operation_is_charged_once() {
    let mut bench = Bench::new();
    let id = bench.vault();
    let start = bench.page(id).head;
    bench.send(id, start, [50; 16], b"content").unwrap();
    let used = bench.used(id);
    let moved = bench.append(id, 10).unwrap().head;
    // Again, from the old position and from the new one.
    for after in [start, moved] {
        let page = bench.send(id, after, [50; 16], b"content").unwrap();
        assert_eq!(page.receipt, Some(OpId([50; 16])));
    }
    assert_eq!(bench.used(id), used + 10);
    assert_eq!(
        code(bench.send(id, moved, [50; 16], b"other")),
        Code::OperationReused
    );
    bench.clean();
}

#[test]
fn a_position_with_another_tag_is_from_another_history() {
    let mut bench = Bench::new();
    let id = bench.vault();
    let head = bench.append(id, 10).unwrap().head;
    let mut foreign = head;
    foreign.0[15] ^= 1;
    let read = |at| store::read(&bench.db, &LIMITS, id, Some(at));
    assert!(read(head).is_ok());
    assert_eq!(code(read(foreign)), Code::FullRequired);
    assert_eq!(code(read(Cursor([255; 16]))), Code::FullRequired);
    assert_eq!(
        code(bench.send(id, foreign, [60; 16], b"x")),
        Code::FullRequired
    );
    // Every vault has a position 1, and none is good for another.
    let other = bench.vault();
    bench.append(other, 10).unwrap();
    let foreign = store::read(&bench.db, &LIMITS, other, Some(head));
    assert_eq!(code(foreign), Code::FullRequired);
}

#[test]
fn a_commit_checks_what_was_uploaded() {
    let mut bench = Bench::new();
    let id = bench.vault();
    bench.append(id, 100).unwrap();
    let snapshot = bench.begin(id, 1000).unwrap();
    let bad = Code::BadRequest;
    assert_eq!(
        code(bench.commit(id, snapshot, &[b"one"])),
        bad,
        "missing page"
    );
    bench.put(id, snapshot, 0, b"one").unwrap();
    bench.put(id, snapshot, 2, b"three").unwrap();
    assert_eq!(
        code(bench.commit(id, snapshot, &[b"one", b"three"])),
        bad,
        "gap"
    );
    bench.put(id, snapshot, 1, b"zwei").unwrap();
    bench.put(id, snapshot, 1, b"two").unwrap();
    assert_eq!(code(bench.put(id, snapshot, 3, &[0; 990])), Code::TooLarge);
    assert_eq!(
        code(bench.commit(id, snapshot, &[b"one", b"two"])),
        bad,
        "one more"
    );
    assert_eq!(
        code(bench.commit(id, snapshot, &[b"two", b"one", b"three"])),
        bad
    );
    bench
        .commit(id, snapshot, &[b"one", b"two", b"three"])
        .unwrap();
    assert_eq!(bench.used(id), 11 + MANIFEST);
    assert_eq!(code(bench.put(id, snapshot, 0, b"late")), Code::NotFound);
    let other = bench.vault();
    let foreign = store::page(&bench.db, other, snapshot, PageKind::Data, 0);
    assert_eq!(code(foreign), Code::SnapshotGone);
    bench.clean();
}

/// S02: an append lands between the upload and its commit.
#[test]
fn an_append_during_compaction_survives_it() {
    let mut bench = Bench::new();
    let id = bench.vault();
    let covered = bench.append(id, 100).unwrap().head;
    let snapshot = bench.begin(id, 500).unwrap();
    let rival = bench.begin(id, 500).unwrap();
    bench.put(id, snapshot, 0, b"page").unwrap();
    let head = bench.append(id, 50).unwrap().head;
    bench.commit(id, snapshot, &[b"page"]).unwrap();
    assert_eq!(bench.used(id), 4 + MANIFEST + 50);
    let page = store::read(&bench.db, &LIMITS, id, Some(covered)).unwrap();
    assert_eq!((page.entries.len(), page.head), (1, head));
    // The other one was prepared against a snapshot that is no longer active.
    assert_eq!(code(bench.commit(id, rival, &[])), Code::Conflict);
    bench.clean();
}

#[test]
fn a_pinned_snapshot_outlives_compaction_and_then_goes() {
    let mut bench = Bench::new();
    let id = bench.vault();
    bench.append(id, 100).unwrap();
    let old = bench.compact(id, 200 * KIB).unwrap();
    let start = store::pin(&bench.db, id, old, 0).unwrap().through;
    bench.append(id, 100).unwrap();
    bench.compact(id, 300).unwrap();
    let read = |bench: &Bench| store::page(&bench.db, id, old, PageKind::Data, 0);
    // The empty snapshot the vault began with goes, this one stays.
    while store::sweep(&bench.db, PIN_MS - 1).unwrap() {}
    read(&bench).unwrap();
    assert_eq!(
        store::read(&bench.db, &LIMITS, id, Some(start))
            .unwrap()
            .entries
            .len(),
        1
    );
    assert!(store::sweep(&bench.db, PIN_MS).unwrap());
    while store::sweep(&bench.db, PIN_MS).unwrap() {}
    assert_eq!(code(read(&bench)), Code::SnapshotGone);
    assert_eq!(
        code(store::read(&bench.db, &LIMITS, id, Some(start))),
        Code::FullRequired
    );
    // Pinning over and over keeps only a few.
    for _ in 0..8 {
        let snapshot = bench.compact(id, 400).unwrap();
        store::pin(&bench.db, id, snapshot, 0).unwrap();
    }
    let kept: i64 = bench
        .db
        .query_row(
            "SELECT count(*) FROM images WHERE phase = 'retained'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kept, 4);
    bench.clean();
}

/// With a million vaults, looking at every one of them takes a second, in which nobody can write.
#[test]
fn nothing_that_runs_often_looks_at_every_vault() {
    let mut bench = Bench::new();
    let (send, receive) = std::sync::mpsc::channel();
    let note = move |event: TraceEvent<'_>| {
        if let TraceEvent::Stmt(statement, _) = event {
            send.send(statement.sql().into_owned()).unwrap();
        }
    };
    let events = TraceEventCodes::SQLITE_TRACE_STMT;
    bench.db.trace_v2(events, Some(note)).unwrap();
    let id = bench.vault();
    bench.append(id, 100).unwrap();
    let old = bench.compact(id, 200 * KIB).unwrap();
    store::pin(&bench.db, id, old, 0).unwrap();
    bench.compact(id, 300).unwrap();
    bench.begin(id, 1000).unwrap();
    while store::sweep(&bench.db, 1 << 50).unwrap() {}
    // This also ends the list.
    let nobody = None::<fn(TraceEvent<'_>)>;
    bench.db.trace_v2(TraceEventCodes::empty(), nobody).unwrap();

    let run: BTreeSet<String> = receive.into_iter().collect();
    assert!(run.len() > 30, "only {} statements", run.len());
    let mut scans = Vec::new();
    for sql in &run {
        let mut plan = bench
            .db
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        let nothing = vec![rusqlite::types::Null; plan.parameter_count()];
        let steps = plan
            .query_map(rusqlite::params_from_iter(nothing), |r| {
                r.get::<_, String>(3)
            })
            .unwrap();
        for step in steps.map(Result::unwrap) {
            let partial = ["vaults_in_transit", "expiring_images"]
                .iter()
                .any(|index| step.contains(index));
            let large = ["vaults", "images", "log", "pages", "receipts"]
                .iter()
                .any(|table| step.starts_with(&format!("SCAN {table}")));
            if large && !partial {
                scans.push(format!("{step}: {sql}"));
            }
        }
    }
    assert!(scans.is_empty(), "{scans:#?}");
}

#[test]
fn unfinished_uploads_share_a_bounded_pool() {
    let mut bench = Bench::new();
    let (a, b) = (bench.vault(), bench.vault());
    store::set_default(&bench.db, 100).unwrap();
    let first = bench.begin(a, 60 * MIB as usize).unwrap();
    assert_eq!(
        code(bench.begin(b, 5 * MIB as usize)),
        Code::StagingCapacity
    );
    store::discard_upload(&bench.db, a, first).unwrap();
    for _ in 0..4 {
        bench.begin(b, 1000).unwrap();
    }
    assert_eq!(code(bench.begin(b, 1000)), Code::StagingCapacity);
    while store::sweep(&bench.db, 2 * 60 * 60 * 1000).unwrap() {}
    bench.begin(b, 1000).unwrap();
    bench.clean();
}

#[test]
fn a_restored_vault_waits_for_its_administrator() {
    let mut bench = Bench::new();
    let id = bench.vault();
    bench.append(id, 10).unwrap();
    store::mark_restored(&bench.db, 78).unwrap();
    assert_eq!(store::identity(&bench.db).unwrap().restore_id, 78);
    assert!(bench.page(id).read_only);
    assert_eq!(code(bench.append(id, 10)), Code::ReadOnly);
    assert_eq!(code(bench.begin(id, 200)), Code::ReadOnly);
    store::confirm(&bench.db, id).unwrap();
    bench.append(id, 10).unwrap();
}

#[test]
fn the_audit_notices_wrong_totals() {
    let mut bench = Bench::new();
    let id = bench.vault();
    bench.append(id, 10).unwrap();
    for sql in [
        "UPDATE vaults SET tail_bytes = tail_bytes + 1",
        "UPDATE vaults SET snapshot_bytes = snapshot_bytes - 1",
        "DELETE FROM log",
    ] {
        bench.db.execute_batch("SAVEPOINT x").unwrap();
        bench.db.execute_batch(sql).unwrap();
        assert_eq!(store::audit(&bench.db).unwrap().len(), 1, "{sql}");
        bench.db.execute_batch("ROLLBACK TO x; RELEASE x").unwrap();
    }
    bench.clean();
}

#[test]
fn an_upgrade_that_fails_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cell.db");
    let db = open(&path);
    // The second table of the new layout cannot be made.
    db.execute_batch(
        "DROP TABLE moves; DROP TABLE arrivals; PRAGMA user_version = 2;
         CREATE VIEW arrivals AS SELECT 1",
    )
    .unwrap();
    let layout = |db: &Connection| -> (i64, Vec<String>) {
        let version = db.query_row("PRAGMA user_version", [], |r| r.get(0));
        let mut names = db
            .prepare("SELECT name FROM sqlite_schema ORDER BY name")
            .unwrap();
        let names = names.query_map([], |r| r.get(0)).unwrap();
        (version.unwrap(), names.collect::<Result<_, _>>().unwrap())
    };
    let before = layout(&db);
    drop(db);
    let identity = Identity {
        cell: 1,
        service: [0; 16],
        restore_id: 0,
    };
    store::open_writer(&path, identity).unwrap_err();
    let db = Connection::open(&path).unwrap();
    assert_eq!(layout(&db), before);

    // Without the obstacle it works.
    db.execute_batch("DROP VIEW arrivals").unwrap();
    drop(db);
    assert!(store::audit(&open(&path)).unwrap().is_empty());
}

#[test]
fn a_newer_database_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cell.db");
    open(&path).pragma_update(None, "user_version", 99).unwrap();
    let identity = Identity {
        cell: 1,
        service: [0; 16],
        restore_id: 0,
    };
    assert!(matches!(
        store::open_writer(&path, identity),
        Err(StoreError::Unusable(_))
    ));
}

// The writer thread ---------------------------------------------------------------------------

struct Service {
    writer: Arc<Writer>,
    shared: Shared,
    news: Arc<Mutex<Vec<Changed>>>,
    free: Arc<AtomicU64>,
    vault: VaultId,
    start: Cursor,
    path: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

fn service() -> Service {
    let mut bench = Bench::new();
    let vault = bench.vault();
    let start = bench.page(vault).head;
    let path = bench._dir.path().join("cell.db");
    let shared = Shared::new(Live {
        limits: LIMITS,
        disk_reserve: 10 * MIB,
        create: Creation::Key,
        browser_origins: Vec::new(),
        log_requests: false,
        relay: true,
    });
    let news = Arc::new(Mutex::new(Vec::new()));
    let free = Arc::new(AtomicU64::new(1 << 40));
    let (on_disk, heard) = (free.clone(), news.clone());
    let writer = Writer::start(
        bench.db,
        shared.clone(),
        Box::new(move || Ok(on_disk.load(Ordering::Relaxed))),
        Box::new(move |changed| heard.lock().unwrap().push(changed)),
    );
    Service {
        writer: Arc::new(writer),
        shared,
        news,
        free,
        vault,
        start,
        path,
        _dir: bench._dir,
    }
}

impl Service {
    async fn append(&self, op: u16, size: usize) -> Result<Page, StoreError> {
        let mut id = [0; 16];
        id[..2].copy_from_slice(&op.to_be_bytes());
        let (vault, after) = (self.vault, self.start);
        self.writer
            .run(move |cell| {
                cell.reserve(size as u64, false)?;
                let append = Append {
                    after,
                    op_id: OpId(id),
                    batch: vec![1; size],
                };
                let limits = cell.live.limits;
                let page = store::append(cell.db, &limits, vault, &append, [1; 8], 0)?;
                cell.changed.vaults.insert(vault);
                Ok(page)
            })
            .await
    }
}

/// Q06: a crowd wants the last bytes. Exactly as many get in as fit.
#[tokio::test(flavor = "multi_thread")]
async fn a_race_for_the_last_bytes_cannot_overcommit() {
    let service = Arc::new(service());
    let size = 100 * KIB;
    let fits = (MIB as usize - MANIFEST) / size;
    let tasks: Vec<_> = (0..200)
        .map(|n| {
            let service = service.clone();
            tokio::spawn(async move { service.append(n, size).await.is_ok() })
        })
        .collect();
    let mut accepted = 0;
    for task in tasks {
        accepted += usize::from(task.await.unwrap());
    }
    assert_eq!(accepted, fits);
    service.writer.stop();
    let db = open(&service.path);
    assert_eq!(
        store::usage(&db, service.vault).unwrap().used_bytes as usize,
        fits * size + MANIFEST
    );
    assert_eq!(store::audit(&db).unwrap(), Vec::<String>::new());
    assert!(
        service
            .news
            .lock()
            .unwrap()
            .iter()
            .all(|c| c.vaults.contains(&service.vault))
    );
}

/// D01: nobody hears of success when the transaction fails, and the service goes on.
#[tokio::test]
async fn a_failed_commit_acknowledges_nothing() {
    let service = service();
    // Undoes the shared transaction, as SQLite does itself on some disk errors.
    let sabotage = service.writer.run(|cell| {
        cell.db.execute_batch("ROLLBACK")?;
        Ok(())
    });
    let (first, failed) = tokio::join!(biased; service.append(1, 10), sabotage);
    assert_eq!(code(failed), Code::Internal);
    // Both were in one transaction, or the first was already stored.
    let stored = open(&service.path)
        .query_row("SELECT count(*) FROM log", [], |r| r.get::<_, i64>(0))
        .unwrap();
    assert_eq!(first.is_ok(), stored == 1);
    service.append(2, 10).await.unwrap();
    service.writer.stop();
}

/// Q07: a full disk refuses the write and leaves everything as it was.
#[tokio::test]
async fn a_full_disk_stops_growth_before_it_stops_compaction() {
    let service = service();
    service.free.store(8 * MIB, Ordering::Relaxed);
    assert_eq!(code(service.append(1, 10).await), Code::HostDiskFull);
    let compact = |n| service.writer.run(move |cell| cell.reserve(n, true));
    compact(10).await.unwrap();
    assert_eq!(code(compact(4 * MIB).await), Code::HostDiskFull);
    service.free.store(20 * MIB, Ordering::Relaxed);
    service.append(1, 10).await.unwrap();
    service.writer.stop();
    assert_eq!(code(service.append(2, 10).await), Code::Busy);
}

/// Q09, and settings change between writes, never during one.
#[tokio::test]
async fn settings_change_together_with_the_policy() {
    let service = service();
    let reload = |mib| {
        let live = Live {
            disk_reserve: 1,
            ..(*service.shared.get()).clone()
        };
        service.writer.run(move |cell| {
            cell.changed.everyone = store::set_default(cell.db, mib)?;
            cell.activate(live);
            Ok(())
        })
    };
    for bad in [0, -1, i64::MAX] {
        assert!(reload(bad).await.is_err());
        assert_eq!(service.shared.get().disk_reserve, 10 * MIB);
    }
    reload(3).await.unwrap();
    assert_eq!(service.shared.get().disk_reserve, 1);
    assert!(service.news.lock().unwrap().iter().any(|c| c.everyone));
    service.writer.stop();
    assert_eq!(
        store::server_policy(&open(&service.path))
            .unwrap()
            .default_bytes(),
        3 * MIB
    );
}

// Replacing a vault (plan, section 9: R01 and R02) -----------------------------------------------

mod replacing {
    use super::*;
    use std::collections::BTreeMap;

    use kybisis_core::control::{Note, Replace, StoredRoster, Successor, Transition};
    use kybisis_core::sign::SigningKey;

    fn key(n: u8) -> SigningKey {
        SigningKey::from_bytes(&[n; 32])
    }

    fn vault_id(n: u8) -> VaultId {
        creation(n).0
    }

    /// Vault 1 belongs to key 1, and so on.
    fn start() -> (Bench, VaultId) {
        let bench = Bench::new();
        let (id, create) = creation(1);
        let create = Create {
            admin_pub: key(1).verifying_key().to_bytes(),
            ..create
        };
        store::authorize(&bench.db, [1; 16], 10).unwrap();
        store::create(&bench.db, &LIMITS, id, &create, 0).unwrap();
        (bench, id)
    }

    fn successor(source: u8, n: u8) -> Successor {
        let (vault, create) = creation(n);
        let create = Create {
            admin_pub: key(n).verifying_key().to_bytes(),
            roster: Vec::new(),
            authorization: None,
            ..create
        };
        Successor::new(vault_id(source), vault, create, &key(n)).unwrap()
    }

    fn prepare(bench: &Bench, source: u8, n: u8, now: u64) -> Result<(), StoreError> {
        let request = successor(source, n);
        store::prepare_successor(&bench.db, &LIMITS, vault_id(source), &request, now)
    }

    fn note(source: u8, n: u8, generation: u64) -> Note {
        let transition = Transition {
            source: vault_id(source),
            successor: vault_id(n),
            generation,
            op_id: OpId([n; 16]),
            admin_pub: key(n).verifying_key().to_bytes(),
            member_pub: [n + 100; 32],
            grants: BTreeMap::new(),
            origin: None,
        };
        Note::new(&key(source), &transition).unwrap()
    }

    fn request(bench: &Bench, source: u8, n: u8, generation: u64) -> Replace {
        let read = |id| bench.page(vault_id(id));
        Replace {
            head: Some(read(source).head),
            roster_rev: read(source).roster_rev,
            roster: vec![n; 9],
            snapshot: read(n).snapshot,
            note: note(source, n, generation),
            recovery: None,
        }
    }

    fn replace(bench: &Bench, source: u8, request: &Replace) -> Result<(), StoreError> {
        store::replace(&bench.db, vault_id(source), request)
    }

    #[test]
    fn a_replacement_closes_one_vault_and_opens_the_other() {
        let (mut bench, one) = start();
        let two = vault_id(2);
        prepare(&bench, 1, 2, 0).unwrap();
        prepare(&bench, 1, 2, 5).unwrap();
        prepare(&bench, 1, 3, 0).unwrap();
        assert_eq!(
            store::vaults(&bench.db).unwrap(),
            [one],
            "two is not open yet"
        );
        assert_eq!(code(bench.append(two, 10)), Code::Conflict);
        let first = request(&bench, 1, 2, 1);
        replace(&bench, 1, &first).unwrap();
        // The answer was lost.
        replace(&bench, 1, &first).unwrap();
        let Err(StoreError::Refused(failure)) = store::read(&bench.db, &LIMITS, one, None) else {
            panic!("closed");
        };
        assert_eq!(failure.code, Code::Closed);
        assert_eq!(failure.note.unwrap().0, first.note.body);
        for refused in [
            code(bench.send(one, first.head.unwrap(), [9; 16], &[1; 10])),
            code(store::usage(&bench.db, one)),
            code(store::confirm(&bench.db, one)),
            code(prepare(&bench, 1, 4, 0)),
        ] {
            assert_eq!(refused, Code::Closed);
        }
        // Somebody else had prepared another one. That is over.
        let second = Replace {
            note: note(1, 3, 1),
            ..first
        };
        assert_eq!(code(replace(&bench, 1, &second)), Code::Closed);
        bench.append(two, 10).unwrap();
        assert_eq!(store::roster(&bench.db, two).unwrap().revision, 2);
        while store::sweep(&bench.db, 1).unwrap() {}
        let left = |sql: &str| bench.db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(left("SELECT count(*) FROM images"), 1, "only the open one");
        assert_eq!(left("SELECT count(*) FROM vaults"), 2);
        assert_eq!(store::vaults(&bench.db).unwrap(), [two]);
        bench.clean();
    }

    #[test]
    fn a_replacement_needs_the_state_it_was_made_from() {
        let (mut bench, one) = start();
        prepare(&bench, 1, 2, 0).unwrap();
        let old = request(&bench, 1, 2, 1);
        bench.append(one, 10).unwrap();
        assert_eq!(code(replace(&bench, 1, &old)), Code::Conflict, "an edit");
        let old = request(&bench, 1, 2, 1);
        let list = |revision| StoredRoster {
            revision,
            roster: vec![7],
            recovery: None,
        };
        store::set_roster(&bench.db, one, &list(2)).unwrap();
        assert_eq!(code(replace(&bench, 1, &old)), Code::Conflict, "a device");
        assert_eq!(
            code(store::set_roster(&bench.db, one, &list(2))),
            Code::Conflict
        );
        assert_eq!(
            code(store::set_roster(&bench.db, one, &list(4))),
            Code::Conflict
        );
        let lost = Replace {
            head: None,
            ..request(&bench, 1, 2, 1)
        };
        assert_eq!(
            code(replace(&bench, 1, &lost)),
            Code::Conflict,
            "it is here"
        );
        let other = Replace {
            snapshot: SnapshotId([77; 16]),
            ..request(&bench, 1, 2, 1)
        };
        assert_eq!(code(replace(&bench, 1, &other)), Code::Conflict);
        assert_eq!(
            code(replace(&bench, 1, &request(&bench, 1, 2, 2))),
            Code::BadRequest
        );
        replace(&bench, 1, &request(&bench, 1, 2, 1)).unwrap();
        bench.clean();
    }

    #[test]
    fn r02_only_the_administrator_replaces() {
        let (bench, _) = start();
        prepare(&bench, 1, 2, 0).unwrap();
        let good = request(&bench, 1, 2, 1);
        let content = good
            .note
            .verified(&key(1).verifying_key().to_bytes())
            .unwrap();
        // By a member, by the successor's administrator, and for a vault nobody knows.
        for signer in [101, 2] {
            let forged = Replace {
                note: Note::new(&key(signer), &content).unwrap(),
                ..good.clone()
            };
            assert_eq!(code(replace(&bench, 1, &forged)), Code::BadRequest);
        }
        assert_eq!(code(replace(&bench, 9, &good)), Code::UnknownVault);
        assert_eq!(code(prepare(&bench, 9, 3, 0)), Code::UnknownVault);
        // A key its sender does not have.
        let mut stolen = successor(1, 3);
        stolen.create.admin_pub = key(4).verifying_key().to_bytes();
        let result = store::prepare_successor(&bench.db, &LIMITS, vault_id(1), &stolen, 0);
        assert_eq!(code(result), Code::BadRequest);
        // And a successor somebody prepared for another vault.
        assert_eq!(
            code(store::hand_over(&bench.db, &[good.note])),
            Code::Conflict
        );
        bench.clean();
    }

    #[test]
    fn q08_the_successor_keeps_the_allowance_and_what_was_over_it() {
        let (mut bench, one) = start();
        store::set_quota(&bench.db, one, Some(3)).unwrap();
        for _ in 0..10 {
            bench.append(one, 200 * KIB).unwrap();
        }
        store::set_quota(&bench.db, one, Some(1)).unwrap();
        prepare(&bench, 1, 2, 0).unwrap();
        let two = vault_id(2);
        let body = vec![3; 200 * KIB];
        let bodies = vec![&body[..]; 9];
        let snapshot = SnapshotId([50; 16]);
        let page = bench.page(two);
        let upload = |bytes: usize| Upload {
            snapshot,
            previous: page.snapshot,
            through: page.head,
            bytes: bytes as u64,
        };
        let begin = |bytes| store::begin_upload(&bench.db, &LIMITS, two, &upload(bytes), 0);
        assert_eq!(
            code(begin(2100 * KIB)),
            Code::VaultQuota,
            "more than before"
        );
        begin(9 * 200 * KIB + MANIFEST).unwrap();
        for (n, body) in bodies.iter().enumerate() {
            bench.put(two, snapshot, n as u32, body).unwrap();
        }
        bench.commit(two, snapshot, &bodies).unwrap();
        replace(&bench, 1, &request(&bench, 1, 2, 1)).unwrap();
        let usage = store::usage(&bench.db, two).unwrap();
        assert_eq!(usage.limit_bytes, MIB);
        assert!(usage.over_quota && !usage.inherited);
        assert_eq!(code(bench.append(two, 10)), Code::VaultQuota);
        bench.clean();
    }

    #[test]
    fn a_forgotten_successor_goes_away() {
        let (bench, one) = start();
        for n in 2..=5 {
            prepare(&bench, 1, n, 0).unwrap();
        }
        assert_eq!(code(prepare(&bench, 1, 6, 0)), Code::StagingCapacity);
        let day = 24 * 60 * 60 * 1000;
        while store::sweep(&bench.db, day).unwrap() {}
        assert_eq!(
            code(store::usage(&bench.db, vault_id(2))),
            Code::UnknownVault
        );
        prepare(&bench, 1, 2, day).unwrap();
        assert_eq!(store::vaults(&bench.db).unwrap(), [one]);
        bench.clean();
    }

    #[test]
    fn notes_that_arrive_after_a_restore() {
        let (bench, one) = start();
        let notes = [note(1, 2, 1), note(2, 3, 2)];
        let give = |notes: &[Note]| store::hand_over(&bench.db, notes);
        assert_eq!(code(give(&notes)), Code::Conflict, "it takes writes");
        store::mark_restored(&bench.db, 8).unwrap();
        assert_eq!(code(give(&notes[1..])), Code::UnknownVault, "from nowhere");
        assert_eq!(
            code(give(&[note(1, 2, 2)])),
            Code::BadRequest,
            "one is missing"
        );
        let forged = Note {
            signature: note(1, 3, 1).signature,
            ..notes[0].clone()
        };
        assert_eq!(code(give(&[forged])), Code::BadRequest);
        assert_eq!(give(&notes).unwrap(), 2);
        assert_eq!(give(&notes).unwrap(), 0);
        assert_eq!(code(give(&[note(1, 4, 1)])), Code::Conflict, "two answers");
        assert_eq!(code(store::confirm(&bench.db, one)), Code::Closed);
        // The third is known by name only. Its administrator can put another in its place.
        let three = vault_id(3);
        assert_eq!(code(store::usage(&bench.db, three)), Code::UnknownVault);
        prepare(&bench, 3, 4, 0).unwrap();
        let repair = Replace {
            head: None,
            roster_rev: 7,
            roster: vec![1],
            snapshot: bench.page(vault_id(4)).snapshot,
            note: note(3, 4, 3),
            recovery: None,
        };
        replace(&bench, 3, &repair).unwrap();
        assert_eq!(store::vaults(&bench.db).unwrap(), [vault_id(4)]);
        assert_eq!(store::roster(&bench.db, vault_id(4)).unwrap().revision, 8);
        bench.clean();
    }
}

// Moving a vault between two services (plan, section 17: X02) ------------------------------------

mod moving {
    use super::*;
    use std::collections::BTreeMap;

    use kybisis_core::control::{Activate, Departure, Note, Transition};
    use kybisis_core::moving::Destination;
    use kybisis_core::sign::SigningKey;

    fn key(n: u8) -> SigningKey {
        SigningKey::from_bytes(&[n; 32])
    }

    fn create(n: u8) -> (VaultId, Create) {
        let (id, create) = creation(n);
        let create = Create {
            admin_pub: key(n).verifying_key().to_bytes(),
            roster: Vec::new(),
            ..create
        };
        (id, create)
    }

    fn announce(bench: &Bench, n: u8, now: u64) -> Result<VaultId, StoreError> {
        let (id, create) = create(n);
        store::announce(&bench.db, &LIMITS, id, &create, now).map(|()| id)
    }

    /// Two services. The first one has vault 1, the second one waits for vault 2.
    fn start() -> (Bench, VaultId, Bench, VaultId) {
        let (from, to) = (Bench::new(), Bench::new());
        let (one, create) = create(1);
        let create = Create {
            roster: vec![1; 10],
            ..create
        };
        store::authorize(&from.db, [1; 16], 10).unwrap();
        store::create(&from.db, &LIMITS, one, &create, 0).unwrap();
        store::authorize(&to.db, [2; 16], 10).unwrap();
        (from, one, Bench { next: 50, ..to }, announce_first())
    }

    fn announce_first() -> VaultId {
        create(2).0
    }

    fn departure(from: &Bench, one: VaultId, two: VaultId, attempt: SnapshotId) -> Departure {
        let page = from.page(one);
        let transition = Transition {
            source: one,
            successor: two,
            generation: 0,
            op_id: OpId(attempt.0),
            admin_pub: key(2).verifying_key().to_bytes(),
            member_pub: [102; 32],
            grants: BTreeMap::new(),
            origin: Some("https://other.example".to_owned()),
        };
        Departure {
            position: Some((page.head, page.roster_rev)),
            note: Note::new(&key(1), &transition).unwrap(),
            roster: vec![7; 20],
        }
    }

    fn activation(snapshot: SnapshotId) -> Activate {
        Activate {
            snapshot,
            roster: vec![7; 20],
        }
    }

    #[test]
    fn x02_a_vault_moves_and_every_request_can_be_repeated() {
        let (mut from, one, mut to, two) = start();
        from.append(one, 100).unwrap();
        announce(&to, 2, 0).unwrap();
        announce(&to, 2, 5).unwrap();
        assert!(store::vaults(&to.db).unwrap().is_empty(), "it is not open");
        assert_eq!(code(to.append(two, 10)), Code::Conflict);
        let attempt = to.compact(two, 500).unwrap();
        assert_eq!(
            store::arrival(&to.db, two).unwrap(),
            Destination::Waiting(attempt)
        );

        // Something was written while the content was copied.
        let late = departure(&from, one, two, attempt);
        from.append(one, 10).unwrap();
        assert_eq!(code(store::depart(&from.db, one, &late)), Code::Conflict);

        let leave = departure(&from, one, two, attempt);
        for _ in 0..2 {
            store::depart(&from.db, one, &leave).unwrap();
        }
        let page = from.page(one);
        assert!(page.read_only && page.moving);
        assert_eq!(code(from.append(one, 10)), Code::ReadOnly);
        assert_eq!(code(from.compact(one, 10)), Code::ReadOnly);
        let shown = store::departing(&from.db, one).unwrap();
        assert_eq!(shown.note, leave.note);
        assert_eq!(shown.roster, leave.roster);
        // Members hear nothing about where it goes before it takes writes there.
        assert!(store::transition(&from.db, one).unwrap().is_none());

        for _ in 0..2 {
            store::activate(&to.db, two, &activation(attempt)).unwrap();
        }
        assert_eq!(
            store::arrival(&to.db, two).unwrap(),
            Destination::Active(attempt)
        );
        assert_eq!(code(store::withdraw(&to.db, two)), Code::Conflict);
        to.append(two, 10).unwrap();
        // Also after the devices made another snapshot.
        to.compact(two, 300).unwrap();
        store::activate(&to.db, two, &activation(attempt)).unwrap();

        for _ in 0..2 {
            let note = store::finish(&from.db, one, attempt, None).unwrap();
            assert_eq!(note, leave.note);
        }
        let Err(StoreError::Refused(failure)) = store::read(&from.db, &LIMITS, one, None) else {
            panic!("closed");
        };
        assert_eq!(failure.code, Code::Closed);
        assert_eq!(failure.note.unwrap().0, leave.note.body);
        assert_eq!(code(store::stay(&from.db, one, attempt)), Code::Closed);
        assert_eq!(store::transitions(&from.db).unwrap(), [leave.note]);
        for bench in [from, to] {
            while store::sweep(&bench.db, 1).unwrap() {}
            bench.clean();
        }
    }

    #[test]
    fn a_vault_that_was_given_up_never_comes_back() {
        let (from, one, mut to, two) = start();
        announce(&to, 2, 0).unwrap();
        let attempt = to.compact(two, 500).unwrap();
        store::depart(&from.db, one, &departure(&from, one, two, attempt)).unwrap();
        for _ in 0..2 {
            store::withdraw(&to.db, two).unwrap();
        }
        store::authorize(&to.db, [2; 16], 10).unwrap();
        for _ in 0..2 {
            assert_eq!(store::arrival(&to.db, two).unwrap(), Destination::Absent);
            assert_eq!(code(announce(&to, 2, 0)), Code::Conflict);
            let (_, again) = create(2);
            assert_eq!(
                code(store::create(&to.db, &LIMITS, two, &again, 0)),
                Code::Conflict
            );
            assert_eq!(
                code(store::activate(&to.db, two, &activation(attempt))),
                Code::Conflict
            );
            // Its remains are gone after this.
            while store::sweep(&to.db, 1).unwrap() {}
        }
        let other = SnapshotId([99; 16]);
        assert_eq!(code(store::stay(&from.db, one, other)), Code::Conflict);
        assert_eq!(
            code(store::finish(&from.db, one, other, None)),
            Code::Conflict
        );
        for _ in 0..2 {
            store::stay(&from.db, one, attempt).unwrap();
        }
        assert_eq!(
            code(store::finish(&from.db, one, attempt, None)),
            Code::Conflict
        );
        let mut from = from;
        assert!(!from.append(one, 10).unwrap().read_only);
        from.clean();
        to.clean();
    }

    #[test]
    fn a_vault_that_waits_for_too_long_is_given_up() {
        let (_, _, to, two) = start();
        announce(&to, 2, 0).unwrap();
        let day = 24 * 60 * 60 * 1000;
        while store::sweep(&to.db, day).unwrap() {}
        assert_eq!(store::arrival(&to.db, two).unwrap(), Destination::Absent);
        assert_eq!(code(announce(&to, 2, day)), Code::Conflict);
        to.clean();
    }

    #[test]
    fn a_restore_gives_up_what_waits_and_takes_the_note_of_what_left() {
        let (from, one, mut to, two) = start();
        announce(&to, 2, 0).unwrap();
        let attempt = to.compact(two, 500).unwrap();
        let leave = departure(&from, one, two, attempt);
        for bench in [&from, &to] {
            store::mark_restored(&bench.db, 5).unwrap();
        }
        assert_eq!(store::arrival(&to.db, two).unwrap(), Destination::Absent);
        // The backup is from before it left.
        assert_eq!(
            store::hand_over(&from.db, std::slice::from_ref(&leave.note)).unwrap(),
            1
        );
        assert_eq!(
            store::hand_over(&from.db, std::slice::from_ref(&leave.note)).unwrap(),
            0
        );
        assert_eq!(code(store::confirm(&from.db, one)), Code::Closed);
        from.clean();
        to.clean();
    }

    #[test]
    fn only_a_note_of_the_administrator_about_this_vault_freezes_it() {
        let (mut from, one, _, two) = start();
        from.append(one, 100).unwrap();
        let attempt = SnapshotId([9; 16]);
        let good = departure(&from, one, two, attempt);
        let content = Transition::decode(&good.note.body).unwrap();
        let bad = |signer: u8, change: &dyn Fn(&mut Transition)| {
            let mut content = content.clone();
            change(&mut content);
            let note = Note::new(&key(signer), &content).unwrap();
            let request = Departure {
                note,
                ..good.clone()
            };
            assert_eq!(
                code(store::depart(&from.db, one, &request)),
                Code::BadRequest
            );
        };
        bad(3, &|_| {});
        bad(1, &|t| t.source = two);
        bad(1, &|t| t.origin = None);
        bad(1, &|t| t.generation = 1);
        store::depart(&from.db, one, &good).unwrap();
    }

    /// After a restore, the administrator who moved it brings the note. It can come after another
    /// administrator has confirmed the backup and devices have written.
    #[test]
    fn only_a_note_of_the_administrator_about_this_attempt_finishes_a_move() {
        let (mut from, one, _, two) = start();
        let attempt = SnapshotId([9; 16]);
        let good = departure(&from, one, two, attempt).note;
        let content = Transition::decode(&good.body).unwrap();
        let bad = |signer: u8, change: &dyn Fn(&mut Transition)| {
            let mut content = content.clone();
            change(&mut content);
            let note = Note::new(&key(signer), &content).unwrap();
            assert_eq!(
                code(store::finish(&from.db, one, attempt, Some(&note))),
                Code::BadRequest
            );
        };
        bad(3, &|_| {});
        bad(1, &|t| t.source = two);
        bad(1, &|t| t.origin = None);
        bad(1, &|t| t.generation = 1);
        // It says itself which attempt it belongs to.
        let other = SnapshotId([8; 16]);
        assert_eq!(
            code(store::finish(&from.db, one, other, Some(&good))),
            Code::BadRequest
        );
        assert!(!from.append(one, 10).unwrap().read_only);

        // While another attempt has frozen it, that one counts.
        let present = departure(&from, one, two, other);
        store::depart(&from.db, one, &present).unwrap();
        assert_eq!(
            code(store::finish(&from.db, one, attempt, Some(&good))),
            Code::Conflict
        );
        store::stay(&from.db, one, other).unwrap();

        store::mark_restored(&from.db, 5).unwrap();
        store::confirm(&from.db, one).unwrap();
        from.append(one, 10).unwrap();
        for _ in 0..2 {
            let note = store::finish(&from.db, one, attempt, Some(&good)).unwrap();
            assert_eq!(note, good);
        }
        assert_eq!(
            code(store::read(&from.db, &LIMITS, one, None)),
            Code::Closed
        );
        assert_eq!(store::transitions(&from.db).unwrap(), [good]);
        from.clean();
    }

    #[test]
    fn a_database_from_before_gets_what_moving_needs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cell.db");
        let db = open(&path);
        db.execute_batch("DROP TABLE moves; DROP TABLE arrivals; PRAGMA user_version = 2")
            .unwrap();
        assert!(store::transitions(&db).unwrap().is_empty());
        drop(db);
        let db = open(&path);
        let (id, create) = create(2);
        store::authorize(&db, [2; 16], 10).unwrap();
        store::announce(&db, &LIMITS, id, &create, 0).unwrap();
        assert!(store::audit(&db).unwrap().is_empty());
    }
}
