//! The one thread that changes the database.
//!
//! Requests that are waiting share a transaction, each in a savepoint of its own. Nobody is told
//! that anything succeeded before the shared transaction is on disk.

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;

use kybisis_core::ids::VaultId;
use kybisis_core::wire::Code;
use rusqlite::Connection;
use tokio::sync::oneshot;

use crate::config::Creation;
use crate::store::{self, Limits, StoreError};

const QUEUE: usize = 1024;
const BATCH_JOBS: usize = 256;
const BATCH_BYTES: u64 = 16 << 20;

/// Settings that take effect without a restart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Live {
    pub limits: Limits,
    /// Free space on the disk that only compaction may still use, down to half of it.
    pub disk_reserve: u64,
    pub create: Creation,
    /// Web origins that may read responses, or `*`.
    pub browser_origins: Vec<String>,
    pub log_requests: bool,
    /// Whether devices can meet here to connect.
    pub relay: bool,
}

/// The current settings, shared by everyone. Only the writer replaces them, between writes.
#[derive(Clone, Debug)]
pub struct Shared(Arc<RwLock<Arc<Live>>>);

impl Shared {
    pub fn new(live: Live) -> Shared {
        Shared(Arc::new(RwLock::new(Arc::new(live))))
    }

    pub fn get(&self) -> Arc<Live> {
        self.0.read().expect("nobody panics holding it").clone()
    }

    fn set(&self, live: Live) {
        *self.0.write().expect("nobody panics holding it") = Arc::new(live);
    }
}

/// What a job works with.
#[derive(Debug)]
pub struct Cell<'a> {
    pub db: &'a Connection,
    pub live: Arc<Live>,
    /// Vaults with news for whoever is waiting. `Everyone` after a change to the default.
    pub changed: Changed,
    replace: Option<Live>,
    free: u64,
    bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changed {
    pub vaults: HashSet<VaultId>,
    pub everyone: bool,
}

impl Cell<'_> {
    /// Checks the disk before storing `bytes`. Compaction makes room in the end, so it may use
    /// half of the reserve.
    pub fn reserve(&mut self, bytes: u64, compaction: bool) -> Result<(), StoreError> {
        let keep = self.live.disk_reserve / if compaction { 2 } else { 1 };
        self.bytes += bytes;
        if self.free < keep.saturating_add(self.bytes) {
            return Err(Code::HostDiskFull.into());
        }
        Ok(())
    }

    /// Switches to new settings together with this transaction.
    pub fn activate(&mut self, live: Live) {
        self.replace = Some(live);
    }
}

type Finish = Box<dyn FnOnce(Option<Code>) + Send>;
type Job = Box<dyn FnOnce(&mut Cell<'_>) -> (bool, Finish) + Send>;
/// Bytes that can still be written to the disk.
pub type FreeSpace = Box<dyn Fn() -> io::Result<u64> + Send>;
pub type Notify = Box<dyn Fn(Changed) + Send>;

pub struct Writer {
    jobs: Mutex<Option<SyncSender<Job>>>,
    waiting: Arc<Waiting>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// Jobs that the thread has not begun.
#[derive(Debug, Default)]
struct Waiting {
    now: AtomicUsize,
    most: AtomicUsize,
}

impl fmt::Debug for Writer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Writer")
    }
}

impl Writer {
    pub fn start(db: Connection, shared: Shared, free: FreeSpace, notify: Notify) -> Writer {
        let (sender, receiver) = sync_channel(QUEUE);
        let waiting = Arc::new(Waiting::default());
        let thread = std::thread::Builder::new()
            .name("writer".to_owned())
            .spawn(move || {
                // A service that cannot write any more has to stop, so that it gets restarted.
                let guard = AbortOnPanic;
                run(db, &receiver, &shared, &free, &notify);
                std::mem::forget(guard);
            })
            .expect("a thread can start");
        Writer {
            jobs: Mutex::new(Some(sender)),
            waiting,
            thread: Mutex::new(Some(thread)),
        }
    }

    /// Runs `job` in the next transaction. An error it returns undoes what it did.
    pub async fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Cell<'_>) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        let (sender, receiver) = oneshot::channel();
        let waiting = self.waiting.clone();
        let job: Job = Box::new(move |cell| {
            waiting.now.fetch_sub(1, Ordering::Relaxed);
            let result = job(cell);
            let ok = result.is_ok();
            let finish: Finish = Box::new(move |failed| {
                let _ = sender.send(match failed {
                    // A refusal stands whether or not the others were stored.
                    Some(code) if ok => Err(code.into()),
                    _ => result,
                });
            });
            (ok, finish)
        });
        let queue = self.jobs.lock().expect("nobody panics holding it").clone();
        let queue = queue.ok_or(Code::Busy)?;
        let before = self.waiting.now.fetch_add(1, Ordering::Relaxed);
        match queue.try_send(job) {
            Ok(()) => {
                self.waiting.most.fetch_max(before + 1, Ordering::Relaxed);
                receiver.await.unwrap_or(Err(Code::Internal.into()))
            }
            Err(error) => {
                self.waiting.now.fetch_sub(1, Ordering::Relaxed);
                Err(match error {
                    TrySendError::Full(_) => Code::Busy.into(),
                    TrySendError::Disconnected(_) => Code::Internal.into(),
                })
            }
        }
    }

    /// The most writes that have waited for their turn at once.
    pub fn longest_queue(&self) -> usize {
        self.waiting.most.load(Ordering::Relaxed)
    }

    /// Finishes what is queued, accepts nothing more and closes the database.
    pub fn stop(&self) {
        drop(self.jobs.lock().expect("nobody panics holding it").take());
        let thread = self.thread.lock().expect("nobody panics holding it").take();
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }
}

struct AbortOnPanic;

impl Drop for AbortOnPanic {
    fn drop(&mut self) {
        eprintln!("the writer failed; stopping");
        std::process::abort();
    }
}

fn run(db: Connection, jobs: &Receiver<Job>, shared: &Shared, free: &FreeSpace, notify: &Notify) {
    while let Ok(first) = jobs.recv() {
        let on_disk = free().unwrap_or(0);
        let mut cell = Cell {
            db: &db,
            live: shared.get(),
            changed: Changed::default(),
            replace: None,
            free: on_disk.saturating_add(store::reusable_bytes(&db).unwrap_or(0)),
            bytes: 0,
        };
        let mut finishes = Vec::new();
        let outcome = transaction(&mut cell, first, jobs, &mut finishes);
        let failed = outcome.err().map(|error| {
            eprintln!("a write transaction failed: {error}");
            if !db.is_autocommit() {
                let _ = db.execute_batch("ROLLBACK");
            }
            StoreError::from(error).code()
        });
        if failed.is_none()
            && let Some(live) = cell.replace
        {
            shared.set(live);
        }
        // Waiting readers first, so an answered write is one that was announced.
        if failed.is_none() && cell.changed != Changed::default() {
            notify(cell.changed);
        }
        for finish in finishes {
            finish(failed);
        }
    }
}

fn transaction(
    cell: &mut Cell<'_>,
    first: Job,
    jobs: &Receiver<Job>,
    finishes: &mut Vec<Finish>,
) -> rusqlite::Result<()> {
    let db = cell.db;
    let mut next = Some(first);
    // On failure the job is dropped unrun, which its caller sees as an internal error.
    db.execute_batch("BEGIN IMMEDIATE")?;
    while let Some(job) = next {
        db.execute_batch("SAVEPOINT job")?;
        let (ok, finish) = job(cell);
        finishes.push(finish);
        // A full disk can undo the whole transaction, not just this part of it. Then the commit
        // below fails, and everyone hears about it.
        if db.is_autocommit() {
            break;
        }
        db.execute_batch(if ok {
            "RELEASE job"
        } else {
            "ROLLBACK TO job; RELEASE job"
        })?;
        // New settings apply from the next transaction.
        let room = finishes.len() < BATCH_JOBS && cell.bytes < BATCH_BYTES;
        next = if room && cell.replace.is_none() {
            jobs.try_recv().ok()
        } else {
            None
        };
    }
    db.execute_batch("COMMIT")
}
