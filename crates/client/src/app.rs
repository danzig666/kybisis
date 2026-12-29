//! What a native app uses. Everything works at once and without a network. Connecting to other
//! devices is up to the user, and what is here already goes along.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kybisis_core::cbor::Value;
use kybisis_core::connect::{ANY, Granted, Held as Vault, Holding, Introduction};
use kybisis_core::delivery::DeliveryKey;
use kybisis_core::hlc::{EARLIEST_PLAUSIBLE_MS, TimeSource};
use kybisis_core::ids::OpId;
use kybisis_core::replica::{EditError, RecordKey, Replica};
use kybisis_core::roster::Roster;
use kybisis_core::sync::Status as Link;
use kybisis_core::wire::Usage;

use crate::connecting::{Connecting, Flow};
use crate::data::{Content, Data, Held, Item, Items, NOWHERE, Shared};
use crate::history::{Difference, Point};
use crate::http::{Dial, Error, Interrupt, Offset, random, time, wall_ms};
use crate::moving::Moved;
use crate::recovery::{NewSheet, held};
use crate::session::{Entrance, Outcome, Session, not_connected};
use crate::steps::Recent;
use crate::transport::{Transport, default_transport};

/// The service answers a wait after this many seconds at the latest.
const WAIT_S: u64 = 50;
const FIRST_PAUSE: Duration = Duration::from_secs(1);
/// After failures, also those that only a person can resolve.
const LONGEST_PAUSE: Duration = Duration::from_secs(15 * 60);
/// So many rounds may follow each other without a pause.
const QUICK_ROUNDS: u32 = 10;
/// Between looks at what others changed, unless the app is live and visible.
const REST: Duration = Duration::from_secs(60 * 60);
/// The same while the vault moves, which takes a moment.
const MOVE_PAUSE: Duration = Duration::from_secs(60);
/// How exactly "when this device last had everything" is known after a restart.
const NOTE_MS: u64 = 10 * 60 * 1000;

/// How to open an app's content.
#[derive(Clone)]
pub struct Options {
    /// The local copy. It is created if there is none. It contains the keys of the vault, so it
    /// belongs where other programs and users cannot read it.
    pub path: PathBuf,
    /// The app's name for itself in reverse domain style. It must never change.
    pub app: String,
    /// What other devices call this one.
    pub device_name: String,
    /// Where codes for connecting are exchanged, such as `https://sync.example.org`.
    pub relay: Option<String>,
    /// The password of that service, if the app knows it. Then the user of the first device is not
    /// asked. Whoever has the app can find it there, so it only keeps out those who do not.
    pub password: Option<String>,
    /// Whether anyone in the room can use this device, such as a television. If two new devices
    /// connect, the other one gets to manage them, unless both are shared.
    pub is_shared: bool,
    /// Whether changes from other devices arrive within a second while the app is visible. A request then stays
    /// open all the time. Otherwise the app looks when it opens, becomes visible or changes
    /// something, and about once an hour.
    pub is_live: bool,
    /// The program's own network stack.
    pub transport: Option<Arc<dyn Transport>>,
}

impl Options {
    pub fn new(path: impl Into<PathBuf>, app: &str) -> Options {
        Options {
            path: path.into(),
            app: app.to_owned(),
            device_name: String::new(),
            relay: None,
            password: None,
            is_shared: false,
            is_live: false,
            transport: None,
        }
    }
}

impl fmt::Debug for Options {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Options({}, {})", self.app, self.path.display())
    }
}

/// What to tell the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Not connected to other devices.
    Local,
    Syncing,
    Current,
    Offline,
    /// There is a network, but the service does not answer.
    Unavailable,
    /// This device's date is wrong, so that no secure connection is possible.
    Clock,
    /// The vault is full. Edits stay here.
    Full,
    /// The service was restored from a backup, or lost the vault. An administrator has to confirm.
    Restored,
    Removed,
    /// The device cannot store anything more.
    Storage,
    /// Something is wrong that waiting does not resolve. See [`Status::error`].
    Failing,
    /// The vault is moving to another service. Edits stay here until it has arrived.
    Moving,
}

#[derive(Clone, Debug)]
pub struct Status {
    pub state: State,
    /// Edits that are stored here and not known to be at the service.
    pub pending: usize,
    pub is_connected: bool,
    pub is_admin: bool,
    /// When this device last had everything, by its own clock.
    pub synced_ms: Option<u64>,
    /// Parts of the first copy that have arrived, and how many there are.
    pub progress: Option<(usize, usize)>,
    pub error: Option<Error>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Identifies the device in calls to [`App`].
    pub key: [u8; 32],
    pub name: String,
    pub is_admin: bool,
    pub is_this: bool,
}

#[derive(Debug)]
enum Edit {
    Put(BTreeMap<String, Value>),
    Patch(BTreeMap<String, Value>),
    Recreate(BTreeMap<String, Value>),
    Clear(String),
    Delete,
}

/// Collects edits that are stored together, or not at all.
#[derive(Debug, Default)]
pub struct Batch(Vec<(RecordKey, Edit)>);

impl Batch {
    /// Creates a record, changes the named fields, or brings a deleted record back.
    pub fn put(&mut self, collection: &str, id: &str, fields: BTreeMap<String, Value>) {
        self.add(collection, id, Edit::Put(fields));
    }

    /// Changes the named fields. The record must exist.
    pub fn patch(&mut self, collection: &str, id: &str, fields: BTreeMap<String, Value>) {
        self.add(collection, id, Edit::Patch(fields));
    }

    /// Brings a deleted record back.
    pub fn recreate(&mut self, collection: &str, id: &str, fields: BTreeMap<String, Value>) {
        self.add(collection, id, Edit::Recreate(fields));
    }

    /// Removes one field. The record must exist.
    pub fn clear_field(&mut self, collection: &str, id: &str, field: &str) {
        self.add(collection, id, Edit::Clear(field.to_owned()));
    }

    /// The record must exist.
    pub fn delete(&mut self, collection: &str, id: &str) {
        self.add(collection, id, Edit::Delete);
    }

    fn add(&mut self, collection: &str, id: &str, edit: Edit) {
        self.0.push((RecordKey::new(collection, id), edit));
    }

    fn apply(
        self,
        replica: &mut Replica,
        op: &mut dyn FnMut() -> OpId,
        time: TimeSource,
    ) -> Result<(), EditError> {
        self.0.into_iter().try_for_each(|(key, edit)| match edit {
            Edit::Put(fields) => replica.put(key, fields, op(), time),
            Edit::Patch(fields) => replica.patch(key, fields, op(), time),
            Edit::Recreate(fields) => replica.recreate(key, fields, op(), time),
            Edit::Clear(field) => replica.clear_field(key, &field, op(), time),
            Edit::Delete => replica.delete(key, op()),
        })
    }
}

/// The connection as the app sees it. The worker writes it after every step.
#[derive(Clone)]
struct Connection {
    origin: String,
    app: String,
    vault: Vault,
    key: [u8; 32],
    roster: Roster,
    offset: Offset,
    /// The vault does not know this device any more.
    is_removed: bool,
}

impl Connection {
    fn of(session: &Session, is_removed: bool) -> Connection {
        Connection {
            origin: session.origin().to_owned(),
            app: session.app().to_owned(),
            vault: Vault {
                vault: session.place.vault,
                generation: session.place.generation,
                gives: session.is_admin().then_some(false),
            },
            key: session.device(),
            roster: session.roster.clone(),
            offset: session.http.offset.clone(),
            is_removed,
        }
    }

    fn is_admin(&self) -> bool {
        self.vault.gives.is_some()
    }
}

#[derive(Clone)]
enum Heard {
    /// It is under way, and may take a while.
    Busy,
    Result(Outcome),
    Error(Error),
}

#[derive(Default)]
struct Front {
    connection: Option<Connection>,
    heard: Option<Heard>,
    synced_ms: Option<u64>,
}

type Command = Box<dyn FnOnce(&mut Worker) + Send>;

/// Commands for the worker, or `None` when it does not take any more.
type Queue = Mutex<Option<VecDeque<Command>>>;

pub(crate) struct Inner {
    pub options: Options,
    /// Without anything that ends its requests.
    pub dial: Dial,
    pub shared: Arc<Shared>,
    front: Mutex<Front>,
    queue: Queue,
    /// Ends what the worker waits for.
    pub interrupt: Interrupt,
    visible: AtomicBool,
    online: AtomicBool,
    news: Arc<News>,
    flow: Mutex<Weak<Flow>>,
}

/// Counts changes that an app may want to show.
struct News {
    count: Mutex<u64>,
    came: Condvar,
    call: Box<dyn Fn() + Send + Sync>,
}

const NO_PANIC: &str = "nobody panics holding it";

impl News {
    fn tell(&self) {
        self.wake();
        (self.call)();
    }

    /// Only those who wait. The app need not hear of what it did itself.
    fn wake(&self) {
        *self.count.lock().expect(NO_PANIC) += 1;
        self.came.notify_all();
    }
}

/// An app's content, and its connection to other devices. Copies of it are the same.
///
/// Reading never waits. An edit is stored on this device when its call returns, which takes as long
/// as the device needs to store something. Calls that say so wait for the network; they belong on a
/// thread that nobody looks at.
#[derive(Clone)]
pub struct App {
    pub(crate) inner: Arc<Inner>,
    closer: Arc<Closer>,
}

impl fmt::Debug for App {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "App({:?})", self.inner.options)
    }
}

/// Goes away with the last copy of the app.
struct Closer {
    inner: Arc<Inner>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for Closer {
    fn drop(&mut self) {
        self.close();
    }
}

impl Closer {
    fn close(&self) {
        let Some(worker) = self.worker.lock().expect(NO_PANIC).take() else {
            return;
        };
        let flow = self.inner.flow.lock().expect(NO_PANIC).upgrade();
        if let Some(flow) = flow {
            flow.end();
        }
        self.inner.interrupt.stop();
        // The app may do this when it is told about something, on that thread.
        if worker.thread().id() != std::thread::current().id() {
            let _ = worker.join();
        }
        self.inner.shared.close();
        self.inner.news.wake();
    }
}

impl App {
    /// Opens what is stored on this device. It does not wait for the network.
    ///
    /// `changed` is called when there is something new to see, from any thread and also during calls
    /// to this object. It should only wake up whoever draws. Those who prefer to ask can use
    /// [`App::version`].
    pub fn open(
        options: Options,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Result<App, Error> {
        let bad = options.app.is_empty()
            || options.app.len() > 128
            || options.app.contains(char::is_whitespace);
        if bad {
            return Err(Error::Invalid(
                "the app needs a name without spaces".to_owned(),
            ));
        }
        let network = match &options.transport {
            Some(transport) => transport.clone(),
            None => default_transport()?,
        };
        let dial = Dial::new(network);
        let interrupt = Interrupt::default();
        let data = if options.path.exists() {
            Data::open(&options.path)?
        } else {
            Data::create(&options.path)?
        };
        let is_connected = data.local.get("identity")?.is_some();
        let synced = data.local.get("synced")?;
        let synced_ms = synced.and_then(|b| Some(u64::from_be_bytes(b.try_into().ok()?)));

        let news = Arc::new(News {
            count: Mutex::new(0),
            came: Condvar::new(),
            call: Box::new(changed),
        });
        let tell = news.clone();
        let shared = Arc::new(Shared::new(data, move || tell.tell()));
        let (mut session, mut is_removed) = (None, false);
        if is_connected {
            let mut opened = Session::resume(&dial.until(&interrupt), Held::new(&shared))?;
            if options.app != ANY && opened.app() != options.app {
                return Err(Error::Invalid(format!(
                    "the local copy belongs to {}",
                    opened.app()
                )));
            }
            is_removed = opened.data.client.status() == Link::Disconnected;
            opened.data.lend();
            session = Some(opened);
        }
        let inner = Arc::new(Inner {
            options,
            dial,
            shared,
            front: Mutex::new(Front {
                synced_ms,
                ..Front::default()
            }),
            queue: Mutex::new(Some(VecDeque::new())),
            interrupt,
            visible: AtomicBool::new(true),
            online: AtomicBool::new(true),
            news,
            flow: Mutex::default(),
        });
        let mut worker = Worker {
            inner: inner.clone(),
            session,
            first: true,
            is_removed,
        };
        worker.publish();
        let worker = std::thread::Builder::new()
            .name("kybisis".to_owned())
            .spawn(move || worker.run())
            .map_err(|e| Error::Local(e.to_string()))?;
        Ok(App {
            closer: Arc::new(Closer {
                inner: inner.clone(),
                worker: Mutex::new(Some(worker)),
            }),
            inner,
        })
    }

    /// Ends the synchronization and lets go of the local copy. Without this call, that happens when
    /// the last copy of this object goes away. Calls that wait, on other threads, return. Reading
    /// still works afterwards.
    pub fn close(&self) {
        self.closer.close();
    }

    // Content ----------------------------------------------------------------------------------

    /// Everything as it is now.
    pub fn content(&self) -> Arc<Content> {
        self.inner.shared.shown().content
    }

    /// The live records of a collection, in the order of their IDs.
    pub fn list(&self, collection: &str) -> Arc<Items> {
        self.content().collection(collection)
    }

    pub fn get(&self, collection: &str, id: &str) -> Option<Arc<Item>> {
        self.content().get(collection, id).cloned()
    }

    /// Several edits as one step: all are stored or none. What `write` reads from this object does
    /// not have the edits of the batch yet.
    pub fn batch(&self, write: impl FnOnce(&mut Batch)) -> Result<(), Error> {
        let mut batch = Batch::default();
        write(&mut batch);
        if batch.0.is_empty() {
            return Ok(());
        }
        let time = self.inner.time();
        self.inner
            .shared
            .with(|data| data.edit(|replica, op| batch.apply(replica, op, time)))??;
        // It should not have to wait for news from others.
        self.inner.interrupt.interrupt();
        Ok(())
    }

    /// Creates a record, changes the named fields, or brings a deleted record back.
    pub fn put(
        &self,
        collection: &str,
        id: &str,
        fields: BTreeMap<String, Value>,
    ) -> Result<(), Error> {
        self.batch(|b| b.put(collection, id, fields))
    }

    /// Changes the named fields. The record must exist.
    pub fn patch(
        &self,
        collection: &str,
        id: &str,
        fields: BTreeMap<String, Value>,
    ) -> Result<(), Error> {
        self.batch(|b| b.patch(collection, id, fields))
    }

    /// Removes one field. The record must exist.
    pub fn clear_field(&self, collection: &str, id: &str, field: &str) -> Result<(), Error> {
        self.batch(|b| b.clear_field(collection, id, field))
    }

    /// The record must exist.
    pub fn delete(&self, collection: &str, id: &str) -> Result<(), Error> {
        self.batch(|b| b.delete(collection, id))
    }

    // Recently changed -------------------------------------------------------------------------

    /// The last steps of this device, the newest first: what was edited here, and which edits from
    /// here were replaced by those of other devices. It keeps up to 100 of them.
    pub fn recent(&self, limit: usize) -> Result<Vec<Recent>, Error> {
        self.inner.shared.with(|data| data.recent(limit))?
    }

    /// Takes back one step of [`App::recent`], or the newest edit. This is a new edit like any other,
    /// so it can be taken back too. Only fields that the step had changed get their earlier values.
    pub fn undo(&self, step: Option<i64>) -> Result<(), Error> {
        let time = self.inner.time();
        self.inner.shared.with(|data| data.undo(step, time))??;
        self.inner.interrupt.interrupt();
        Ok(())
    }

    // Earlier times ----------------------------------------------------------------------------

    /// Earlier times whose content can be restored, the newest first. This device makes them by
    /// itself: before the first change of an hour, wherever that comes from, and before connecting
    /// and restoring. Other devices have their own.
    pub fn points(&self) -> Result<Vec<Point>, Error> {
        self.inner.shared.with(|data| data.points())?
    }

    /// The records that were different at a restore point, in the order of collections and IDs.
    pub fn differences(&self, point: i64) -> Result<Vec<Difference>, Error> {
        self.inner.shared.with(|data| data.differences(point))?
    }

    /// Makes these records what they were at a restore point: changes them back, brings them back
    /// or deletes them. The rest stays as it is. Like any edit it reaches the other devices, and it
    /// can be taken back with the restore point that this makes before. Returns how many records
    /// were different.
    pub fn restore(&self, point: i64, keys: &BTreeSet<RecordKey>) -> Result<usize, Error> {
        let time = self.inner.time();
        let restored = self
            .inner
            .shared
            .with(|data| data.restore(point, keys, time))??;
        self.inner.interrupt.interrupt();
        Ok(restored)
    }

    /// Forgets all restore points of this device, and with them what was deleted.
    pub fn forget_points(&self) -> Result<(), Error> {
        self.inner.shared.with(Data::forget_points)?
    }

    // What is going on -------------------------------------------------------------------------

    /// Rises when there is something new to see, in the content or in the status.
    pub fn version(&self) -> u64 {
        *self.inner.news.count.lock().expect(NO_PANIC)
    }

    /// Waits until [`App::version`] is not `seen` any more, for `time` at most.
    pub fn wait_for_news(&self, seen: u64, time: Duration) -> u64 {
        let count = self.inner.news.count.lock().expect(NO_PANIC);
        let same = |count: &mut u64| *count == seen;
        let result = self.inner.news.came.wait_timeout_while(count, time, same);
        *result.expect(NO_PANIC).0
    }

    pub fn status(&self) -> Status {
        self.inner.status()
    }

    /// The vault's devices as last seen. Empty while this one is not connected.
    pub fn devices(&self) -> Vec<DeviceInfo> {
        let Some(connection) = self.inner.connection() else {
            return Vec::new();
        };
        let own = connection.key;
        let devices = connection.roster.devices.into_iter();
        devices
            .map(|d| DeviceInfo {
                is_this: d.key == own,
                key: d.key,
                name: d.name,
                is_admin: d.is_admin,
            })
            .collect()
    }

    /// Whether someone may be looking. At first it is so. An app that becomes visible looks for
    /// changes at once, and a live one waits for them only while it is visible.
    pub fn set_visible(&self, visible: bool) {
        self.inner.visible.store(visible, Ordering::Relaxed);
        if visible || self.inner.options.is_live {
            self.inner.interrupt.interrupt();
        }
    }

    /// Whether there is a network, if the program knows that. At first it is so. A change ends the
    /// pause after a failure.
    pub fn set_online(&self, online: bool) {
        self.inner.online.store(online, Ordering::Relaxed);
        self.inner.interrupt.interrupt();
        self.inner.news.tell();
    }

    // The connection ---------------------------------------------------------------------------

    /// Starts to connect this device with others. An earlier attempt ends.
    pub fn connect(&self) -> Connecting {
        let flow = Flow::new(self.inner.clone());
        let mut present = self.inner.flow.lock().expect(NO_PANIC);
        let earlier = std::mem::replace(&mut *present, Arc::downgrade(&flow));
        drop(present);
        if let Some(earlier) = earlier.upgrade() {
            earlier.end();
        }
        Connecting::new(flow)
    }

    /// Synchronizes now, and waits for that. The app does so by itself too.
    pub fn sync(&self) -> Result<Status, Error> {
        self.inner.call(Worker::sync)?;
        // Closing the app may have cut it short.
        if self.inner.interrupt.is_stopped() {
            return Err(Error::Interrupted);
        }
        Ok(self.status())
    }

    /// Takes a device out of the vault. It keeps what it has, and gets nothing that is written from
    /// now on. Only for administrators. Waits for the network.
    pub fn remove_device(&self, key: [u8; 32]) -> Result<(), Error> {
        self.inner.call(move |worker| {
            worker.work(|session| session.remove(&key))?;
            worker.sync();
            Ok(())
        })?
    }

    /// The present recovery sheet, to show it whenever the user wants. None if there is none, or if
    /// this device cannot know it, because another one made it: see [`App::has_recovery_sheet`].
    pub fn recovery_sheet(&self) -> Result<Option<NewSheet>, Error> {
        let Some(connection) = self.inner.connection().filter(Connection::is_admin) else {
            return Ok(None);
        };
        let Some(sheet) = connection.roster.sheet.clone() else {
            return Ok(None);
        };
        let code = self.inner.shared.with(|data| held(&data.local, &sheet))??;
        Ok(code.map(|code| NewSheet::of(&connection.origin, code)))
    }

    /// Makes a recovery sheet. An earlier one stops working, so ask the user first if there is one.
    /// Waits for the network.
    pub fn new_recovery_sheet(&self) -> Result<NewSheet, Error> {
        self.inner
            .call(|worker| worker.work(Session::new_recovery))?
    }

    /// Makes the recovery sheet useless. Returns whether there was one. Waits for the network.
    pub fn remove_recovery_sheet(&self) -> Result<bool, Error> {
        self.inner
            .call(|worker| worker.work(Session::remove_recovery))?
    }

    pub fn has_recovery_sheet(&self) -> bool {
        let connection = self.inner.connection();
        connection.is_some_and(|c| c.roster.sheet.is_some())
    }

    /// The user says that a service which was restored from a backup has the right copy. Waits for
    /// the network.
    pub fn confirm_restored(&self) -> Result<(), Error> {
        self.inner.call(|worker| {
            worker.work(Session::confirm)?;
            worker.sync();
            Ok(())
        })?
    }

    /// Moves the vault to another service, and all devices with it. `link` is a setup link from its
    /// operator, or its address if anyone can create a vault there. Only for administrators. Waits for
    /// the network, for as long as copying takes.
    ///
    /// If this fails, the vault is still here or on its way. This device goes on by itself while it says
    /// [`State::Moving`], otherwise with [`App::resume_move`]. There is no recovery sheet at the other
    /// service. Offer a new one.
    pub fn move_to(&self, link: &str) -> Result<Moved, Error> {
        let link = link.to_owned();
        self.moving(move |session| session.move_to(&link))
    }

    /// Goes on with a move that was interrupted, also one that another administrator began.
    pub fn resume_move(&self) -> Result<Moved, Error> {
        self.moving(Session::resume_move)
    }

    /// Gives a move up. It may be too late for that, see the result.
    pub fn cancel_move(&self) -> Result<Moved, Error> {
        self.moving(Session::cancel_move)
    }

    fn moving(
        &self,
        run: impl FnOnce(&mut Session) -> Result<Moved, Error> + Send + 'static,
    ) -> Result<Moved, Error> {
        self.inner.call(|worker| {
            let result = worker.work(run);
            worker.sync();
            result
        })?
    }

    /// Asks the service how full the vault is. Waits for the network.
    pub fn usage(&self) -> Result<Usage, Error> {
        self.inner.call(|worker| worker.work(Session::usage))?
    }

    /// The app that the content belongs to. For [`ANY`] in the options, that is known once this device
    /// is connected.
    pub fn app(&self) -> String {
        self.inner.app()
    }

    /// The service that has the vault, also if this device was removed from it.
    pub fn service(&self) -> Option<String> {
        let front = self.inner.front();
        front.connection.as_ref().map(|c| c.origin.clone())
    }

    /// Forgets the vault. The content stays here, and the other devices keep theirs.
    pub fn disconnect(&self) -> Result<(), Error> {
        self.inner.call(Worker::leave)?
    }
}

impl Inner {
    fn front(&self) -> MutexGuard<'_, Front> {
        self.front.lock().expect(NO_PANIC)
    }

    /// None if this device can connect: it has no vault, or was removed from the one it had.
    fn connection(&self) -> Option<Connection> {
        let connection = self.front().connection.clone();
        connection.filter(|c| !c.is_removed)
    }

    /// The app of the vault, or else what the options say.
    pub fn app(&self) -> String {
        let front = self.front();
        let connection = front.connection.as_ref();
        connection.map_or_else(|| self.options.app.clone(), |c| c.app.clone())
    }

    /// The service of a connected device.
    pub fn origin(&self) -> Option<String> {
        self.connection().map(|c| c.origin)
    }

    pub fn count(&self) -> usize {
        self.shared.shown().content.count()
    }

    pub fn tell(&self) {
        self.news.tell();
    }

    /// What this device tells another one, if it is connected. `as_admin` is the role it offers.
    pub fn introduce(&self, as_admin: bool) -> Option<Introduction> {
        let Connection {
            app,
            vault,
            key,
            roster,
            ..
        } = self.connection()?;
        Some(Introduction {
            app,
            name: roster.get(&key).map(|d| d.name.clone()).unwrap_or_default(),
            delivery_pub: key,
            holds: Holding::Vault(Vault {
                gives: vault.gives.map(|_| as_admin),
                ..vault
            }),
        })
    }

    /// The vault and its generation, as an exported file names them.
    #[cfg(feature = "archive")]
    pub fn origin_of_exports(&self) -> (kybisis_core::ids::VaultId, u64) {
        let vault = self
            .connection()
            .map(|c| (c.vault.vault, c.vault.generation));
        vault.unwrap_or((NOWHERE, 0))
    }

    pub fn time(&self) -> TimeSource {
        match &self.front().connection {
            Some(connection) => time(&connection.offset),
            None => time(&Offset::default()),
        }
    }

    pub fn status(&self) -> Status {
        let shown = self.shared.shown();
        let front = self.front();
        let connection = front.connection.as_ref();
        Status {
            state: self.state(&front),
            pending: shown.pending,
            is_connected: connection.is_some(),
            is_admin: connection.is_some_and(Connection::is_admin),
            synced_ms: front.synced_ms.filter(|_| connection.is_some()),
            progress: shown.progress,
            error: match &front.heard {
                Some(Heard::Error(error)) => Some(error.clone()),
                _ => None,
            },
        }
    }

    fn state(&self, front: &Front) -> State {
        if let Some(Heard::Error(Error::Local(_))) = front.heard {
            return State::Storage;
        }
        match (&front.connection, &front.heard) {
            (None, _) => State::Local,
            (Some(connection), _) if connection.is_removed => State::Removed,
            (_, None | Some(Heard::Busy)) => State::Syncing,
            (_, Some(Heard::Error(Error::Offline(_)))) => {
                if wall_ms() < EARLIEST_PLAUSIBLE_MS {
                    State::Clock
                } else if self.online.load(Ordering::Relaxed) {
                    State::Unavailable
                } else {
                    State::Offline
                }
            }
            (_, Some(Heard::Error(_))) => State::Failing,
            (_, Some(Heard::Result(outcome))) => match outcome {
                Outcome::Current => State::Current,
                Outcome::Full => State::Full,
                Outcome::ReadOnly | Outcome::Unknown => State::Restored,
                Outcome::Moving => State::Moving,
                Outcome::Removed => State::Removed,
            },
        }
    }

    /// Has the worker do something, and waits for the result.
    pub fn call<T: Send + 'static>(
        &self,
        run: impl FnOnce(&mut Worker) -> T + Send + 'static,
    ) -> Result<T, Error> {
        let (results, result) = channel();
        {
            let mut queue = self.queue.lock().expect(NO_PANIC);
            let queue = queue.as_mut().ok_or(Error::Interrupted)?;
            queue.push_back(Box::new(move |worker| {
                let _ = results.send(run(worker));
            }));
        }
        self.interrupt.interrupt();
        // Also ends if the worker does without doing it.
        result.recv().map_err(|_| Error::Interrupted)
    }
}

/// Between half and all of `time`, so that devices do not all come back at the same moment.
fn spread(time: Duration) -> Duration {
    time.mul_f64(0.5 + f64::from(u16::from_be_bytes(random())) / f64::from(u16::MAX) / 2.0)
}

/// Does everything that uses the vault, one thing after the other, on a thread of its own.
pub(crate) struct Worker {
    inner: Arc<Inner>,
    /// While nothing is done with it, the app has the data.
    session: Option<Session>,
    /// The next round is the first one with this vault.
    first: bool,
    /// The vault does not know this device any more.
    is_removed: bool,
}

impl Worker {
    fn run(mut self) {
        let inner = self.inner.clone();
        let rounds = std::panic::AssertUnwindSafe(|| self.rounds());
        if std::panic::catch_unwind(rounds).is_err() {
            // The app goes on without synchronizing.
            inner.front().heard = Some(Heard::Error(Error::Invalid(
                "the synchronization stopped because of a fault".to_owned(),
            )));
            inner.news.tell();
        }
        // Whoever waits for a result hears that there will be none.
        inner.queue.lock().expect(NO_PANIC).take();
    }

    fn rounds(&mut self) {
        let inner = self.inner.clone();
        let mut failures = 0;
        let mut quick = 0;
        while !inner.interrupt.is_stopped() {
            // What happens from here on ends the next wait.
            let since = inner.interrupt.count();
            while let Some(command) = inner.next() {
                command(self);
            }
            if self.is_free() {
                self.first = true;
                failures = 0;
                inner.interrupt.rest(since, None);
                continue;
            }
            let is_live = inner.options.is_live && inner.visible.load(Ordering::Relaxed);
            let started = Instant::now();
            if self.first || failures > 0 {
                self.heard(Heard::Busy);
            }
            let waits = is_live && !self.first && failures == 0;
            let result = self.exchange(waits.then_some(since));
            if inner.interrupt.is_stopped() {
                break;
            }
            let pause = match result {
                Err(Error::Interrupted) => continue,
                Ok(outcome) => {
                    let is_quick = started.elapsed() < FIRST_PAUSE;
                    quick = if is_quick { quick + 1 } else { 0 };
                    failures = 0;
                    self.first = false;
                    match outcome {
                        Outcome::Removed | Outcome::Unknown => REST,
                        _ if is_live && quick > QUICK_ROUNDS => spread(FIRST_PAUSE),
                        _ if is_live => continue,
                        Outcome::Moving => spread(MOVE_PAUSE),
                        _ => spread(REST),
                    }
                }
                Err(error) => {
                    let passes = matches!(error, Error::Offline(_));
                    let pause = (FIRST_PAUSE * (1 << failures.min(10))).min(LONGEST_PAUSE);
                    failures += 1;
                    spread(if passes { pause } else { LONGEST_PAUSE })
                }
            };
            inner.interrupt.rest(since, Some(pause));
        }
    }

    /// One synchronization, and the news about it. With `since`, it waits for news from other
    /// devices, unless there was an interruption after those.
    fn exchange(&mut self, since: Option<u64>) -> Result<Outcome, Error> {
        let result = self.work(|session| {
            let mut outcome = match since {
                Some(since) => session.wait_until(WAIT_S, since)?,
                None => session.sync()?,
            };
            if outcome == Outcome::Moving && session.is_mover() {
                // Nobody can write until this has ended.
                session.resume_move()?;
                outcome = session.sync()?;
            }
            if outcome == Outcome::Current {
                let now = wall_ms();
                let stored = session.data.local.get("synced")?;
                let stored = stored.and_then(|b| Some(u64::from_be_bytes(b.try_into().ok()?)));
                if stored.is_none_or(|stored| now.abs_diff(stored) > NOTE_MS) {
                    session.data.local.set("synced", &now.to_be_bytes())?;
                }
            }
            Ok(outcome)
        });
        match &result {
            Ok(outcome) => self.heard(Heard::Result(*outcome)),
            Err(Error::Interrupted) => {}
            Err(error) => self.heard(Heard::Error(error.clone())),
        }
        result
    }

    fn heard(&self, heard: Heard) {
        let changed = {
            let mut front = self.inner.front();
            let before = self.inner.state(&front);
            // As far as anyone knows, it still has everything.
            if matches!(heard, Heard::Busy) && before == State::Current {
                return;
            }
            if matches!(heard, Heard::Result(Outcome::Current)) {
                front.synced_ms = Some(wall_ms());
            }
            front.heard = Some(heard);
            self.inner.state(&front) != before
        };
        if changed {
            self.inner.news.tell();
        }
    }

    /// Uses the session. The app has the data before and after, and whenever this waits.
    pub fn work<T>(
        &mut self,
        run: impl FnOnce(&mut Session) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let session = self.session.as_mut().ok_or_else(not_connected)?;
        session.data.take_back();
        let result = run(session);
        let is_left = session.vault() == NOWHERE;
        self.is_removed = session.data.client.status() == Link::Disconnected;
        session.data.lend();
        if is_left {
            // A vault that was to be made, and that the service does not want.
            self.session = None;
        }
        self.publish();
        result
    }

    fn is_free(&self) -> bool {
        self.inner.connection().is_none()
    }

    fn publish(&mut self) {
        let connection = self.session.as_ref();
        let connection = connection.map(|s| Connection::of(s, self.is_removed));
        let key = |c: &Option<Connection>| {
            c.as_ref()
                .map(|c| (c.vault, c.roster.clone(), c.is_removed))
        };
        let changed = {
            let mut front = self.inner.front();
            let changed = key(&front.connection) != key(&connection);
            front.connection = connection;
            changed
        };
        if changed {
            self.inner.news.tell();
        }
    }

    /// The result is in the status.
    pub fn sync(&mut self) {
        if !self.is_free() {
            self.heard(Heard::Busy);
            if self.exchange(None).is_ok() {
                self.first = false;
            }
        }
    }

    pub fn dial(&self) -> Dial {
        self.inner.dial.until(&self.inner.interrupt)
    }

    fn enter(&mut self, entrance: Entrance) -> Result<(), Error> {
        if !self.is_free() {
            return Err(Error::Invalid("this app is connected already".to_owned()));
        }
        if self.session.is_some() {
            self.leave()?;
        }
        let mut session = Session::enter(Held::new(&self.inner.shared), entrance)?;
        session.data.lend();
        self.session = Some(session);
        self.is_removed = false;
        self.start_over();
        Ok(())
    }

    fn start_over(&mut self) {
        self.first = true;
        {
            let mut front = self.inner.front();
            front.heard = None;
            front.synced_ms = None;
        }
        self.publish();
        self.inner.news.tell();
    }

    /// Connects this device to a vault. With `merge`, what is here becomes part of it. Otherwise it
    /// is replaced by what the vault has.
    pub fn join(
        &mut self,
        app: &str,
        delivery: DeliveryKey,
        granted: &Granted,
        merge: bool,
    ) -> Result<(), Error> {
        let mut entrance = Entrance::join(&self.dial(), app, delivery, granted)?;
        // What one that manages has can be from another app.
        entrance.afresh = !merge || self.inner.options.app == ANY;
        self.enter(entrance)
    }

    /// Makes a vault and puts what is here into it. This can be repeated if the connection fails.
    pub fn found(
        &mut self,
        origin: &str,
        delivery: DeliveryKey,
        token: Option<[u8; 16]>,
    ) -> Result<(), Error> {
        if self.inner.options.app == ANY {
            return Err(Error::Invalid(
                "a vault is made by the app it is for".to_owned(),
            ));
        }
        let own = delivery.public();
        let connection = self.inner.connection();
        if connection.is_none_or(|c| c.key != own) {
            let Options {
                app, device_name, ..
            } = &self.inner.options;
            let dial = self.dial();
            let entrance = Entrance::found(&dial, origin, app, device_name, delivery, token)?;
            self.enter(entrance)?;
        }
        self.work(Session::finish_creation)
    }

    pub fn leave(&mut self) -> Result<(), Error> {
        let Some(session) = &mut self.session else {
            return Ok(());
        };
        session.data.take_back();
        let result = session.data.disconnect();
        session.data.lend();
        result?;
        self.session = None;
        self.start_over();
        Ok(())
    }
}

impl Inner {
    fn next(&self) -> Option<Command> {
        if self.interrupt.is_stopped() {
            return None;
        }
        self.queue.lock().expect(NO_PANIC).as_mut()?.pop_front()
    }
}
