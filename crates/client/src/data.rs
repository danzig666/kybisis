//! The content of one device, which its app and the exchange with the service share.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use kybisis_core::cbor::Value;
use kybisis_core::ids::{OpId, ReplicaId, VaultId};
use kybisis_core::replica::{EditError, RecordKey, Replica};
use kybisis_core::sync::Client;

use crate::history::Why;
use crate::http::{Error, random};
use crate::local::{Local, Touched};
use crate::steps::{self, Note};

/// The vault of a device that is not connected.
pub const NOWHERE: VaultId = VaultId([0; 16]);

/// What belongs to one vault and not to the device.
/// Remembers which vault the content comes from.
const LEFT: &str = "left";

const OF_VAULT: [&str; 8] = [
    "identity",
    "roster",
    "batch",
    "pages_root",
    "create",
    "decision",
    "synced",
    SHEET,
];

/// The recovery code, as [`crate::recovery`] writes it.
pub const SHEET: &str = "sheet";

/// The local copy, in memory and as stored.
#[derive(Debug)]
pub struct Data {
    pub client: Client,
    pub local: Local,
    /// What the app may see differently since it was shown last.
    unseen: Touched,
    /// `client` has something that could not be stored, and what is stored could not be read either.
    /// Nothing is stored until it can: that would keep a part of it.
    is_ahead: bool,
}

impl Data {
    fn new(client: Client, local: Local) -> Data {
        Data {
            client,
            local,
            unseen: Touched::All,
            is_ahead: false,
        }
    }

    fn fresh(mut local: Local) -> Result<Data, Error> {
        let client = Client::new(Replica::new(ReplicaId(random())), NOWHERE);
        local.save(&client, &Touched::All, &[])?;
        Ok(Data::new(client, local))
    }

    pub fn create(path: &Path) -> Result<Data, Error> {
        Data::fresh(Local::create(path)?)
    }

    pub fn open(path: &Path) -> Result<Data, Error> {
        let mut local = Local::open(path)?;
        Ok(Data::new(local.load()?, local))
    }

    pub fn save(&mut self, touched: Touched) -> Result<(), Error> {
        self.save_with(touched, &[])
    }

    fn save_with(&mut self, touched: Touched, meta: &[(&str, Option<&[u8]>)]) -> Result<(), Error> {
        let stored = match self.is_ahead {
            true => Err(Error::Local("an earlier change was not stored".to_owned())),
            false => self.local.save(&self.client, &touched, meta),
        };
        match stored {
            Ok(()) => self.see(touched),
            Err(_) => _ = self.go_back(),
        }
        stored
    }

    /// Takes the client back to what is stored. Whatever comes next must not build on what is not: the
    /// next step stores only its own changes, and a position after changes that are missing would lose
    /// them for good.
    fn go_back(&mut self) -> Result<(), Error> {
        self.is_ahead = true;
        self.unseen = Touched::All;
        self.client = self.local.load()?;
        self.is_ahead = false;
        Ok(())
    }

    fn catch_up(&mut self) -> Result<(), Error> {
        if self.is_ahead {
            self.go_back()
        } else {
            Ok(())
        }
    }

    fn see(&mut self, touched: Touched) {
        match (&mut self.unseen, touched) {
            (Touched::Keys(all), Touched::Keys(more)) => all.extend(more),
            (unseen, Touched::All) => *unseen = Touched::All,
            (Touched::All, _) => {}
        }
    }

    /// Makes several edits and stores them: all or none. `write` gets an operation ID for each.
    pub fn edit(
        &mut self,
        write: impl FnOnce(&mut Replica, &mut dyn FnMut() -> OpId) -> Result<(), EditError>,
    ) -> Result<(), Error> {
        self.catch_up()?;
        // Only those that are stored already. The new ones may have to be taken back.
        self.client.replica.join_drafts();
        let known = self.client.replica.outbox().len();
        let mut ops = Vec::new();
        let edited = write(&mut self.client.replica, &mut || {
            ops.push(OpId(random()));
            ops[ops.len() - 1]
        });
        let stored = edited.map_err(Error::from).and_then(|()| {
            let replica = &self.client.replica;
            // Edits are only added at the end.
            let (earlier, new) = replica.outbox().split_at(known);
            let keys: BTreeSet<_> = new.iter().map(|p| p.change.key.clone()).collect();
            let after = steps::seen(replica, replica.outbox(), keys.clone());
            let changes = steps::compare(steps::seen(replica, earlier, keys), &after, None);
            self.local.note(Note::Edited(changes));
            self.save(Touched::Keys(BTreeSet::new()))
        });
        if stored.is_err() {
            // An edit that was reported as failed must not be saved with the next one.
            for op in ops.into_iter().rev() {
                self.client.replica.withdraw(op);
            }
        }
        stored
    }

    /// Moves a device without a vault to `vault`, and stores `meta` with that. What the device has
    /// becomes part of the vault, unless it is to start `afresh`. Its deletions only count if it comes
    /// back to the vault that they were made in. If this fails, nothing changed.
    pub fn connect(
        &mut self,
        vault: VaultId,
        afresh: bool,
        meta: &[(&str, Option<&[u8]>)],
    ) -> Result<(), Error> {
        self.catch_up()?;
        if self.client.vault() != NOWHERE {
            return Err(Error::Invalid("it is connected already".to_owned()));
        }
        let is_back = self.local.get(LEFT)?.is_some_and(|left| left == vault.0);
        let mut meta = meta.to_vec();
        meta.push((LEFT, None));
        self.local.mark(Some(Why::Connect));
        if afresh {
            self.local.note(Note::Forget);
            self.client = Client::new(Replica::new(ReplicaId(random())), vault);
        } else {
            if !is_back {
                self.client.replica.leave_history(ReplicaId(random()));
            }
            self.client.follow(vault);
        }
        self.save_with(Touched::All, &meta)
    }

    /// Forgets the vault and its keys, and keeps the content.
    pub fn disconnect(&mut self) -> Result<(), Error> {
        self.catch_up()?;
        let left = self.client.vault();
        debug_assert!(left != NOWHERE);
        self.client.follow(NOWHERE);
        let mut meta = OF_VAULT.map(|key| (key, None)).to_vec();
        meta.push((LEFT, Some(&left.0[..])));
        self.save_with(Touched::Keys(BTreeSet::new()), &meta)
    }
}

/// A record as the app sees it.
#[derive(Debug, PartialEq)]
pub struct Item {
    pub id: String,
    pub fields: BTreeMap<String, Value>,
}

/// The live records of one collection by ID, in the order of the IDs.
pub type Items = BTreeMap<String, Arc<Item>>;

/// What an app sees. It never changes. Records that stay the same are the same objects in the next
/// one.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Content {
    collections: BTreeMap<String, Arc<Items>>,
}

impl Content {
    pub fn collection(&self, name: &str) -> Arc<Items> {
        self.collections.get(name).cloned().unwrap_or_default()
    }

    pub fn get(&self, collection: &str, id: &str) -> Option<&Arc<Item>> {
        self.collections.get(collection)?.get(id)
    }

    /// How many records there are, in all collections.
    pub fn count(&self) -> usize {
        self.collections.values().map(|items| items.len()).sum()
    }

    fn of(replica: &Replica) -> Content {
        let mut content = Content::default();
        for (key, state) in replica.view() {
            content.set(&key, state.values());
        }
        content
    }

    /// Returns whether that is a difference.
    fn set(&mut self, key: &RecordKey, fields: Option<BTreeMap<String, Value>>) -> bool {
        let known = self.get(&key.collection, &key.id);
        if known.map(|item| &item.fields) == fields.as_ref() {
            return false;
        }
        let items = self.collections.entry(key.collection.clone()).or_default();
        let items = Arc::make_mut(items);
        match fields {
            Some(fields) => {
                let id = key.id.clone();
                items.insert(id.clone(), Arc::new(Item { id, fields }));
            }
            None => {
                items.remove(&key.id);
                if items.is_empty() {
                    self.collections.remove(&key.collection);
                }
            }
        }
        true
    }

    /// Takes over from `other` whatever is different, and leaves the rest as the same objects.
    fn become_like(&mut self, other: Content) -> bool {
        let mut changed = false;
        let old: Vec<_> = self
            .keys()
            .filter(|key| other.get(&key.collection, &key.id).is_none())
            .collect();
        for key in old {
            changed |= self.set(&key, None);
        }
        for key in other.keys() {
            let item = other.get(&key.collection, &key.id);
            changed |= self.set(&key, item.map(|item| item.fields.clone()));
        }
        changed
    }

    fn keys(&self) -> impl Iterator<Item = RecordKey> + '_ {
        self.collections
            .iter()
            .flat_map(|(name, items)| items.keys().map(move |id| RecordKey::new(name, id)))
    }
}

/// What an app can look at without waiting for anyone.
#[derive(Clone, Debug, Default)]
pub struct Shown {
    pub content: Arc<Content>,
    /// Edits that are not confirmed yet.
    pub pending: usize,
    /// Pages of a full copy that have arrived, and how many there are.
    pub progress: Option<(usize, usize)>,
    /// Records with an edit that is not confirmed yet.
    waiting: BTreeSet<RecordKey>,
}

impl Shown {
    fn update(&mut self, data: &mut Data) -> bool {
        let replica = &data.client.replica;
        let unseen = std::mem::replace(&mut data.unseen, Touched::Keys(BTreeSet::new()));
        let waiting: BTreeSet<_> = replica
            .outbox()
            .iter()
            .map(|p| p.change.key.clone())
            .collect();
        let content = Arc::make_mut(&mut self.content);
        let mut changed = match unseen {
            Touched::All => content.become_like(Content::of(replica)),
            Touched::Keys(mut keys) => {
                // Edits come and go without being named.
                keys.append(&mut self.waiting);
                keys.extend(waiting.iter().cloned());
                keys.iter().fold(false, |changed, key| {
                    let fields = replica.get(key).and_then(|state| state.values());
                    content.set(key, fields) || changed
                })
            }
        };
        self.waiting = waiting;
        let now = (replica.outbox().len(), data.client.progress());
        changed |= (self.pending, self.progress) != now;
        (self.pending, self.progress) = now;
        changed
    }
}

/// Where the data is while no exchange computes something from it. That is nearly always: it is
/// there while an answer is awaited and between the exchanges. An app can edit it there.
#[derive(Default)]
pub struct Shared {
    slot: Mutex<Slot>,
    returned: Condvar,
    /// For an app. Without one, nobody looks.
    shown: Option<Mutex<Shown>>,
    changed: Option<Box<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
struct Slot {
    data: Option<Data>,
    /// The app has closed it. Nothing comes back, and nobody waits for it.
    is_closed: bool,
}

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Shared(..)")
    }
}

const NO_PANIC: &str = "nobody panics holding it";

impl Shared {
    /// For an app. `changed` is called when it can see something new, from any thread, and without
    /// holding anything up here.
    pub fn new(mut data: Data, changed: impl Fn() + Send + Sync + 'static) -> Shared {
        let mut shown = Shown::default();
        shown.update(&mut data);
        Shared {
            slot: Mutex::new(Slot {
                data: Some(data),
                is_closed: false,
            }),
            returned: Condvar::new(),
            shown: Some(Mutex::new(shown)),
            changed: Some(Box::new(changed)),
        }
    }

    pub fn shown(&self) -> Shown {
        let shown = self.shown.as_ref().map(|s| s.lock().expect(NO_PANIC));
        shown.map(|s| s.clone()).unwrap_or_default()
    }

    fn show(&self, data: &mut Data) -> bool {
        let Some(shown) = &self.shown else {
            return false;
        };
        // Whoever has the data is the only one who writes here, so readers need not wait for this.
        let mut next = shown.lock().expect(NO_PANIC).clone();
        let changed = next.update(data);
        *shown.lock().expect(NO_PANIC) = next;
        changed
    }

    fn call(&self, changed: bool) {
        if let (true, Some(call)) = (changed, &self.changed) {
            call();
        }
    }

    fn put(&self, mut data: Data) {
        let changed = self.show(&mut data);
        {
            let mut slot = self.slot.lock().expect(NO_PANIC);
            if !slot.is_closed {
                slot.data = Some(data);
            }
        }
        self.returned.notify_all();
        self.call(changed);
    }

    /// Lets go of the file, at the latest when an exchange returns it.
    pub fn close(&self) {
        let mut slot = self.slot.lock().expect(NO_PANIC);
        slot.is_closed = true;
        slot.data = None;
        self.returned.notify_all();
    }

    /// The slot with the data in it, unless it is closed. Waits until whoever has it is done.
    fn full(&self) -> MutexGuard<'_, Slot> {
        let slot = self.slot.lock().expect(NO_PANIC);
        let empty = |slot: &mut Slot| slot.data.is_none() && !slot.is_closed;
        self.returned.wait_while(slot, empty).expect(NO_PANIC)
    }

    /// An app closes it only after the exchange has ended.
    fn take(&self) -> Data {
        self.full().data.take().expect("it is open")
    }

    /// Uses the data where it is. Only for edits: an exchange that is waiting for an answer relies
    /// on everything else.
    pub fn with<T>(&self, run: impl FnOnce(&mut Data) -> T) -> Result<T, Error> {
        let mut slot = self.full();
        // Only closing takes the data away for good.
        let data = slot.data.as_mut().ok_or(Error::Interrupted)?;
        let result = run(data);
        let changed = self.show(data);
        drop(slot);
        self.call(changed);
        Ok(result)
    }
}

/// The data in the hands of a session.
#[derive(Debug)]
pub struct Held {
    data: Option<Data>,
    shared: Arc<Shared>,
}

impl Held {
    /// Takes the data out of `shared`.
    pub fn new(shared: &Arc<Shared>) -> Held {
        Held {
            data: Some(shared.take()),
            shared: shared.clone(),
        }
    }

    /// For a program without an app that wants to edit at the same time.
    fn alone(data: Data) -> Held {
        Held {
            data: Some(data),
            shared: Arc::default(),
        }
    }

    pub fn create(path: &Path) -> Result<Held, Error> {
        Ok(Held::alone(Data::create(path)?))
    }

    pub fn open(path: &Path) -> Result<Held, Error> {
        Ok(Held::alone(Data::open(path)?))
    }

    pub fn in_memory() -> Result<Held, Error> {
        Ok(Held::alone(Data::fresh(Local::in_memory()?)?))
    }

    pub fn lend(&mut self) {
        self.shared.put(self.data.take().expect("not lent already"));
    }

    pub fn take_back(&mut self) {
        self.data = Some(self.shared.take());
    }
}

impl Drop for Held {
    /// Leaves it to the app, also if something here has failed.
    fn drop(&mut self) {
        if let Some(data) = self.data.take() {
            // Nobody may be there any more. Then it goes away with `shared`.
            self.shared.put(data);
        }
    }
}

impl Deref for Held {
    type Target = Data;
    fn deref(&self) -> &Data {
        self.data.as_ref().expect("not lent")
    }
}

impl DerefMut for Held {
    fn deref_mut(&mut self) -> &mut Data {
        self.data.as_mut().expect("not lent")
    }
}

#[cfg(test)]
mod tests {
    use kybisis_core::hlc::TimeSource;
    use kybisis_core::ids::SnapshotId;
    use kybisis_core::replica::{Change, View};
    use kybisis_core::sync::Cursor;

    use super::*;

    const TIME: TimeSource = TimeSource {
        wall_ms: 1_800_000_000_000,
        offset_ms: None,
    };

    fn write(replica: &mut Replica, n: u64, op: OpId) -> Result<(), EditError> {
        let key = RecordKey::new(["a", "b"][(n % 2) as usize], (n / 2 % 5).to_string());
        match n / 10 % 3 {
            0 => match replica.delete(key, op) {
                Err(EditError::NotLive) => Ok(()),
                other => other,
            },
            _ => {
                let value = Value::text(n.to_string());
                replica.put(key, BTreeMap::from([("n".to_owned(), value)]), op, TIME)
            }
        }
    }

    /// What is shown is put together from differences. It has to be what the whole gives.
    #[test]
    fn what_is_shown_is_what_is_there() {
        let shared = Arc::new(Shared::new(
            Held::in_memory().unwrap().data.take().unwrap(),
            || {},
        ));
        let mut others = Replica::new(ReplicaId([7; 16]));
        for _ in 0..300 {
            let n = u64::from_be_bytes(random());
            if n % 4 > 0 {
                let edit = |data: &mut Data| data.edit(|r, op| write(r, n >> 8, op()));
                shared.with(edit).unwrap().unwrap();
            } else {
                let mut held = Held::new(&shared);
                write(&mut others, n >> 8, OpId(random())).unwrap();
                let mut changes: Vec<Change> =
                    others.outbox().iter().map(|p| p.change.clone()).collect();
                if n >> 4 & 1 == 0 {
                    let own = held.client.replica.outbox();
                    changes.extend(own.iter().map(|p| p.change.clone()));
                }
                held.client.replica.receive(&changes, u64::MAX);
                let keys = changes.into_iter().map(|c| c.key).collect();
                held.save(Touched::Keys(keys)).unwrap();
            }
            let shown = shared.shown();
            shared
                .with(|data| {
                    assert_eq!(*shown.content, Content::of(&data.client.replica));
                    assert_eq!(shown.pending, data.client.replica.outbox().len());
                })
                .unwrap();
        }
    }

    #[test]
    fn connecting_keeps_the_content_or_replaces_it() {
        let vault = VaultId([1; 16]);
        for afresh in [false, true] {
            let mut held = Held::in_memory().unwrap();
            held.edit(|r, op| write(r, 10, op())).unwrap();
            held.connect(vault, afresh, &[("identity", Some(b"x"))])
                .unwrap();
            assert_eq!(held.client.replica.view().len(), usize::from(!afresh));
            assert!(held.connect(vault, false, &[]).is_err());
            // What was confirmed there has to get into the next vault too.
            let mut ids = random;
            held.client.adopt(
                vault,
                View::default(),
                Cursor([0; 16]),
                SnapshotId([2; 16]),
                TIME,
                &mut ids,
            );
            held.disconnect().unwrap();
            assert_eq!(held.local.get("identity").unwrap(), None);
            assert_eq!(held.client.vault(), NOWHERE);
            assert_eq!(held.client.replica.view().len(), usize::from(!afresh));
        }
    }

    #[test]
    fn a_refused_batch_leaves_nothing_behind() {
        let mut held = Held::in_memory().unwrap();
        held.edit(|r, op| write(r, 10, op())).unwrap();
        let before = held.client.replica.view();
        let failed = held.edit(|r, op| {
            write(r, 11, op())?;
            r.delete(RecordKey::new("a", "unknown"), op())
        });
        assert!(failed.is_err());
        assert_eq!(held.client.replica.view(), before);
        // Edits of one record take one place while nobody has seen them.
        for n in [10, 20, 40, 50, 10] {
            held.edit(|r, op| write(r, n, op())).unwrap();
        }
        assert!(held.client.replica.outbox().len() <= 2);
    }
}
