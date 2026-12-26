//! What must hold, judged without calling the merge under test.

use std::collections::BTreeMap;
use std::fmt;

use kybisis_core::ids::ReplicaId;
use kybisis_core::record::{DeletionVector, FieldWrite, RecordState};
use kybisis_core::replica::{Change, RecordKey};

#[derive(Clone, Debug, PartialEq)]
pub enum Violation {
    /// One operation ID arrived with two different contents.
    OperationIdReused,
    /// A published image is not exactly the history through its cursor.
    SnapshotDiffersFromHistory,
    /// Two edits carry the same stamp for the same field.
    StampReused,
    /// Two deletions of one record carry the same replica and counter.
    DeletionCounterReused,
    /// More than one generation accepts writes.
    TwoWritableVaults,
    /// A device no longer has an edit it reported as saved.
    LocalEditLost { device: usize },
    /// After the faults stopped, devices never settled.
    NeverSettles,
    /// No single open vault is left.
    NoSingleAuthority,
    /// A remaining device is not in the current generation.
    LeftBehind { device: usize },
    /// A removed device still has access.
    StillConnected { device: usize },
    /// A device shows something other than the service's content.
    Diverged { device: usize },
    /// Something a remaining device saved or saw is not in the result.
    Missing { device: usize },
    /// The result contains something nobody wrote.
    Fabricated,
    /// Nothing was lost on purpose, yet the result is not the merge of all edits.
    Incomplete,
    /// An edit made after the device's removal was reported complete got in.
    RevokedEditAccepted { device: usize },
}

impl Violation {
    /// The part that has to stay the same while a trace is reduced.
    pub fn kind(&self) -> String {
        let text = format!("{self:?}");
        text.split([' ', '{']).next().unwrap_or("").to_owned()
    }
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

pub type Records = BTreeMap<RecordKey, RecordState>;

/// The merge definition applied to all inputs at once: take the highest deletion counter seen per
/// replica; keep the live inputs that carry exactly those; per field, keep the last write.
pub fn evaluate<'a>(changes: impl IntoIterator<Item = &'a Change>) -> Records {
    let mut by_key: BTreeMap<&RecordKey, Vec<&RecordState>> = BTreeMap::new();
    for change in changes {
        by_key.entry(&change.key).or_default().push(&change.state);
    }
    let mut out = Records::new();
    for (key, states) in by_key {
        let mut top: BTreeMap<ReplicaId, u64> = BTreeMap::new();
        for (replica, counter) in states.iter().flat_map(|s| s.vector.iter()) {
            let highest = top.entry(replica).or_default();
            *highest = counter.max(*highest);
        }
        let mut current = states
            .iter()
            .filter(|s| s.vector.iter().collect::<BTreeMap<_, _>>() == top)
            .filter_map(|s| s.fields())
            .peekable();
        let mut vector = DeletionVector::default();
        for (replica, counter) in &top {
            vector.set(*replica, *counter);
        }
        if current.peek().is_none() {
            if !top.is_empty() {
                out.insert(key.clone(), RecordState::deleted(vector));
            }
            continue;
        }
        let mut fields: BTreeMap<String, FieldWrite> = BTreeMap::new();
        for (name, write) in current.flatten() {
            let rank = |w: &FieldWrite| (w.stamp, w.op.encoded().expect("sent, so encodable"));
            if fields.get(name).is_none_or(|old| rank(old) < rank(write)) {
                fields.insert(name.clone(), write.clone());
            }
        }
        out.insert(key.clone(), RecordState::live(vector, fields));
    }
    out
}

pub fn as_changes(records: &Records) -> Vec<Change> {
    records
        .iter()
        .map(|(key, state)| Change {
            key: key.clone(),
            state: state.clone(),
        })
        .collect()
}

/// Adding `extra` to `records` would change nothing.
pub fn includes(records: &Records, extra: &[Change]) -> bool {
    let mut all = as_changes(records);
    all.extend_from_slice(extra);
    evaluate(&all) == *records
}
