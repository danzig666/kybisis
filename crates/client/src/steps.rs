//! "Recently changed": what was edited on this device, and which edits from here were replaced by
//! those of others. Each step can be taken back.
//!
//! It stays on this device. It is never sent and not in an export.

use std::collections::{BTreeMap, BTreeSet};

use kybisis_core::cbor::{self, Value};
use kybisis_core::hlc::TimeSource;
use kybisis_core::ids::OpId;
use kybisis_core::record::RecordState;
use kybisis_core::replica::{EditError, Pending, RecordKey, Replica};
use rusqlite::{Connection, params};

use crate::data::Data;
use crate::history::put_all;
use crate::http::Error;

pub const TABLES: &str = "
    CREATE TABLE steps (n INTEGER PRIMARY KEY AUTOINCREMENT, at_ms INTEGER NOT NULL,
        replaced INTEGER NOT NULL, changes BLOB NOT NULL) STRICT;";

const MAX_STEPS: i64 = 100;
const MAX_BYTES: i64 = 128 * 1024;

type Fields = BTreeMap<String, Value>;

/// What a step did to a record. If the record is there before and after, only the fields that are
/// different.
#[derive(Clone, Debug, PartialEq)]
pub struct Changed {
    pub key: RecordKey,
    /// `None`: there was no such record.
    pub before: Option<Fields>,
    pub after: Option<Fields>,
}

/// Edits that were made together, or lost together.
#[derive(Clone, Debug, PartialEq)]
pub struct Recent {
    pub id: i64,
    /// By this device's clock.
    pub at_ms: u64,
    /// Edits from here lost against those of another device. Otherwise they were made here.
    pub is_replaced: bool,
    /// Empty if they were too large to keep. Then Undo cannot take them back, but a restore
    /// point from before them can.
    pub changes: Vec<Changed>,
}

/// What the next save does to the list.
#[derive(Debug)]
pub enum Note {
    Edited(Vec<Changed>),
    Replaced(Vec<Changed>),
    /// The content it is about is gone.
    Forget,
}

/// Records as the app sees them.
pub type Seen = BTreeMap<RecordKey, Option<RecordState>>;

/// These records, with only `edits` on top of what is confirmed.
pub fn seen(replica: &Replica, edits: &[Pending], keys: BTreeSet<RecordKey>) -> Seen {
    let confirmed = &replica.confirmed().records;
    let mut all: Seen = keys
        .into_iter()
        .map(|key| {
            let state = confirmed.get(&key).cloned();
            (key, state)
        })
        .collect();
    for Pending { change, .. } in edits {
        match all.get_mut(&change.key) {
            Some(Some(state)) => state.merge(&change.state),
            Some(none) => *none = Some(change.state.clone()),
            None => {}
        }
    }
    all
}

/// What is different. With `written`, only fields that are named there, and nothing about records
/// that were not there.
pub fn compare(
    before: Seen,
    after: &Seen,
    written: Option<&BTreeMap<RecordKey, BTreeSet<String>>>,
) -> Vec<Changed> {
    let values = |state: Option<&RecordState>| state.and_then(RecordState::values);
    let mut all = Vec::new();
    for (key, was) in before {
        let is = values(after.get(&key).and_then(Option::as_ref));
        let (before, after) = match (values(was.as_ref()), is) {
            (None, None) => continue,
            (None, Some(_)) if written.is_some() => continue,
            (Some(mut was), Some(mut is)) => {
                let names = written.and_then(|w| w.get(&key));
                let differs = |name: &String, a: &Fields, b: &Fields| {
                    a.get(name) != b.get(name)
                        && (written.is_none() || names.is_some_and(|n| n.contains(name)))
                };
                let names: BTreeSet<String> = was
                    .keys()
                    .chain(is.keys())
                    .filter(|name| differs(name, &was, &is))
                    .cloned()
                    .collect();
                if names.is_empty() {
                    continue;
                }
                was.retain(|name, _| names.contains(name));
                is.retain(|name, _| names.contains(name));
                (Some(was), Some(is))
            }
            other => other,
        };
        all.push(Changed { key, before, after });
    }
    all
}

/// The fields that these edits wrote, for each record.
pub fn written(edits: &[Pending]) -> BTreeMap<RecordKey, BTreeSet<String>> {
    let mut all = BTreeMap::<_, BTreeSet<String>>::new();
    for Pending { change, .. } in edits {
        let names = all.entry(change.key.clone()).or_default();
        names.extend(
            change
                .state
                .fields()
                .into_iter()
                .flatten()
                .map(|f| f.0.clone()),
        );
    }
    all
}

fn encode(changes: Vec<Changed>) -> Result<Vec<u8>, Error> {
    let fields = |fields: Option<Fields>| match fields {
        Some(fields) => Value::Map(fields),
        None => Value::Null,
    };
    let changes = changes.into_iter().map(|c| {
        let key = [c.key.collection, c.key.id].map(Value::text);
        Value::Array(
            key.into_iter()
                .chain([fields(c.before), fields(c.after)])
                .collect(),
        )
    });
    Ok(cbor::encode(&Value::Array(changes.collect()))?)
}

fn decode(bytes: &[u8]) -> Result<Vec<Changed>, Error> {
    let damaged = || Error::Local("the list of recent changes is damaged".to_owned());
    let fields = |value: &Value| match value {
        Value::Null => Ok(None),
        Value::Map(fields) => Ok(Some(fields.clone())),
        _ => Err(damaged()),
    };
    let all = cbor::decode(bytes)?;
    let all = all.as_array()?.iter().map(|change| {
        let [collection, id, before, after] = change.as_array()? else {
            return Err(damaged());
        };
        Ok(Changed {
            key: RecordKey::new(collection.as_text()?, id.as_text()?),
            before: fields(before)?,
            after: fields(after)?,
        })
    });
    all.collect()
}

/// Stores a step, and forgets the oldest ones if there are too many. One that is too large by itself
/// stays without its changes: Undo must not take an older one for what the user did last.
pub fn note(db: &Connection, note: Note, now_ms: u64) -> Result<(), Error> {
    let (is_replaced, changes) = match note {
        Note::Edited(changes) => (false, changes),
        Note::Replaced(changes) => (true, changes),
        Note::Forget => {
            db.execute("DELETE FROM steps", [])?;
            return Ok(());
        }
    };
    if changes.is_empty() {
        return Ok(());
    }
    let mut changes = encode(changes)?;
    if changes.len() as i64 > MAX_BYTES {
        changes = encode(Vec::new())?;
    }
    db.prepare_cached("INSERT INTO steps (at_ms, replaced, changes) VALUES (?, ?, ?)")?
        .execute(params![now_ms as i64, is_replaced, changes])?;
    db.prepare_cached(
        "DELETE FROM steps WHERE n <= (SELECT coalesce(max(n), 0) FROM (
             SELECT n, row_number() OVER (ORDER BY n DESC) AS place,
                 sum(length(changes)) OVER (ORDER BY n DESC) AS bytes FROM steps)
         WHERE place > ? OR bytes > ?)",
    )?
    .execute([MAX_STEPS, MAX_BYTES])?;
    Ok(())
}

impl Data {
    /// The newest first.
    pub fn recent(&self, limit: usize) -> Result<Vec<Recent>, Error> {
        let mut steps = self.local.db().prepare_cached(
            "SELECT n, at_ms, replaced, changes FROM steps ORDER BY n DESC LIMIT ?",
        )?;
        let mut rows = steps.query([i64::try_from(limit).unwrap_or(i64::MAX)])?;
        let mut all = Vec::new();
        while let Some(row) = rows.next()? {
            all.push(Recent {
                id: row.get(0)?,
                at_ms: row.get::<_, i64>(1)? as u64,
                is_replaced: row.get(2)?,
                changes: decode(&row.get::<_, Vec<u8>>(3)?)?,
            });
        }
        Ok(all)
    }

    /// Takes back a step, or the newest edit. That is an edit like any other.
    pub fn undo(&mut self, id: Option<i64>, time: TimeSource) -> Result<(), Error> {
        let all = self.recent(usize::MAX)?;
        let step = all.into_iter().find(|step| match id {
            Some(id) => step.id == id,
            None => !step.is_replaced,
        });
        let step = step.ok_or_else(|| Error::Invalid("there is nothing to undo".to_owned()))?;
        if step.changes.is_empty() {
            let mut problem = "this step was too large to keep".to_owned();
            if self.points()?.iter().any(|p| p.at_ms <= step.at_ms) {
                problem += ". A restore point has what was before";
            }
            return Err(Error::Invalid(problem));
        }
        self.edit(|replica, op| {
            let mut changes = step.changes.into_iter();
            changes.try_for_each(|change| take_back(replica, change, op, time))
        })
    }
}

fn take_back(
    replica: &mut Replica,
    Changed { key, before, after }: Changed,
    op: &mut dyn FnMut() -> OpId,
    time: TimeSource,
) -> Result<(), EditError> {
    let is_live = replica.get(&key).is_some_and(|state| state.is_live());
    let Some(before) = before else {
        return match is_live {
            true => replica.delete(key, op()),
            false => Ok(()),
        };
    };
    if let Some(after) = after {
        // Only some of its fields are known.
        if !is_live {
            return Err(EditError::NotLive);
        }
        for name in after.keys().filter(|name| !before.contains_key(*name)) {
            replica.clear_field(key.clone(), name, op(), time)?;
        }
        if before.is_empty() {
            return Ok(());
        }
    }
    put_all(replica, &key, before, op, time)
}

#[cfg(test)]
mod tests {
    use kybisis_core::ids::{ReplicaId, VaultId};

    use super::*;
    use crate::data::Held;
    use crate::http::random;
    use crate::local::Touched;

    const TIME: TimeSource = TimeSource {
        wall_ms: 1_800_000_000_000,
        offset_ms: None,
    };

    fn fields(all: &[(&str, &str)]) -> Fields {
        let all = all.iter();
        all.map(|(name, value)| ((*name).to_owned(), Value::text(*value)))
            .collect()
    }

    fn key(id: &str) -> RecordKey {
        RecordKey::new("films", id)
    }

    fn put(data: &mut Data, id: &str, all: &[(&str, &str)]) {
        data.edit(|r, op| r.put(key(id), fields(all), op(), TIME))
            .unwrap();
    }

    fn content(data: &Data) -> BTreeMap<RecordKey, Fields> {
        let view = data.client.replica.view().into_iter();
        view.filter_map(|(key, state)| Some((key, state.values()?)))
            .collect()
    }

    type Step = fn(&mut Replica, &mut dyn FnMut() -> OpId) -> Result<(), EditError>;

    #[test]
    fn every_kind_of_edit_can_be_taken_back_and_that_too() {
        let mut held = Held::in_memory().unwrap();
        let steps: [Step; 7] = [
            |r, op| {
                r.put(
                    key("1"),
                    fields(&[("title", "one"), ("year", "1")]),
                    op(),
                    TIME,
                )
            },
            |r, op| r.patch(key("1"), fields(&[("title", "uno")]), op(), TIME),
            |r, op| {
                r.put(
                    key("1"),
                    fields(&[("title", "eins"), ("tag", "new")]),
                    op(),
                    TIME,
                )
            },
            |r, op| r.clear_field(key("1"), "year", op(), TIME),
            |r, op| r.delete(key("1"), op()),
            |r, op| r.recreate(key("1"), fields(&[("title", "again")]), op(), TIME),
            |r, op| {
                r.put(key("2"), fields(&[("title", "two")]), op(), TIME)?;
                r.put(key("2"), fields(&[("title", "zwei")]), op(), TIME)?;
                r.delete(key("1"), op())
            },
        ];
        for step in steps {
            let earlier = content(&held);
            held.edit(step).unwrap();
            let later = content(&held);
            assert_ne!(earlier, later);
            held.undo(None, TIME).unwrap();
            assert_eq!(content(&held), earlier);
            held.undo(None, TIME).unwrap();
            assert_eq!(content(&held), later);
        }
    }

    #[test]
    fn an_older_step_is_taken_back_without_the_later_ones() {
        let mut held = Held::in_memory().unwrap();
        assert!(held.undo(None, TIME).is_err());
        put(&mut held, "1", &[("title", "one"), ("year", "1")]);
        put(&mut held, "1", &[("title", "uno")]);
        let step = held.recent(1).unwrap().remove(0);
        let change = Changed {
            key: key("1"),
            before: Some(fields(&[("title", "one")])),
            after: Some(fields(&[("title", "uno")])),
        };
        assert_eq!((step.is_replaced, step.changes), (false, vec![change]));
        put(&mut held, "1", &[("year", "2")]);
        // The same again changes nothing, so there is nothing to take back.
        put(&mut held, "1", &[("year", "2")]);
        assert_eq!(held.recent(9).unwrap().len(), 3);
        held.undo(Some(step.id), TIME).unwrap();
        let now = fields(&[("title", "one"), ("year", "2")]);
        assert_eq!(content(&held)[&key("1")], now);
        assert!(held.undo(Some(999), TIME).is_err());

        held.edit(|r, op| r.delete(key("1"), op())).unwrap();
        let count = held.recent(99).unwrap().len();
        // What the other fields were is not in this step.
        assert!(held.undo(Some(step.id), TIME).is_err());
        assert!(content(&held).is_empty());
        assert_eq!(held.recent(99).unwrap().len(), count);
    }

    #[test]
    fn a_deleted_record_larger_than_one_edit_comes_back() {
        let mut held = Held::in_memory().unwrap();
        let long = "x".repeat(40_000);
        for name in ["one", "two", "three"] {
            put(&mut held, "large", &[(name, &long)]);
        }
        let before = content(&held);
        held.edit(|r, op| r.delete(key("large"), op())).unwrap();
        held.undo(None, TIME).unwrap();
        assert_eq!(content(&held), before);
    }

    #[test]
    fn the_list_has_a_limit_and_survives_a_restart() {
        let path = std::env::temp_dir().join(format!("kybisis-steps-{:x?}", random::<8>()));
        let mut data = Data::create(&path).unwrap();
        for n in 0..130 {
            put(&mut data, &n.to_string(), &[("title", "film")]);
        }
        let recent = data.recent(usize::MAX).unwrap();
        assert_eq!(recent.len(), 100);
        assert_eq!(recent[0].changes[0].key, key("129"));
        data.connect(VaultId([1; 16]), false, &[]).unwrap();
        data.disconnect().unwrap();
        drop(data);
        let mut data = Data::open(&path).unwrap();
        assert_eq!(data.recent(usize::MAX).unwrap(), recent);

        let long = "x".repeat(50_000);
        for _ in 0..3 {
            put(&mut data, "a", &[("title", &long)]);
            put(&mut data, "a", &[("title", "short")]);
        }
        let kept = data.recent(usize::MAX).unwrap();
        assert_eq!(kept.len(), 2);
        // Undo must not take back something older instead of this.
        data.edit(|r, op| {
            (0..9).try_for_each(|n| {
                r.put(
                    key(&format!("b{n}")),
                    fields(&[("title", &long)]),
                    op(),
                    TIME,
                )
            })
        })
        .unwrap();
        assert!(data.undo(None, TIME).is_err());
        let recent = data.recent(usize::MAX).unwrap();
        assert!(recent[0].changes.is_empty());
        assert_eq!(recent[1..], kept);
        data.undo(Some(kept[0].id), TIME).unwrap();

        put(&mut data, "a", &[("title", "last")]);
        data.connect(VaultId([1; 16]), true, &[]).unwrap();
        assert!(data.recent(usize::MAX).unwrap().is_empty());
        drop(data);

        // A file from before there was a list.
        let db = Connection::open(&path).unwrap();
        db.execute_batch("DROP TABLE steps; PRAGMA user_version = 2;")
            .unwrap();
        drop(db);
        let mut data = Data::open(&path).unwrap();
        put(&mut data, "a", &[("title", "new")]);
        assert_eq!(data.recent(usize::MAX).unwrap().len(), 1);
        drop(data);
        for end in ["", "-wal", "-shm"] {
            let mut file = path.clone().into_os_string();
            file.push(end);
            let _ = std::fs::remove_file(file);
        }
    }

    /// Only a restore point that exists is worth mentioning.
    #[test]
    fn a_first_step_that_is_too_large_promises_nothing() {
        let mut held = Held::in_memory().unwrap();
        let long = "x".repeat(40_000);
        let add = |held: &mut Held, from: u32| {
            let all = |r: &mut Replica, op: &mut dyn FnMut() -> OpId| {
                (from..from + 4).try_for_each(|n| {
                    r.put(key(&n.to_string()), fields(&[("f", &long)]), op(), TIME)
                })
            };
            held.edit(all).unwrap();
            held.undo(None, TIME).unwrap_err().to_string()
        };
        let problem = add(&mut held, 0);
        assert!(held.points().unwrap().is_empty());
        assert!(problem.contains("too large") && !problem.contains("restore point"));
        assert!(add(&mut held, 4).contains("restore point"));
    }

    #[test]
    fn a_step_that_fails_is_not_in_the_list() {
        let mut held = Held::in_memory().unwrap();
        let failed = held.edit(|r, op| {
            r.put(key("1"), fields(&[("title", "one")]), op(), TIME)?;
            r.delete(key("none"), op())
        });
        assert!(failed.is_err());
        assert!(held.recent(9).unwrap().is_empty());
        held.save(Touched::All).unwrap();
        assert!(held.recent(9).unwrap().is_empty());
    }

    #[test]
    fn only_what_this_device_wrote_counts_as_replaced() {
        let mut held = Held::in_memory().unwrap();
        put(&mut held, "1", &[("title", "mine")]);
        let mut others = Replica::new(ReplicaId([7; 16]));
        let later = TimeSource {
            wall_ms: TIME.wall_ms + 1000,
            offset_ms: None,
        };
        let theirs = [
            ("1", fields(&[("title", "theirs"), ("year", "5")])),
            ("2", fields(&[("title", "new")])),
        ];
        for (id, fields) in theirs {
            let op = OpId(random());
            others.put(key(id), fields, op, later).unwrap();
        }
        let changes: Vec<_> = others.outbox().iter().map(|p| p.change.clone()).collect();
        let replica = &mut held.client.replica;
        let names = written(replica.outbox());
        let keys: BTreeSet<_> = changes.iter().map(|c| c.key.clone()).collect();
        let before = seen(replica, replica.outbox(), keys.clone());
        replica.receive(&changes, u64::MAX);
        let after = seen(replica, replica.outbox(), keys);
        let lost = Changed {
            key: key("1"),
            before: Some(fields(&[("title", "mine")])),
            after: Some(fields(&[("title", "theirs")])),
        };
        assert_eq!(compare(before, &after, Some(&names)), [lost]);
    }
}
