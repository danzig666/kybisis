//! The native client for languages that UniFFI writes code for. Kotlin is the first.
//!
//! This only translates. What the calls do is described in `kybisis_client`, and the names are the
//! same. Reading never waits. Edits wait for this device's storage, and calls that say so for the
//! network, so both belong on a thread that nobody looks at.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use kybisis_client as client;
use kybisis_client::RecordKey;

uniffi::setup_scaffolding!("kybisis");

// Values ------------------------------------------------------------------------------------------

/// What a field can hold.
#[derive(Clone, Debug, PartialEq, uniffi::Enum)]
pub enum Value {
    Null,
    Bool {
        value: bool,
    },
    Int {
        value: i64,
    },
    Float {
        value: f64,
    },
    Bytes {
        value: Vec<u8>,
    },
    Text {
        value: String,
    },
    Array {
        values: Vec<Value>,
    },
    /// Not called a map, because it would hide the type of that name in Kotlin.
    Fields {
        values: HashMap<String, Value>,
    },
}

type Fields = HashMap<String, Value>;

impl From<&client::Value> for Value {
    fn from(value: &client::Value) -> Value {
        match value {
            client::Value::Null => Value::Null,
            client::Value::Bool(value) => Value::Bool { value: *value },
            client::Value::Int(value) => Value::Int { value: *value },
            client::Value::Float(value) => Value::Float { value: *value },
            client::Value::Bytes(value) => Value::Bytes {
                value: value.clone(),
            },
            client::Value::Text(value) => Value::Text {
                value: value.clone(),
            },
            client::Value::Array(values) => Value::Array {
                values: values.iter().map(Value::from).collect(),
            },
            client::Value::Map(values) => Value::Fields {
                values: shown(values),
            },
        }
    }
}

fn shown(fields: &BTreeMap<String, client::Value>) -> Fields {
    fields.iter().map(|(k, v)| (k.clone(), v.into())).collect()
}

fn stored(value: Value) -> Result<client::Value, KybisisError> {
    Ok(match value {
        Value::Null => client::Value::Null,
        Value::Bool { value } => client::Value::Bool(value),
        Value::Int { value } => client::Value::Int(value),
        // An integral number has one form only, whatever type the app keeps it in.
        Value::Float { value } => client::Value::number(value).map_err(|_| KybisisError::Edit {
            reason: "this number cannot be stored".to_owned(),
        })?,
        Value::Bytes { value } => client::Value::Bytes(value),
        Value::Text { value } => client::Value::Text(value),
        Value::Array { values } => {
            client::Value::Array(values.into_iter().map(stored).collect::<Result<_, _>>()?)
        }
        Value::Fields { values } => client::Value::Map(stored_all(values)?),
    })
}

fn stored_all(fields: Fields) -> Result<BTreeMap<String, client::Value>, KybisisError> {
    let stored = fields.into_iter().map(|(k, v)| Ok((k, stored(v)?)));
    stored.collect()
}

// Errors ------------------------------------------------------------------------------------------

#[derive(Debug, uniffi::Error)]
pub enum KybisisError {
    /// The service cannot be reached. Nothing is lost.
    Offline {
        reason: String,
    },
    /// The service refused, and trying again does not help.
    Refused {
        reason: String,
    },
    /// An edit that is not possible, such as patching a deleted record.
    Edit {
        reason: String,
    },
    /// This device's own storage, such as a full disk or a file that is open already.
    Local {
        reason: String,
    },
    Interrupted,
    Other {
        reason: String,
    },
}

impl fmt::Display for KybisisError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KybisisError::Offline { reason }
            | KybisisError::Refused { reason }
            | KybisisError::Edit { reason }
            | KybisisError::Local { reason }
            | KybisisError::Other { reason } => f.write_str(reason),
            KybisisError::Interrupted => f.write_str("interrupted"),
        }
    }
}

impl std::error::Error for KybisisError {}

impl From<client::Error> for KybisisError {
    fn from(error: client::Error) -> KybisisError {
        let reason = error.to_string();
        match error {
            client::Error::Offline(_) => KybisisError::Offline { reason },
            client::Error::Refused(_) => KybisisError::Refused { reason },
            client::Error::Edit(_) => KybisisError::Edit { reason },
            client::Error::Local(_) => KybisisError::Local { reason },
            client::Error::Interrupted => KybisisError::Interrupted,
            _ => KybisisError::Other { reason },
        }
    }
}

// The platform ------------------------------------------------------------------------------------

#[derive(Clone, Debug, uniffi::Record)]
pub struct Header {
    pub name: String,
    pub value: String,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<Header>,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct HttpAnswer {
    pub status: u16,
    pub headers: Vec<Header>,
    pub body: Vec<u8>,
}

/// There was no answer.
#[derive(Debug, uniffi::Error)]
pub enum NoAnswer {
    Because { reason: String },
}

impl fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let NoAnswer::Because { reason } = self;
        f.write_str(reason)
    }
}

impl std::error::Error for NoAnswer {}

impl From<uniffi::UnexpectedUniFFICallbackError> for NoAnswer {
    fn from(error: uniffi::UnexpectedUniFFICallbackError) -> NoAnswer {
        NoAnswer::Because {
            reason: error.reason,
        }
    }
}

/// Sends requests with the platform's network stack. Several can be on their way at the same time,
/// from different threads.
///
/// It gives the answer whatever its status, and fails only if there is none. It has to check the
/// certificate, must not follow redirects, sends the path and the query exactly as given, and waits
/// for at least 60 seconds.
#[uniffi::export(with_foreign)]
pub trait Network: Send + Sync {
    fn send(&self, request: HttpRequest) -> Result<HttpAnswer, NoAnswer>;
}

struct Host(Arc<dyn Network>);

impl client::Transport for Host {
    fn run(&self, request: http::Request<Vec<u8>>) -> Result<http::Response<Vec<u8>>, String> {
        let (parts, body) = request.into_parts();
        let headers = parts.headers.iter().map(|(name, value)| {
            let value = value.to_str().map_err(|e| e.to_string())?.to_owned();
            Ok(Header {
                name: name.to_string(),
                value,
            })
        });
        let request = HttpRequest {
            method: parts.method.to_string(),
            url: parts.uri.to_string(),
            headers: headers.collect::<Result<_, String>>()?,
            body,
        };
        let answer = self.0.send(request).map_err(|e| e.to_string())?;
        let mut response = http::Response::builder().status(answer.status);
        for Header { name, value } in answer.headers {
            response = response.header(name, value);
        }
        response.body(answer.body).map_err(|e| e.to_string())
    }
}

/// Hears that there is something new to see.
#[uniffi::export(with_foreign)]
pub trait Listener: Send + Sync {
    /// Called from any thread, also during calls to [`Kybisis`]. It should only wake up whoever
    /// draws.
    fn changed(&self);
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct Options {
    /// The local copy. It has the keys of the vault, so it belongs where no other app and no backup
    /// of the system gets it.
    pub path: String,
    /// The app's name for itself in reverse domain style. It must never change. `*` is for a program
    /// that manages the devices of other apps: it takes the name of the one that lets it in.
    pub app: String,
    /// What other devices call this one.
    pub device_name: String,
    /// Where codes for connecting are exchanged, such as `https://sync.example.org`.
    pub relay: Option<String>,
    /// Whether anyone in the room can use this device, such as a television.
    pub is_shared: bool,
    /// Whether changes from other devices arrive within a second while the app is visible. A request
    /// then stays open all the time. Otherwise the app looks when it opens, becomes visible or
    /// changes something, and about once an hour.
    #[uniffi(default = false)]
    pub is_live: bool,
    /// The password of the service, if the app knows it. Then the user of the first device is not
    /// asked. Whoever has the app can find it there, so it only keeps out those who do not.
    #[uniffi(default = None)]
    pub password: Option<String>,
}

// What there is to see ----------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct Item {
    pub id: String,
    pub fields: Fields,
}

impl From<&client::Item> for Item {
    fn from(item: &client::Item) -> Item {
        Item {
            id: item.id.clone(),
            fields: shown(&item.fields),
        }
    }
}

/// What to tell the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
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
    /// The vault is moving to another service. Edits stay here until it has arrived.
    Moving,
    Removed,
    /// The device cannot store anything more.
    Storage,
    Failing,
}

impl From<client::State> for State {
    fn from(state: client::State) -> State {
        match state {
            client::State::Local => State::Local,
            client::State::Syncing => State::Syncing,
            client::State::Current => State::Current,
            client::State::Offline => State::Offline,
            client::State::Unavailable => State::Unavailable,
            client::State::Clock => State::Clock,
            client::State::Full => State::Full,
            client::State::Restored => State::Restored,
            client::State::Moving => State::Moving,
            client::State::Removed => State::Removed,
            client::State::Storage => State::Storage,
            client::State::Failing => State::Failing,
        }
    }
}

/// How a move ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum Moved {
    /// The vault has just moved to the other service, and this device with it.
    There,
    /// No move is under way.
    Not,
}

impl From<client::Moved> for Moved {
    fn from(moved: client::Moved) -> Moved {
        match moved {
            client::Moved::There => Moved::There,
            client::Moved::Not => Moved::Not,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Progress {
    pub done: u32,
    pub of: u32,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct Status {
    pub state: State,
    /// Edits that are stored here and not known to be at the service.
    pub pending: u32,
    pub is_connected: bool,
    pub is_admin: bool,
    /// When this device last had everything, by its own clock.
    pub synced_ms: Option<u64>,
    /// Parts of the first copy that have arrived.
    pub progress: Option<Progress>,
    pub error: Option<String>,
}

const fn small(count: usize) -> u32 {
    if count > u32::MAX as usize {
        u32::MAX
    } else {
        count as u32
    }
}

impl From<client::Status> for Status {
    fn from(status: client::Status) -> Status {
        Status {
            state: status.state.into(),
            pending: small(status.pending),
            is_connected: status.is_connected,
            is_admin: status.is_admin,
            synced_ms: status.synced_ms,
            progress: status.progress.map(|(done, of)| Progress {
                done: small(done),
                of: small(of),
            }),
            error: status.error.map(|e| e.to_string()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct DeviceInfo {
    /// Identifies the device in calls to [`Kybisis`].
    pub key: Vec<u8>,
    pub name: String,
    pub is_admin: bool,
    pub is_this: bool,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct Usage {
    pub limit_bytes: u64,
    pub used_bytes: u64,
    pub remaining_bytes: u64,
    pub over_quota: bool,
}

/// Opens the vault if all devices are lost.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct RecoverySheet {
    /// To be written down, in groups of four characters.
    pub code: String,
    /// The content of a QR code with the same.
    pub link: String,
    /// The one before may still work until another one is made or a device is removed.
    pub earlier_lingers: bool,
}

impl RecoverySheet {
    fn of(sheet: kybisis_client::NewSheet) -> RecoverySheet {
        RecoverySheet {
            code: sheet.code.grouped().to_string(),
            link: sheet.link,
            earlier_lingers: sheet.earlier_lingers.is_some(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum Why {
    /// The first change in an hour, here or from another device.
    Change,
    Connect,
    Import,
    Restore,
}

/// A time that can be restored.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct Point {
    pub id: i64,
    /// By this device's clock.
    pub at_ms: u64,
    pub why: Why,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Record {
    pub collection: String,
    pub id: String,
}

/// What importing a file would do, or did, in numbers of records.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Import {
    /// Not here yet.
    pub added: u32,
    /// Here with other values.
    pub different: u32,
    pub deleted_here: u32,
    pub same: u32,
    /// When the file was made, by the clock of the device that made it.
    pub created_ms: u64,
}

impl Import {
    fn of(import: &client::Import, created_ms: u64) -> Import {
        Import {
            added: small(import.added.len()),
            different: small(import.different.len()),
            deleted_here: small(import.deleted_here.len()),
            same: small(import.same),
            created_ms,
        }
    }
}

/// A record that was different then. Absent fields: there was or is no such record.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct Difference {
    pub record: Record,
    pub then: Option<Fields>,
    pub now: Option<Fields>,
}

/// What a step did to a record. Absent fields: there was no such record. If it was there before and after,
/// only the fields that are different.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct Changed {
    pub record: Record,
    pub before: Option<Fields>,
    pub after: Option<Fields>,
}

/// Edits that were made in one step on this device, or that lost together.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct Recent {
    pub id: i64,
    /// By this device's clock.
    pub at_ms: u64,
    /// Edits from here were replaced by those of another device. Otherwise they were made here.
    pub is_replaced: bool,
    /// Empty if they were too large to keep. Then undo cannot take them back, but a restore
    /// point from before them can.
    pub changes: Vec<Changed>,
}

/// One of several edits that are stored together, or not at all.
#[derive(Clone, Debug, PartialEq, uniffi::Enum)]
pub enum Edit {
    /// Creates a record, changes the named fields, or brings a deleted record back.
    Put {
        collection: String,
        id: String,
        fields: Fields,
    },
    /// Changes the named fields. The record must exist.
    Patch {
        collection: String,
        id: String,
        fields: Fields,
    },
    ClearField {
        collection: String,
        id: String,
        field: String,
    },
    Delete {
        collection: String,
        id: String,
    },
}

// The app -----------------------------------------------------------------------------------------

/// An app's content, and its connection to other devices. There can be one for each file.
#[derive(Debug, uniffi::Object)]
pub struct Kybisis(client::App);

type Result<T, E = KybisisError> = std::result::Result<T, E>;

#[uniffi::export]
impl Kybisis {
    /// Opens what is stored on this device. It does not wait for the network.
    #[uniffi::constructor]
    pub fn open(
        options: Options,
        network: Arc<dyn Network>,
        listener: Arc<dyn Listener>,
    ) -> Result<Arc<Kybisis>> {
        let mut to = client::Options::new(options.path, &options.app);
        to.device_name = options.device_name;
        to.relay = options.relay;
        to.is_shared = options.is_shared;
        to.is_live = options.is_live;
        to.password = options.password;
        to.transport = Some(Arc::new(Host(network)));
        let app = client::App::open(to, move || listener.changed())?;
        Ok(Arc::new(Kybisis(app)))
    }

    /// Ends the synchronization and closes the file. Edits that were stored stay.
    pub fn shut_down(&self) {
        self.0.close();
    }

    /// In the order of the IDs.
    pub fn list(&self, collection: &str) -> Vec<Item> {
        self.0
            .list(collection)
            .values()
            .map(|i| i.as_ref().into())
            .collect()
    }

    pub fn get(&self, collection: &str, id: &str) -> Option<Item> {
        self.0.get(collection, id).map(|i| i.as_ref().into())
    }

    /// Stores all of the edits, or none.
    pub fn edit(&self, edits: Vec<Edit>) -> Result<()> {
        let mut batch = client::Batch::default();
        for edit in edits {
            match edit {
                Edit::Put {
                    collection,
                    id,
                    fields,
                } => batch.put(&collection, &id, stored_all(fields)?),
                Edit::Patch {
                    collection,
                    id,
                    fields,
                } => {
                    batch.patch(&collection, &id, stored_all(fields)?);
                }
                Edit::ClearField {
                    collection,
                    id,
                    field,
                } => {
                    batch.clear_field(&collection, &id, &field);
                }
                Edit::Delete { collection, id } => batch.delete(&collection, &id),
            }
        }
        Ok(self.0.batch(|b| *b = batch)?)
    }

    pub fn status(&self) -> Status {
        self.0.status().into()
    }

    /// Whether the user looks at the app. Only then does it wait for news all the time.
    pub fn set_visible(&self, visible: bool) {
        self.0.set_visible(visible);
    }

    pub fn set_online(&self, online: bool) {
        self.0.set_online(online);
    }

    /// The app that the content belongs to.
    pub fn app(&self) -> String {
        self.0.app()
    }

    /// The address of the service that has the vault.
    pub fn service(&self) -> Option<String> {
        self.0.service()
    }

    /// Synchronizes now, and waits for that.
    pub fn sync(&self) -> Result<Status> {
        Ok(self.0.sync()?.into())
    }

    /// Connects this device with others. It ends when the result is closed.
    pub fn connect(&self) -> Arc<Connecting> {
        Arc::new(Connecting(self.0.connect()))
    }

    pub fn devices(&self) -> Vec<DeviceInfo> {
        let devices = self.0.devices().into_iter().map(|d| DeviceInfo {
            key: d.key.to_vec(),
            name: d.name,
            is_admin: d.is_admin,
            is_this: d.is_this,
        });
        devices.collect()
    }

    /// Waits for the network. The device keeps what it has, and gets nothing any more.
    pub fn remove_device(&self, key: Vec<u8>) -> Result<()> {
        let key = <[u8; 32]>::try_from(key).map_err(|_| KybisisError::Other {
            reason: "this is not the key of a device".to_owned(),
        })?;
        Ok(self.0.remove_device(key)?)
    }

    /// Waits for the network.
    pub fn usage(&self) -> Result<Usage> {
        let usage = self.0.usage()?;
        Ok(Usage {
            limit_bytes: usage.limit_bytes,
            used_bytes: usage.used_bytes,
            remaining_bytes: usage.remaining_bytes,
            over_quota: usage.over_quota,
        })
    }

    /// The vault's service was restored from a backup, and the user accepts that.
    pub fn confirm_restored(&self) -> Result<()> {
        Ok(self.0.confirm_restored()?)
    }

    /// Moves the vault to another service, and all devices with it. The link is a setup link from there.
    /// Only for administrators. Waits for the network, for as long as copying takes. Offer a new recovery
    /// code afterwards, because the earlier one leads to the old service.
    ///
    /// If this fails, the vault is still here or on its way. This device goes on by itself while the state
    /// is `Moving`, otherwise with `resume_move`.
    pub fn move_to(&self, link: String) -> Result<Moved> {
        Ok(self.0.move_to(&link)?.into())
    }

    /// Goes on with a move that was interrupted, also one that another administrator began. Waits for
    /// the network.
    pub fn resume_move(&self) -> Result<Moved> {
        Ok(self.0.resume_move()?.into())
    }

    /// Gives a move up. It can be too late for that, as the result tells. Waits for the network.
    pub fn cancel_move(&self) -> Result<Moved> {
        Ok(self.0.cancel_move()?.into())
    }

    /// Leaves the vault. The content stays on this device.
    pub fn disconnect(&self) -> Result<()> {
        Ok(self.0.disconnect()?)
    }

    /// The present recovery code, to show it whenever the user wants. None if there is none, or if
    /// another device made it and this one cannot know it.
    pub fn recovery_sheet(&self) -> Result<Option<RecoverySheet>> {
        Ok(self.0.recovery_sheet()?.map(RecoverySheet::of))
    }

    /// Makes a recovery code. An earlier one stops working, so ask the user first if there is one.
    /// Waits for the network.
    pub fn new_recovery_sheet(&self) -> Result<RecoverySheet> {
        Ok(RecoverySheet::of(self.0.new_recovery_sheet()?))
    }

    /// Makes the recovery code useless. Gives whether there was one. Waits for the network.
    pub fn remove_recovery_sheet(&self) -> Result<bool> {
        Ok(self.0.remove_recovery_sheet()?)
    }

    pub fn has_recovery_sheet(&self) -> bool {
        self.0.has_recovery_sheet()
    }

    /// The last steps of this device, the newest first. The library keeps up to 100 of them.
    pub fn recent(&self, limit: u32) -> Result<Vec<Recent>> {
        let all = self.0.recent(limit as usize)?.into_iter().map(|step| {
            let changes = step.changes.into_iter().map(|c| Changed {
                record: Record {
                    collection: c.key.collection,
                    id: c.key.id,
                },
                before: c.before.as_ref().map(shown),
                after: c.after.as_ref().map(shown),
            });
            Recent {
                id: step.id,
                at_ms: step.at_ms,
                is_replaced: step.is_replaced,
                changes: changes.collect(),
            }
        });
        Ok(all.collect())
    }

    /// Takes back one step, or the newest edit. This is a new edit like any other, so it can be taken
    /// back too.
    #[uniffi::method(default(step = None))]
    pub fn undo(&self, step: Option<i64>) -> Result<()> {
        Ok(self.0.undo(step)?)
    }

    /// The times that can be restored, the newest first.
    pub fn points(&self) -> Result<Vec<Point>> {
        let points = self.0.points()?.into_iter().map(|p| Point {
            id: p.id,
            at_ms: p.at_ms,
            why: match p.why {
                client::Why::Change => Why::Change,
                client::Why::Connect => Why::Connect,
                client::Why::Import => Why::Import,
                client::Why::Restore => Why::Restore,
            },
        });
        Ok(points.collect())
    }

    pub fn differences(&self, point: i64) -> Result<Vec<Difference>> {
        let all = self.0.differences(point)?.into_iter().map(|d| Difference {
            record: Record {
                collection: d.key.collection,
                id: d.key.id,
            },
            then: d.then.as_ref().map(shown),
            now: d.now.as_ref().map(shown),
        });
        Ok(all.collect())
    }

    /// Makes these records what they were then, on all devices. Gives how many it changed.
    pub fn restore(&self, point: i64, records: Vec<Record>) -> Result<u32> {
        let keys: BTreeSet<RecordKey> = records
            .iter()
            .map(|r| RecordKey::new(&r.collection, &r.id))
            .collect();
        Ok(small(self.0.restore(point, &keys)?))
    }

    /// Writes everything to a new encrypted file and gives its passphrase, which is kept nowhere: show
    /// it once. It needs no network. A large vault takes a moment.
    pub fn export_file(&self, path: String) -> Result<String> {
        Ok(self.0.export(Path::new(&path))?)
    }

    /// Opens an exported file and says what importing it would do. Nothing is changed yet.
    pub fn preview_import(&self, path: String, passphrase: String) -> Result<Import> {
        let archive = client::read_archive(Path::new(&path), &passphrase)?;
        Ok(Import::of(
            &self.0.preview_import(&archive)?,
            archive.header.created_ms,
        ))
    }

    /// Adds the records that are missing here. With `overwrite`, those that differ or were deleted here
    /// also get the file's values. All or nothing, and it makes a restore point first.
    pub fn import_file(&self, path: String, passphrase: String, overwrite: bool) -> Result<Import> {
        let archive = client::read_archive(Path::new(&path), &passphrase)?;
        Ok(Import::of(
            &self.0.import(&archive, overwrite)?,
            archive.header.created_ms,
        ))
    }
}

// Connecting --------------------------------------------------------------------------------------

/// What went wrong, for the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum Trouble {
    /// Nothing that leads to a device, a service or a recovery sheet.
    NotACode,
    /// Too old, or the other device stopped.
    Expired,
    Used,
    WrongDigits,
    Declined,
    /// Digits need a relay to be looked up.
    NoRelay,
    OtherApp,
    OldSheet,
    /// The service or the relay cannot be reached.
    Offline,
    NotAdmin,
    NoVault,
    /// The service makes a vault only for whoever has its password or a setup link. Either can be
    /// entered now.
    NeedsLink,
    /// The right password can be entered now.
    WrongPassword,
    TwoVaults,
    SameVault,
    SetupRefused,
    TooMany,
    Failed,
}

impl From<client::Trouble> for Trouble {
    fn from(trouble: client::Trouble) -> Trouble {
        use client::Reason;
        match trouble {
            client::Trouble::Because(reason) => match reason {
                Reason::NotACode => Trouble::NotACode,
                Reason::Expired => Trouble::Expired,
                Reason::Used => Trouble::Used,
                Reason::WrongDigits => Trouble::WrongDigits,
                Reason::Declined => Trouble::Declined,
                Reason::NoRelay => Trouble::NoRelay,
                Reason::OtherApp => Trouble::OtherApp,
                Reason::OldSheet => Trouble::OldSheet,
            },
            client::Trouble::Offline => Trouble::Offline,
            client::Trouble::NotAdmin => Trouble::NotAdmin,
            client::Trouble::NoVault => Trouble::NoVault,
            client::Trouble::NeedsLink => Trouble::NeedsLink,
            client::Trouble::WrongPassword => Trouble::WrongPassword,
            client::Trouble::TwoVaults => Trouble::TwoVaults,
            client::Trouble::SameVault => Trouble::SameVault,
            client::Trouble::SetupRefused => Trouble::SetupRefused,
            client::Trouble::TooMany => Trouble::TooMany,
            client::Trouble::Failed => Trouble::Failed,
        }
    }
}

/// A code for another device to read.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Code {
    /// The content of the QR code.
    pub link: String,
    /// To be typed on a device that uses the same relay.
    pub digits: Option<String>,
    /// There is another one after this time.
    pub remaining_ms: u64,
    /// Modules of the QR code in a row, margin included.
    pub width: u32,
    /// One byte for each module, row by row. 1 where it is dark.
    pub modules: Vec<u8>,
}

impl From<&client::Shown> for Code {
    fn from(code: &client::Shown) -> Code {
        let remaining = code.until.saturating_duration_since(Instant::now());
        Code {
            link: code.link.clone(),
            digits: code.digits.clone(),
            remaining_ms: u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX),
            width: small(code.matrix.width),
            modules: code
                .matrix
                .modules
                .iter()
                .map(|dark| u8::from(*dark))
                .collect(),
        }
    }
}

/// Where connecting is. `Step` in `kybisis_client` explains each.
#[derive(Clone, Debug, PartialEq, uniffi::Enum)]
pub enum Step {
    Opening,
    /// Show the code, and take one from another device.
    ShowCode {
        /// Absent without a relay. Then the user can only enter something.
        code: Option<Code>,
        trouble: Option<Trouble>,
        is_renewed: bool,
        is_created: bool,
    },
    Checking,
    /// Both users have to see the same `value`, and say so.
    Confirm {
        value: String,
        /// What the other device calls itself.
        other: String,
        /// This device lets the other one in. Otherwise it is let in.
        gives: bool,
        makes: bool,
        as_admin: bool,
        /// Records on this device.
        count: u32,
    },
    Waiting {
        value: String,
        other: String,
    },
    Copying,
    Done {
        count: u32,
        state: State,
    },
    /// The sheet leads to a service that was restored from a backup. Is its copy the right one?
    Restored,
    Failed {
        trouble: Trouble,
        error: Option<String>,
    },
}

impl From<client::Step> for Step {
    fn from(step: client::Step) -> Step {
        match step {
            client::Step::Opening => Step::Opening,
            client::Step::Code {
                code,
                trouble,
                is_renewed,
                is_created,
            } => Step::ShowCode {
                code: code.map(|c| c.as_ref().into()),
                trouble: trouble.map(Trouble::from),
                is_renewed,
                is_created,
            },
            client::Step::Checking => Step::Checking,
            client::Step::Confirm {
                value,
                other,
                gives,
                makes,
                as_admin,
                count,
            } => Step::Confirm {
                value,
                other,
                gives,
                makes,
                as_admin,
                count: small(count),
            },
            client::Step::Waiting { value, other } => Step::Waiting { value, other },
            client::Step::Copying => Step::Copying,
            client::Step::Done { count, state } => Step::Done {
                count: small(count),
                state: state.into(),
            },
            client::Step::Restored => Step::Restored,
            client::Step::Failed { trouble, error } => Step::Failed {
                trouble: trouble.into(),
                error: error.map(|e| e.to_string()),
            },
        }
    }
}

/// Connects a device with others. No call waits for the network. The listener hears about the next
/// step.
#[derive(Debug, uniffi::Object)]
pub struct Connecting(client::Connecting);

#[uniffi::export]
impl Connecting {
    pub fn step(&self) -> Step {
        self.0.step().into()
    }

    /// Shows a code. `as_admin`: a device that uses it will manage devices too.
    pub fn start(&self, as_admin: bool) {
        self.0.start(as_admin);
    }

    /// Makes a vault at the server that the options name, for the first device. Ask the user before
    /// whether there is another one: two vaults do not become one by themselves.
    pub fn create(&self) {
        self.0.create();
    }

    /// Something the user typed, pasted or scanned.
    pub fn enter(&self, text: &str) {
        self.0.enter(text);
    }

    /// The user has compared the values. If this device is let in, `merge` tells whether its records
    /// are added to the vault. Otherwise the vault's replace them.
    pub fn confirm(&self, merge: bool) {
        self.0.confirm(merge);
    }

    /// The user does not want this, or the values are different.
    pub fn decline(&self) {
        self.0.decline();
    }

    pub fn accept_restored(&self) {
        self.0.accept_restored();
    }
}

/// Looks for a QR code in a camera image and gives its text, for [`Connecting::enter`]. `light` has
/// one byte for each pixel, such as the first plane of Android's YUV images, and `row` bytes from one
/// line to the next. It takes a while, so it belongs on a thread of its own.
#[uniffi::export]
pub fn read_qr_code(light: Vec<u8>, width: u32, height: u32, row: u32) -> Option<String> {
    let [width, height, row] = [width, height, row].map(|n| n as usize);
    // The last line may end with its last pixel.
    let needed = row
        .checked_mul(height.checked_sub(1)?)?
        .checked_add(width)?;
    if width == 0 || row < width || light.len() < needed {
        return None;
    }
    let mut image =
        rqrr::PreparedImage::prepare_from_greyscale(width, height, |x, y| light[y * row + x]);
    let found = image.detect_grids().into_iter();
    found
        .filter_map(|grid| grid.decode().ok())
        .map(|(_, text)| text)
        .next()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Nothing;
    impl Listener for Nothing {
        fn changed(&self) {}
    }
    impl Network for Nothing {
        fn send(&self, _: HttpRequest) -> Result<HttpAnswer, NoAnswer> {
            Err(NoAnswer::Because {
                reason: "no network".to_owned(),
            })
        }
    }

    fn open(dir: &tempfile::TempDir) -> Result<Arc<Kybisis>> {
        let options = Options {
            path: dir.path().join("a.db").to_string_lossy().into_owned(),
            app: "org.example.test".to_owned(),
            device_name: "Phone".to_owned(),
            relay: None,
            is_shared: false,
            is_live: true,
            password: None,
        };
        Kybisis::open(options, Arc::new(Nothing), Arc::new(Nothing))
    }

    #[test]
    fn values_survive_and_edits_are_all_or_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let app = open(&dir).unwrap();
        let nested = Value::Fields {
            values: HashMap::from([(
                "list".to_owned(),
                Value::Array {
                    values: vec![
                        Value::Null,
                        Value::Bool { value: true },
                        Value::Float { value: 1.5 },
                    ],
                },
            )]),
        };
        let fields = Fields::from([
            ("nested".to_owned(), nested),
            (
                "bytes".to_owned(),
                Value::Bytes {
                    value: vec![0, 255],
                },
            ),
            (
                "title".to_owned(),
                Value::Text {
                    value: "é😀".to_owned(),
                },
            ),
            ("number".to_owned(), Value::Int { value: -7 }),
        ]);
        let put = |id: &str, fields: &Fields| Edit::Put {
            collection: "films".to_owned(),
            id: id.to_owned(),
            fields: fields.clone(),
        };
        app.edit(vec![put("a", &fields)]).unwrap();
        // The second edit is not possible, so the first must not happen.
        let patch = Edit::Patch {
            collection: "films".to_owned(),
            id: "nobody".to_owned(),
            fields: fields.clone(),
        };
        let refused = app.edit(vec![put("b", &fields), patch]);
        assert!(matches!(refused, Err(KybisisError::Edit { .. })));
        // Two of them would be two writers with one identity.
        assert!(matches!(open(&dir), Err(KybisisError::Local { .. })));
        app.shut_down();
        drop(app);
        let app = open(&dir).unwrap();
        assert_eq!(
            app.list("films"),
            [Item {
                id: "a".to_owned(),
                fields
            }]
        );
        assert_eq!(app.status().state, State::Local);
    }

    /// A code as a camera sees it: larger or smaller, turned, uneven light, noise, and lines that are
    /// longer than the picture.
    fn photo(code: &Code, size: usize, scale: f64, degrees: f64, noise: u32) -> (Vec<u8>, usize) {
        let row = size + 13;
        let mut random = 1_u32;
        let (sin, cos) = degrees.to_radians().sin_cos();
        let middle = size as f64 / 2.0;
        let width = code.width as usize;
        let mut light = vec![0; row * size];
        for y in 0..size {
            for x in 0..size {
                let (dx, dy) = (x as f64 - middle, y as f64 - middle);
                let at = |v: f64| (v / scale + width as f64 / 2.0).floor();
                let (u, v) = (at(dx * cos + dy * sin), at(dy * cos - dx * sin));
                let inside = |v: f64| v >= 0.0 && v < width as f64;
                let is_dark =
                    inside(u) && inside(v) && code.modules[v as usize * width + u as usize] == 1;
                random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let base = if is_dark { 45 } else { 170 };
                light[y * row + x] =
                    (base + x * 40 / size) as u8 + (random >> 24) as u8 % noise as u8;
            }
        }
        (light, row)
    }

    fn code_of(text: &str) -> Code {
        let code = qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Low).unwrap();
        // With the margin that this library draws.
        let range = -2..code.size() + 2;
        let dark = range
            .clone()
            .flat_map(|y| range.clone().map(move |x| (x, y)));
        Code {
            link: text.to_owned(),
            digits: None,
            remaining_ms: 0,
            width: range.len() as u32,
            modules: dark.map(|(x, y)| u8::from(code.get_module(x, y))).collect(),
        }
    }

    #[test]
    fn a_camera_image_leads_to_the_code() {
        let link = format!("https://sync.example.org/k#{}", "Ab3-_".repeat(30));
        let code = code_of(&link);
        let read = |(light, row): &(Vec<u8>, usize), size: u32| {
            read_qr_code(light.to_vec(), size, size, *row as u32)
        };
        for (scale, degrees, noise) in [
            (5.0, 0.0, 1),
            (5.0, 90.0, 20),
            (6.3, 17.0, 20),
            (3.7, -8.0, 10),
            (9.0, 200.0, 30),
        ] {
            let picture = photo(&code, 720, scale, degrees, noise);
            assert_eq!(
                read(&picture, 720).as_ref(),
                Some(&link),
                "{scale} {degrees} {noise}"
            );
        }
        assert_eq!(read_qr_code(vec![128; 720 * 720], 720, 720, 720), None);
        // Sizes that do not fit the picture.
        for (width, height, row) in [(0, 0, 0), (720, 0, 720), (720, 721, 720), (10, 10, 9)] {
            assert_eq!(read_qr_code(vec![0; 720 * 720], width, height, row), None);
        }
        assert_eq!(read_qr_code(Vec::new(), u32::MAX, u32::MAX, u32::MAX), None);
    }
}
