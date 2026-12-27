//! Random histories of a few devices. Another implementation repeats every step and has to arrive
//! at the same state each time.

use std::collections::{BTreeMap, BTreeSet};

use kybisis_core::cbor::{self, Value};
use kybisis_core::hlc::{EARLIEST_PLAUSIBLE_MS, Hlc, MAX_HLC_DRIFT_MS, TimeSource};
use kybisis_core::ids::{OpId, ReplicaId};
use kybisis_core::replica::{Change, EditError, MAX_CHANGE_BYTES, Phase, RecordKey, Replica, View};
use kybisis_core::wire::encode_changes;
use kybisis_sim::rng::Rng;
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};

use crate::hex;

const DEVICES: usize = 3;
/// Keys that a careless separator or JavaScript's own text order would confuse.
pub const KEYS: [(&str, &str); 5] = [
    ("a", "bc"),
    ("ab", "c"),
    ("a", "\u{ffee}"),
    ("a", "\u{1d11e}"),
    ("", ""),
];
pub const FIELDS: [&str; 5] = ["a", "bb", "\u{ffee}", "\u{1d11e}", "z"];

/// The first bytes of the hash of everything a device stores and shows.
pub fn digest(replica: &Replica) -> String {
    let list = |changes: &mut dyn Iterator<Item = Change>| {
        Value::Array(changes.map(|c| c.to_value().expect("small")).collect())
    };
    let clock = |c: Hlc| {
        Value::Array(vec![
            Value::uint(c.ms).expect("small"),
            Value::Int(i64::from(c.counter)),
        ])
    };
    let records = |records| View {
        records,
        held: Vec::new(),
    };
    let (settled, now) = replica.clocks();
    let confirmed = replica.confirmed();
    let outbox = replica.outbox().iter().map(|p| {
        Value::Array(vec![
            Value::bytes(p.op_id.0),
            p.change.to_value().expect("small"),
            Value::text(match p.phase {
                Phase::Draft => "draft",
                Phase::Sent => "sent",
                Phase::Accepted => "accepted",
            }),
        ])
    });
    let state = Value::Array(vec![
        Value::bytes(replica.id().0),
        clock(settled),
        clock(now),
        list(&mut confirmed.changes()),
        Value::Array(outbox.collect()),
        list(&mut records(replica.view()).changes()),
    ]);
    hex(&Sha256::digest(cbor::encode(&state).expect("small"))[..6])
}

struct World<'a> {
    rng: &'a mut Rng,
    /// Values close to the limits. They make a history long.
    large: bool,
    now: u64,
    /// How much each device is mistaken about the time, though it has checked it.
    mistake: [u64; DEVICES],
    replicas: Vec<Replica>,
    /// How far each device has read the log.
    read: Vec<usize>,
    log: Vec<Change>,
    operations: u64,
}

fn value(rng: &mut Rng, large: bool, levels: u64) -> Value {
    match rng.below(if levels == 0 { 7 } else { 9 }) {
        0 => Value::Null,
        1 => Value::Bool(rng.below(2) == 0),
        2 => Value::Int(rng.below(1 << 40) as i64 - (1 << 39)),
        3 => Value::number(rng.below(99) as f64 / 8.0).expect("finite"),
        4 => Value::bytes(vec![rng.below(256) as u8; rng.below(30) as usize]),
        5 if large => Value::text("x".repeat(rng.below(70_000) as usize)),
        5 | 6 => Value::text("é".repeat(rng.below(20) as usize)),
        7 => Value::Array(
            (0..rng.below(3))
                .map(|_| value(rng, false, levels - 1))
                .collect(),
        ),
        _ => Value::Map(
            (0..rng.below(3))
                .map(|n| (FIELDS[n as usize].to_owned(), value(rng, false, levels - 1)))
                .collect(),
        ),
    }
}

pub fn fields(rng: &mut Rng, large: bool) -> BTreeMap<String, Value> {
    let mut fields = BTreeMap::new();
    for name in FIELDS {
        if rng.below(3) == 0 {
            fields.insert(name.to_owned(), value(rng, large, 3));
        }
    }
    if rng.below(40) == 0 {
        let levels = 15 + rng.below(3);
        let deep = (0..levels).fold(Value::Null, |inner, _| Value::Array(vec![inner]));
        fields.insert("deep".to_owned(), deep);
    }
    fields
}

/// Mostly right. Sometimes not checked, before 2026, or wrong by `mistake` in spite of a check.
pub fn time(rng: &mut Rng, now: u64, mistake: u64) -> TimeSource {
    let skew = [0, 0, 0, 3_600_000][rng.below(4) as usize];
    let (wall_ms, offset_ms) = match rng.below(10) {
        0 => (now + skew, None),
        1 => (5_000, None),
        2 => (5_000, Some(-10_000)),
        _ => (now + skew, Some(mistake as i64 - skew as i64)),
    };
    TimeSource { wall_ms, offset_ms }
}

/// Makes the edit with number `n` below 8.
pub fn edit(
    replica: &mut Replica,
    n: u64,
    (collection, id): (&str, &str),
    fields: BTreeMap<String, Value>,
    field: &str,
    op: OpId,
    time: TimeSource,
) -> Json {
    let key = RecordKey::new(collection, id);
    let sent = cbor::encode(&Value::Map(fields.clone())).expect("not that deep");
    let (name, result) = match n {
        0..=2 => ("put", replica.put(key, fields, op, time)),
        3 => ("patch", replica.patch(key, fields, op, time)),
        4 => ("clear", replica.clear_field(key, field, op, time)),
        5 => ("recreate", replica.recreate(key, fields, op, time)),
        _ => ("delete", replica.delete(key, op)),
    };
    json!({
        "do": name,
        "key": [collection, id],
        "fields": hex(sent),
        "field": field,
        "op": hex(op.0),
        "time": [time.wall_ms, time.offset_ms],
        "result": match result {
            Ok(()) => "done",
            Err(EditError::NotLive) => "not live",
            Err(EditError::NotDeleted) => "not deleted",
            Err(EditError::Unencodable(_)) => "unencodable",
            Err(EditError::TooLarge { .. }) => "too large",
        },
    })
}

impl World<'_> {
    fn op(&mut self) -> OpId {
        self.operations += 1;
        let digest: [u8; 32] = Sha256::digest(self.operations.to_be_bytes()).into();
        OpId(digest[..16].try_into().expect("16 bytes"))
    }

    /// Fields that make a change as large as it may be, or one byte more.
    fn just_about(&mut self, r: usize, key: &RecordKey) -> BTreeMap<String, Value> {
        let field = |bytes| BTreeMap::from([("a".to_owned(), Value::text("x".repeat(bytes)))]);
        let mut trial = self.replicas[r].clone();
        let time = TimeSource {
            wall_ms: self.now,
            offset_ms: None,
        };
        let guess = MAX_CHANGE_BYTES - 5_000;
        trial
            .put(key.clone(), field(guess), OpId([0; 16]), time)
            .expect("small enough");
        let size = trial.outbox().last().expect("just added").change.size();
        field(guess + MAX_CHANGE_BYTES - size + self.rng.below(2) as usize)
    }

    fn time(&mut self, r: usize) -> TimeSource {
        time(self.rng, self.now, self.mistake[r])
    }

    fn step(&mut self) -> Json {
        self.now += self.rng.below(3) * self.rng.below(120_000);
        let r = self.rng.below(DEVICES as u64) as usize;
        if self.rng.below(12) == 0 {
            self.mistake[r] = [0, 0, 2, 4][self.rng.below(4) as usize] * MAX_HLC_DRIFT_MS;
        }
        let (collection, id) = KEYS[self.rng.below(KEYS.len() as u64) as usize];
        let key = RecordKey::new(collection, id);
        let horizon = self.now + MAX_HLC_DRIFT_MS;
        let mut step = match self.rng.below(21) {
            n @ 0..=7 => {
                let (op, time) = (self.op(), self.time(r));
                let fields = if self.large && self.rng.below(8) == 0 {
                    self.just_about(r, &key)
                } else {
                    fields(self.rng, self.large)
                };
                let field = FIELDS[self.rng.below(5) as usize];
                edit(
                    &mut self.replicas[r],
                    n,
                    (collection, id),
                    fields,
                    field,
                    op,
                    time,
                )
            }
            8 => {
                let time = self.time(r);
                let result = self.replicas[r].settle_drafts(time);
                json!({"do": "settle", "time": [time.wall_ms, time.offset_ms], "result": result})
            }
            // What a device does before it sends: stamps first, then one batch.
            9..=12 => {
                let time = TimeSource {
                    wall_ms: self.now,
                    offset_ms: Some(self.mistake[r] as i64),
                };
                let (max, bytes) = (1 + self.rng.below(4), 100 + self.rng.below(200_000));
                self.replicas[r].settle_drafts(time);
                let batch = self.replicas[r].take_batch(max as usize, bytes as usize, false);
                // It may get lost, or only the receipt.
                let lost = self.rng.below(4);
                if lost > 0 {
                    self.log.extend(batch.iter().map(|p| p.change.clone()));
                }
                if lost > 1 {
                    for pending in &batch {
                        self.replicas[r].accepted(pending.op_id);
                    }
                }
                json!({
                    "do": "send",
                    "time": [time.wall_ms, time.offset_ms],
                    "max": [max, bytes],
                    "accepted": lost > 1,
                    "result": batch.iter().map(|p| hex(p.op_id.0)).collect::<String>(),
                })
            }
            13..=16 => {
                let from = self.read[r].min(self.log.len());
                let to = (from + self.rng.below(6) as usize).min(self.log.len());
                let changes = &self.log[from..to];
                self.replicas[r].receive(changes, horizon);
                self.read[r] = to;
                let changes = hex(encode_changes(changes).expect("small"));
                json!({"do": "receive", "changes": changes, "horizon": horizon})
            }
            17 => {
                self.replicas[r].advance_time(horizon);
                json!({"do": "advance", "horizon": horizon})
            }
            // The service is restored now and then, and has less than before.
            18 => {
                if self.rng.below(2) == 0 {
                    let keep = self.rng.below(self.log.len() as u64 + 1) as usize;
                    self.log.truncate(keep);
                }
                let mut view = View::default();
                for change in &self.log {
                    view.apply(change, horizon);
                }
                self.read[r] = self.log.len();
                let changes: Vec<_> = view.changes().collect();
                let mut fresh = Vec::new();
                let mut replica = self.replicas[r].clone();
                replica.replace_confirmed(view, horizon, || {
                    fresh.push(self.op());
                    fresh[fresh.len() - 1]
                });
                self.replicas[r] = replica;
                json!({
                    "do": "replace",
                    "changes": hex(encode_changes(&changes).expect("small")),
                    "horizon": horizon,
                    "fresh": fresh.iter().map(|op| hex(op.0)).collect::<Vec<_>>(),
                })
            }
            19 => {
                let before = self.replicas[r].view();
                self.replicas[r].join_drafts();
                assert_eq!(self.replicas[r].view(), before, "the app sees the same");
                json!({"do": "join"})
            }
            // Its content goes to another vault. Here that is the same one, which does not matter.
            20 if self.rng.below(3) == 0 => {
                let id = ReplicaId(self.op().0);
                let seen = |replica: &Replica| {
                    let view = replica.view().into_iter();
                    view.filter_map(|(key, state)| Some((key, state.values()?)))
                        .collect::<Vec<_>>()
                };
                let before = seen(&self.replicas[r]);
                self.replicas[r].leave_history(id);
                assert_eq!(seen(&self.replicas[r]), before, "the app sees the same");
                json!({"do": "leave", "id": hex(id.0)})
            }
            _ if self.rng.below(2) == 0 => {
                let id = ReplicaId(self.op().0);
                self.replicas[r].adopt_fresh_identity(id);
                json!({"do": "adopt", "id": hex(id.0)})
            }
            _ => {
                let last = self.replicas[r].outbox().last();
                let op = last.map_or(OpId([0; 16]), |p| p.op_id);
                self.replicas[r].withdraw(op);
                json!({"do": "withdraw", "op": hex(op.0)})
            }
        };
        step["device"] = json!(r);
        step["state"] = json!(digest(&self.replicas[r]));
        step
    }
}

/// A clock that jumps ahead between two edits of the same record and is corrected before they are sent.
/// Only the later one may get a new stamp. Random histories rarely come across this.
pub fn corrected_clock() -> Json {
    const START: u64 = EARLIEST_PLAUSIBLE_MS + 1_000_000;
    let id = ReplicaId([0xa0; 16]);
    let mut replica = Replica::new(id);
    let mut steps = Vec::new();
    let mut step = |replica: &Replica, mut step: Json| {
        step["device"] = json!(0);
        step["state"] = json!(digest(replica));
        steps.push(step);
    };
    let day = 86_400_000;
    for (n, (field, later)) in [("a", 0), ("bb", day), ("z", day), ("a", 0), ("z", 0)]
        .into_iter()
        .enumerate()
    {
        let time = TimeSource {
            wall_ms: START + later + n as u64 * 1000,
            offset_ms: None,
        };
        let fields = BTreeMap::from([(field.to_owned(), Value::Int(n as i64))]);
        let op = OpId([n as u8 + 1; 16]);
        let made = edit(&mut replica, 0, KEYS[0], fields, field, op, time);
        step(&replica, made);
        replica.join_drafts();
        step(&replica, json!({"do": "join"}));
        if n == 2 {
            let time = TimeSource {
                wall_ms: START + 20_000,
                offset_ms: Some(0),
            };
            let result = replica.settle_drafts(time);
            let settle = json!({"do": "settle", "time": [time.wall_ms, 0], "result": result});
            step(&replica, settle);
        }
    }
    json!({"seed": "corrected clock", "devices": [hex(id.0)], "steps": steps})
}

/// One history, and the kinds of steps with their results.
pub fn history(seed: u64, steps: usize, large: bool) -> (Json, BTreeSet<String>) {
    let mut rng = Rng::new(seed);
    let ids = [[0xa0; 16], [0x0b; 16], [0xff; 16]].map(ReplicaId);
    let mut world = World {
        rng: &mut rng,
        large,
        now: EARLIEST_PLAUSIBLE_MS + 1_000_000,
        mistake: [0; DEVICES],
        replicas: ids.map(Replica::new).to_vec(),
        read: vec![0; DEVICES],
        log: Vec::new(),
        operations: seed << 20,
    };
    let steps: Vec<_> = (0..steps).map(|_| world.step()).collect();
    let kinds = steps
        .iter()
        .filter(|s| !s["result"].is_string() || s["do"] != "send")
        .map(|s| format!("{} {}", s["do"], s["result"]))
        .collect();
    let devices: Vec<_> = ids.iter().map(|id| hex(id.0)).collect();
    (
        json!({"seed": seed, "devices": devices, "steps": steps}),
        kinds,
    )
}
