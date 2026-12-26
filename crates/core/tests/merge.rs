//! The merge rule on its own: section 4's outcomes, the algebraic laws over every small state, and
//! proof that the checks notice a wrong rule.

use std::collections::BTreeMap;

use kybisis_core::cbor::{self, Value};
use kybisis_core::hlc::Stamp;
use kybisis_core::ids::ReplicaId;
use kybisis_core::record::{Body, DeletionVector, FieldOp, FieldWrite, RecordState};

const TV: ReplicaId = ReplicaId([1; 16]);
const PHONE: ReplicaId = ReplicaId([2; 16]);

fn vector(tv: u64, phone: u64) -> DeletionVector {
    let mut v = DeletionVector::default();
    v.set(TV, tv);
    v.set(PHONE, phone);
    v
}

fn write(ms: u64, op: FieldOp) -> FieldWrite {
    FieldWrite {
        stamp: Stamp {
            ms,
            counter: 0,
            replica: TV,
        },
        op,
    }
}

fn set(ms: u64, value: i64) -> FieldWrite {
    write(ms, FieldOp::Set(Value::Int(value)))
}

fn live<const N: usize>(v: DeletionVector, fields: [(&str, FieldWrite); N]) -> RecordState {
    RecordState::live(
        v,
        fields.into_iter().map(|(k, w)| (k.to_owned(), w)).collect(),
    )
}

fn merged(a: &RecordState, b: &RecordState) -> RecordState {
    let mut out = a.clone();
    out.merge(b);
    out
}

/// Every state over two deletion counters (0..=1) and two fields, each field absent or one of
/// `writes`. Includes markers, partial patches, and live records with no fields.
fn states(writes: &[FieldWrite]) -> Vec<RecordState> {
    let options: Vec<Option<&FieldWrite>> = std::iter::once(None)
        .chain(writes.iter().map(Some))
        .collect();
    let mut out = Vec::new();
    for (a, b) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
        out.push(RecordState::deleted(vector(a, b)));
        for f1 in &options {
            for f2 in &options {
                let fields = [("a", f1), ("b", f2)]
                    .into_iter()
                    .filter_map(|(k, w)| w.map(|w| (k.to_owned(), w.clone())))
                    .collect();
                out.push(RecordState::live(vector(a, b), fields));
            }
        }
    }
    out
}

type Rule = fn(&RecordState, &RecordState) -> RecordState;

/// Names the first requirement `rule` breaks.
///
/// The laws are not enough. "Live always wins" satisfies all three and still brings deleted
/// records back, so the section 4 outcomes are stated separately.
fn broken_law(rule: Rule, states: &[RecordState]) -> Option<&'static str> {
    for x in states.iter().filter(|s| s.is_live()) {
        let deletion = RecordState::deleted(x.vector.deleted_by(PHONE));
        if rule(x, &deletion) != deletion {
            return Some("a deletion that saw the record wins");
        }
        let recreated = RecordState::live(deletion.vector.clone(), Default::default());
        if rule(&rule(x, &deletion), &recreated) != recreated {
            return Some("a recreation that saw the deletion starts fresh");
        }
    }
    if states.iter().any(|x| rule(x, x) != *x) {
        return Some("idempotence");
    }
    for x in states {
        for y in states {
            let xy = rule(x, y);
            if xy != rule(y, x) {
                return Some("commutativity");
            }
            if states.iter().any(|z| rule(&xy, z) != rule(x, &rule(y, z))) {
                return Some("associativity");
            }
        }
    }
    None
}

/// Two different values share the second stamp, so the encoded-bytes tie break is exercised.
fn sample_writes() -> Vec<FieldWrite> {
    vec![set(0, 0), set(1, 1), set(1, 2), write(1, FieldOp::Clear)]
}

#[test]
fn the_merge_is_associative_commutative_and_idempotent() {
    let states = states(&sample_writes());
    assert_eq!(states.len(), 104);
    assert_eq!(broken_law(merged, &states), None);
}

#[test]
fn subsumes_means_merging_changes_nothing() {
    let states = states(&sample_writes());
    for x in &states {
        for y in &states {
            assert_eq!(x.subsumes(y), merged(x, y) == *x, "{x:?}\n{y:?}");
        }
    }
}

/// The same finite model as the Python check in section 17, evaluated from its definition: take
/// the maximum vector, then the best write per field among live inputs at that vector.
#[test]
fn pairwise_merging_equals_evaluating_all_inputs_at_once() {
    let states = states(&[set(0, 0), set(1, 1)]);
    for x in &states {
        for y in &states {
            for z in &states {
                let all = [x, y, z];
                let mut top = DeletionVector::default();
                all.iter().for_each(|s| top.join(&s.vector));
                let current: Vec<_> = all
                    .iter()
                    .filter(|s| s.vector == top)
                    .filter_map(|s| s.fields())
                    .collect();
                let want = if current.is_empty() {
                    RecordState::deleted(top)
                } else {
                    let mut fields: BTreeMap<String, FieldWrite> = BTreeMap::new();
                    for (name, w) in current.into_iter().flatten() {
                        if fields.get(name).is_none_or(|old| old.stamp < w.stamp) {
                            fields.insert(name.clone(), w.clone());
                        }
                    }
                    RecordState::live(top, fields)
                };
                assert_eq!(merged(&merged(x, y), z), want);
            }
        }
    }
}

mod broken {
    use super::*;

    fn newest(s: &RecordState) -> Option<Stamp> {
        s.fields()?.values().map(|w| w.stamp).max()
    }

    /// Lets a newer timestamp survive a deletion.
    pub fn timestamps_beat_deletion(a: &RecordState, b: &RecordState) -> RecordState {
        let mut out = merged(a, b);
        if out.body == Body::Deleted
            && let Some(s) = [a, b]
                .into_iter()
                .filter(|s| s.is_live())
                .max_by_key(|s| newest(s))
        {
            out.body = s.body.clone();
        }
        out
    }

    /// Ignores the encoded bytes when stamps tie.
    pub fn first_wins_ties(a: &RecordState, b: &RecordState) -> RecordState {
        let mut out = merged(a, b);
        if let (Body::Live(fields), Some(ours)) = (&mut out.body, a.fields())
            && a.vector == out.vector
        {
            for (name, w) in ours {
                if fields[name].stamp == w.stamp {
                    fields.insert(name.clone(), w.clone());
                }
            }
        }
        out
    }

    /// Rebases an old patch onto the current vector.
    pub fn old_patches_apply(a: &RecordState, b: &RecordState) -> RecordState {
        let mut top = a.vector.clone();
        top.join(&b.vector);
        let rebase = |s: &RecordState| RecordState {
            vector: if s.is_live() {
                top.clone()
            } else {
                s.vector.clone()
            },
            body: s.body.clone(),
        };
        merged(&rebase(a), &rebase(b))
    }

    /// Treats a live record without fields as deleted.
    pub fn no_fields_means_deleted(a: &RecordState, b: &RecordState) -> RecordState {
        let mut out = merged(a, b);
        if out.fields().is_some_and(BTreeMap::is_empty) {
            out.body = Body::Deleted;
        }
        out
    }
}

#[test]
fn wrong_rules_are_noticed() {
    let states = states(&sample_writes());
    let rules: [(&str, Rule); 4] = [
        ("timestamps beat deletion", broken::timestamps_beat_deletion),
        ("first wins ties", broken::first_wins_ties),
        ("old patches apply", broken::old_patches_apply),
        ("no fields means deleted", broken::no_fields_means_deleted),
    ];
    for (name, rule) in rules {
        assert!(broken_law(rule, &states).is_some(), "not noticed: {name}");
    }
}

#[test]
fn states_survive_encoding_and_the_order_is_the_documented_one() {
    for state in states(&sample_writes()) {
        let bytes = cbor::encode(&state.to_value().unwrap()).unwrap();
        let back = RecordState::from_value(&cbor::decode(&bytes).unwrap()).unwrap();
        assert_eq!(back, state);
    }
    // Null is a value. Clearing is not.
    let null = write(1, FieldOp::Set(Value::Null));
    let clear = write(1, FieldOp::Clear);
    assert_ne!(null.op.encoded(), clear.op.encoded());
    assert!(clear.order(&null).is_lt());
}

#[test]
fn vectors_ignore_zero_components_and_refuse_them_on_the_wire() {
    let mut v = vector(0, 0);
    v.set(TV, 3);
    v.set(TV, 0);
    assert_eq!(v, DeletionVector::default());
    let entry = |r: ReplicaId, n| Value::Array(vec![Value::bytes(r.0), Value::Int(n)]);
    let state = |entries| Value::Array(vec![Value::Array(entries), Value::Null]);
    assert!(RecordState::from_value(&state(vec![entry(TV, 1), entry(PHONE, 1)])).is_ok());
    for bad in [
        vec![entry(TV, 0)],
        vec![entry(PHONE, 1), entry(TV, 1)],
        vec![entry(TV, 1), entry(TV, 1)],
    ] {
        assert!(RecordState::from_value(&state(bad)).is_err());
    }
}

#[test]
fn a_patch_arriving_before_its_recreation_converges() {
    let deleted = RecordState::deleted(vector(1, 0));
    let recreated = live(vector(1, 0), [("title", set(5, 1)), ("year", set(5, 1994))]);
    let patch = live(vector(1, 0), [("title", set(6, 2))]);
    let early = merged(&merged(&deleted, &patch), &recreated);
    assert_eq!(early, merged(&merged(&deleted, &recreated), &patch));
    assert_eq!(early.fields().unwrap().len(), 2);
}
