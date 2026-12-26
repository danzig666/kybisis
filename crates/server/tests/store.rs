//! Allowances, uploads and transactions (plan, section 17: Q01 to Q07 and Q09, S02, D01).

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

const KIB: usize = 1024;
const LIMITS: Limits = Limits {
    fragment: 256 * KIB as u64,
    snapshot_page: 256 * KIB as u64,
    read_entries: 256,
    read_bytes: MIB,
    tail_entries: 1024,
    staging_pool: 64 * MIB,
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
