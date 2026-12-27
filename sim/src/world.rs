//! Devices, the network between them and the service, and everything that goes wrong.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use kybisis_core::cbor::{self, Value};
use kybisis_core::hlc::{EARLIEST_PLAUSIBLE_MS, Stamp, TimeSource};
use kybisis_core::ids::{OpId, ReplicaId, SnapshotId, VaultId};
use kybisis_core::record::RecordState;
use kybisis_core::replica::{Change, Phase, RecordKey, Replica, View};
use kybisis_core::sync::{Client, Closure, Cursor, Reply, Request, Response, Status, paginate};

use crate::action::Action;
use crate::check::{self, Records, Violation};
use crate::scenario::{Bug, Scenario};
use crate::server::{Message, Note, PER_PAGE, Plan, Roster, Server};

const START_MS: u64 = EARLIEST_PLAUSIBLE_MS + 30 * 86_400_000;
const HOUR_MS: u64 = 3_600_000;
/// Rounds in which every device completes one exchange. Healthy runs need far fewer.
const SETTLE_ROUNDS: usize = 300;

#[derive(Clone, Debug)]
enum Flight {
    Sent(Message),
    /// The reply, with the transition it refers to if it says the vault is closed.
    Answered(Message, Response, Option<Note>),
}

/// What an administrator has decided about one generation, kept until that generation is replaced.
///
/// The successor's identity (and, outside this model, its secrets) belongs to the decision, not to
/// one attempt at it. An attempt may have been committed and then lost with the service's disk; if
/// the next one used another successor, devices that had already moved would be stranded. For the
/// same reason the set of removed devices is fixed: they must never receive these secrets.
#[derive(Clone, Debug)]
struct Decision {
    source: VaultId,
    successor: VaultId,
    remove: BTreeSet<usize>,
}

#[derive(Clone, Debug)]
struct Device {
    client: Client,
    roster: Roster,
    /// Verified transitions this device has followed or made.
    chain: Vec<(VaultId, Note)>,
    /// Persisted before it is sent, and sent again until its fate is known. The flag marks a
    /// repair after a restore.
    plan: Option<(Plan, bool)>,
    decision: Option<Decision>,
    /// Removals the user asked for that no decision covers yet.
    wants_removed: BTreeSet<usize>,
    /// Edits the user was told are saved.
    authored: BTreeMap<OpId, Authored>,
    saved: Option<Box<Device>>,
    /// Wall clock minus real time.
    skew_ms: i64,
    rogue: bool,

    // Lost in a crash:
    flight: Option<Flight>,
    offset_ms: Option<i64>,
    caught_up: bool,
    vault_unknown: bool,
}

impl Device {
    /// What was joined to another edit has to arrive with that one.
    fn join_drafts(&mut self) {
        let ops = |device: &Device| -> BTreeSet<OpId> {
            let outbox = device.client.replica.outbox().iter();
            outbox.map(|p| p.op_id).collect()
        };
        let before = ops(self);
        self.client.replica.join_drafts();
        for gone in before.difference(&ops(self)) {
            self.authored.remove(gone);
        }
        for pending in self.client.replica.outbox() {
            if let Some(authored) = self.authored.get_mut(&pending.op_id) {
                authored.change = pending.change.clone();
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Authored {
    device: usize,
    author: ReplicaId,
    change: Change,
    /// The removal that had already shut the device out, if any.
    after_removal: Option<u32>,
}

/// Unique, reproducible identifiers.
#[derive(Clone, Debug)]
struct Counter(u64);

impl Counter {
    fn id(&mut self) -> [u8; 16] {
        self.0 += 1;
        let mut id = [0; 16];
        id[8..].copy_from_slice(&self.0.to_be_bytes());
        id
    }

    fn tag(&mut self) -> [u8; 8] {
        self.0 += 1;
        self.0.to_be_bytes()
    }
}

/// What reached the service, for comparing another implementation with the model.
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)] // Nearly every event is the large one.
pub enum Event {
    /// Time passed: pins may have run out.
    Reclaim {
        now: u64,
    },
    Handled {
        device: usize,
        now: u64,
        tag: [u8; 8],
        message: Message,
        response: Response,
    },
    Backup,
    Restore,
}

#[derive(Clone, Debug)]
pub struct World {
    /// Filled when present.
    pub tape: Option<Vec<Event>>,
    scenario: &'static Scenario,
    bug: Option<Bug>,
    now: u64,
    ids: Counter,
    server: Server,
    backup: Option<Server>,
    /// The off-host copy of the transitions.
    journal: BTreeMap<VaultId, Note>,
    devices: Vec<Device>,
    late: VecDeque<(usize, Message)>,

    // Bookkeeping for the checks only:
    /// Every edit that left a device. A device restored from a local backup can send an edit again
    /// with another stamp.
    sent: BTreeMap<OpId, Vec<Authored>>,
    deletions: BTreeSet<(RecordKey, ReplicaId, u64)>,
    stamps: BTreeMap<(RecordKey, String, Stamp), Vec<u8>>,
    /// Devices whose removal took effect, each with a number for that removal. From then on their
    /// edits must stay out.
    removed: BTreeMap<usize, u32>,
    removals: u32,
}

fn record(r: u8) -> RecordKey {
    RecordKey::new("c", if r.is_multiple_of(2) { "r0" } else { "r1" })
}

fn field(f: u8) -> String {
    if f.is_multiple_of(2) { "f0" } else { "f1" }.to_owned()
}

impl Device {
    fn time(&self, now: u64) -> TimeSource {
        if self.rogue {
            return TimeSource {
                wall_ms: now + 2 * HOUR_MS,
                offset_ms: Some(0),
            };
        }
        TimeSource {
            wall_ms: now.saturating_add_signed(self.skew_ms),
            offset_ms: self.offset_ms,
        }
    }

    /// Continues from storage, the way a restarted program does.
    fn crash(&mut self) {
        let old = &self.client;
        let small = cbor::encode(&old.small_state()).expect("the state encodes");
        self.client = Client::from_stored(
            &cbor::decode(&small).expect("and decodes"),
            old.replica.confirmed().clone(),
            old.replica.outbox().to_vec(),
            old.download(),
        )
        .expect("into a client");
        self.flight = None;
        self.offset_ms = None;
        self.caught_up = false;
        self.vault_unknown = false;
    }

    /// Everything on the device: what the application sees and what is being held back.
    fn everything(&self) -> View {
        View {
            records: self.client.replica.view(),
            held: self.client.replica.confirmed().held.clone(),
        }
    }

    fn is_settled(&self) -> bool {
        self.client.status() == Status::Disconnected
            || (self.caught_up
                && !self.client.is_downloading()
                && !self.client.is_read_only()
                && self.client.replica.outbox().is_empty()
                && self.client.replica.confirmed().held.is_empty()
                && self.decision.is_none()
                && self.wants_removed.is_empty())
    }
}

impl World {
    pub fn new(scenario: &'static Scenario, bug: Option<Bug>) -> World {
        let mut ids = Counter(0);
        let vault = VaultId(ids.id());
        let server = Server::new(vault, SnapshotId(ids.id()), ids.tag(), bug);
        let roster = Roster {
            members: (0..scenario.devices).collect(),
            admins: (0..scenario.admins).collect(),
        };
        let devices = (0..scenario.devices)
            .map(|_| Device {
                client: Client::new(Replica::new(ReplicaId(ids.id())), vault),
                roster: roster.clone(),
                chain: Vec::new(),
                plan: None,
                decision: None,
                wants_removed: BTreeSet::new(),
                authored: BTreeMap::new(),
                saved: None,
                skew_ms: 0,
                rogue: false,
                flight: None,
                offset_ms: None,
                caught_up: false,
                vault_unknown: false,
            })
            .collect();
        World {
            tape: None,
            scenario,
            bug,
            now: START_MS,
            ids,
            server,
            backup: None,
            journal: BTreeMap::new(),
            devices,
            late: VecDeque::new(),
            sent: BTreeMap::new(),
            deletions: BTreeSet::new(),
            stamps: BTreeMap::new(),
            removed: BTreeMap::new(),
            removals: 0,
        }
    }

    fn record(&mut self, event: impl FnOnce() -> Event) {
        if let Some(tape) = &mut self.tape {
            tape.push(event());
        }
    }

    /// Lets the service drop what nobody needs any more.
    fn reclaim(&mut self) {
        let now = self.now;
        self.record(|| Event::Reclaim { now });
        self.server.reclaim(now);
    }

    pub fn step(&mut self, action: Action) -> Result<(), Violation> {
        let n = self.devices.len();
        let d = |d: u8| usize::from(d) % n;
        match action {
            Action::Go(i) => return self.go(d(i)),
            Action::Lose(i) => self.devices[d(i)].flight = None,
            Action::Copy(i) => {
                if let Some(Flight::Sent(message)) = &self.devices[d(i)].flight {
                    self.late.push_back((d(i), message.clone()));
                }
            }
            Action::ArriveLate => {
                if let Some((from, message)) = self.late.pop_front() {
                    self.arrive(from, &message)?;
                }
            }
            Action::Crash(i) => self.devices[d(i)].crash(),
            Action::Put(i, r, f, v) | Action::Patch(i, r, f, v) | Action::Recreate(i, r, f, v) => {
                let fields = BTreeMap::from([(field(f), Value::Int(i64::from(v)))]);
                return self.edit(d(i), |replica, op, time| {
                    let key = record(r);
                    match action {
                        Action::Put(..) => replica.put(key, fields, op, time),
                        Action::Patch(..) => replica.patch(key, fields, op, time),
                        _ => replica.recreate(key, fields, op, time),
                    }
                    .is_ok()
                });
            }
            Action::Clear(i, r, f) => {
                return self.edit(d(i), |replica, op, time| {
                    replica.clear_field(record(r), field(f), op, time).is_ok()
                });
            }
            Action::Delete(i, r) => {
                return self.edit(d(i), |replica, op, _| replica.delete(record(r), op).is_ok());
            }
            Action::Compact(i) => {
                let i = d(i);
                if self.devices[i].flight.is_none()
                    && let Some(request) = self.compaction(i)
                {
                    self.devices[i].flight = Some(Flight::Sent(Message::Sync(request)));
                }
            }
            Action::Remove(admin, target) => {
                let (admin, target) = (d(admin), d(target));
                let roster = &self.devices[admin].roster;
                if admin != target
                    && roster.admins.contains(&admin)
                    && roster.members.contains(&target)
                {
                    self.devices[admin].wants_removed.insert(target);
                }
            }
            Action::Tick(seconds) => {
                self.now += u64::from(seconds) * 1000;
                self.reclaim();
            }
            Action::Clock(i, kind) => {
                let device = &mut self.devices[d(i)];
                device.offset_ms = None;
                device.skew_ms = match kind % 4 {
                    0 => 5_000 - self.now as i64,
                    1 => 73 * 365 * 86_400_000,
                    2 => -90_000,
                    _ => 0,
                };
            }
            Action::Rogue(i) => {
                let device = &mut self.devices[d(i)];
                device.rogue = !device.rogue;
            }
            Action::Backup => {
                self.record(|| Event::Backup);
                self.backup = Some(self.server.clone());
                self.journal = self.server.transitions.clone();
            }
            Action::Restore => {
                if let Some(backup) = &self.backup {
                    if let Some(tape) = &mut self.tape {
                        tape.push(Event::Restore);
                    }
                    let id = self.server.restore_id + 1;
                    self.server = Server::restored(backup, &self.journal, id);
                    self.forget_undone_removals();
                }
            }
            Action::SaveLocal(i) => {
                let device = &mut self.devices[d(i)];
                device.saved = None;
                device.saved = Some(Box::new(device.clone()));
            }
            Action::LoadLocal(i) => self.load_local(d(i)),
        }
        Ok(())
    }

    fn load_local(&mut self, i: usize) {
        // An administrator going back to before its own removals is a decision for people, not
        // something the protocol resolves by itself.
        if self.scenario.removal && i < self.scenario.admins {
            return;
        }
        let Some(saved) = self.devices[i].saved.clone() else {
            return;
        };
        let mut device = (*saved).clone();
        device.saved = Some(saved);
        device.crash();
        let id = if self.bug == Some(Bug::ReuseReplicaId) {
            device.client.replica.id()
        } else {
            ReplicaId(self.ids.id())
        };
        device.client.restored_locally(id);
        self.devices[i] = device;
    }

    fn edit(
        &mut self,
        i: usize,
        apply: impl FnOnce(&mut Replica, OpId, TimeSource) -> bool,
    ) -> Result<(), Violation> {
        let op = OpId(self.ids.id());
        let device = &mut self.devices[i];
        let time = device.time(self.now);
        // The apps' client always does this. Not doing it must not make a difference.
        if self.ids.0.is_multiple_of(2) {
            device.join_drafts();
        }
        if !apply(&mut device.client.replica, op, time) {
            return Ok(());
        }
        let change = device
            .client
            .replica
            .outbox()
            .last()
            .expect("the edit is in the outbox")
            .change
            .clone();
        let author = device.client.replica.id();
        if !change.state.is_live() {
            let counter = change.state.vector.get(author);
            if !self.deletions.insert((change.key.clone(), author, counter)) {
                return Err(Violation::DeletionCounterReused);
            }
        }
        device.authored.insert(
            op,
            Authored {
                device: i,
                author,
                change,
                after_removal: self.removed.get(&i).copied(),
            },
        );
        Ok(())
    }

    /// A removal stands while the service or an administrator knows of it. A restore can undo one
    /// that only members have heard of, some of them from a reply that was still on its way. The
    /// administrator was never told that it was complete, still has the decision, and makes it
    /// again. Edits written in between count as made before it.
    fn forget_undone_removals(&mut self) {
        let (server, devices) = (&self.server, &self.devices);
        self.removed.retain(|gone, _| {
            let known = |roster: &Roster| !roster.members.contains(gone);
            server.transitions.values().any(|n| known(&n.roster))
                || devices
                    .iter()
                    .enumerate()
                    .any(|(i, d)| d.roster.admins.contains(&i) && known(&d.roster))
        });
    }

    /// Moves one device's exchange forward by one stage.
    fn go(&mut self, i: usize) -> Result<(), Violation> {
        match self.devices[i].flight.take() {
            None => {
                if let Some(message) = self.next_message(i) {
                    self.note_sent(i, &message)?;
                    self.devices[i].flight = Some(Flight::Sent(message));
                }
                Ok(())
            }
            Some(Flight::Sent(message)) => {
                let (response, note) = self.arrive(i, &message)?;
                self.devices[i].flight = Some(Flight::Answered(message, response, note));
                Ok(())
            }
            Some(Flight::Answered(message, response, note)) => {
                self.deliver(i, message, response, note)
            }
        }
    }

    fn compaction(&mut self, i: usize) -> Option<Request> {
        let ids = &mut self.ids;
        let client = &self.devices[i].client;
        let mut request = client.compaction(PER_PAGE, &mut || ids.id())?;
        if self.bug == Some(Bug::PendingInSnapshot)
            && let Request::Publish { pages, .. } = &mut request
        {
            *pages = paginate(&self.devices[i].everything(), PER_PAGE);
        }
        Some(request)
    }

    fn next_message(&mut self, i: usize) -> Option<Message> {
        let device = &self.devices[i];
        if device.client.status() == Status::Disconnected {
            return None;
        }
        if device.roster.admins.contains(&i)
            && let Some(message) = self.next_admin_message(i)
        {
            return Some(message);
        }
        let device = &self.devices[i];
        if device.client.compaction_required()
            && device.caught_up
            && let Some(request) = self.compaction(i)
        {
            return Some(Message::Sync(request));
        }
        let ids = &mut self.ids;
        let device = &mut self.devices[i];
        let time = device.time(self.now);
        device
            .client
            .next_request(time, &mut || ids.id())
            .map(Message::Sync)
    }

    fn next_admin_message(&mut self, i: usize) -> Option<Message> {
        let device = &mut self.devices[i];
        let vault = device.client.vault();
        device.plan.take_if(|(plan, _)| plan.source != vault);
        device.decision.take_if(|d| d.source != vault);
        device
            .wants_removed
            .retain(|t| device.roster.members.contains(t));
        if device.client.is_read_only() {
            return Some(Message::Confirm(vault));
        }
        if device.plan.is_none() {
            if device.decision.is_none()
                && (device.vault_unknown || !device.wants_removed.is_empty())
            {
                let remove = std::mem::take(&mut device.wants_removed);
                device.decision = Some(Decision {
                    source: vault,
                    successor: VaultId(self.ids.id()),
                    // A repair replaces the generation for exactly the devices it had.
                    remove: if device.vault_unknown {
                        device.wants_removed = remove;
                        BTreeSet::new()
                    } else {
                        remove
                    },
                });
            }
            let decision = device.decision.as_ref()?;
            let head = if device.vault_unknown {
                Cursor([0; 16])
            } else if device.caught_up {
                device.client.cursor()?
            } else {
                return None;
            };
            let mut roster = device.roster.clone();
            roster.members.retain(|m| !decision.remove.contains(m));
            roster.admins.retain(|m| !decision.remove.contains(m));
            let plan = Plan {
                op_id: OpId(self.ids.id()),
                source: vault,
                head,
                successor: if self.bug == Some(Bug::NewSuccessorPerAttempt) {
                    VaultId(self.ids.id())
                } else {
                    decision.successor
                },
                snapshot: SnapshotId(self.ids.id()),
                view: device.client.replica.confirmed().clone(),
                roster,
            };
            device.plan = Some((plan, device.vault_unknown));
        }
        let (plan, repair) = device.plan.clone()?;
        Some(if repair {
            Message::Repair {
                plan,
                chain: device.chain.clone(),
            }
        } else {
            Message::Replace(plan)
        })
    }

    /// Records final stamps, and plays the part of a client that trusts an unsent request.
    fn note_sent(&mut self, i: usize, message: &Message) -> Result<(), Violation> {
        let Message::Sync(request @ Request::Append { after, batch, .. }) = message else {
            return Ok(());
        };
        let device = &mut self.devices[i];
        for pending in device.client.replica.outbox() {
            let Some(authored) = device.authored.get_mut(&pending.op_id) else {
                continue;
            };
            authored.change = pending.change.clone();
            let versions = self.sent.entry(pending.op_id).or_default();
            if pending.phase != Phase::Draft && !versions.contains(authored) {
                versions.push(authored.clone());
            }
        }
        for change in &batch.changes {
            for (name, write) in change.state.fields().into_iter().flatten() {
                let bytes = write.op.encoded().expect("checked when edited");
                let known = self
                    .stamps
                    .entry((change.key.clone(), name.clone(), write.stamp))
                    .or_insert_with(|| bytes.clone());
                if *known != bytes {
                    return Err(Violation::StampReused);
                }
            }
        }
        if self.bug == Some(Bug::AcceptOnSend) {
            let forged = Response {
                restore_id: self.server.restore_id,
                reply: Reply::Changes {
                    changes: kybisis_core::sync::Changes {
                        entries: Vec::new(),
                        through: *after,
                        head: *after,
                        snapshot: SnapshotId([0; 16]),
                        read_only: false,
                    },
                    receipt: Some(batch.op_id),
                },
            };
            let ids = &mut self.ids;
            let time = device.time(self.now);
            device
                .client
                .handle(request, forged, time, &mut || ids.id());
        }
        Ok(())
    }

    fn arrive(
        &mut self,
        i: usize,
        message: &Message,
    ) -> Result<(Response, Option<Note>), Violation> {
        self.reclaim();
        let tag = self.ids.tag();
        let response = self.server.handle(i, message, self.now, tag)?;
        let now = self.now;
        self.record(|| Event::Handled {
            device: i,
            now,
            tag,
            message: message.clone(),
            response: response.clone(),
        });
        if self.scenario.journal_current {
            self.journal
                .extend(self.server.transitions.iter().map(|(k, v)| (*k, v.clone())));
        }
        let writable = self.server.vaults.values().filter(|v| v.is_writable());
        if writable.count() > 1 {
            return Err(Violation::TwoWritableVaults);
        }
        let source = match message {
            Message::Sync(
                Request::Read { vault, .. }
                | Request::Append { vault, .. }
                | Request::Pin { vault, .. }
                | Request::Page { vault, .. }
                | Request::Publish { vault, .. },
            )
            | Message::Confirm(vault) => vault,
            Message::Replace(plan) | Message::Repair { plan, .. } => &plan.source,
        };
        let note = self.server.transitions.get(source).cloned();
        Ok((response, note))
    }

    fn deliver(
        &mut self,
        i: usize,
        message: Message,
        mut response: Response,
        note: Option<Note>,
    ) -> Result<(), Violation> {
        if self.bug == Some(Bug::IgnoreRestoreId) {
            response.restore_id = 1;
        }
        let ids = &mut self.ids;
        let device = &mut self.devices[i];
        if !device.rogue {
            // The response carries the service's time over a verified connection.
            device.offset_ms = Some(-device.skew_ms);
        }
        let time = device.time(self.now);
        if self.bug == Some(Bug::ClampFutureStamps) {
            clamp(&mut response.reply, time.horizon().unwrap_or(0));
        }

        device.vault_unknown = response.reply == Reply::Unknown;
        device.caught_up = match &response.reply {
            Reply::Changes { changes, .. } => changes.through == changes.head,
            Reply::CompactionRequired | Reply::Conflict => false,
            _ => device.caught_up,
        };
        let follows = matches!(response.reply, Reply::Closed(Closure::Successor(_)));
        if follows && let Some(note) = &note {
            device.caught_up = false;
            device.chain.push((device.client.vault(), note.clone()));
            let before = std::mem::replace(&mut device.roster, note.roster.clone());
            // A lost reply is answered this way too, so this also is how a removal completes.
            for gone in before.members.difference(&device.roster.members) {
                self.removals += 1;
                self.removed.entry(*gone).or_insert(self.removals);
            }
        }

        match message {
            Message::Sync(request) => {
                device
                    .client
                    .handle(&request, response, time, &mut || ids.id());
            }
            Message::Replace(plan) | Message::Repair { plan, .. } => {
                if let Reply::Manifest { through, .. } = response.reply {
                    let note = Note {
                        op_id: plan.op_id,
                        successor: plan.successor,
                        roster: plan.roster.clone(),
                    };
                    let before = std::mem::replace(&mut device.roster, plan.roster);
                    for gone in before.members.difference(&device.roster.members) {
                        self.removals += 1;
                        self.removed.entry(*gone).or_insert(self.removals);
                    }
                    device.chain.push((plan.source, note));
                    device.plan = None;
                    device.caught_up = false;
                    device.client.adopt(
                        plan.successor,
                        plan.view,
                        through,
                        plan.snapshot,
                        time,
                        &mut || ids.id(),
                    );
                } else {
                    if response.reply != Reply::ReadOnly {
                        device.plan = None;
                    }
                    let request = Request::Read {
                        vault: plan.source,
                        after: None,
                    };
                    device
                        .client
                        .handle(&request, response, time, &mut || ids.id());
                }
            }
            Message::Confirm(vault) => {
                // Its reply describes the head, which this device may not have reached.
                device.caught_up = false;
                let request = Request::Read { vault, after: None };
                if let Reply::Changes { .. } = response.reply {
                    device.client.follow(vault);
                } else {
                    device
                        .client
                        .handle(&request, response, time, &mut || ids.id());
                }
            }
        }
        self.forget_undone_removals();
        self.check_local_edits(i)
    }

    fn check_local_edits(&self, i: usize) -> Result<(), Violation> {
        let device = &self.devices[i];
        let here = device.everything();
        for authored in device.authored.values() {
            if !here.contains(&authored.change) {
                return Err(Violation::LocalEditLost { device: i });
            }
        }
        Ok(())
    }

    /// Ends the faults, lets every device finish, and checks the result.
    pub fn finish(mut self) -> Result<(), Violation> {
        self.late.clear();
        for device in &mut self.devices {
            device.crash();
            device.skew_ms = 0;
            device.rogue = false;
        }
        // Past every stamp a rogue device can have issued.
        self.now += 3 * HOUR_MS;
        self.reclaim();
        // Only what came from the service: unsent drafts may still be stamped, and are checked as
        // each device's own edits.
        let seen: Vec<View> = self
            .devices
            .iter()
            .map(|d| d.client.replica.confirmed().clone())
            .collect();

        let mut settled = false;
        for _ in 0..SETTLE_ROUNDS {
            for i in 0..self.devices.len() {
                self.go(i)?;
                while self.devices[i].flight.is_some() {
                    self.go(i)?;
                }
            }
            // One quiet round is not proof: a later device may have written in it.
            let quiet = self.devices.iter().all(Device::is_settled)
                && self.devices.iter().all(|d| {
                    d.client.status() == Status::Disconnected
                        || self
                            .server
                            .vaults
                            .get(&d.client.vault())
                            .is_none_or(|v| Some(v.head()) == d.client.cursor())
                });
            if quiet {
                settled = true;
                break;
            }
        }
        if !settled {
            return Err(Violation::NeverSettles);
        }
        self.judge(&seen)
    }

    fn judge(&self, seen: &[View]) -> Result<(), Violation> {
        let mut open = self.server.vaults.iter().filter(|(_, v)| v.is_open());
        let (Some((current, vault)), None) = (open.next(), open.next()) else {
            return Err(Violation::NoSingleAuthority);
        };
        let result = check::evaluate(&vault.content(None));

        for (i, device) in self.devices.iter().enumerate() {
            if device.client.status() == Status::Disconnected {
                if !self.removed.contains_key(&i) {
                    return Err(Violation::LeftBehind { device: i });
                }
                continue;
            }
            if self.removed.contains_key(&i) {
                return Err(Violation::StillConnected { device: i });
            }
            if device.client.vault() != *current {
                return Err(Violation::LeftBehind { device: i });
            }
            if device.client.replica.view() != result {
                return Err(Violation::Diverged { device: i });
            }
            let saw: Vec<Change> = seen[i].changes().collect();
            let kept: Vec<Change> = device.authored.values().map(|a| a.change.clone()).collect();
            if !check::includes(&result, &saw) || !check::includes(&result, &kept) {
                return Err(Violation::Missing { device: i });
            }
        }

        let ideal = check::evaluate(self.sent.values().flatten().map(|a| &a.change));
        if !check::includes(&ideal, &check::as_changes(&result)) {
            return Err(Violation::Fabricated);
        }
        let s = self.scenario;
        if !s.removal && !s.restore && !s.clones && ideal != result {
            return Err(Violation::Incomplete);
        }
        self.check_removed_devices(&result)
    }

    fn check_removed_devices(&self, result: &Records) -> Result<(), Violation> {
        for authored in self.sent.values().flatten() {
            // Only if that removal still stands.
            if authored.after_removal.is_none()
                || authored.after_removal != self.removed.get(&authored.device).copied()
            {
                continue;
            }
            let Some(state) = result.get(&authored.change.key) else {
                continue;
            };
            if contains_part_of(state, &authored.change.state, authored.author) {
                return Err(Violation::RevokedEditAccepted {
                    device: authored.device,
                });
            }
        }
        Ok(())
    }
}

/// Whether `state` holds a field written by `edit`, or the deletion `edit` made.
fn contains_part_of(state: &RecordState, edit: &RecordState, author: ReplicaId) -> bool {
    match edit.fields() {
        Some(fields) => state.fields().is_some_and(|current| {
            fields
                .iter()
                .any(|(name, w)| current.get(name).is_some_and(|c| c.stamp == w.stamp))
        }),
        None => state.vector.get(author) >= edit.vector.get(author),
    }
}

fn clamp(reply: &mut Reply, horizon: u64) {
    let changes: Vec<&mut Change> = match reply {
        Reply::Changes { changes, .. } => changes
            .entries
            .iter_mut()
            .flat_map(|e| e.batch.changes.iter_mut())
            .collect(),
        Reply::Page { changes } => changes.iter_mut().collect(),
        _ => return,
    };
    for change in changes {
        if let kybisis_core::record::Body::Live(fields) = &mut change.state.body {
            for write in fields.values_mut() {
                write.stamp.ms = write.stamp.ms.min(horizon);
            }
        }
    }
}
