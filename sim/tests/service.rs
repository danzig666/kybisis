//! Directed schedules for the section 17 cases that random ones reach rarely or never, run with
//! the rule in place and with it broken.

use std::collections::BTreeMap;

use kybisis_core::cbor::Value;
use kybisis_core::hlc::{EARLIEST_PLAUSIBLE_MS, TimeSource};
use kybisis_core::ids::{OpId, ReplicaId, SnapshotId, VaultId};
use kybisis_core::replica::{RecordKey, Replica};
use kybisis_core::sync::{Budget, Client, Cursor, Reply, Request, Response, Status};
use kybisis_sim::check;
use kybisis_sim::scenario::Bug;
use kybisis_sim::server::{Message, Plan, Roster, Server};

const FOUR: Budget = Budget {
    changes: 4,
    bytes: usize::MAX,
};

const START: u64 = EARLIEST_PLAUSIBLE_MS + 86_400_000;
const VAULT: VaultId = VaultId([200; 16]);

/// Perfectly behaved devices and network around the model service.
struct Rig {
    server: Server,
    clients: Vec<Client>,
    now: u64,
    ids: u64,
}

impl Rig {
    fn new(devices: u8, bug: Option<Bug>) -> Rig {
        Rig {
            server: Server::new(VAULT, SnapshotId([201; 16]), [0; 8], bug),
            clients: (0..devices)
                .map(|n| Client::new(Replica::new(ReplicaId([n + 1; 16])), VAULT))
                .collect(),
            now: START,
            ids: 0,
        }
    }

    fn time(&self) -> TimeSource {
        TimeSource {
            wall_ms: self.now,
            offset_ms: Some(0),
        }
    }

    fn id(&mut self) -> [u8; 16] {
        self.ids += 1;
        let mut id = [0; 16];
        id[8..].copy_from_slice(&self.ids.to_be_bytes());
        id
    }

    fn put(&mut self, i: usize, id: &str, value: i64) {
        self.now += 1;
        let (op, time) = (OpId(self.id()), self.time());
        let fields = BTreeMap::from([("v".to_owned(), Value::Int(value))]);
        self.clients[i]
            .replica
            .put(RecordKey::new("c", id), fields, op, time)
            .unwrap();
    }

    fn ask(&mut self, message: &Message) -> Response {
        self.now += 1;
        let mut tag = [0; 8];
        tag.copy_from_slice(&self.id()[8..]);
        self.server.reclaim(self.now);
        self.server.handle(0, message, self.now, tag).unwrap()
    }

    /// One request and its reply. Returns the reply.
    fn exchange(&mut self, i: usize, request: Option<Request>) -> Reply {
        let time = self.time();
        let mut n = self.ids + 1_000_000;
        self.ids += 1_000;
        let mut ids = || {
            n += 1;
            let mut id = [0; 16];
            id[8..].copy_from_slice(&n.to_be_bytes());
            id
        };
        let request = request
            .or_else(|| self.clients[i].next_request(time, &mut ids))
            .expect("the device is connected");
        self.ids += 2_000_000;
        let response = self.ask(&Message::Sync(request.clone()));
        let time = self.time();
        self.clients[i].handle(&request, response.clone(), time, &mut ids);
        response.reply
    }

    fn compact(&mut self, i: usize) -> Reply {
        let snapshot = self.id();
        let request = self.clients[i].compaction(FOUR, &mut || snapshot);
        self.exchange(i, Some(request.expect("the device has a position")))
    }

    /// Exchanges until the device has sent everything and read everything.
    fn sync(&mut self, i: usize) {
        for _ in 0..500 {
            let reply = self.exchange(i, None);
            if reply == Reply::CompactionRequired {
                while !self.reads_to_head(i) {}
                assert_eq!(self.compact(i), Reply::Published);
            }
            let done = matches!(&reply, Reply::Changes { changes, .. }
                if changes.through == changes.head);
            if done && self.clients[i].replica.outbox().is_empty() {
                return;
            }
        }
        panic!("device {i} does not settle");
    }

    fn reads_to_head(&mut self, i: usize) -> bool {
        matches!(self.exchange(i, None), Reply::Changes { changes, .. }
            if changes.through == changes.head)
    }

    fn head(&self) -> Cursor {
        self.server.vaults[&VAULT].head()
    }

    fn agrees(&self, i: usize) -> bool {
        self.clients[i].replica.view() == check::evaluate(&self.server.vaults[&VAULT].content(None))
    }
}

/// Two devices at entry 100. The service goes back to entry 80, and more edits follow.
/// `reader_at` is how far the second device had read. With `announced`, the restore changed the
/// restore identifier as it must; without it, someone copied an old database file into place.
fn restore_to_80(bug: Option<Bug>, announced: bool, reader_at: usize) -> Rig {
    let mut rig = Rig::new(2, bug);
    let mut backup = None;
    for n in 1..=100 {
        rig.put(0, &format!("r{}", n % 7), n);
        rig.sync(0);
        if n as usize == reader_at {
            rig.sync(1);
        }
        if n == 80 {
            // Leaves room in the tail, so nothing below depends on a later compaction.
            rig.compact(0);
            backup = Some(rig.server.clone());
        }
    }
    let backup = backup.unwrap();
    if announced {
        rig.server = Server::restored(&backup, &BTreeMap::new(), 2);
        rig.ask(&Message::Confirm(VAULT));
    } else {
        rig.server = backup;
    }
    for n in 0..5 {
        rig.put(0, &format!("after{n}"), n);
        rig.sync(0);
    }
    for i in [1, 0, 1, 0] {
        rig.sync(i);
    }
    rig
}

#[test]
fn s01_devices_ahead_of_a_restored_service_repair_it() {
    for reader_at in [60, 80, 83, 100] {
        let rig = restore_to_80(None, true, reader_at);
        assert!(rig.agrees(0) && rig.agrees(1), "reader at {reader_at}");
        assert_eq!(rig.clients[0].replica.view().len(), 7 + 5);
    }
}

/// If the restore identifier did not change, the random tag in each cursor is the only sign that
/// entry 83 is not the entry 83 this device read.
#[test]
fn s01_cursor_tags_catch_an_unannounced_restore() {
    let rig = restore_to_80(None, false, 83);
    assert!(rig.agrees(0) && rig.agrees(1));
    let rig = restore_to_80(Some(Bug::SkipCursorValidation), false, 83);
    assert!(!(rig.agrees(0) && rig.agrees(1)), "the check has to notice");
}

/// What tags cannot catch, and why every response carries the restore identifier. The device's
/// cursor is from before the backup, so it stays valid, yet an edit it holds a receipt for is
/// gone.
#[test]
fn s01_a_valid_cursor_does_not_prove_that_nothing_was_lost() {
    for announced in [true, false] {
        let mut rig = Rig::new(2, None);
        rig.sync(0);
        rig.sync(1);
        // More entries than one response returns, so the receipt runs ahead of the cursor.
        for n in 0..6 {
            rig.put(1, &format!("r{n}"), n);
            rig.sync(1);
        }
        let backup = rig.server.clone();
        rig.put(0, "mine", 1);
        assert!(matches!(
            rig.exchange(0, None),
            Reply::Changes { changes, receipt: Some(_) } if changes.through != changes.head
        ));
        rig.server = backup;
        if announced {
            rig.server.restore_id = 2;
        }
        for _ in 0..20 {
            rig.exchange(0, None);
        }
        let arrived = check::evaluate(&rig.server.vaults[&VAULT].content(None))
            .contains_key(&RecordKey::new("c", "mine"));
        assert_eq!(arrived, announced);
        // Even then the device itself still shows the edit.
        let mine = rig.clients[0].replica.get(&RecordKey::new("c", "mine"));
        assert!(mine.is_some());
    }
}

/// Our client never moves its cursor while a batch is unresolved, so only a hand-made retry shows
/// that the receipt must not depend on read parameters.
#[test]
fn s02_a_retry_with_a_newer_cursor_finds_its_receipt() {
    for (bug, accepted) in [(None, true), (Some(Bug::DigestCoversCursor), false)] {
        let mut rig = Rig::new(2, bug);
        rig.sync(0);
        rig.sync(1);
        rig.put(0, "a", 1);
        let time = rig.time();
        let Some(Request::Append {
            vault,
            batch,
            after,
        }) = rig.clients[0].next_request(time, &mut || [77; 16])
        else {
            panic!("expected an append");
        };
        let append = |after| {
            Message::Sync(Request::Append {
                vault,
                after,
                batch: batch.clone(),
            })
        };
        rig.ask(&append(after)); // The reply is lost.
        let head = rig.head();
        let reply = rig.ask(&append(head)).reply;
        assert_eq!(
            matches!(reply, Reply::Changes { receipt: Some(id), .. } if id == batch.op_id),
            accepted
        );
        assert_eq!(rig.head(), head, "nothing was appended twice");
    }
}

#[test]
fn s02_the_tail_bound_stops_appends_until_someone_compacts() {
    let mut rig = Rig::new(1, None);
    rig.sync(0);
    let mut reply = Reply::Published;
    for n in 0..13 {
        rig.put(0, "a", n);
        reply = rig.exchange(0, None);
    }
    assert_eq!(reply, Reply::CompactionRequired);
    while !rig.reads_to_head(0) {}
    assert_eq!(rig.compact(0), Reply::Published);
    rig.sync(0);
    assert!(rig.agrees(0));
}

#[test]
fn s02_an_append_after_a_compacted_cursor_changes_nothing() {
    let mut rig = Rig::new(2, None);
    rig.sync(1);
    for n in 0..4 {
        rig.put(0, "a", n);
        rig.sync(0);
    }
    // The snapshot device 1 started from is pinned, which keeps its cursor valid for a while.
    rig.now += 11 * 60 * 1000;
    rig.compact(0);
    let head = rig.head();
    rig.put(1, "b", 1);
    assert!(matches!(rig.exchange(1, None), Reply::FullRequired { .. }));
    assert_eq!(rig.head(), head);
    rig.sync(1);
    rig.sync(0);
    assert!(rig.agrees(0) && rig.agrees(1));
}

/// Fills a vault with several pages of records and starts a new device's first copy.
fn start_download(bug: Option<Bug>, pages: usize) -> Rig {
    let mut rig = Rig::new(2, bug);
    for n in 0..24 {
        rig.put(0, &format!("r{n:02}"), n);
        rig.sync(0);
    }
    rig.compact(0);
    while rig.clients[1]
        .progress()
        .is_none_or(|(have, _)| have < pages)
    {
        rig.exchange(1, None);
    }
    rig
}

#[test]
fn s03_a_download_resumes_after_a_restart_and_starts_over_after_its_pin() {
    let mut rig = start_download(None, 3);
    rig.put(1, "local", 1);
    // Everything in `Client` is durable; a restart continues from it.
    assert_eq!(rig.clients[1].progress(), Some((3, 6)));
    rig.exchange(1, None);
    assert_eq!(rig.clients[1].progress(), Some((4, 6)));

    // The pin runs out and a compaction replaces the snapshot.
    rig.now += 11 * 60 * 1000;
    rig.put(0, "late", 1);
    rig.sync(0);
    rig.compact(0);
    assert_eq!(rig.exchange(1, None), Reply::SnapshotGone);
    assert_eq!(rig.clients[1].progress(), None);
    let local = rig.clients[1].replica.get(&RecordKey::new("c", "local"));
    assert!(local.is_some(), "local edits survive");
    rig.sync(1);
    rig.sync(0);
    assert!(rig.agrees(0) && rig.agrees(1));
}

/// The plan prunes the log through the newest snapshot. A device still copying an older, pinned
/// snapshot then finds the changes after it gone and has to start over, and in a busy vault that
/// repeats forever. Keeping the entries after a pinned snapshot fixes it.
#[test]
fn s03_a_slow_reader_finishes_in_a_busy_vault() {
    for (bug, finishes) in [(None, true), (Some(Bug::PruneIgnoresPins), false)] {
        let mut rig = start_download(bug, 0);
        let mut finished = false;
        for n in 0..200 {
            rig.exchange(1, None);
            finished |= rig.clients[1].cursor().is_some();
            rig.put(0, "busy", n);
            rig.sync(0);
            if n % 3 == 0 {
                rig.compact(0);
            }
        }
        assert_eq!(finished, finishes);
    }
}

#[test]
fn r02_an_unknown_vault_is_never_created_by_a_device() {
    let mut rig = Rig::new(2, None);
    rig.put(1, "a", 1);
    rig.sync(1);
    let known = rig.server.clone();
    rig.server.vaults.clear();
    for _ in 0..5 {
        assert_eq!(rig.exchange(1, None), Reply::Unknown);
    }
    assert_eq!(rig.clients[1].status(), Status::NeedsAdmin);
    assert_eq!(rig.clients[1].replica.view().len(), 1, "local copy kept");
    let plan = Plan {
        op_id: OpId([9; 16]),
        source: VAULT,
        head: Cursor([0; 16]),
        successor: VaultId([10; 16]),
        snapshot: SnapshotId([11; 16]),
        view: Default::default(),
        roster: Roster {
            members: [0].into(),
            admins: [0].into(),
        },
    };
    assert_eq!(rig.ask(&Message::Replace(plan)).reply, Reply::Unknown);
    assert!(rig.server.vaults.is_empty());
    rig.server = known;
    rig.sync(1);
    assert_eq!(rig.clients[1].status(), Status::Connected);
}
