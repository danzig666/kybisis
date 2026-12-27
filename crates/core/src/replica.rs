//! One device's durable view of a vault.
//!
//! The state is split by where it came from, because each part answers a different question:
//!
//! * `confirmed`: exactly what the service holds through the read cursor. Compaction publishes
//!   this and nothing else.
//! * `held`: confirmed writes whose stamps are too far in the future. They are kept as received,
//!   shown once time catches up, and carried in snapshots.
//! * `outbox`: local edits not yet known to be contained in `confirmed`.
//!
//! The application sees `confirmed` with the outbox merged on top.

use std::collections::{BTreeMap, BTreeSet};

use crate::cbor::{self, Error, Value};
use crate::hlc::{EARLIEST_PLAUSIBLE_MS, Hlc, Stamp, TimeSource};
use crate::ids::{OpId, ReplicaId};
use crate::record::{Body, DeletionVector, FieldOp, FieldWrite, Fields, RecordState};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RecordKey {
    pub collection: String,
    pub id: String,
}

impl RecordKey {
    pub fn new(collection: impl Into<String>, id: impl Into<String>) -> RecordKey {
        RecordKey {
            collection: collection.into(),
            id: id.into(),
        }
    }
}

/// Largest encoded change an application may submit. Batches and pages have room for several.
pub const MAX_CHANGE_BYTES: usize = 64 * 1024;

/// One change as it travels: a record and the state to merge into it.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub key: RecordKey,
    pub state: RecordState,
}

impl Change {
    pub fn to_value(&self) -> Result<Value, Error> {
        Ok(Value::Array(vec![
            Value::text(&self.key.collection),
            Value::text(&self.key.id),
            self.state.to_value()?,
        ]))
    }

    pub fn from_value(value: &Value) -> Result<Change, Error> {
        let [collection, id, state] = value.as_array()? else {
            return Err(Error::Shape("a change has three parts"));
        };
        Ok(Change {
            key: RecordKey::new(collection.as_text()?, id.as_text()?),
            state: RecordState::from_value(state)?,
        })
    }

    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        cbor::encode(&self.to_value()?)
    }

    pub fn decode(bytes: &[u8]) -> Result<Change, Error> {
        Change::from_value(&cbor::decode(bytes)?)
    }

    /// Bytes this change takes on the wire. Zero if it cannot be encoded, which `Replica` rules
    /// out before a change gets in.
    pub fn size(&self) -> usize {
        self.encode().map_or(0, |bytes| bytes.len())
    }

    /// What counts towards [`MAX_CHANGE_BYTES`]: the size without the deletion vector, and with stamps as
    /// long as they can get. So the same fields always weigh the same, and what was accepted once can be
    /// written again: after a deletion, or with another stamp.
    pub fn weight(&self) -> usize {
        let stamp = Stamp {
            ms: cbor::MAX_SAFE_INT as u64,
            counter: u32::MAX,
            replica: ReplicaId([0; 16]),
        };
        let mut fields = self.state.fields().cloned().unwrap_or_default();
        fields.values_mut().for_each(|write| write.stamp = stamp);
        let state = RecordState::live(DeletionVector::default(), fields);
        let key = self.key.clone();
        Change { key, state }.size()
    }

    /// Divides a record that has grown past a [weight](Change::weight) of `max` over several changes with
    /// the same deletion vector. Merging them gives the record back. Every part has at least one field.
    pub fn split(self, max: usize) -> Vec<Change> {
        if self.weight() <= max {
            return vec![self];
        }
        let Change { key, state } = self;
        let Body::Live(fields) = state.body else {
            return vec![Change { key, state }];
        };
        let part = |fields: Fields| Change {
            key: key.clone(),
            state: RecordState::live(state.vector.clone(), fields),
        };
        let empty = part(Fields::new()).weight();
        // How much longer the head of a map gets with the number of its entries.
        let head = |count: usize| match count {
            0..24 => 0,
            24..256 => 1,
            256..65_536 => 2,
            _ => 4,
        };
        let (mut parts, mut open, mut used) = (Vec::new(), Fields::new(), empty);
        for (name, write) in fields {
            let one = Fields::from([(name, write)]);
            let size = part(one.clone()).weight() - empty;
            if !open.is_empty() && used + size + head(open.len() + 1) > max {
                parts.push(part(std::mem::take(&mut open)));
                used = empty;
            }
            open.extend(one);
            used += size;
        }
        parts.push(part(open));
        parts
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Saved here. Fields may still have no final stamp, and nothing has left the device.
    Draft,
    /// Possibly sent. The stamps and the operation ID are fixed.
    Sent,
    /// The service returned a receipt, but `confirmed` has not reached the entry yet.
    Accepted,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pending {
    pub op_id: OpId,
    pub change: Change,
    pub phase: Phase,
}

impl Pending {
    /// Whether this leaves nothing of the record but the marker.
    fn is_deletion(&self) -> bool {
        matches!(self.change.state.body, Body::Deleted)
    }
}

/// A fault in the caller's request. Nothing was changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditError {
    /// `patch`, `clear` or `delete` on a record that is deleted or was never here.
    NotLive,
    /// `recreate` on a record that is not deleted.
    NotDeleted,
    /// A value cannot be encoded.
    Unencodable(Error),
    /// The edit exceeds [`MAX_CHANGE_BYTES`].
    TooLarge { bytes: usize },
}

/// Everything the service holds through some cursor, in the form a snapshot carries.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct View {
    pub records: BTreeMap<RecordKey, RecordState>,
    /// Writes the publisher had not accepted yet. Merging them into `records` would lose the
    /// value they are waiting to replace.
    pub held: Vec<Change>,
}

impl View {
    /// Merges a received change, holding back fields stamped after `horizon`.
    ///
    /// Deletion vectors carry no time and always apply. A state whose every field is held back
    /// contributes only its vector, so a record is not shown empty. Returns the stamps accepted.
    pub fn apply(&mut self, change: &Change, horizon: u64) -> Option<Stamp> {
        let (state, late) = split(&change.state, horizon);
        if let Some(late) = late {
            self.hold(Change {
                key: change.key.clone(),
                state: late,
            });
        }
        let newest = newest(&state);
        self.merge(&change.key, &state);
        newest
    }

    /// Merges without any time check.
    pub fn merge(&mut self, key: &RecordKey, state: &RecordState) {
        if state.is_vacuous() {
            return;
        }
        match self.records.get_mut(key) {
            Some(mine) => mine.merge(state),
            None => {
                self.records.insert(key.clone(), state.clone());
            }
        }
    }

    fn hold(&mut self, change: Change) {
        if !self.held.contains(&change) {
            self.held.push(change);
        }
    }

    /// Applies held writes that `horizon` has reached and drops those a deletion defeated.
    /// Returns the newest stamp released.
    pub fn release(&mut self, horizon: u64) -> Option<Stamp> {
        if self.held.is_empty() {
            return None;
        }
        let mut released = None;
        for change in std::mem::take(&mut self.held) {
            released = released.max(self.apply(&change, horizon));
        }
        let records = &self.records;
        // `apply` has already raised the record to at least the held vector.
        self.held.retain(|c| {
            records
                .get(&c.key)
                .is_none_or(|r| r.vector == c.state.vector)
        });
        released
    }

    /// Whether everything in `change` is already here, accepted or held.
    pub fn contains(&self, change: &Change) -> bool {
        let empty = RecordState::deleted(DeletionVector::default());
        let record = self.records.get(&change.key).unwrap_or(&empty);
        if record.subsumes(&change.state) {
            return true;
        }
        let mut all = record.clone();
        for held in self.held.iter().filter(|h| h.key == change.key) {
            all.merge(&held.state);
        }
        all.subsumes(&change.state)
    }

    /// Every change needed to rebuild this view, in a stable order.
    pub fn changes(&self) -> impl Iterator<Item = Change> + '_ {
        self.records
            .iter()
            .map(|(key, state)| Change {
                key: key.clone(),
                state: state.clone(),
            })
            .chain(self.held.iter().cloned())
    }
}

fn newest(state: &RecordState) -> Option<Stamp> {
    state.fields()?.values().map(|w| w.stamp).max()
}

/// Separates a state into what is acceptable now and what must wait.
fn split(state: &RecordState, horizon: u64) -> (RecordState, Option<RecordState>) {
    let Body::Live(fields) = &state.body else {
        return (state.clone(), None);
    };
    if fields.values().all(|w| w.stamp.ms <= horizon) {
        return (state.clone(), None);
    }
    let (now, late): (Fields, Fields) = fields
        .iter()
        .map(|(k, w)| (k.clone(), w.clone()))
        .partition(|(_, w)| w.stamp.ms <= horizon);
    let vector = state.vector.clone();
    let accepted = if now.is_empty() {
        RecordState::deleted(vector.clone())
    } else {
        RecordState::live(vector.clone(), now)
    };
    (accepted, Some(RecordState::live(vector, late)))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Replica {
    id: ReplicaId,
    confirmed: View,
    outbox: Vec<Pending>,
    /// High-water mark over stamps that are fixed: observed, or possibly sent.
    settled: Hlc,
    /// High-water mark including drafts. Falls back to `settled` when drafts are re-stamped.
    clock: Hlc,
}

impl Replica {
    pub fn new(id: ReplicaId) -> Replica {
        Replica {
            id,
            confirmed: View::default(),
            outbox: Vec::new(),
            settled: Hlc::default(),
            clock: Hlc::default(),
        }
    }

    /// The parts that have to be stored, besides `confirmed` and `outbox`.
    pub fn clocks(&self) -> (Hlc, Hlc) {
        (self.settled, self.clock)
    }

    pub fn from_stored(
        id: ReplicaId,
        (settled, clock): (Hlc, Hlc),
        confirmed: View,
        outbox: Vec<Pending>,
    ) -> Replica {
        Replica {
            id,
            confirmed,
            outbox,
            settled,
            clock,
        }
    }

    pub fn id(&self) -> ReplicaId {
        self.id
    }

    pub fn confirmed(&self) -> &View {
        &self.confirmed
    }

    pub fn outbox(&self) -> &[Pending] {
        &self.outbox
    }

    /// Continues as a new author after this state was restored from a backup or copied to another
    /// device. Operations already issued keep their identity.
    pub fn adopt_fresh_identity(&mut self, id: ReplicaId) {
        self.id = id;
    }

    /// Keeps what the application sees, and forgets the history it comes from. Goes on as a new author.
    ///
    /// Call this before the content becomes part of another vault. Deletions only mean something in
    /// the history they were made in. Elsewhere they would delete or replace records that have the
    /// same ID by chance.
    pub fn leave_history(&mut self, id: ReplicaId) {
        let mut seen = self.view();
        seen.retain(|_, state| matches!(state.body, Body::Live(_)));
        // The parts of what is seen. An earlier deletion has beaten all others.
        let keeps = |key: &RecordKey, state: &mut RecordState| {
            let counts = matches!(state.body, Body::Live(_))
                && seen.get(key).is_some_and(|s| s.vector == state.vector);
            state.vector = DeletionVector::default();
            counts
        };
        self.confirmed.records.retain(keeps);
        let held = &mut self.confirmed.held;
        held.retain_mut(|c| keeps(&c.key, &mut c.state));
        self.outbox
            .retain_mut(|p| keeps(&p.change.key, &mut p.change.state));
        self.id = id;
    }

    /// The record as the application sees it, or `None` if nothing is known about it.
    pub fn get(&self, key: &RecordKey) -> Option<RecordState> {
        let mut state = self.confirmed.records.get(key).cloned();
        for pending in self.outbox.iter().filter(|p| p.change.key == *key) {
            match &mut state {
                Some(state) => state.merge(&pending.change.state),
                None => state = Some(pending.change.state.clone()),
            }
        }
        state
    }

    /// Every record as the application sees it, deletion markers included.
    pub fn view(&self) -> BTreeMap<RecordKey, RecordState> {
        let mut view = View {
            records: self.confirmed.records.clone(),
            held: Vec::new(),
        };
        for pending in &self.outbox {
            view.merge(&pending.change.key, &pending.change.state);
        }
        view.records
    }

    /// Creates a record, updates the named fields of a live one, or brings back a deleted one.
    ///
    /// Fields that are not named are left alone, including fields this version of the application
    /// does not know about.
    pub fn put(
        &mut self,
        key: RecordKey,
        fields: BTreeMap<String, Value>,
        op_id: OpId,
        time: TimeSource,
    ) -> Result<(), EditError> {
        let vector = self.get(&key).map(|s| s.vector).unwrap_or_default();
        self.write(key, vector, set_all(fields), op_id, time)
    }

    /// Updates the named fields of a live record.
    pub fn patch(
        &mut self,
        key: RecordKey,
        fields: BTreeMap<String, Value>,
        op_id: OpId,
        time: TimeSource,
    ) -> Result<(), EditError> {
        let vector = self.live_vector(&key)?;
        self.write(key, vector, set_all(fields), op_id, time)
    }

    pub fn clear_field(
        &mut self,
        key: RecordKey,
        field: impl Into<String>,
        op_id: OpId,
        time: TimeSource,
    ) -> Result<(), EditError> {
        let vector = self.live_vector(&key)?;
        let ops = BTreeMap::from([(field.into(), FieldOp::Clear)]);
        self.write(key, vector, ops, op_id, time)
    }

    /// Brings back a record that is known to be deleted, for Undo.
    pub fn recreate(
        &mut self,
        key: RecordKey,
        fields: BTreeMap<String, Value>,
        op_id: OpId,
        time: TimeSource,
    ) -> Result<(), EditError> {
        match self.get(&key) {
            Some(state) if !state.is_live() => {
                self.write(key, state.vector, set_all(fields), op_id, time)
            }
            _ => Err(EditError::NotDeleted),
        }
    }

    /// Deletes a live record. Needs no clock: deletion order never depends on time.
    pub fn delete(&mut self, key: RecordKey, op_id: OpId) -> Result<(), EditError> {
        let vector = self.live_vector(&key)?.deleted_by(self.id);
        self.outbox.push(Pending {
            op_id,
            change: Change {
                key,
                state: RecordState::deleted(vector),
            },
            phase: Phase::Draft,
        });
        Ok(())
    }

    /// Takes back an edit that could not be saved. It must not have been sent.
    pub fn withdraw(&mut self, op_id: OpId) {
        self.outbox
            .retain(|p| p.op_id != op_id || p.phase != Phase::Draft);
    }

    fn live_vector(&self, key: &RecordKey) -> Result<DeletionVector, EditError> {
        self.get(key)
            .filter(RecordState::is_live)
            .map(|s| s.vector)
            .ok_or(EditError::NotLive)
    }

    fn write(
        &mut self,
        key: RecordKey,
        vector: DeletionVector,
        ops: BTreeMap<String, FieldOp>,
        op_id: OpId,
        time: TimeSource,
    ) -> Result<(), EditError> {
        for op in ops.values() {
            op.check().map_err(EditError::Unencodable)?;
        }
        // With an unusable clock the stamp only orders local drafts; `settle_drafts` replaces it.
        let now = time.adjusted().unwrap_or(0);
        let mut clock = self.clock;
        let stamp = clock.tick(now, self.id);
        let fields = ops
            .into_iter()
            .map(|(name, op)| (name, FieldWrite { stamp, op }))
            .collect();
        let change = Change {
            key,
            state: RecordState::live(vector, fields),
        };
        let bytes = change.weight();
        if bytes > MAX_CHANGE_BYTES {
            return Err(EditError::TooLarge { bytes });
        }
        self.clock = clock;
        self.outbox.push(Pending {
            op_id,
            change,
            phase: Phase::Draft,
        });
        Ok(())
    }

    /// Joins the drafts of each record into its first one, so that a device that stays offline or is
    /// not connected yet does not collect an entry for every edit. Drafts from before the clock was
    /// usable stay apart from later ones, because only they get new stamps.
    pub fn join_drafts(&mut self) {
        let plausible = |s: &RecordState| newest(s).map(|s| s.ms >= EARLIEST_PLAUSIBLE_MS);
        let mut last: BTreeMap<RecordKey, usize> = BTreeMap::new();
        let mut kept: Vec<Pending> = Vec::with_capacity(self.outbox.len());
        for pending in std::mem::take(&mut self.outbox) {
            if pending.phase != Phase::Draft {
                kept.push(pending);
                continue;
            }
            let key = &pending.change.key;
            if let Some(first) = last.get(key).map(|&n| &mut kept[n]) {
                let (a, b) = (&first.change.state, &pending.change.state);
                let apart = matches!((plausible(a), plausible(b)), (Some(x), Some(y)) if x != y);
                let mut joined = first.change.clone();
                joined.state.merge(b);
                if !apart && joined.weight() <= MAX_CHANGE_BYTES {
                    first.change = joined;
                    continue;
                }
            }
            last.insert(key.clone(), kept.len());
            kept.push(pending);
        }
        self.outbox = kept;
    }

    /// Gives every draft its final stamp. Call before sending.
    ///
    /// A draft keeps its stamp if it is believable: within `horizon` and not from before the
    /// earliest plausible time. In particular, an offline edit stays older than remote edits made
    /// after it, even when those were read first. An unbelievable draft is stamped now, and later
    /// drafts move with it as far as needed to keep the order the edits were made in. A draft that
    /// others were joined to has several stamps, and each counts by itself. What a later draft here has
    /// replaced goes away first: it can win nowhere, and so its stamp must not move others. That makes
    /// it irrelevant which drafts were joined.
    ///
    /// Returns false, changing nothing, until the time has been checked against the service.
    pub fn settle_drafts(&mut self, time: TimeSource) -> bool {
        let (Some(_), Some(now), Some(horizon)) = (time.offset_ms, time.adjusted(), time.horizon())
        else {
            return false;
        };
        self.drop_replaced();
        let mut writes = Vec::new();
        for pending in &mut self.outbox {
            if let (Phase::Draft, Body::Live(fields)) =
                (pending.phase, &mut pending.change.state.body)
            {
                writes.extend(fields.values_mut());
            }
        }
        // In the order the edits were made in.
        let stamps: BTreeSet<Stamp> = writes.iter().map(|w| w.stamp).collect();
        let mut clock = self.settled;
        let mut restamped = Hlc::default();
        let mut moved = BTreeMap::new();
        for old in stamps {
            if (EARLIEST_PLAUSIBLE_MS..=horizon).contains(&old.ms)
                && (old.ms, old.counter) > (restamped.ms, restamped.counter)
            {
                clock.observe(old);
                continue;
            }
            moved.insert(old, clock.tick(now, self.id));
            restamped = clock;
        }
        for write in writes {
            if let Some(stamp) = moved.get(&write.stamp) {
                write.stamp = *stamp;
            }
        }
        self.clock = clock;
        true
    }

    /// Removes writes from drafts that do not survive the later drafts of the same record. All of them
    /// together stay the same.
    fn drop_replaced(&mut self) {
        let drafts = || self.outbox.iter().filter(|p| p.phase == Phase::Draft);
        let mut count: BTreeMap<&RecordKey, usize> = BTreeMap::new();
        for pending in drafts() {
            *count.entry(&pending.change.key).or_default() += 1;
        }
        let mut whole: BTreeMap<RecordKey, RecordState> = BTreeMap::new();
        for Pending { change, .. } in drafts().filter(|p| count[&p.change.key] > 1) {
            match whole.get_mut(&change.key) {
                Some(state) => state.merge(&change.state),
                None => _ = whole.insert(change.key.clone(), change.state.clone()),
            }
        }
        for pending in &mut self.outbox {
            let change = &mut pending.change;
            let Some(whole) = whole.get(&change.key) else {
                continue;
            };
            if let (Phase::Draft, Body::Live(fields)) = (pending.phase, &mut change.state.body) {
                let is_current = change.state.vector == whole.vector;
                let last = whole.fields();
                fields.retain(|name, write| {
                    is_current && last.and_then(|f| f.get(name)) == Some(&*write)
                });
            }
        }
    }

    /// The drafts and possibly-lost sends to submit next. They become immutable: persist that
    /// before the request leaves the device.
    ///
    /// With `only_deletions` everything else stays where it is. The order does not matter: an edit
    /// from before a deletion has no effect after it.
    pub fn take_batch(
        &mut self,
        max: usize,
        max_bytes: usize,
        only_deletions: bool,
    ) -> Vec<Pending> {
        let mut batch = Vec::new();
        let mut used = 0;
        for pending in &mut self.outbox {
            if batch.len() == max {
                break;
            }
            if pending.phase == Phase::Accepted || (only_deletions && !pending.is_deletion()) {
                continue;
            }
            used += pending.change.size();
            if used > max_bytes && !batch.is_empty() {
                break;
            }
            pending.phase = Phase::Sent;
            // Republished state can carry other authors' stamps, which say nothing about our clock.
            if let Some(stamp) = newest(&pending.change.state).filter(|s| s.replica == self.id) {
                self.settled.observe(stamp);
            }
            batch.push(pending.clone());
        }
        batch
    }

    /// Whether anything still has to be sent.
    pub fn has_unsent(&self) -> bool {
        self.outbox.iter().any(|p| p.phase != Phase::Accepted)
    }

    /// Whether deletions still have to be sent.
    pub fn has_unsent_deletions(&self) -> bool {
        let mut unsent = self.outbox.iter().filter(|p| p.phase != Phase::Accepted);
        unsent.any(Pending::is_deletion)
    }

    /// What is confirmed, without what this device has deleted since.
    pub fn confirmed_after_deletions(&self) -> View {
        let mut view = self.confirmed.clone();
        for pending in self.outbox.iter().filter(|p| p.is_deletion()) {
            view.merge(&pending.change.key, &pending.change.state);
        }
        view
    }

    /// Records a receipt. The edit stays in the outbox until it is read back.
    pub fn accepted(&mut self, op_id: OpId) {
        for pending in self.outbox.iter_mut().filter(|p| p.op_id == op_id) {
            pending.phase = Phase::Accepted;
        }
    }

    /// Merges changes read from the service. Persist together with the cursor they advance to.
    pub fn receive(&mut self, changes: &[Change], horizon: u64) {
        let mut seen = self.confirmed.release(horizon);
        for change in changes {
            seen = seen.max(self.confirmed.apply(change, horizon));
        }
        self.saw(seen);
        self.discharge();
    }

    /// Accepts held writes that time has reached.
    pub fn advance_time(&mut self, horizon: u64) {
        let seen = self.confirmed.release(horizon);
        self.saw(seen);
    }

    /// Replaces the confirmed state with a complete, verified view of the service.
    ///
    /// Anything this device had confirmed that the service no longer holds goes back into the
    /// outbox, as do edits the service had acknowledged. That is the repair for a service
    /// restored from a backup, and costs nothing when there is nothing to repair.
    pub fn replace_confirmed(
        &mut self,
        view: View,
        horizon: u64,
        mut fresh_op_id: impl FnMut() -> OpId,
    ) {
        let mut service = View::default();
        let mut seen = None;
        for change in view.changes() {
            seen = seen.max(service.apply(&change, horizon));
        }
        let previous = std::mem::replace(&mut self.confirmed, service);
        self.saw(seen);
        let mut missing: Vec<Pending> = previous
            .changes()
            .filter(|c| !self.confirmed.contains(c))
            .flat_map(|c| c.split(MAX_CHANGE_BYTES))
            .map(|change| Pending {
                op_id: fresh_op_id(),
                change,
                // Its stamps were issued long ago and stay as they are.
                phase: Phase::Sent,
            })
            .collect();
        // Older than anything still in the outbox.
        missing.append(&mut self.outbox);
        self.outbox = missing;
        for pending in &mut self.outbox {
            if pending.phase == Phase::Accepted {
                pending.phase = Phase::Sent;
            }
        }
        self.discharge();
    }

    fn saw(&mut self, stamp: Option<Stamp>) {
        if let Some(stamp) = stamp {
            self.settled.observe(stamp);
            self.clock.observe(stamp);
        }
    }

    /// An edit leaves the outbox only when the confirmed state contains it. A receipt alone is not
    /// enough: the entry may be past the cursor, and dropping the edit would hide it here.
    fn discharge(&mut self) {
        let confirmed = &self.confirmed;
        self.outbox.retain(|p| !confirmed.contains(&p.change));
    }
}

fn set_all(fields: BTreeMap<String, Value>) -> BTreeMap<String, FieldOp> {
    fields
        .into_iter()
        .map(|(name, value)| (name, FieldOp::Set(value)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::MAX_VALUE_DEPTH;

    #[test]
    fn no_part_is_too_large_whatever_its_number_of_fields() {
        let stamp = Hlc::default().tick(EARLIEST_PLAUSIBLE_MS, ReplicaId([1; 16]));
        for count in [23, 24, 25, 255, 256, 257, 700] {
            let fields: Fields = (0..count)
                .map(|n| {
                    let op = FieldOp::Set(Value::text("x".repeat(100)));
                    (format!("f{n:03}"), FieldWrite { stamp, op })
                })
                .collect();
            let whole = Change {
                key: RecordKey::new("c", "1"),
                state: RecordState::live(DeletionVector::default(), fields),
            };
            let limits = (0..8).map(|less| whole.weight() - less);
            for max in limits.chain([3000, MAX_CHANGE_BYTES]) {
                let parts = whole.clone().split(max);
                assert!(parts.iter().all(|p| p.size() <= p.weight()));
                assert!(parts.iter().all(|p| p.weight() <= max), "{count} {max}");
                if max + 8 > whole.weight() {
                    assert_eq!(parts.len(), 1 + usize::from(max < whole.weight()));
                }
                let mut state = parts[0].state.clone();
                parts.iter().for_each(|p| state.merge(&p.state));
                assert_eq!(state, whole.state);
            }
        }
    }

    /// A value sits deeper in a batch or in storage than alone.
    #[test]
    fn a_value_that_is_nested_too_deep_is_refused() {
        let nested = |levels| (0..levels).fold(Value::Null, |inner, _| Value::Array(vec![inner]));
        let time = TimeSource {
            wall_ms: EARLIEST_PLAUSIBLE_MS,
            offset_ms: Some(0),
        };
        for levels in 0..40 {
            let mut replica = Replica::new(ReplicaId([1; 16]));
            let fields = BTreeMap::from([("f".to_owned(), nested(levels))]);
            let key = RecordKey::new("c", "1");
            match replica.put(key, fields, OpId([2; 16]), time) {
                Ok(()) => {
                    assert!(levels <= MAX_VALUE_DEPTH);
                    let mut value = replica.outbox()[0].change.to_value().unwrap();
                    assert!(Change::from_value(&value).is_ok());
                    for _ in 0..3 {
                        value = Value::Array(vec![value]);
                    }
                    assert!(cbor::encode(&value).is_ok(), "{levels} levels do not fit");
                }
                Err(error) => {
                    assert!(levels > MAX_VALUE_DEPTH);
                    assert_eq!(error, EditError::Unencodable(Error::TooDeep));
                    assert!(replica.outbox().is_empty());
                }
            }
        }
        // Nor is it taken from another device.
        let change = |levels| {
            let stamp = Hlc::default().tick(EARLIEST_PLAUSIBLE_MS, ReplicaId([1; 16]));
            let op = FieldOp::Set(nested(levels));
            let fields = Fields::from([("f".to_owned(), FieldWrite { stamp, op })]);
            let state = RecordState::live(DeletionVector::default(), fields);
            Change::from_value(&Value::Array(vec![
                Value::text("c"),
                Value::text("1"),
                state.to_value().unwrap(),
            ]))
        };
        assert!(change(MAX_VALUE_DEPTH).is_ok());
        assert_eq!(change(MAX_VALUE_DEPTH + 1), Err(Error::TooDeep));
    }
}
