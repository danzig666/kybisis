//! Restore points: what the content was at earlier times.
//!
//! A point has no copy of everything. When a record is about to change for the first time since the
//! newest point, what it was goes to that point. So the content at a point is the present one, with
//! what this point and the later ones have in its place, where the earliest counts.
//!
//! Points stay on this device. They are never sent and not in an export. A restore is an edit like
//! any other.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use kybisis_core::cbor::Value;
use kybisis_core::hlc::TimeSource;
use kybisis_core::ids::OpId;
use kybisis_core::record::RecordState;
use kybisis_core::replica::{Change, EditError, Pending, RecordKey, Replica};
use kybisis_core::sync::Client;
use rusqlite::{Connection, OptionalExtension, params};

use crate::data::Data;
use crate::http::Error;
use crate::local::Touched;

pub const TABLES: &str = "
    CREATE TABLE points (n INTEGER PRIMARY KEY AUTOINCREMENT, at_ms INTEGER NOT NULL,
        why INTEGER NOT NULL) STRICT;
    CREATE TABLE past (point INTEGER NOT NULL, collection TEXT NOT NULL, id TEXT NOT NULL,
        change BLOB, PRIMARY KEY (point, collection, id)) STRICT, WITHOUT ROWID;";

const HOUR_MS: u64 = 60 * 60 * 1000;
const DAY_MS: u64 = 24 * HOUR_MS;
const MAX_POINTS: usize = 60;
const MAX_BYTES: i64 = 16 * 1024 * 1024;

type Fields = BTreeMap<String, Value>;

/// What a restore point was made before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// The first change in an hour, here or from another device.
    Change,
    /// Connecting, which may have replaced everything.
    Connect,
    Import,
    Restore,
}

impl Why {
    fn code(self) -> u8 {
        match self {
            Why::Change => 0,
            Why::Connect => 1,
            Why::Import => 2,
            Why::Restore => 3,
        }
    }

    fn of(code: u8) -> Why {
        match code {
            1 => Why::Connect,
            2 => Why::Import,
            3 => Why::Restore,
            _ => Why::Change,
        }
    }
}

/// A time whose content can be restored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    pub id: i64,
    /// By this device's clock.
    pub at_ms: u64,
    pub why: Why,
}

/// A record that was different at a restore point. `None`: there was or is no such record.
#[derive(Clone, Debug, PartialEq)]
pub struct Difference {
    pub key: RecordKey,
    pub then: Option<Fields>,
    pub now: Option<Fields>,
}

type Edits<'a> = HashMap<&'a RecordKey, Vec<&'a RecordState>>;

fn by_record<'a>(edits: impl Iterator<Item = &'a Pending>) -> Edits<'a> {
    let mut all = Edits::new();
    for Pending { change, .. } in edits {
        all.entry(&change.key).or_default().push(&change.state);
    }
    all
}

/// What the app sees, if that is something.
fn visible(
    confirmed: Option<RecordState>,
    key: &RecordKey,
    edits: &Edits<'_>,
) -> Option<RecordState> {
    let mut states = confirmed
        .into_iter()
        .chain(edits.get(key).into_iter().flatten().copied().cloned());
    let mut state = states.next()?;
    states.for_each(|other| state.merge(&other));
    state.is_live().then_some(state)
}

fn newest(db: &Connection) -> Result<Option<(i64, u64)>, Error> {
    Ok(db
        .prepare_cached("SELECT n, at_ms FROM points ORDER BY n DESC LIMIT 1")?
        .query_row([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)))
        .optional()?)
}

/// Keeps what is about to change. `db` and `outbox` still have what is stored, `client` has what
/// will be.
pub fn keep(
    db: &Connection,
    outbox: &HashMap<OpId, Pending>,
    client: &Client,
    touched: &Touched,
    marked: Option<Why>,
    now_ms: u64,
) -> Result<(), Error> {
    let confirmed = &client.replica.confirmed().records;
    let next = client.replica.outbox();
    let mut keys = BTreeSet::new();
    let stored = |key: &RecordKey| -> Result<Option<RecordState>, Error> {
        let change: Option<Vec<u8>> = db
            .prepare_cached("SELECT change FROM records WHERE collection = ? AND id = ?")?
            .query_row([&key.collection, &key.id], |r| r.get(0))
            .optional()?;
        Ok(change
            .map(|c| Change::decode(&c))
            .transpose()?
            .map(|c| c.state))
    };
    match touched {
        Touched::Keys(some) => {
            keys.extend(some.iter().cloned());
            let there: BTreeSet<OpId> = next.iter().map(|p| p.op_id).collect();
            let gone = outbox.values().filter(|p| !there.contains(&p.op_id));
            let new = next
                .iter()
                .filter(|p| outbox.get(&p.op_id).is_none_or(|q| q.change != p.change));
            keys.extend(gone.chain(new).map(|p| p.change.key.clone()));
        }
        Touched::All => {
            let mut all = db.prepare("SELECT collection, id FROM records")?;
            let all = all.query_map([], |r| {
                Ok(RecordKey::new(
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                ))
            })?;
            for key in all {
                keys.insert(key?);
            }
            keys.extend(confirmed.keys().cloned());
            let edits = outbox.values().chain(next);
            keys.extend(edits.map(|p| p.change.key.clone()));
        }
    }
    let was = by_record(outbox.values());
    let will = by_record(next.iter());
    let mut changes = Vec::new();
    for key in keys {
        let before = visible(stored(&key)?, &key, &was);
        let after = visible(confirmed.get(&key).cloned(), &key, &will);
        let values = |state: &Option<RecordState>| state.as_ref().and_then(RecordState::values);
        if values(&before) != values(&after) {
            changes.push((key, before));
        }
    }
    if changes.is_empty() && marked.is_none() {
        return Ok(());
    }
    let mut point = newest(db)?;
    let hour = now_ms / HOUR_MS;
    let is_due = marked.is_some() || point.is_none_or(|(_, at_ms)| at_ms / HOUR_MS != hour);
    if is_due && has_content(db, &was)? {
        db.prepare_cached("INSERT INTO points (at_ms, why) VALUES (?, ?)")?
            .execute(params![now_ms as i64, marked.unwrap_or(Why::Change).code()])?;
        point = Some((db.last_insert_rowid(), now_ms));
        thin(db, now_ms)?;
    }
    let Some((point, _)) = point else {
        return Ok(());
    };
    let mut put = db.prepare_cached("INSERT OR IGNORE INTO past VALUES (?, ?, ?, ?)")?;
    for (key, state) in changes {
        let (collection, id) = (key.collection.clone(), key.id.clone());
        let change = state
            .map(|state| Change { key, state }.encode())
            .transpose()?;
        put.execute(params![point, collection, id, change])?;
    }
    Ok(())
}

/// An empty app is nothing that anyone wants back.
fn has_content(db: &Connection, edits: &Edits<'_>) -> Result<bool, Error> {
    if !edits.is_empty() {
        return Ok(true);
    }
    let mut records = db.prepare_cached("SELECT change FROM records")?;
    let mut rows = records.query([])?;
    while let Some(row) = rows.next()? {
        if Change::decode(&row.get::<_, Vec<u8>>(0)?)?.state.is_live() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Keeps all points of the last day, and before that the first one of each day and those that were
/// made on purpose. Nothing goes away because of its age alone: the clock may be wrong.
fn thin(db: &Connection, now_ms: u64) -> Result<(), Error> {
    let mut points = points(db)?;
    points.reverse();
    let mut days = BTreeSet::new();
    let mut kept: Vec<Point> = Vec::new();
    let newest = points.last().map(|p| p.id);
    for point in points {
        let is_first = days.insert(point.at_ms / DAY_MS);
        let is_recent = point.at_ms.saturating_add(DAY_MS) > now_ms;
        if is_first || is_recent || point.why != Why::Change || Some(point.id) == newest {
            kept.push(point);
            continue;
        }
        // What the one before does not have has not changed between the two.
        if let Some(before) = kept.last() {
            db.execute(
                "UPDATE OR IGNORE past SET point = ? WHERE point = ?",
                [before.id, point.id],
            )?;
        }
        remove(db, point.id)?;
    }
    let mut kept = kept.into_iter();
    loop {
        let bytes: i64 = db.query_row(
            "SELECT coalesce(sum(length(change)), 0) FROM past",
            [],
            |r| r.get(0),
        )?;
        if kept.len() <= 1 || (kept.len() <= MAX_POINTS && bytes <= MAX_BYTES) {
            return Ok(());
        }
        if let Some(oldest) = kept.next() {
            remove(db, oldest.id)?;
        }
    }
}

fn remove(db: &Connection, point: i64) -> Result<(), Error> {
    db.execute("DELETE FROM past WHERE point = ?", [point])?;
    db.execute("DELETE FROM points WHERE n = ?", [point])?;
    Ok(())
}

/// The newest first.
fn points(db: &Connection) -> Result<Vec<Point>, Error> {
    Ok(db
        .prepare_cached("SELECT n, at_ms, why FROM points ORDER BY n DESC")?
        .query_map([], |r| {
            Ok(Point {
                id: r.get(0)?,
                at_ms: r.get::<_, i64>(1)? as u64,
                why: Why::of(r.get(2)?),
            })
        })?
        .collect::<Result<_, _>>()?)
}

impl Data {
    pub fn points(&self) -> Result<Vec<Point>, Error> {
        points(self.local.db())
    }

    /// Forgets all restore points.
    pub fn forget_points(&mut self) -> Result<(), Error> {
        let tx = self.local.db().unchecked_transaction()?;
        tx.execute_batch("DELETE FROM past; DELETE FROM points;")?;
        Ok(tx.commit()?)
    }

    /// The records that were different at a restore point, in the order of their keys.
    pub fn differences(&self, point: i64) -> Result<Vec<Difference>, Error> {
        let db = self.local.db();
        if !points(db)?.iter().any(|p| p.id == point) {
            return Err(Error::Invalid("there is no such restore point".to_owned()));
        }
        let mut past = BTreeMap::new();
        let mut rows = db.prepare_cached(
            "SELECT collection, id, change FROM past WHERE point >= ? ORDER BY point DESC",
        )?;
        let mut rows = rows.query([point])?;
        while let Some(row) = rows.next()? {
            let key = RecordKey::new(row.get::<_, String>(0)?, row.get::<_, String>(1)?);
            let change = row.get::<_, Option<Vec<u8>>>(2)?;
            let change = change.map(|c| Change::decode(&c)).transpose()?;
            past.insert(key, change.and_then(|c| c.state.values()));
        }
        let mut view = self.client.replica.view();
        let all = past.into_iter().map(|(key, then)| {
            let now = view.remove(&key).and_then(|state| state.values());
            Difference { key, then, now }
        });
        Ok(all.filter(|d| d.then != d.now).collect())
    }

    /// Makes these records what they were at a restore point. These are new edits, so other devices
    /// get them too. Before that, it makes another restore point. Returns how many were different.
    pub fn restore(
        &mut self,
        point: i64,
        keys: &BTreeSet<RecordKey>,
        time: TimeSource,
    ) -> Result<usize, Error> {
        let mut all = self.differences(point)?;
        all.retain(|d| keys.contains(&d.key));
        if all.is_empty() {
            return Ok(0);
        }
        self.local.mark(Some(Why::Restore));
        let restored = self.edit(|replica, op| {
            all.iter()
                .try_for_each(|d| become_like(replica, &d.key, d.then.clone(), op, time))
        });
        self.local.mark(None);
        restored.map(|()| all.len())
    }
}

/// Makes a record have just these fields, or deletes it.
pub fn become_like(
    replica: &mut Replica,
    key: &RecordKey,
    fields: Option<Fields>,
    op: &mut dyn FnMut() -> OpId,
    time: TimeSource,
) -> Result<(), EditError> {
    let now = replica.get(key).and_then(|state| state.values());
    let Some(mut fields) = fields else {
        return match now {
            Some(_) => replica.delete(key.clone(), op()),
            None => Ok(()),
        };
    };
    if let Some(now) = now {
        for name in now.keys().filter(|name| !fields.contains_key(*name)) {
            replica.clear_field(key.clone(), name, op(), time)?;
        }
        // Others may be changing the rest at this moment.
        fields.retain(|name, value| now.get(name) != Some(value));
        if fields.is_empty() {
            return Ok(());
        }
    }
    put_all(replica, key, fields, op, time)
}

/// Writes these fields, in several edits if one cannot hold them.
pub fn put_all(
    replica: &mut Replica,
    key: &RecordKey,
    fields: Fields,
    op: &mut dyn FnMut() -> OpId,
    time: TimeSource,
) -> Result<(), EditError> {
    match replica.put(key.clone(), fields.clone(), op(), time) {
        // A record can be larger than one edit may be.
        Err(EditError::TooLarge { .. }) if fields.len() > 1 => {
            fields.into_iter().try_for_each(|(name, value)| {
                let one = BTreeMap::from([(name, value)]);
                replica.put(key.clone(), one, op(), time)
            })
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use kybisis_core::ids::{ReplicaId, SnapshotId, VaultId};
    use kybisis_core::replica::View;
    use kybisis_core::sync::Cursor;

    use super::*;
    use crate::data::Held;
    use crate::http::random;

    type Content = BTreeMap<RecordKey, Fields>;

    const TIME: TimeSource = TimeSource {
        wall_ms: 1_800_000_000_000,
        offset_ms: None,
    };
    const START: u64 = 1_800_000_000_000 / DAY_MS * DAY_MS;

    fn content(data: &Data) -> Content {
        let view = data.client.replica.view().into_iter();
        view.filter_map(|(key, state)| Some((key, state.values()?)))
            .collect()
    }

    /// The content at a restore point, from what is there now.
    fn at(data: &Data, point: i64) -> Content {
        let mut content = content(data);
        for Difference { key, then, now } in data.differences(point).unwrap() {
            assert_eq!(content.remove(&key), now);
            if let Some(then) = then {
                content.insert(key, then);
            }
        }
        content
    }

    fn fields(all: &[(&str, &str)]) -> Fields {
        let all = all.iter();
        all.map(|(name, value)| ((*name).to_owned(), Value::text(*value)))
            .collect()
    }

    fn put(data: &mut Data, id: &str, all: &[(&str, &str)]) {
        let key = RecordKey::new("a", id);
        data.edit(|r, op| r.put(key, fields(all), op(), TIME))
            .unwrap();
    }

    fn all_keys(data: &Data, point: i64) -> BTreeSet<RecordKey> {
        let all = data.differences(point).unwrap().into_iter();
        all.map(|d| d.key).collect()
    }

    fn change(replica: &mut Replica, n: u64, op: OpId) -> Result<(), EditError> {
        let key = RecordKey::new(["a", "b"][(n % 2) as usize], (n / 2 % 6).to_string());
        let name = ["x", "y"][(n / 12 % 2) as usize];
        match n / 24 % 4 {
            0 => match replica.delete(key, op) {
                Err(EditError::NotLive) => Ok(()),
                other => other,
            },
            1 => match replica.clear_field(key, name, op, TIME) {
                Err(EditError::NotLive) => Ok(()),
                other => other,
            },
            _ => replica.put(key, fields(&[(name, &n.to_string())]), op, TIME),
        }
    }

    /// Whatever happens in between, a restore point gives what was there when it was made.
    #[test]
    fn every_point_gives_what_was_there() {
        let mut held = Held::in_memory().unwrap();
        let mut others = Replica::new(ReplicaId([7; 16]));
        let mut known: BTreeMap<i64, Content> = BTreeMap::new();
        let mut now_ms = START;
        let (mut most, mut made) = (0, 0);
        for step in 0..600 {
            let n = u64::from_be_bytes(random());
            now_ms = match n >> 32 & 63 {
                0 => now_ms - 5 * HOUR_MS,
                1 => now_ms + 9 * DAY_MS,
                k => now_ms + k * HOUR_MS / 16,
            };
            held.local.now_ms = Some(now_ms);
            let before = content(&held);
            let n = n & 0xffff_ffff;
            match n % 16 {
                0..8 => held.edit(|r, op| change(r, n >> 4, op())).unwrap(),
                8..13 => {
                    change(&mut others, n >> 4, OpId(random())).unwrap();
                    let own = held.client.replica.outbox().iter();
                    let changes: Vec<Change> = own
                        .chain(others.outbox())
                        .map(|p| p.change.clone())
                        .collect();
                    held.client.replica.receive(&changes, u64::MAX);
                    let keys = changes.into_iter().map(|c| c.key).collect();
                    held.save(Touched::Keys(keys)).unwrap();
                }
                13 => {
                    let points = held.points().unwrap();
                    if let Some(point) = points.get((n >> 4) as usize % points.len().max(1)) {
                        let keys = all_keys(&held, point.id);
                        assert_eq!(held.restore(point.id, &keys, TIME).unwrap(), keys.len());
                        assert_eq!(content(&held), known[&point.id]);
                    }
                }
                14 if step % 5 == 0 => {
                    held.connect(VaultId([1; 16]), n >> 4 & 1 == 0, &[])
                        .unwrap();
                    let view = View::default();
                    let (from, snapshot) = (Cursor([0; 16]), SnapshotId([2; 16]));
                    held.client
                        .adopt(VaultId([1; 16]), view, from, snapshot, TIME, &mut random);
                    held.save(Touched::All).unwrap();
                    held.disconnect().unwrap();
                }
                _ => held.save(Touched::All).unwrap(),
            }
            let points = held.points().unwrap();
            let newest = known.keys().next_back().copied().unwrap_or(0);
            for point in points.iter().filter(|p| p.id > newest) {
                made += 1;
                known.insert(point.id, before.clone());
            }
            most = most.max(points.len());
            assert!(points.len() <= MAX_POINTS);
            for point in points {
                assert_eq!(at(&held, point.id), known[&point.id], "step {step}");
            }
        }
        assert!(most > 20 && made > 2 * MAX_POINTS, "{most} {made}");
    }

    #[test]
    fn a_restore_changes_only_what_was_chosen() {
        let mut held = Held::in_memory().unwrap();
        held.local.now_ms = Some(START);
        put(&mut held, "changed", &[("x", "1"), ("same", "s")]);
        put(&mut held, "deleted", &[("x", "1")]);
        put(&mut held, "other", &[("x", "1")]);
        assert_eq!(held.points().unwrap().len(), 1);
        held.local.now_ms = Some(START + DAY_MS);
        put(&mut held, "changed", &[("x", "2"), ("added", "2")]);
        put(&mut held, "other", &[("x", "2")]);
        put(&mut held, "new", &[("x", "2")]);
        let gone = RecordKey::new("a", "deleted");
        held.edit(|r, op| r.delete(gone, op())).unwrap();

        let point = held.points().unwrap()[0];
        assert_eq!((point.at_ms, point.why), (START + DAY_MS, Why::Change));
        let mut keys = all_keys(&held, point.id);
        assert_eq!(keys.len(), 4);
        keys.remove(&RecordKey::new("a", "other"));
        let before = content(&held);
        let sent = held.client.replica.outbox().len();
        assert_eq!(held.restore(point.id, &keys, TIME).unwrap(), 3);
        let now = content(&held);
        let of = |id: &str| now.get(&RecordKey::new("a", id)).cloned();
        assert_eq!(of("changed"), Some(fields(&[("x", "1"), ("same", "s")])));
        assert_eq!(of("deleted"), Some(fields(&[("x", "1")])));
        assert_eq!(of("new"), None);
        assert_eq!(of("other"), Some(fields(&[("x", "2")])));
        assert!(held.client.replica.outbox().len() > sent, "others get it");
        // What is the same is not written again.
        let mut new = held.client.replica.outbox()[sent..].iter();
        assert!(new.all(|p| {
            p.change
                .state
                .fields()
                .is_none_or(|f| !f.contains_key("same"))
        }));

        // And back.
        let back = held.points().unwrap()[0];
        assert_eq!(back.why, Why::Restore);
        let keys = all_keys(&held, back.id);
        assert_eq!(held.restore(back.id, &keys, TIME).unwrap(), 3);
        assert_eq!(content(&held), before);
        // Nothing to do makes no point.
        let count = held.points().unwrap().len();
        assert_eq!(held.restore(back.id, &keys, TIME).unwrap(), 0);
        assert_eq!(held.points().unwrap().len(), count);
        assert!(held.restore(999, &keys, TIME).is_err());

        held.forget_points().unwrap();
        assert!(held.points().unwrap().is_empty());
        assert!(held.restore(back.id, &keys, TIME).is_err());
        assert_eq!(content(&held), before);
        // Numbers are never used again, so nobody restores something else by mistake.
        put(&mut held, "changed", &[("x", "3")]);
        assert!(held.points().unwrap()[0].id > back.id);
    }

    #[test]
    fn a_record_larger_than_one_edit_comes_back() {
        let mut held = Held::in_memory().unwrap();
        held.local.now_ms = Some(START);
        let long = "x".repeat(40_000);
        for name in ["one", "two", "three"] {
            put(&mut held, "large", &[(name, &long)]);
        }
        let before = content(&held);
        held.local.now_ms = Some(START + HOUR_MS);
        let key = RecordKey::new("a", "large");
        held.edit(|r, op| r.delete(key.clone(), op())).unwrap();
        let point = held.points().unwrap()[0].id;
        assert_eq!(held.restore(point, &[key].into(), TIME).unwrap(), 1);
        assert_eq!(content(&held), before);
    }

    #[test]
    fn points_survive_a_restart_a_new_vault_and_disconnecting() {
        let path = std::env::temp_dir().join(format!("kybisis-points-{:x?}", random::<8>()));
        let mut data = Data::create(&path).unwrap();
        data.local.now_ms = Some(START);
        put(&mut data, "mine", &[("x", "1")]);
        let before = content(&data);
        data.connect(VaultId([1; 16]), true, &[]).unwrap();
        assert!(content(&data).is_empty());
        data.disconnect().unwrap();
        drop(data);
        let mut data = Data::open(&path).unwrap();
        let points = data.points().unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].why, Why::Connect);
        let keys = all_keys(&data, points[0].id);
        assert_eq!(data.restore(points[0].id, &keys, TIME).unwrap(), 1);
        assert_eq!(content(&data), before);
        drop(data);

        // A file from before there were restore points.
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "DROP TABLE points; DROP TABLE past; DROP TABLE steps; PRAGMA user_version = 1;",
        )
        .unwrap();
        drop(db);
        for _ in 0..2 {
            let mut data = Data::open(&path).unwrap();
            assert_eq!(content(&data), before);
            data.local.mark(Some(Why::Import));
            put(&mut data, "mine", &[("x", "1")]);
        }
        let data = Data::open(&path).unwrap();
        assert_eq!(data.points().unwrap().len(), 2);
        drop(data);
        for end in ["", "-wal", "-shm"] {
            let mut file = path.clone().into_os_string();
            file.push(end);
            let _ = std::fs::remove_file(file);
        }
    }

    #[test]
    fn a_step_that_fails_makes_no_point() {
        let mut held = Held::in_memory().unwrap();
        put(&mut held, "mine", &[("x", "1")]);
        let unknown = RecordKey::new("a", "unknown");
        held.local.mark(Some(Why::Restore));
        assert!(held.edit(|r, op| r.delete(unknown, op())).is_err());
        assert!(held.points().unwrap().is_empty());
    }

    #[test]
    fn old_points_make_room() {
        let mut held = Held::in_memory().unwrap();
        let long = "x".repeat(60_000);
        for n in 0..70 {
            held.local.now_ms = Some(START + n * DAY_MS);
            put(
                &mut held,
                &(n % 10).to_string(),
                &[("x", &format!("{n}{long}"))],
            );
        }
        let points = held.points().unwrap();
        assert_eq!(points.len(), MAX_POINTS);
        for n in 70..76 {
            held.local.now_ms = Some(START + n * DAY_MS);
            held.edit(|r, op| {
                (0..100).try_for_each(|id| {
                    let key = RecordKey::new("a", id.to_string());
                    r.put(key, fields(&[("x", &format!("{n}{long}"))]), op(), TIME)
                })
            })
            .unwrap();
        }
        let bytes = |held: &Held| -> i64 {
            let all = "SELECT sum(length(change)) FROM past";
            held.local.db().query_row(all, [], |r| r.get(0)).unwrap()
        };
        let left = held.points().unwrap();
        assert!(left.len() < 10 && left.len() > 1, "{}", left.len());
        // What the newest one needs comes on top.
        assert!(bytes(&held) <= MAX_BYTES + 100 * 61_000);
    }
}
