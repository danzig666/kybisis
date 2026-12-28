//! The functions of `include/kybisis.h`, which also has the rules for calling them.
//!
//! Everything here only translates. What an app can do is in `kybisis_client::App`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::null;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use http::{Request, Response};
use kybisis_client::{
    App, Batch, Connecting, DeviceInfo, Difference, Error, Item, Items, Moved, Options, Point,
    Reason, Recent, State, Step, Transport, Trouble, Value, Why,
};
use kybisis_core::cbor;

type Fields = BTreeMap<String, Value>;

// Passing things -------------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KybText {
    data: *const u8,
    length: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KybBytes {
    data: *const u8,
    length: usize,
}

const NO_TEXT: KybText = KybText {
    data: null(),
    length: 0,
};
const NO_BYTES: KybBytes = KybBytes {
    data: null(),
    length: 0,
};

impl From<&str> for KybText {
    fn from(text: &str) -> KybText {
        KybText {
            data: text.as_ptr(),
            length: text.len(),
        }
    }
}

impl From<&[u8]> for KybBytes {
    fn from(bytes: &[u8]) -> KybBytes {
        KybBytes {
            data: bytes.as_ptr(),
            length: bytes.len(),
        }
    }
}

/// `KybCode` of the header, except for success.
#[derive(Clone, Copy, Debug)]
#[repr(i32)]
enum Code {
    Invalid = 1,
    Offline = 2,
    Refused = 3,
    Damaged = 4,
    Local = 5,
    Edit = 6,
    Closed = 7,
    Fault = 8,
}

struct Failure(Code, String);

impl From<Error> for Failure {
    fn from(error: Error) -> Failure {
        let code = match &error {
            Error::Offline(_) => Code::Offline,
            Error::Refused(_) => Code::Refused,
            Error::Damaged(_) => Code::Damaged,
            Error::Local(_) => Code::Local,
            Error::Edit(_) => Code::Edit,
            Error::Interrupted => Code::Closed,
            Error::Invalid(_) | Error::Connecting(_) => Code::Invalid,
        };
        Failure(code, error.to_string())
    }
}

fn invalid(message: &str) -> Failure {
    Failure(Code::Invalid, message.to_owned())
}

thread_local! {
    static MESSAGE: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Runs a function that returns a `KybCode`. A panic must not get into code in other languages.
fn code(run: impl FnOnce() -> Result<(), Failure>) -> i32 {
    let result = catch_unwind(AssertUnwindSafe(run));
    let fault = |_| Err(Failure(Code::Fault, "a fault in Kybisis".to_owned()));
    match result.unwrap_or_else(fault) {
        Ok(()) => 0,
        Err(Failure(code, message)) => {
            MESSAGE.with_borrow_mut(|m| *m = message);
            code as i32
        }
    }
}

/// Runs a function that cannot say what went wrong.
fn or<T>(otherwise: T, run: impl FnOnce() -> Option<T>) -> T {
    catch_unwind(AssertUnwindSafe(run))
        .ok()
        .flatten()
        .unwrap_or(otherwise)
}

/// # Safety
/// The caller of the outer function promises what the header says about text.
unsafe fn bytes<'a>(given: KybBytes) -> Result<&'a [u8], Failure> {
    if given.length == 0 {
        return Ok(&[]);
    }
    if given.data.is_null() || given.length > isize::MAX as usize {
        return Err(invalid("a length without data"));
    }
    // SAFETY: It is not null, and the caller promises that it is valid during the call.
    Ok(unsafe { std::slice::from_raw_parts(given.data, given.length) })
}

/// # Safety
/// As for [`bytes`].
unsafe fn text<'a>(given: KybText) -> Result<&'a str, Failure> {
    let KybText { data, length } = given;
    // SAFETY: The same promise.
    let bytes = unsafe { bytes(KybBytes { data, length }) }?;
    std::str::from_utf8(bytes).map_err(|_| invalid("text that is not UTF-8"))
}

/// # Safety
/// The caller of the outer function promises that `object` is null or an object of this library that
/// was not freed.
unsafe fn see<'a, T>(object: *const T) -> Result<&'a T, Failure> {
    // SAFETY: The same promise.
    unsafe { object.as_ref() }.ok_or_else(|| invalid("an object is missing"))
}

/// # Safety
/// As for [`see`], and nobody else uses it during the call.
unsafe fn change<'a, T>(object: *mut T) -> Result<&'a mut T, Failure> {
    // SAFETY: The same promise.
    unsafe { object.as_mut() }.ok_or_else(|| invalid("an object is missing"))
}

/// # Safety
/// As for [`see`], and nobody uses it any more.
unsafe fn free<T>(object: *mut T) {
    if !object.is_null() {
        // SAFETY: It came from `Box::into_raw`, and the caller promises that this is the only time.
        let object = unsafe { Box::from_raw(object) };
        let _ = catch_unwind(AssertUnwindSafe(|| drop(object)));
    }
}

fn give<T>(object: T) -> *mut T {
    Box::into_raw(Box::new(object))
}

/// Writes a result to where the caller wants it.
///
/// # Safety
/// The caller of the outer function promises that `place` is null or can be written to.
unsafe fn put<T>(place: *mut T, value: T) -> Option<()> {
    if place.is_null() {
        return None;
    }
    // SAFETY: The same promise.
    unsafe { place.write(value) };
    Some(())
}

fn check_size<T>(size: usize) -> Result<(), Failure> {
    if size == size_of::<T>() {
        return Ok(());
    }
    Err(invalid("a structure of another size than expected"))
}

/// Changes with every change that existing programs notice.
#[unsafe(no_mangle)]
pub extern "C" fn kyb_abi() -> u32 {
    1
}

#[unsafe(no_mangle)]
pub extern "C" fn kyb_message() -> KybText {
    MESSAGE.with_borrow(|message| message.as_str().into())
}

// Network --------------------------------------------------------------------------------------

type Answer = Result<Response<Vec<u8>>, String>;

#[derive(Debug)]
pub struct KybRequest {
    request: Request<Vec<u8>>,
    url: String,
    headers: Vec<(String, String)>,
    answer: Sender<Answer>,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KybHeader {
    name: KybText,
    value: KybText,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KybTransport {
    size: usize,
    context: *mut c_void,
    send: Option<extern "C" fn(*mut c_void, *mut KybRequest)>,
    release: Option<extern "C" fn(*mut c_void)>,
}

struct Host {
    /// Whether the app has been told that it was opened. Before that, `context` stays its own.
    is_opened: AtomicBool,
    context: *mut c_void,
    send: extern "C" fn(*mut c_void, *mut KybRequest),
    release: Option<extern "C" fn(*mut c_void)>,
}

// SAFETY: This only passes the pointer on. The header says that it is used from any thread.
unsafe impl Send for Host {}
// SAFETY: The same.
unsafe impl Sync for Host {}

impl Transport for Host {
    fn run(&self, request: Request<Vec<u8>>) -> Answer {
        let (answers, answer) = channel();
        let text = |v: &http::HeaderValue| String::from_utf8_lossy(v.as_bytes()).into_owned();
        let headers = request.headers().iter();
        let headers = headers.map(|(n, v)| (n.to_string(), text(v))).collect();
        let request = KybRequest {
            url: request.uri().to_string(),
            headers,
            request,
            answer: answers,
        };
        (self.send)(self.context, give(request));
        let lost = "the app's network stack did not answer".to_owned();
        answer.recv().unwrap_or(Err(lost))
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let (Some(release), true) = (self.release, *self.is_opened.get_mut()) {
            release(self.context);
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_request_method(request: *const KybRequest) -> KybText {
    // SAFETY: The rules of the header.
    or(NO_TEXT, || unsafe {
        Some(see(request).ok()?.request.method().as_str().into())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_request_url(request: *const KybRequest) -> KybText {
    // SAFETY: The rules of the header.
    or(NO_TEXT, || unsafe {
        Some(see(request).ok()?.url.as_str().into())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_request_header_count(request: *const KybRequest) -> usize {
    // SAFETY: The rules of the header.
    or(0, || unsafe { Some(see(request).ok()?.headers.len()) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_request_header(request: *const KybRequest, index: usize) -> KybHeader {
    let none = KybHeader {
        name: NO_TEXT,
        value: NO_TEXT,
    };
    or(none, || {
        // SAFETY: The rules of the header.
        let request = unsafe { see(request) }.ok()?;
        let (name, value) = request.headers.get(index)?;
        Some(KybHeader {
            name: name.as_str().into(),
            value: value.as_str().into(),
        })
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_request_body(request: *const KybRequest) -> KybBytes {
    // SAFETY: The rules of the header.
    or(NO_BYTES, || unsafe {
        Some(see(request).ok()?.request.body().as_slice().into())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_request_answer(
    request: *mut KybRequest,
    status: u16,
    headers: *const KybHeader,
    header_count: usize,
    body: KybBytes,
) {
    or((), || {
        // SAFETY: The rules of the header.
        let answers = unsafe { see(request) }.ok()?.answer.clone();
        let read = || -> Result<Response<Vec<u8>>, Failure> {
            let mut response = Response::builder().status(status);
            for n in 0..header_count {
                // SAFETY: The caller promises that there are so many.
                let header = unsafe { see(headers.wrapping_add(n)) }?;
                // SAFETY: The rules of the header.
                let (name, value) = unsafe { (bytes_of(header.name)?, bytes_of(header.value)?) };
                response = response.header(name, value);
            }
            // SAFETY: The rules of the header.
            let body = unsafe { bytes(body) }?.to_vec();
            response.body(body).map_err(|e| invalid(&e.to_string()))
        };
        let _ = answers.send(read().map_err(|Failure(_, message)| message));
        Some(())
    });
    // SAFETY: The rules of the header.
    unsafe { free(request) };
}

/// # Safety
/// As for [`bytes`].
unsafe fn bytes_of<'a>(given: KybText) -> Result<&'a [u8], Failure> {
    let KybText { data, length } = given;
    // SAFETY: The same promise.
    unsafe { bytes(KybBytes { data, length }) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_request_fail(request: *mut KybRequest, why: KybText) {
    or((), || {
        // SAFETY: The rules of the header.
        let (request, why) = unsafe { (see(request).ok()?, text(why).unwrap_or("failed")) };
        let _ = request.answer.send(Err(why.to_owned()));
        Some(())
    });
    // SAFETY: The rules of the header.
    unsafe { free(request) };
}

// The app --------------------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KybOptions {
    size: usize,
    path: KybText,
    app: KybText,
    device_name: KybText,
    relay: KybText,
    is_shared: bool,
    is_live: bool,
    changed: Option<extern "C" fn(*mut c_void)>,
    changed_context: *mut c_void,
    transport: *const KybTransport,
    password: KybText,
}

/// The app's callback, until it is closed.
struct Bell {
    call: extern "C" fn(*mut c_void),
    context: *mut c_void,
    /// Calls going on, and whether there may be new ones.
    state: Mutex<(usize, bool)>,
    ended: Condvar,
}

// SAFETY: This only passes the pointer on. The header says that it is used from any thread.
unsafe impl Send for Bell {}
// SAFETY: The same.
unsafe impl Sync for Bell {}

const NO_PANIC: &str = "nobody panics holding it";

impl Bell {
    fn ring(&self) {
        {
            let mut state = self.state.lock().expect(NO_PANIC);
            if !state.1 {
                return;
            }
            state.0 += 1;
        }
        // Without the lock: the app may call something that rings again.
        (self.call)(self.context);
        self.state.lock().expect(NO_PANIC).0 -= 1;
        self.ended.notify_all();
    }

    /// Nothing rings any more when this returns.
    fn silence(&self) {
        let mut state = self.state.lock().expect(NO_PANIC);
        state.1 = false;
        drop(self.ended.wait_while(state, |s| s.0 > 0).expect(NO_PANIC));
    }
}

pub struct KybApp {
    app: App,
    bell: Option<Arc<Bell>>,
}

impl std::fmt::Debug for KybApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.app.fmt(f)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_open(options: *const KybOptions, app: *mut *mut KybApp) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let given = unsafe { see(options) }?;
        check_size::<KybOptions>(given.size)?;
        if app.is_null() {
            return Err(invalid("a place for the app is missing"));
        }
        // SAFETY: The rules of the header, for all of these.
        let (path, name, device_name, relay, password, transport) = unsafe {
            (
                text(given.path)?,
                text(given.app)?,
                text(given.device_name)?,
                text(given.relay)?,
                text(given.password)?,
                given.transport.as_ref(),
            )
        };
        if path.is_empty() {
            return Err(invalid("the path is missing"));
        }
        let mut options = Options::new(path, name);
        options.device_name = device_name.to_owned();
        options.relay = Some(relay.to_owned()).filter(|r| !r.is_empty());
        options.password = Some(password.to_owned()).filter(|p| !p.is_empty());
        options.is_shared = given.is_shared;
        options.is_live = given.is_live;
        let mut host = None;
        if let Some(transport) = transport {
            check_size::<KybTransport>(transport.size)?;
            let made = Arc::new(Host {
                is_opened: AtomicBool::new(false),
                context: transport.context,
                send: transport.send.ok_or_else(|| invalid("send is missing"))?,
                release: transport.release,
            });
            options.transport = Some(made.clone());
            host = Some(made);
        }
        let bell = given.changed.map(|call| {
            Arc::new(Bell {
                call,
                context: given.changed_context,
                state: Mutex::new((0, true)),
                ended: Condvar::new(),
            })
        });
        let rings = bell.clone();
        let opened = App::open(options, move || {
            if let Some(bell) = &rings {
                bell.ring();
            }
        })?;
        if let Some(host) = host {
            host.is_opened.store(true, Ordering::Release);
        }
        // SAFETY: The rules of the header.
        unsafe { put(app, give(KybApp { app: opened, bell })) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_close(app: *const KybApp) {
    or((), || {
        // SAFETY: The rules of the header.
        let app = unsafe { see(app) }.ok()?;
        app.app.close();
        if let Some(bell) = &app.bell {
            bell.silence();
        }
        Some(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_app_free(app: *mut KybApp) {
    // SAFETY: The rules of the header.
    unsafe { kyb_close(app) };
    // SAFETY: The rules of the header.
    unsafe { free(app) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_version(app: *const KybApp) -> u64 {
    // SAFETY: The rules of the header.
    or(0, || unsafe { Some(see(app).ok()?.app.version()) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_wait(app: *const KybApp, seen: u64, milliseconds: u32) -> u64 {
    let time = Duration::from_millis(milliseconds.into());
    // SAFETY: The rules of the header.
    or(seen, || unsafe {
        Some(see(app).ok()?.app.wait_for_news(seen, time))
    })
}

fn state(state: State) -> i32 {
    match state {
        State::Local => 0,
        State::Syncing => 1,
        State::Current => 2,
        State::Offline => 3,
        State::Unavailable => 4,
        State::Clock => 5,
        State::Full => 6,
        State::Restored => 7,
        State::Removed => 8,
        State::Storage => 9,
        State::Failing => 10,
        State::Moving => 11,
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KybStatus {
    size: usize,
    state: i32,
    is_connected: bool,
    is_admin: bool,
    has_recovery_sheet: bool,
    pending: u64,
    synced_ms: u64,
    progress_done: u32,
    progress_of: u32,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_status(app: *const KybApp, status: *mut KybStatus) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let (app, place) = unsafe { (&see(app)?.app, change(status)?) };
        check_size::<KybStatus>(place.size)?;
        let now = app.status();
        let (done, of) = now.progress.unwrap_or_default();
        *place = KybStatus {
            size: place.size,
            state: state(now.state),
            is_connected: now.is_connected,
            is_admin: now.is_admin,
            has_recovery_sheet: app.has_recovery_sheet(),
            pending: now.pending as u64,
            synced_ms: now.synced_ms.unwrap_or(0),
            progress_done: done as u32,
            progress_of: of as u32,
        };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_set_visible(app: *const KybApp, visible: bool) {
    or((), || {
        // SAFETY: The rules of the header.
        unsafe { see(app).ok()?.app.set_visible(visible) };
        Some(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_set_online(app: *const KybApp, online: bool) {
    or((), || {
        // SAFETY: The rules of the header.
        unsafe { see(app).ok()?.app.set_online(online) };
        Some(())
    });
}

// Reading --------------------------------------------------------------------------------------

#[derive(Debug)]
pub struct KybList {
    /// Keeps the order for access by number.
    items: Vec<Arc<Item>>,
}

impl KybList {
    fn field(&self, index: usize, name: KybText) -> Option<&Value> {
        // SAFETY: The rules of the header, which every caller of this relies on.
        let name = unsafe { text(name) }.ok()?;
        self.items.get(index)?.fields.get(name)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_list(app: *const KybApp, collection: KybText) -> *mut KybList {
    or(std::ptr::null_mut(), || {
        // SAFETY: The rules of the header.
        let (app, name) = unsafe { (see(app).ok()?, text(collection).ok()?) };
        let items: Arc<Items> = app.app.list(name);
        Some(give(KybList {
            items: items.values().cloned().collect(),
        }))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_list_free(list: *mut KybList) {
    // SAFETY: The rules of the header.
    unsafe { free(list) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_list_count(list: *const KybList) -> usize {
    // SAFETY: The rules of the header.
    or(0, || unsafe { Some(see(list).ok()?.items.len()) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_list_id(list: *const KybList, index: usize) -> KybText {
    // SAFETY: The rules of the header.
    or(NO_TEXT, || unsafe {
        Some(see(list).ok()?.items.get(index)?.id.as_str().into())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_list_find(
    list: *const KybList,
    id: KybText,
    index: *mut usize,
) -> bool {
    // SAFETY: The rules of the header.
    or(false, || unsafe {
        let (list, id) = (see(list).ok()?, text(id).ok()?);
        let at = list.items.binary_search_by(|item| item.id.as_str().cmp(id));
        put(index, at.ok()?).map(|()| true)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_list_field_count(list: *const KybList, index: usize) -> usize {
    // SAFETY: The rules of the header.
    or(0, || unsafe {
        Some(see(list).ok()?.items.get(index)?.fields.len())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_list_field_name(
    list: *const KybList,
    index: usize,
    field: usize,
) -> KybText {
    // SAFETY: The rules of the header.
    or(NO_TEXT, || unsafe {
        let item = see(list).ok()?.items.get(index)?;
        Some(item.fields.keys().nth(field)?.as_str().into())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_list_kind(list: *const KybList, index: usize, field: KybText) -> i32 {
    // SAFETY: The rules of the header.
    or(0, || unsafe {
        Some(match see(list).ok()?.field(index, field)? {
            Value::Null => 1,
            Value::Bool(_) => 2,
            Value::Int(_) => 3,
            Value::Float(_) => 4,
            Value::Bytes(_) => 5,
            Value::Text(_) => 6,
            Value::Array(_) => 7,
            Value::Map(_) => 8,
        })
    })
}

/// Reads one field as one type.
///
/// # Safety
/// The caller of the outer function promises what the header says.
unsafe fn read<T>(
    list: *const KybList,
    index: usize,
    field: KybText,
    place: *mut T,
    convert: impl FnOnce(&Value) -> Option<T>,
) -> bool {
    // SAFETY: The same promise.
    or(false, || unsafe {
        let value = convert(see(list).ok()?.field(index, field)?)?;
        put(place, value).map(|()| true)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_list_text(
    list: *const KybList,
    index: usize,
    field: KybText,
    value: *mut KybText,
) -> bool {
    let convert = |v: &Value| match v {
        Value::Text(text) => Some(text.as_str().into()),
        _ => None,
    };
    // SAFETY: The rules of the header.
    unsafe { read(list, index, field, value, convert) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_list_bytes(
    list: *const KybList,
    index: usize,
    field: KybText,
    value: *mut KybBytes,
) -> bool {
    let convert = |v: &Value| match v {
        Value::Bytes(bytes) => Some(bytes.as_slice().into()),
        _ => None,
    };
    // SAFETY: The rules of the header.
    unsafe { read(list, index, field, value, convert) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_list_integer(
    list: *const KybList,
    index: usize,
    field: KybText,
    value: *mut i64,
) -> bool {
    let convert = |v: &Value| match v {
        Value::Int(n) => Some(*n),
        _ => None,
    };
    // SAFETY: The rules of the header.
    unsafe { read(list, index, field, value, convert) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_list_number(
    list: *const KybList,
    index: usize,
    field: KybText,
    value: *mut f64,
) -> bool {
    let convert = |v: &Value| match v {
        // They are in the range where this is exact.
        Value::Int(n) => Some(*n as f64),
        Value::Float(n) => Some(*n),
        _ => None,
    };
    // SAFETY: The rules of the header.
    unsafe { read(list, index, field, value, convert) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_list_bool(
    list: *const KybList,
    index: usize,
    field: KybText,
    value: *mut bool,
) -> bool {
    let convert = |v: &Value| match v {
        Value::Bool(b) => Some(*b),
        _ => None,
    };
    // SAFETY: The rules of the header.
    unsafe { read(list, index, field, value, convert) }
}

#[derive(Debug)]
pub struct KybBuffer(Vec<u8>);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_list_cbor(list: *const KybList, index: usize) -> *mut KybBuffer {
    or(std::ptr::null_mut(), || {
        // SAFETY: The rules of the header.
        let item = unsafe { see(list) }.ok()?.items.get(index)?;
        let bytes = cbor::encode(&Value::Map(item.fields.clone())).ok()?;
        Some(give(KybBuffer(bytes)))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_buffer_bytes(buffer: *const KybBuffer) -> KybBytes {
    // SAFETY: The rules of the header.
    or(NO_BYTES, || unsafe {
        Some(see(buffer).ok()?.0.as_slice().into())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_buffer_free(buffer: *mut KybBuffer) {
    // SAFETY: The rules of the header.
    unsafe { free(buffer) };
}

// Editing --------------------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct KybFields(Fields);

#[unsafe(no_mangle)]
pub extern "C" fn kyb_fields_new() -> *mut KybFields {
    give(KybFields::default())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_fields_free(fields: *mut KybFields) {
    // SAFETY: The rules of the header.
    unsafe { free(fields) };
}

/// # Safety
/// The caller of the outer function promises what the header says.
unsafe fn set(
    fields: *mut KybFields,
    name: KybText,
    value: impl FnOnce() -> Result<Value, Failure>,
) -> i32 {
    code(|| {
        // SAFETY: The same promise.
        let (fields, name) = unsafe { (change(fields)?, text(name)?) };
        fields.0.insert(name.to_owned(), value()?);
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_fields_null(fields: *mut KybFields, name: KybText) -> i32 {
    // SAFETY: The rules of the header.
    unsafe { set(fields, name, || Ok(Value::Null)) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_fields_bool(
    fields: *mut KybFields,
    name: KybText,
    value: bool,
) -> i32 {
    // SAFETY: The rules of the header.
    unsafe { set(fields, name, || Ok(Value::Bool(value))) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_fields_integer(
    fields: *mut KybFields,
    name: KybText,
    value: i64,
) -> i32 {
    const LIMIT: u64 = (1 << 53) - 1;
    let value = || match value.unsigned_abs() {
        0..=LIMIT => Ok(Value::Int(value)),
        _ => Err(invalid("a number that is too large")),
    };
    // SAFETY: The rules of the header.
    unsafe { set(fields, name, value) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_fields_number(
    fields: *mut KybFields,
    name: KybText,
    value: f64,
) -> i32 {
    let value = || Value::number(value).map_err(|_| invalid("not a finite number"));
    // SAFETY: The rules of the header.
    unsafe { set(fields, name, value) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_fields_text(
    fields: *mut KybFields,
    name: KybText,
    value: KybText,
) -> i32 {
    // SAFETY: The rules of the header.
    unsafe { set(fields, name, || Ok(Value::text(text(value)?))) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_fields_bytes(
    fields: *mut KybFields,
    name: KybText,
    value: KybBytes,
) -> i32 {
    // SAFETY: The rules of the header.
    unsafe { set(fields, name, || Ok(Value::bytes(bytes(value)?))) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_fields_cbor(
    fields: *mut KybFields,
    name: KybText,
    value: KybBytes,
) -> i32 {
    let value = || {
        // SAFETY: The rules of the header.
        let bytes = unsafe { bytes(value) }?;
        cbor::decode(bytes).map_err(|e| invalid(&e.to_string()))
    };
    // SAFETY: The rules of the header.
    unsafe { set(fields, name, value) }
}

#[derive(Debug, Default)]
pub struct KybBatch(Batch);

#[unsafe(no_mangle)]
pub extern "C" fn kyb_batch_new() -> *mut KybBatch {
    give(KybBatch::default())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_batch_free(batch: *mut KybBatch) {
    // SAFETY: The rules of the header.
    unsafe { free(batch) };
}

/// # Safety
/// The caller of the outer function promises what the header says.
unsafe fn write(
    batch: *mut KybBatch,
    collection: KybText,
    id: KybText,
    fields: *const KybFields,
    write: impl FnOnce(&mut Batch, &str, &str, Fields),
) -> i32 {
    code(|| {
        // SAFETY: The same promise.
        let (batch, collection, id, fields) =
            unsafe { (change(batch)?, text(collection)?, text(id)?, see(fields)?) };
        write(&mut batch.0, collection, id, fields.0.clone());
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_batch_put(
    batch: *mut KybBatch,
    collection: KybText,
    id: KybText,
    fields: *const KybFields,
) -> i32 {
    // SAFETY: The rules of the header.
    unsafe { write(batch, collection, id, fields, Batch::put) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_batch_patch(
    batch: *mut KybBatch,
    collection: KybText,
    id: KybText,
    fields: *const KybFields,
) -> i32 {
    // SAFETY: The rules of the header.
    unsafe { write(batch, collection, id, fields, Batch::patch) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_batch_recreate(
    batch: *mut KybBatch,
    collection: KybText,
    id: KybText,
    fields: *const KybFields,
) -> i32 {
    // SAFETY: The rules of the header.
    unsafe { write(batch, collection, id, fields, Batch::recreate) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_batch_clear_field(
    batch: *mut KybBatch,
    collection: KybText,
    id: KybText,
    field: KybText,
) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let (batch, collection, id, field) =
            unsafe { (change(batch)?, text(collection)?, text(id)?, text(field)?) };
        batch.0.clear_field(collection, id, field);
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_batch_delete(
    batch: *mut KybBatch,
    collection: KybText,
    id: KybText,
) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let (batch, collection, id) = unsafe { (change(batch)?, text(collection)?, text(id)?) };
        batch.0.delete(collection, id);
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_commit(app: *const KybApp, batch: *mut KybBatch) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let (app, batch) = unsafe { (see(app)?, change(batch)?) };
        let edits = std::mem::take(&mut batch.0);
        Ok(app.app.batch(|batch| *batch = edits)?)
    })
}

// Connecting -----------------------------------------------------------------------------------

#[derive(Debug)]
pub struct KybConnecting(Connecting);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_connect(app: *const KybApp) -> *mut KybConnecting {
    // SAFETY: The rules of the header.
    or(std::ptr::null_mut(), || unsafe {
        Some(give(KybConnecting(see(app).ok()?.app.connect())))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_connecting_free(connecting: *mut KybConnecting) {
    // SAFETY: The rules of the header.
    unsafe { free(connecting) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_connecting_start(connecting: *const KybConnecting, as_admin: bool) {
    or((), || {
        // SAFETY: The rules of the header.
        unsafe { see(connecting).ok()?.0.start(as_admin) };
        Some(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_connecting_create(connecting: *const KybConnecting) {
    or((), || {
        // SAFETY: The rules of the header.
        unsafe { see(connecting).ok()?.0.create() };
        Some(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_connecting_enter(connecting: *const KybConnecting, given: KybText) {
    or((), || {
        // SAFETY: The rules of the header. What is not text is not a code either.
        let (connecting, text) = unsafe { (see(connecting).ok()?, text(given).unwrap_or("")) };
        connecting.0.enter(text);
        Some(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_connecting_confirm(connecting: *const KybConnecting, merge: bool) {
    or((), || {
        // SAFETY: The rules of the header.
        unsafe { see(connecting).ok()?.0.confirm(merge) };
        Some(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_connecting_decline(connecting: *const KybConnecting) {
    or((), || {
        // SAFETY: The rules of the header.
        unsafe { see(connecting).ok()?.0.decline() };
        Some(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_connecting_accept_restored(connecting: *const KybConnecting) {
    or((), || {
        // SAFETY: The rules of the header.
        unsafe { see(connecting).ok()?.0.accept_restored() };
        Some(())
    });
}

#[repr(C)]
#[derive(Debug)]
pub struct KybStep {
    kind: i32,
    trouble: i32,
    message: KybText,
    link: KybText,
    digits: KybText,
    seconds_left: u32,
    qr: *const u8,
    qr_width: u32,
    is_renewed: bool,
    is_created: bool,
    gives: bool,
    makes: bool,
    as_admin: bool,
    value: KybText,
    other: KybText,
    count: u64,
    state: i32,
    /// What the texts above point to. Programs do not know of it.
    owned: Owned,
}

#[derive(Debug, Default)]
struct Owned {
    texts: Vec<Box<str>>,
    qr: Box<[u8]>,
}

impl KybStep {
    fn new() -> KybStep {
        KybStep {
            kind: 0,
            trouble: 0,
            message: NO_TEXT,
            link: NO_TEXT,
            digits: NO_TEXT,
            seconds_left: 0,
            qr: null(),
            qr_width: 0,
            is_renewed: false,
            is_created: false,
            gives: false,
            makes: false,
            as_admin: false,
            value: NO_TEXT,
            other: NO_TEXT,
            count: 0,
            state: 0,
            owned: Owned::default(),
        }
    }

    fn keep(&mut self, text: String) -> KybText {
        let text = text.into_boxed_str();
        let kept = KybText::from(&*text);
        // Moving the box does not move the text.
        self.owned.texts.push(text);
        kept
    }

    fn of(step: Step) -> KybStep {
        let mut out = KybStep::new();
        match step {
            Step::Opening => {}
            Step::Code {
                code,
                trouble: why,
                is_renewed,
                is_created,
            } => {
                out.kind = 1;
                out.trouble = why.map_or(0, trouble);
                out.is_renewed = is_renewed;
                out.is_created = is_created;
                if let Some(code) = code {
                    out.link = out.keep(code.link.clone());
                    out.digits = out.keep(code.digits.clone().unwrap_or_default());
                    let left = code.until.saturating_duration_since(Instant::now());
                    out.seconds_left = left.as_secs() as u32;
                    out.owned.qr = code.matrix.modules.iter().map(|m| u8::from(*m)).collect();
                    out.qr = out.owned.qr.as_ptr();
                    out.qr_width = code.matrix.width as u32;
                }
            }
            Step::Checking => out.kind = 2,
            Step::Confirm {
                value,
                other,
                gives,
                makes,
                as_admin,
                count,
            } => {
                out.kind = 3;
                out.value = out.keep(value);
                out.other = out.keep(other);
                out.gives = gives;
                out.makes = makes;
                out.as_admin = as_admin;
                out.count = count as u64;
            }
            Step::Waiting { value, other } => {
                out.kind = 4;
                out.value = out.keep(value);
                out.other = out.keep(other);
            }
            Step::Copying => out.kind = 5,
            Step::Done { count, state: now } => {
                out.kind = 6;
                out.count = count as u64;
                out.state = state(now);
            }
            Step::Restored => out.kind = 7,
            Step::Failed {
                trouble: why,
                error,
            } => {
                out.kind = 8;
                out.trouble = trouble(why);
                let message = error.map(|e| e.to_string()).unwrap_or_default();
                out.message = out.keep(message);
            }
        }
        out
    }
}

fn trouble(trouble: Trouble) -> i32 {
    match trouble {
        Trouble::Because(reason) => match reason {
            Reason::NotACode => 1,
            Reason::Expired => 2,
            Reason::Used => 3,
            Reason::WrongDigits => 4,
            Reason::Declined => 5,
            Reason::NoRelay => 6,
            Reason::OtherApp => 7,
            Reason::OldSheet => 8,
        },
        Trouble::Offline => 9,
        Trouble::NotAdmin => 10,
        Trouble::NoVault => 11,
        Trouble::TwoVaults => 12,
        Trouble::SameVault => 13,
        Trouble::SetupRefused => 14,
        Trouble::TooMany => 15,
        Trouble::Failed => 16,
        Trouble::NeedsLink => 17,
        Trouble::WrongPassword => 18,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_connecting_step(connecting: *const KybConnecting) -> *mut KybStep {
    // SAFETY: The rules of the header.
    or(std::ptr::null_mut(), || unsafe {
        Some(give(KybStep::of(see(connecting).ok()?.0.step())))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_step_free(step: *mut KybStep) {
    // SAFETY: The rules of the header.
    unsafe { free(step) };
}

// The vault ------------------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KybDevice {
    key: [u8; 32],
    name: KybText,
    is_admin: bool,
    is_this: bool,
}

#[derive(Debug)]
pub struct KybDevices(Vec<DeviceInfo>);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_devices(app: *const KybApp) -> *mut KybDevices {
    // SAFETY: The rules of the header.
    or(std::ptr::null_mut(), || unsafe {
        Some(give(KybDevices(see(app).ok()?.app.devices())))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_devices_count(devices: *const KybDevices) -> usize {
    // SAFETY: The rules of the header.
    or(0, || unsafe { Some(see(devices).ok()?.0.len()) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_devices_get(devices: *const KybDevices, index: usize) -> KybDevice {
    let none = KybDevice {
        key: [0; 32],
        name: NO_TEXT,
        is_admin: false,
        is_this: false,
    };
    or(none, || {
        // SAFETY: The rules of the header.
        let device = unsafe { see(devices) }.ok()?.0.get(index)?;
        Some(KybDevice {
            key: device.key,
            name: device.name.as_str().into(),
            is_admin: device.is_admin,
            is_this: device.is_this,
        })
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_devices_free(devices: *mut KybDevices) {
    // SAFETY: The rules of the header.
    unsafe { free(devices) };
}

/// # Safety
/// The caller of the outer function promises what the header says.
unsafe fn call(app: *const KybApp, run: impl FnOnce(&App) -> Result<(), Error>) -> i32 {
    // SAFETY: The same promise.
    code(|| Ok(run(&unsafe { see(app) }?.app)?))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_sync(app: *const KybApp) -> i32 {
    // SAFETY: The rules of the header.
    unsafe { call(app, |app| app.sync().map(|_| ())) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_remove_device(app: *const KybApp, key: *const [u8; 32]) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let (app, key) = unsafe { (see(app)?, see(key)?) };
        Ok(app.app.remove_device(*key)?)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_confirm_restored(app: *const KybApp) -> i32 {
    // SAFETY: The rules of the header.
    unsafe { call(app, App::confirm_restored) }
}

/// Runs something that ends with the vault at one service or the other.
unsafe fn moving(
    app: *const KybApp,
    has_moved: *mut bool,
    run: impl FnOnce(&App) -> Result<Moved, Error>,
) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let moved = run(&unsafe { see(app) }?.app)?;
        // SAFETY: The rules of the header.
        unsafe { put(has_moved, moved == Moved::There) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_move_to(
    app: *const KybApp,
    link: KybText,
    has_moved: *mut bool,
) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let (app, link) = unsafe { (see(app)?, text(link)?) };
        let moved = app.app.move_to(link)?;
        // SAFETY: The rules of the header.
        unsafe { put(has_moved, moved == Moved::There) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_resume_move(app: *const KybApp, has_moved: *mut bool) -> i32 {
    // SAFETY: The rules of the header.
    unsafe { moving(app, has_moved, App::resume_move) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_cancel_move(app: *const KybApp, has_moved: *mut bool) -> i32 {
    // SAFETY: The rules of the header.
    unsafe { moving(app, has_moved, App::cancel_move) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_recovery_sheet(app: *const KybApp, link: *mut *mut KybBuffer) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let app = unsafe { see(app) }?;
        if link.is_null() {
            return Err(invalid("a place for the sheet is missing"));
        }
        let sheet = app.app.recovery_sheet()?;
        let sheet = sheet.map_or(std::ptr::null_mut(), |s| {
            give(KybBuffer(s.link.into_bytes()))
        });
        // SAFETY: The rules of the header.
        unsafe { put(link, sheet) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_new_recovery_sheet(
    app: *const KybApp,
    link: *mut *mut KybBuffer,
) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let app = unsafe { see(app) }?;
        // Before there is something that would get lost.
        if link.is_null() {
            return Err(invalid("a place for the sheet is missing"));
        }
        let sheet = app.app.new_recovery_sheet()?;
        // SAFETY: The rules of the header.
        unsafe { put(link, give(KybBuffer(sheet.link.into_bytes()))) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_remove_recovery_sheet(app: *const KybApp) -> i32 {
    // SAFETY: The rules of the header.
    unsafe { call(app, |app| app.remove_recovery_sheet().map(|_| ())) }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KybUsage {
    size: usize,
    limit_bytes: u64,
    used_bytes: u64,
    remaining_bytes: u64,
    is_over: bool,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_usage(app: *const KybApp, usage: *mut KybUsage) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let (app, place) = unsafe { (see(app)?, change(usage)?) };
        check_size::<KybUsage>(place.size)?;
        let now = app.app.usage()?;
        *place = KybUsage {
            size: place.size,
            limit_bytes: now.limit_bytes,
            used_bytes: now.used_bytes,
            remaining_bytes: now.remaining_bytes,
            is_over: now.over_quota,
        };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_disconnect(app: *const KybApp) -> i32 {
    // SAFETY: The rules of the header.
    unsafe { call(app, App::disconnect) }
}

// Recently changed -----------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KybChange {
    id: i64,
    at_ms: u64,
    is_replaced: bool,
    records: usize,
}

#[derive(Debug)]
pub struct KybRecent(Vec<Recent>);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_recent(
    app: *const KybApp,
    limit: usize,
    recent: *mut *mut KybRecent,
) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let (app, place) = unsafe { (see(app)?, change(recent)?) };
        *place = give(KybRecent(app.app.recent(limit)?));
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_recent_free(recent: *mut KybRecent) {
    // SAFETY: The rules of the header.
    unsafe { free(recent) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_recent_count(recent: *const KybRecent) -> usize {
    // SAFETY: The rules of the header.
    or(0, || unsafe { Some(see(recent).ok()?.0.len()) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_recent_get(recent: *const KybRecent, index: usize) -> KybChange {
    let none = KybChange {
        id: 0,
        at_ms: 0,
        is_replaced: false,
        records: 0,
    };
    or(none, || {
        // SAFETY: The rules of the header.
        let step = unsafe { see(recent) }.ok()?.0.get(index)?;
        Some(KybChange {
            id: step.id,
            at_ms: step.at_ms,
            is_replaced: step.is_replaced,
            records: step.changes.len(),
        })
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_recent_collection(
    recent: *const KybRecent,
    index: usize,
    record: usize,
) -> KybText {
    // SAFETY: The rules of the header.
    or(NO_TEXT, || unsafe {
        let key = &see(recent).ok()?.0.get(index)?.changes.get(record)?.key;
        Some(key.collection.as_str().into())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_recent_id(
    recent: *const KybRecent,
    index: usize,
    record: usize,
) -> KybText {
    // SAFETY: The rules of the header.
    or(NO_TEXT, || unsafe {
        let key = &see(recent).ok()?.0.get(index)?.changes.get(record)?.key;
        Some(key.id.as_str().into())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_recent_record(
    recent: *const KybRecent,
    index: usize,
    record: usize,
    before: bool,
) -> *mut KybList {
    or(std::ptr::null_mut(), || {
        // SAFETY: The rules of the header.
        let step = unsafe { see(recent) }.ok()?.0.get(index)?;
        let one = step.changes.get(record)?;
        let fields = if before { &one.before } else { &one.after };
        let id = one.key.id.clone();
        let item = fields.clone().map(|fields| Arc::new(Item { id, fields }));
        Some(give(KybList {
            items: item.into_iter().collect(),
        }))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_undo(app: *const KybApp, id: i64) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let app = unsafe { see(app)? };
        Ok(app.app.undo((id != 0).then_some(id))?)
    })
}

// Earlier times --------------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KybPoint {
    id: i64,
    at_ms: u64,
    why: i32,
}

#[derive(Debug)]
pub struct KybPoints(Vec<Point>);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_points(app: *const KybApp, points: *mut *mut KybPoints) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let (app, place) = unsafe { (see(app)?, change(points)?) };
        *place = give(KybPoints(app.app.points()?));
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_points_free(points: *mut KybPoints) {
    // SAFETY: The rules of the header.
    unsafe { free(points) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_points_count(points: *const KybPoints) -> usize {
    // SAFETY: The rules of the header.
    or(0, || unsafe { Some(see(points).ok()?.0.len()) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_points_get(points: *const KybPoints, index: usize) -> KybPoint {
    let none = KybPoint {
        id: 0,
        at_ms: 0,
        why: 0,
    };
    or(none, || {
        // SAFETY: The rules of the header.
        let point = unsafe { see(points) }.ok()?.0.get(index)?;
        Some(KybPoint {
            id: point.id,
            at_ms: point.at_ms,
            why: match point.why {
                Why::Change => 0,
                Why::Connect => 1,
                Why::Import => 2,
                Why::Restore => 3,
            },
        })
    })
}

#[derive(Debug)]
pub struct KybDifferences {
    point: i64,
    all: Vec<Difference>,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_differences(
    app: *const KybApp,
    point: i64,
    differences: *mut *mut KybDifferences,
) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let (app, place) = unsafe { (see(app)?, change(differences)?) };
        let all = app.app.differences(point)?;
        *place = give(KybDifferences { point, all });
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_differences_free(differences: *mut KybDifferences) {
    // SAFETY: The rules of the header.
    unsafe { free(differences) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_differences_count(differences: *const KybDifferences) -> usize {
    // SAFETY: The rules of the header.
    or(0, || unsafe { Some(see(differences).ok()?.all.len()) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_differences_collection(
    differences: *const KybDifferences,
    index: usize,
) -> KybText {
    // SAFETY: The rules of the header.
    or(NO_TEXT, || unsafe {
        let key = &see(differences).ok()?.all.get(index)?.key;
        Some(key.collection.as_str().into())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_differences_id(
    differences: *const KybDifferences,
    index: usize,
) -> KybText {
    // SAFETY: The rules of the header.
    or(NO_TEXT, || unsafe {
        let key = &see(differences).ok()?.all.get(index)?.key;
        Some(key.id.as_str().into())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_differences_record(
    differences: *const KybDifferences,
    index: usize,
    then: bool,
) -> *mut KybList {
    or(std::ptr::null_mut(), || {
        // SAFETY: The rules of the header.
        let one = unsafe { see(differences) }.ok()?.all.get(index)?;
        let fields = if then { &one.then } else { &one.now };
        let id = one.key.id.clone();
        let item = fields.clone().map(|fields| Arc::new(Item { id, fields }));
        Some(give(KybList {
            items: item.into_iter().collect(),
        }))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_restore(
    app: *const KybApp,
    differences: *const KybDifferences,
    chosen: *const bool,
    count: *mut usize,
) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let (app, KybDifferences { point, all }) = unsafe { (see(app)?, see(differences)?) };
        let is_chosen = |index: usize| {
            // SAFETY: The header asks for one for each difference.
            chosen.is_null() || unsafe { *chosen.add(index) }
        };
        let keys = all
            .iter()
            .enumerate()
            .filter(|(index, _)| is_chosen(*index));
        let keys = keys.map(|(_, d)| d.key.clone()).collect();
        let restored = app.app.restore(*point, &keys)?;
        // SAFETY: The rules of the header. It can be left out.
        let _ = unsafe { put(count, restored) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_forget_points(app: *const KybApp) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        Ok(unsafe { see(app)? }.app.forget_points()?)
    })
}

// Exported files -------------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KybImport {
    size: usize,
    added: usize,
    different: usize,
    deleted_here: usize,
    same: usize,
    created_ms: u64,
}

#[cfg(feature = "archive")]
fn export(app: &App, path: &str) -> Result<String, Failure> {
    Ok(app.export(path.as_ref())?)
}

/// Imports a file, or only looks at it if `overwrite` is absent.
#[cfg(feature = "archive")]
fn import(
    app: &App,
    path: &str,
    passphrase: &str,
    overwrite: Option<bool>,
) -> Result<KybImport, Failure> {
    let archive = kybisis_client::read_archive(path.as_ref(), passphrase)?;
    let import = match overwrite {
        Some(overwrite) => app.import(&archive, overwrite)?,
        None => app.preview_import(&archive)?,
    };
    Ok(KybImport {
        size: size_of::<KybImport>(),
        added: import.added.len(),
        different: import.different.len(),
        deleted_here: import.deleted_here.len(),
        same: import.same,
        created_ms: archive.header.created_ms,
    })
}

#[cfg(not(feature = "archive"))]
fn export(_: &App, _: &str) -> Result<String, Failure> {
    Err(invalid("this library was built without exported files"))
}

#[cfg(not(feature = "archive"))]
fn import(_: &App, _: &str, _: &str, _: Option<bool>) -> Result<KybImport, Failure> {
    Err(invalid("this library was built without exported files"))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_export(
    app: *const KybApp,
    path: KybText,
    passphrase: *mut *mut KybBuffer,
) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let (app, path, place) = unsafe { (see(app)?, text(path)?, change(passphrase)?) };
        *place = give(KybBuffer(export(&app.app, path)?.into_bytes()));
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_preview_import(
    app: *const KybApp,
    path: KybText,
    passphrase: KybText,
    result: *mut KybImport,
) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let (app, path) = unsafe { (see(app)?, text(path)?) };
        // SAFETY: The rules of the header.
        let (passphrase, place) = unsafe { (text(passphrase)?, change(result)?) };
        check_size::<KybImport>(place.size)?;
        *place = import(&app.app, path, passphrase, None)?;
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kyb_import(
    app: *const KybApp,
    path: KybText,
    passphrase: KybText,
    overwrite: bool,
    result: *mut KybImport,
) -> i32 {
    code(|| {
        // SAFETY: The rules of the header.
        let (app, path, passphrase) = unsafe { (see(app)?, text(path)?, text(passphrase)?) };
        // Before anything is changed.
        if !result.is_null() {
            // SAFETY: The rules of the header.
            check_size::<KybImport>(unsafe { see(result) }?.size)?;
        }
        let done = import(&app.app, path, passphrase, Some(overwrite))?;
        // SAFETY: The rules of the header.
        unsafe { put(result, done) };
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    /// What the app's network stack got, and has not answered yet.
    struct Network {
        requests: Mutex<Sender<Waiting>>,
        released: AtomicUsize,
    }

    struct Waiting(*mut KybRequest);
    // SAFETY: The header allows other threads.
    unsafe impl Send for Waiting {}

    extern "C" fn send(context: *mut c_void, request: *mut KybRequest) {
        // SAFETY: The test keeps it until the end.
        let network = unsafe { &*context.cast::<Network>() };
        let requests = network.requests.lock().unwrap();
        requests.send(Waiting(request)).unwrap();
    }

    extern "C" fn release(context: *mut c_void) {
        // SAFETY: The test keeps it until the end.
        let network = unsafe { &*context.cast::<Network>() };
        network.released.fetch_add(1, Ordering::Relaxed);
    }

    fn until(app: *const KybApp, connecting: *const KybConnecting, kind: i32) -> KybStep {
        let begun = Instant::now();
        loop {
            // SAFETY: The test has not freed them, and nobody else uses the step.
            let step = unsafe { *Box::from_raw(kyb_connecting_step(connecting)) };
            if step.kind == kind {
                return step;
            }
            assert!(begun.elapsed() < Duration::from_secs(20), "{step:?}");
            // SAFETY: The test has not freed it.
            unsafe { kyb_wait(app, kyb_version(app), 20) };
        }
    }

    #[test]
    fn an_app_can_bring_its_network_stack() {
        let (requests, came) = channel();
        let network = Network {
            requests: Mutex::new(requests),
            released: AtomicUsize::new(0),
        };
        let next = || came.recv_timeout(Duration::from_secs(20)).unwrap().0;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        let transport = KybTransport {
            size: size_of::<KybTransport>(),
            context: (&raw const network).cast_mut().cast(),
            send: Some(send),
            release: Some(release),
        };
        let options = KybOptions {
            size: size_of::<KybOptions>(),
            path: path.to_str().unwrap().into(),
            app: "test".into(),
            device_name: "a".into(),
            relay: NO_TEXT,
            is_shared: false,
            is_live: false,
            changed: None,
            changed_context: std::ptr::null_mut(),
            transport: &transport,
            password: NO_TEXT,
        };
        let mut app = std::ptr::null_mut();
        // SAFETY: As the header says.
        unsafe {
            assert_eq!(kyb_open(&options, &mut app), 0);
            let connecting = kyb_connect(app);
            let link = "https://sync.example.org/c#setup=AAAAAAAAAAAAAAAAAAAAAA";
            kyb_connecting_enter(connecting, link.into());
            let request = next();
            assert_eq!(text(kyb_request_method(request)).ok(), Some("GET"));
            let url = text(kyb_request_url(request)).ok().unwrap();
            assert_eq!(url, "https://sync.example.org/v1/info");
            assert_eq!(kyb_request_body(request).length, 0);
            let count = kyb_request_header_count(request);
            assert!(kyb_request_header(request, count).name.data.is_null());
            kyb_request_fail(request, "there is no network".into());
            let step = until(app, connecting, 8);
            assert_eq!(step.trouble, 9);
            let message = text(step.message).ok().unwrap();
            assert!(message.contains("there is no network"), "{message}");

            // An answer, although not one that a service would give.
            kyb_connecting_enter(connecting, link.into());
            let headers = [KybHeader {
                name: "Content-Type".into(),
                value: "text/html".into(),
            }];
            let body: KybBytes = b"<html>"[..].into();
            kyb_request_answer(next(), 200, headers.as_ptr(), 1, body);
            assert_eq!(until(app, connecting, 8).trouble, 16);

            // Closing does not wait for an answer. The network stack is let go after the last one.
            kyb_connecting_enter(connecting, link.into());
            let request = next();
            let begun = Instant::now();
            kyb_app_free(app);
            kyb_connecting_free(connecting);
            assert!(begun.elapsed() < Duration::from_secs(1));
            assert_eq!(network.released.load(Ordering::Relaxed), 0);
            kyb_request_answer(request, 200, null(), 0, NO_BYTES);
        }
        let begun = Instant::now();
        while network.released.load(Ordering::Relaxed) == 0 {
            assert!(begun.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(network.released.load(Ordering::Relaxed), 1);
        assert!(came.try_recv().is_err());
    }

    /// The compiler does not compare them.
    #[test]
    fn the_header_has_every_function() {
        let names = |text: &str, before: &str| {
            let after = text.split(before).skip(1);
            let name = after.filter_map(|t| t.split_once('(').map(|(n, _)| n.trim().to_owned()));
            let mut names: Vec<String> = name.filter(|n| n.starts_with("kyb_")).collect();
            names.sort();
            names
        };
        let header = include_str!("../include/kybisis.h");
        // Without comments, where functions are mentioned.
        let code: String = header
            .split("/*")
            .map(|part| part.split_once("*/").map_or(part, |(_, code)| code))
            .collect();
        let code = code.replace("kyb_", " kyb_");
        let source = include_str!("lib.rs");
        let ours = names(source, "extern \"C\" fn ");
        let theirs = names(&code.replace(" *", " "), " ").into_iter();
        let theirs: Vec<String> = theirs.collect();
        assert!(ours.len() > 60);
        assert_eq!(ours, theirs);
    }

    #[test]
    fn a_fault_does_not_leave_this_library() {
        let quiet = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        assert_eq!(code(|| panic!("a test")), 8);
        assert_eq!(or(5, || panic!("a test")), 5);
        std::panic::set_hook(quiet);
        // SAFETY: It is valid until the next call here.
        let message = unsafe { text(kyb_message()) }.ok();
        assert_eq!(message, Some("a fault in Kybisis"));
    }
}
