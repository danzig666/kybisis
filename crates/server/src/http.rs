//! The HTTP interface, `spec/PROTOCOL.md` section 12.

use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Body, Bytes};
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use kybisis_core::control::{
    Activate, Departure, MAX_ESCROW, MAX_NOTE, MAX_ROSTER, Note, Replace, StoredRoster, Successor,
    decode_notes, encode_arrival, encode_notes,
};
use kybisis_core::ids::{SnapshotId, VaultId};
use kybisis_core::pages::PageKind;
use kybisis_core::sign::{Role, Target, content_digest, verify_request};
use kybisis_core::sync::Cursor;
use kybisis_core::wire::{
    self, Append, Code, Commit, Create, Exchange, Failure, Info, Join, Open, Upload, from_text,
    header as names, to_text,
};
use rusqlite::Connection;
use tokio::sync::{Notify, Semaphore, watch};

use crate::auth::{Replays, check_time};
use crate::backup;
use crate::config::Creation;
use crate::limiter::Limiter;
use crate::relay::{self, Relay, Side};
use crate::store::{self, Identity, StoreError};
use crate::writer::{Cell, Changed, Shared, Writer};

pub const MAX_WAIT_S: u64 = 50;
/// A client has this long to deliver a body.
const BODY_TIME: Duration = Duration::from_secs(60);
/// Bodies held in memory at a time.
const BODIES: usize = 256;
/// Creating a vault is the one request whose body is read before the sender is known.
const MAX_CREATE: u64 = 64 * 1024 + MAX_ROSTER as u64;
/// Transitions an administrator hands over at once.
const MAX_NOTES: u64 = 1 << 20;
const MAX_TARGET: usize = 512;
/// Readers of one vault that may wait at the same time. Others get their answer at once.
const WAITERS: usize = 64;

pub fn now_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |d| d.as_millis() as u64)
}

/// Fills an array from the operating system's generator.
pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).expect("the operating system provides randomness");
    bytes
}

/// Connections for reading. SQLite lets them work while the writer writes.
pub struct Readers {
    path: PathBuf,
    idle: Mutex<Vec<Connection>>,
    slots: Semaphore,
}

impl fmt::Debug for Readers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Readers").finish_non_exhaustive()
    }
}

impl Readers {
    pub fn new(path: PathBuf) -> Readers {
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
        Readers {
            path,
            idle: Mutex::new(Vec::new()),
            slots: Semaphore::new((2 * cores).clamp(4, 32)),
        }
    }

    fn with<T>(
        &self,
        read: impl FnOnce(&Connection) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let idle = self.idle.lock().expect("nobody panics holding it").pop();
        let mut db = match idle {
            Some(db) => db,
            None => store::open_reader(&self.path)?,
        };
        // One transaction, so everything read belongs to the same moment.
        let result = {
            let tx = db.transaction()?;
            read(&tx)
        };
        self.idle.lock().expect("nobody panics holding it").push(db);
        result
    }
}

/// Wakes the readers that wait for news about a vault.
#[derive(Debug, Default)]
pub struct Waiters(Mutex<HashMap<VaultId, (Arc<Notify>, usize)>>);

impl Waiters {
    pub fn wake(&self, changed: &Changed) {
        let waiting = self.0.lock().expect("nobody panics holding it");
        if changed.everyone {
            waiting.values().for_each(|(n, _)| n.notify_waiters());
        } else {
            for (notify, _) in changed.vaults.iter().filter_map(|v| waiting.get(v)) {
                notify.notify_waiters();
            }
        }
    }

    pub fn count(&self) -> usize {
        let waiting = self.0.lock().expect("nobody panics holding it");
        waiting.values().map(|(_, n)| n).sum()
    }

    fn join(self: &Arc<Waiters>, vault: VaultId) -> Option<Waiting> {
        let mut waiting = self.0.lock().expect("nobody panics holding it");
        let (notify, count) = waiting.entry(vault).or_default();
        if *count >= WAITERS {
            return None;
        }
        *count += 1;
        Some(Waiting {
            all: self.clone(),
            vault,
            notify: notify.clone(),
        })
    }
}

struct Waiting {
    all: Arc<Waiters>,
    vault: VaultId,
    notify: Arc<Notify>,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let mut waiting = self.all.0.lock().expect("nobody panics holding it");
        if let Some((_, count)) = waiting.get_mut(&self.vault) {
            *count -= 1;
            if *count == 0 {
                waiting.remove(&self.vault);
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct Counters {
    pub requests: AtomicU64,
    /// Answers that say the service is at fault or out of something.
    pub trouble: AtomicU64,
    pub quota_refusals: AtomicU64,
}

#[derive(Debug)]
pub struct App {
    pub origin: String,
    pub identity: Identity,
    pub shared: Shared,
    pub readers: Readers,
    pub writer: Writer,
    pub waiters: Arc<Waiters>,
    pub replays: Replays,
    pub relay: Relay,
    pub limiter: Limiter,
    pub new_vaults: Limiter,
    /// A proxy tells where requests come from.
    behind_proxy: bool,
    pub counters: Counters,
    pub started_ms: u64,
    pub stop: watch::Receiver<bool>,
    /// Where transitions are kept besides the database.
    notes: PathBuf,
    bodies: Semaphore,
}

// Routing ------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Health,
    Info,
    Handoff,
    Transitions,
    Connect,
    Join,
    Send([u8; 16], Side, u32),
    Receive([u8; 16], Side, u32, u64),
    End([u8; 16], Side),
    Recovery(u32, [u8; 16]),
    Vault(VaultId, Action),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Create,
    Read { after: Option<Cursor>, wait_s: u64 },
    Append,
    Usage,
    Confirm,
    Snapshot(SnapshotId),
    Pin(SnapshotId),
    Page(SnapshotId, PageKind, u32),
    Begin,
    Put(SnapshotId, PageKind, u32),
    Commit(SnapshotId),
    Discard(SnapshotId),
    Roster,
    SetRoster,
    Prepare,
    Replace,
    History(u32),
    Depart,
    Departing,
    Stay(SnapshotId),
    Finish(SnapshotId),
    Announce,
    Arrival,
    Activate,
    Withdraw,
}

impl Route {
    /// For the log, which never names a vault.
    fn template(&self) -> &'static str {
        match self {
            Route::Health => "/healthz",
            Route::Info => "/v1/info",
            Route::Handoff => "/c",
            Route::Transitions => "/v1/transitions",
            Route::Connect => "connect",
            Route::Join => "join",
            Route::Send(..) => "relay send",
            Route::Receive(..) => "relay receive",
            Route::End(..) => "relay end",
            Route::Recovery(..) => "recovery",
            Route::Vault(_, action) => match action {
                Action::Create => "create",
                Action::Read { .. } => "read",
                Action::Append => "append",
                Action::Usage => "usage",
                Action::Confirm => "confirm",
                Action::Snapshot(_) => "snapshot",
                Action::Pin(_) => "pin",
                Action::Page(..) => "page",
                Action::Begin => "upload",
                Action::Put(..) => "upload page",
                Action::Commit(_) => "commit",
                Action::Discard(_) => "discard",
                Action::Roster => "roster",
                Action::SetRoster => "set roster",
                Action::Prepare => "successor",
                Action::Replace => "replace",
                Action::History(_) => "history",
                Action::Depart => "freeze for a move",
                Action::Departing => "move",
                Action::Stay(_) => "give up a move",
                Action::Finish(_) => "finish a move",
                Action::Announce => "announce",
                Action::Arrival => "arrival",
                Action::Activate => "activate",
                Action::Withdraw => "withdraw",
            },
        }
    }
}

fn number(text: &str) -> Result<u32, Code> {
    // One spelling per number, like everywhere else.
    match text.parse::<u32>() {
        Ok(n) if n.to_string() == text => Ok(n),
        _ => Err(Code::BadRequest),
    }
}

fn kind(text: &str) -> Result<PageKind, Code> {
    match text {
        "data" => Ok(PageKind::Data),
        "index" => Ok(PageKind::Index),
        _ => Err(Code::NotFound),
    }
}

fn route(method: &Method, path: &str, query: Option<&str>) -> Result<Route, Code> {
    let snap = |s: &str| from_text(s).map(SnapshotId).ok_or(Code::NotFound);
    let segments: Vec<&str> = path.split('/').skip(1).collect();
    let (id, rest) = match (method.as_str(), segments.as_slice()) {
        ("GET", ["healthz"]) => return Ok(Route::Health),
        ("GET", ["c"]) => return Ok(Route::Handoff),
        ("GET", ["v1", "info"]) => return Ok(Route::Info),
        ("POST", ["v1", "transitions"]) => return Ok(Route::Transitions),
        ("GET", ["v1", "recovery", cell, lookup]) => {
            let lookup = from_text(lookup).ok_or(Code::NotFound)?;
            return Ok(Route::Recovery(number(cell)?, lookup));
        }
        ("POST", ["v1", "connect"]) => return Ok(Route::Connect),
        ("POST", ["v1", "connect", "join"]) => return Ok(Route::Join),
        (method, ["v1", "connect", session, side, rest @ ..]) => {
            let session = from_text(session).ok_or(Code::NotFound)?;
            let side = match *side {
                "display" => Side::Display,
                "reader" => Side::Reader,
                _ => return Err(Code::NotFound),
            };
            return match (method, rest, query) {
                ("POST", [n], None) => Ok(Route::Send(session, side, number(n)?)),
                ("GET", [n], None) => Ok(Route::Receive(session, side, number(n)?, 0)),
                ("GET", [n], Some(query)) => {
                    let wait = query.strip_prefix("wait=").ok_or(Code::BadRequest)?;
                    let wait = u64::from(number(wait)?).min(MAX_WAIT_S);
                    Ok(Route::Receive(session, side, number(n)?, wait))
                }
                ("DELETE", [], None) => Ok(Route::End(session, side)),
                _ => Err(Code::NotFound),
            };
        }
        (_, ["v1", "vaults", id, rest @ ..]) => (from_text(id).ok_or(Code::NotFound)?, rest),
        _ => return Err(Code::NotFound),
    };
    let action = match (method.as_str(), rest) {
        ("GET", []) => {
            let (mut after, mut wait_s) = (None, 0);
            for pair in query
                .unwrap_or_default()
                .split('&')
                .filter(|p| !p.is_empty())
            {
                match pair.split_once('=') {
                    Some(("after", text)) => {
                        after = Some(Cursor(from_text(text).ok_or(Code::BadRequest)?));
                    }
                    Some(("wait", text)) => wait_s = u64::from(number(text)?).min(MAX_WAIT_S),
                    _ => return Err(Code::BadRequest),
                }
            }
            return Ok(Route::Vault(VaultId(id), Action::Read { after, wait_s }));
        }
        ("POST", []) => Action::Create,
        ("POST", ["log"]) => Action::Append,
        ("GET", ["usage"]) => Action::Usage,
        ("POST", ["confirm"]) => Action::Confirm,
        ("GET", ["snapshots", s]) => Action::Snapshot(snap(s)?),
        ("POST", ["snapshots", s, "pin"]) => Action::Pin(snap(s)?),
        ("GET", ["snapshots", s, "pages", k, n]) => Action::Page(snap(s)?, kind(k)?, number(n)?),
        ("POST", ["uploads"]) => Action::Begin,
        ("PUT", ["uploads", s, "pages", k, n]) => Action::Put(snap(s)?, kind(k)?, number(n)?),
        ("POST", ["uploads", s, "commit"]) => Action::Commit(snap(s)?),
        ("DELETE", ["uploads", s]) => Action::Discard(snap(s)?),
        ("GET", ["roster"]) => Action::Roster,
        ("PUT", ["roster"]) => Action::SetRoster,
        ("POST", ["successors"]) => Action::Prepare,
        ("POST", ["replace"]) => Action::Replace,
        ("GET", ["history", n]) => Action::History(number(n)?),
        ("POST", ["move"]) => Action::Depart,
        ("GET", ["move"]) => Action::Departing,
        ("DELETE", ["move", s]) => Action::Stay(snap(s)?),
        ("POST", ["move", s, "finish"]) => Action::Finish(snap(s)?),
        ("POST", ["arrival"]) => Action::Announce,
        ("GET", ["arrival"]) => Action::Arrival,
        ("POST", ["arrival", "activate"]) => Action::Activate,
        ("DELETE", ["arrival"]) => Action::Withdraw,
        _ => return Err(Code::NotFound),
    };
    if query.is_some() {
        return Err(Code::BadRequest);
    }
    Ok(Route::Vault(VaultId(id), action))
}

// Answers ------------------------------------------------------------------------------------

struct Answer {
    body: Vec<u8>,
    content_type: &'static str,
    /// Allowance revision, when the answer is about a vault.
    policy: Option<String>,
}

impl Answer {
    fn cbor(body: Result<Vec<u8>, kybisis_core::cbor::Error>) -> Result<Answer, StoreError> {
        Ok(Answer {
            body: body.map_err(|_| Code::Internal)?,
            content_type: "application/cbor",
            policy: None,
        })
    }

    /// Success with nothing to add.
    fn done() -> Answer {
        Answer {
            body: Vec::new(),
            content_type: "application/cbor",
            policy: None,
        }
    }

    fn with_policy(self, policy: String) -> Answer {
        Answer {
            policy: Some(policy),
            ..self
        }
    }
}

const HANDOFF: &str = "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width\"><title>Kybisis</title>\
<p>This link connects a device. Open it with an app that uses Kybisis, or paste it there.\
<p>Anyone who has the link can use it, so do not share it.</html>";

fn failure_of(error: StoreError) -> Failure {
    match error {
        StoreError::Refused(failure) => failure,
        other => {
            eprintln!("{other}");
            Code::Internal.into()
        }
    }
}

fn text_header(headers: &HeaderMap, name: &str) -> Result<String, Code> {
    let mut all = headers.get_all(name).iter();
    let value = all.next().ok_or(Code::BadSignature)?;
    if all.next().is_some() {
        return Err(Code::BadSignature);
    }
    value
        .to_str()
        .map(str::to_owned)
        .map_err(|_| Code::BadSignature)
}

impl App {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        origin: String,
        identity: Identity,
        shared: Shared,
        path: PathBuf,
        writer: Writer,
        waiters: Arc<Waiters>,
        stop: watch::Receiver<bool>,
        behind_proxy: bool,
    ) -> App {
        App {
            origin,
            identity,
            shared,
            notes: backup::notes_dir(&path.with_file_name("backups")),
            readers: Readers::new(path),
            writer,
            waiters,
            replays: Replays::default(),
            relay: Relay::default(),
            limiter: Limiter::calls(),
            new_vaults: Limiter::vaults(),
            behind_proxy,
            counters: Counters::default(),
            started_ms: now_ms(),
            stop,
            bodies: Semaphore::new(BODIES),
        }
    }

    /// Runs `read` on a thread that may block.
    pub async fn read<T: Send + 'static>(
        self: &Arc<App>,
        read: impl FnOnce(&Connection) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        let slot = tokio::time::timeout(Duration::from_secs(10), self.readers.slots.acquire());
        let _slot = slot
            .await
            .map_err(|_| Code::Busy)?
            .map_err(|_| Code::Busy)?;
        let app = self.clone();
        tokio::task::spawn_blocking(move || app.readers.with(read))
            .await
            .unwrap_or(Err(Code::Internal.into()))
    }

    async fn write(
        &self,
        id: VaultId,
        job: impl FnOnce(&mut Cell<'_>) -> Result<(), StoreError> + Send + 'static,
    ) -> Result<Answer, StoreError> {
        self.writer
            .run(move |cell| {
                job(cell)?;
                cell.changed.vaults.insert(id);
                Ok(())
            })
            .await
            .map(|()| Answer::done())
    }

    pub async fn handle<B>(
        self: Arc<App>,
        request: Request<B>,
        peer: IpAddr,
    ) -> Result<Response<Full<Bytes>>, Infallible>
    where
        B: Body<Data = Bytes> + Unpin,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let begun = Instant::now();
        let live = self.shared.get();
        let origin = request.headers().get(header::ORIGIN).cloned();
        let allowed = origin.filter(|o| {
            live.browser_origins
                .iter()
                .any(|a| a == "*" || a.as_bytes() == o.as_bytes())
        });
        let method = request.method().clone();
        let preflight = method == Method::OPTIONS && allowed.is_some();
        let route = route(&method, request.uri().path(), request.uri().query());
        let result = match route {
            _ if preflight => Ok(Answer::done()),
            Err(code) => Err(code.into()),
            Ok(route) => self.answer(route, request, peer).await,
        };
        let (status, answer) = match result {
            Ok(answer) => (StatusCode::OK, answer),
            Err(error) => {
                let failure = failure_of(error);
                if failure.code == Code::VaultQuota {
                    self.counters.quota_refusals.fetch_add(1, Ordering::Relaxed);
                }
                let status = StatusCode::from_u16(failure.code.status());
                (
                    status.unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    Answer {
                        body: failure.encode(),
                        ..Answer::done()
                    },
                )
            }
        };
        self.counters.requests.fetch_add(1, Ordering::Relaxed);
        if status.is_server_error() && status != StatusCode::INSUFFICIENT_STORAGE {
            self.counters.trouble.fetch_add(1, Ordering::Relaxed);
        }
        if live.log_requests {
            let route = route.map_or("unknown", |r| r.template());
            let ms = begun.elapsed().as_millis();
            eprintln!("{} {route} {} {ms} ms", method, status.as_u16());
        }
        Ok(self.respond(status, answer, allowed, preflight))
    }

    fn respond(
        &self,
        status: StatusCode,
        answer: Answer,
        browser: Option<HeaderValue>,
        preflight: bool,
    ) -> Response<Full<Bytes>> {
        let text = |s: &str| HeaderValue::from_str(s).expect("plain text");
        let fixed = HeaderValue::from_static;
        let restore_id = to_text(&self.identity.restore_id.to_be_bytes());
        let mut response = Response::new(Full::new(Bytes::from(answer.body)));
        *response.status_mut() = status;
        let headers = response.headers_mut();
        headers.insert(header::CONTENT_TYPE, fixed(answer.content_type));
        headers.insert(header::CACHE_CONTROL, fixed("no-store"));
        headers.insert(header::X_CONTENT_TYPE_OPTIONS, fixed("nosniff"));
        headers.insert(header::REFERRER_POLICY, fixed("no-referrer"));
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            fixed("default-src 'none'; frame-ancestors 'none'"),
        );
        headers.insert(
            HeaderName::from_static(names::TIME),
            text(&now_ms().to_string()),
        );
        headers.insert(
            HeaderName::from_static(names::RESTORE_ID),
            text(&restore_id),
        );
        if let Some(policy) = answer.policy {
            headers.insert(HeaderName::from_static(names::POLICY), text(&policy));
        }
        if matches!(
            status,
            StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS
        ) {
            headers.insert(header::RETRY_AFTER, fixed("5"));
        }
        headers.insert(header::VARY, fixed("Origin"));
        if let Some(origin) = browser {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
            headers.insert(
                header::ACCESS_CONTROL_EXPOSE_HEADERS,
                fixed("kybisis-time, kybisis-restore-id, kybisis-policy, retry-after"),
            );
        }
        if preflight {
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                fixed("GET, POST, PUT, DELETE"),
            );
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                fixed("content-digest, content-type, kybisis-token, signature, signature-input"),
            );
            headers.insert(header::ACCESS_CONTROL_MAX_AGE, fixed("7200"));
        }
        response
    }

    async fn answer<B>(
        self: &Arc<App>,
        route: Route,
        request: Request<B>,
        peer: IpAddr,
    ) -> Result<Answer, StoreError>
    where
        B: Body<Data = Bytes> + Unpin,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let (id, action) = match route {
            Route::Health => {
                return Ok(Answer {
                    body: b"ok\n".to_vec(),
                    content_type: "text/plain",
                    policy: None,
                });
            }
            Route::Handoff => {
                return Ok(Answer {
                    body: HANDOFF.into(),
                    content_type: "text/html; charset=utf-8",
                    policy: None,
                });
            }
            Route::Info => return self.info().await,
            Route::Transitions => return self.hand_over(request).await,
            Route::Recovery(cell, lookup) => {
                let from = sender(request.headers(), peer, self.behind_proxy);
                self.limiter.spend(from, Instant::now())?;
                let note = self
                    .read(move |db| store::recovery(db, cell, lookup))
                    .await?;
                return Ok(Answer {
                    body: note,
                    content_type: "application/octet-stream",
                    policy: None,
                });
            }
            Route::Vault(id, action) => (id, action),
            _ => return self.pass_on(route, request, peer).await,
        };
        let limits = self.shared.get().limits;
        // Encoding adds identifiers and field names to what is limited.
        let room = 1024;
        let max_body = match action {
            Action::Create | Action::Announce => MAX_CREATE,
            Action::Depart => (MAX_NOTE + MAX_ROSTER) as u64 + room,
            Action::Activate => MAX_ROSTER as u64 + room,
            Action::Append | Action::Commit(_) => limits.fragment + room,
            Action::Put(..) => limits.snapshot_page,
            Action::SetRoster => (MAX_ROSTER + MAX_ESCROW) as u64 + room,
            Action::Prepare => MAX_CREATE + room,
            Action::Replace => (MAX_NOTE + MAX_ROSTER + MAX_ESCROW) as u64 + room,
            _ => room,
        };
        let from = sender(request.headers(), peer, self.behind_proxy);
        let body = self.authenticate(id, action, request, max_body).await?;
        let malformed = |_| StoreError::from(Code::BadRequest);
        let now = now_ms();
        match action {
            Action::Create | Action::Announce => {
                if self.shared.get().create == Creation::Closed {
                    return Err(Code::NotAllowed.into());
                }
                let create = Create::decode(&body).map_err(malformed)?;
                let app = self.clone();
                self.write(id, move |cell| {
                    // Repeating a request that had arrived costs nothing. So whoever is told to
                    // come back later knows that there is no vault.
                    if !store::exists(cell.db, id)? && !store::has_link(cell.db, &create, now)? {
                        app.new_vaults.spend(from, Instant::now())?;
                    }
                    cell.reserve(create.manifest.len() as u64, false)?;
                    let make = match action {
                        Action::Announce => store::announce,
                        _ => store::create,
                    };
                    make(cell.db, &cell.live.limits, id, &create, now)
                })
                .await
            }
            Action::Read { after, wait_s } => self.read_log(id, after, wait_s).await,
            Action::Append => {
                let append = Append::decode(&body).map_err(malformed)?;
                let tag = random();
                let (page, policy) = self
                    .writer
                    .run(move |cell| {
                        let limits = cell.live.limits;
                        let before = store::usage(cell.db, id)?.used_bytes;
                        let page = store::append(cell.db, &limits, id, &append, tag, now)?;
                        let usage = store::usage(cell.db, id)?;
                        // A repeated append stores nothing and works on a full disk as well.
                        if usage.used_bytes > before {
                            cell.reserve(append.batch.len() as u64, false)?;
                            cell.changed.vaults.insert(id);
                        }
                        Ok((page, usage.policy_revision))
                    })
                    .await?;
                Ok(Answer::cbor(page.encode())?.with_policy(policy))
            }
            Action::Usage => {
                let usage = self.read(move |db| store::usage(db, id)).await?;
                Ok(Answer::cbor(usage.encode())?.with_policy(usage.policy_revision))
            }
            Action::Confirm => {
                self.write(id, move |cell| store::confirm(cell.db, id))
                    .await
            }
            Action::Snapshot(snapshot) => {
                let read = move |db: &Connection| store::snapshot(db, id, snapshot);
                Answer::cbor(self.read(read).await?.encode())
            }
            Action::Pin(snapshot) => {
                let pin = move |cell: &mut Cell<'_>| store::pin(cell.db, id, snapshot, now);
                Answer::cbor(self.writer.run(pin).await?.encode())
            }
            Action::Page(snapshot, kind, n) => {
                let read = move |db: &Connection| store::page(db, id, snapshot, kind, n);
                Ok(Answer {
                    body: self.read(read).await?,
                    content_type: "application/octet-stream",
                    policy: None,
                })
            }
            Action::Begin => {
                let upload = Upload::decode(&body).map_err(malformed)?;
                self.write(id, move |cell| {
                    cell.reserve(upload.bytes, true)?;
                    store::begin_upload(cell.db, &cell.live.limits, id, &upload, now)
                })
                .await
            }
            Action::Put(snapshot, kind, n) => {
                let put = move |cell: &mut Cell<'_>| {
                    cell.reserve(body.len() as u64, true)?;
                    let page = (kind, n);
                    store::put_page(cell.db, &cell.live.limits, id, snapshot, page, &body)
                };
                self.writer.run(put).await.map(|()| Answer::done())
            }
            Action::Commit(snapshot) => {
                let commit = Commit::decode(&body).map_err(malformed)?;
                self.write(id, move |cell| {
                    let limits = cell.live.limits;
                    store::commit_upload(cell.db, &limits, id, snapshot, &commit, now)
                })
                .await
            }
            Action::Discard(snapshot) => {
                let discard =
                    move |cell: &mut Cell<'_>| store::discard_upload(cell.db, id, snapshot);
                self.writer.run(discard).await.map(|()| Answer::done())
            }
            Action::Roster => {
                let roster = self.read(move |db| store::roster(db, id)).await?;
                Answer::cbor(roster.encode())
            }
            Action::History(back) => {
                let note = self.read(move |db| store::history(db, id, back)).await?;
                Answer::cbor(encode_notes(note.as_slice()))
            }
            Action::SetRoster => {
                let roster = StoredRoster::decode(&body).map_err(malformed)?;
                self.write(id, move |cell| store::set_roster(cell.db, id, &roster))
                    .await
            }
            Action::Prepare => {
                let successor = Successor::decode(&body).map_err(malformed)?;
                let prepare = move |cell: &mut Cell<'_>| {
                    cell.reserve(successor.create.manifest.len() as u64, true)?;
                    store::prepare_successor(cell.db, &cell.live.limits, id, &successor, now)
                };
                self.writer.run(prepare).await.map(|()| Answer::done())
            }
            Action::Replace => {
                let replace = Replace::decode(&body).map_err(malformed)?;
                if replace.note.body.len() > MAX_NOTE {
                    return Err(Code::TooLarge.into());
                }
                let note = replace.note.clone();
                let done = self
                    .write(id, move |cell| {
                        // Nearly all of it takes the place of what the source loses.
                        cell.reserve(replace.note.body.len() as u64, true)?;
                        store::replace(cell.db, id, &replace)
                    })
                    .await?;
                self.keep(vec![note]).await;
                Ok(done)
            }
            Action::Depart => {
                let departure = Departure::decode(&body).map_err(malformed)?;
                if departure.note.body.len() > MAX_NOTE {
                    return Err(Code::TooLarge.into());
                }
                self.write(id, move |cell| {
                    cell.reserve(body.len() as u64, true)?;
                    store::depart(cell.db, id, &departure)
                })
                .await
            }
            Action::Departing => {
                let departure = self.read(move |db| store::departing(db, id)).await?;
                Answer::cbor(departure.encode())
            }
            Action::Stay(attempt) => {
                self.write(id, move |cell| store::stay(cell.db, id, attempt))
                    .await
            }
            Action::Finish(attempt) => {
                let given = match body.is_empty() {
                    true => None,
                    false => decode_notes(&body).map_err(malformed)?.pop(),
                };
                if given.as_ref().is_some_and(|n| n.body.len() > MAX_NOTE) {
                    return Err(Code::TooLarge.into());
                }
                let finish = move |cell: &mut Cell<'_>| {
                    cell.reserve(body.len() as u64, true)?;
                    let note = store::finish(cell.db, id, attempt, given.as_ref())?;
                    cell.changed.vaults.insert(id);
                    Ok(note)
                };
                let note = self.writer.run(finish).await?;
                self.keep(vec![note]).await;
                Ok(Answer::done())
            }
            Action::Arrival => {
                let state = self.read(move |db| store::arrival(db, id)).await?;
                Answer::cbor(encode_arrival(state))
            }
            Action::Activate => {
                let activate = Activate::decode(&body).map_err(malformed)?;
                self.write(id, move |cell| {
                    cell.reserve(activate.roster.len() as u64, true)?;
                    store::activate(cell.db, id, &activate)
                })
                .await
            }
            Action::Withdraw => {
                self.write(id, move |cell| store::withdraw(cell.db, id))
                    .await
            }
        }
    }

    /// Copies transitions to where the backups are. They are committed already, and starting the
    /// service makes up for what fails here.
    async fn keep(&self, notes: Vec<Note>) {
        let dir = self.notes.clone();
        let kept = tokio::task::spawn_blocking(move || {
            notes
                .iter()
                .try_for_each(|note| backup::keep_note(&dir, note))
        });
        if let Err(error) = kept.await.unwrap_or_else(|e| Err(e.to_string())) {
            eprintln!("a transition is not kept with the backups: {error}");
        }
    }

    /// Takes in transitions that a restored service has not heard of. Whoever brings them, the
    /// signatures in them decide.
    async fn hand_over<B>(self: &Arc<App>, request: Request<B>) -> Result<Answer, StoreError>
    where
        B: Body<Data = Bytes> + Unpin,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let body = self.collect(request.into_body(), MAX_NOTES).await?;
        let notes = decode_notes(&body).map_err(|_| Code::BadRequest)?;
        if notes.iter().any(|note| note.body.len() > MAX_NOTE) {
            return Err(Code::TooLarge.into());
        }
        let copy = notes.clone();
        self.writer
            .run(move |cell| {
                cell.reserve(body.len() as u64, true)?;
                if store::hand_over(cell.db, &notes)? > 0 {
                    cell.changed.everyone = true;
                }
                Ok(())
            })
            .await?;
        self.keep(copy).await;
        Ok(Answer::done())
    }

    async fn collect<B>(&self, body: B, max: u64) -> Result<Vec<u8>, StoreError>
    where
        B: Body<Data = Bytes> + Unpin,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let collected = tokio::time::timeout(BODY_TIME, async {
            let _slot = self.bodies.acquire().await.map_err(|_| Code::Busy)?;
            let body = Limited::new(body, max as usize).collect().await;
            body.map(|b| b.to_bytes().to_vec()).map_err(|e| {
                if e.is::<http_body_util::LengthLimitError>() {
                    Code::TooLarge
                } else {
                    Code::BadRequest
                }
            })
        });
        Ok(collected.await.map_err(|_| Code::BadRequest)??)
    }

    /// Checks who sent the request, then reads the body and checks that it is the signed one.
    async fn authenticate<B>(
        self: &Arc<App>,
        id: VaultId,
        action: Action,
        request: Request<B>,
        max_body: u64,
    ) -> Result<Vec<u8>, StoreError>
    where
        B: Body<Data = Bytes> + Unpin,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let (head, body) = request.into_parts();
        let has_body = matches!(head.method, Method::POST | Method::PUT);
        let target = head.uri.path_and_query().map_or("/", |t| t.as_str());
        if target.len() > MAX_TARGET {
            return Err(Code::BadRequest.into());
        }
        let uri = format!("{}{target}", self.origin);
        let input = text_header(&head.headers, "signature-input")?;
        let signature = text_header(&head.headers, "signature")?;
        let digest = if has_body {
            Some(text_header(&head.headers, "content-digest")?)
        } else {
            None
        };
        let verify = |key: &[u8; 32]| {
            let target = Target {
                method: head.method.as_str(),
                uri: &uri,
                digest: digest.as_deref(),
            };
            verify_request(key, &target, &input, &signature).map_err(|_| Code::BadSignature)
        };
        let role = match action {
            Action::Create
            | Action::Confirm
            | Action::SetRoster
            | Action::Prepare
            | Action::Replace
            | Action::Depart
            | Action::Departing
            | Action::Stay(_)
            | Action::Finish(_)
            | Action::Announce
            | Action::Arrival
            | Action::Activate
            | Action::Withdraw => Role::Admin,
            _ => Role::Member,
        };
        let is_new = matches!(action, Action::Create | Action::Announce);
        if !is_new {
            let keys = self.read(move |db| store::keys(db, id)).await?;
            let params = verify(match role {
                Role::Admin => &keys.admin,
                Role::Member => &keys.member,
            })?;
            if params.role != role {
                return Err(Code::NotAllowed.into());
            }
            check_time(&params, now_ms(), self.started_ms)?;
            self.replays.check(id, &params, now_ms())?;
        }
        if !has_body {
            return Ok(Vec::new());
        }
        let body = self.collect(body, max_body).await?;
        if digest != Some(content_digest(&body)) {
            return Err(Code::BadSignature.into());
        }
        if is_new {
            // Signed with the key that the vault will belong to. Repeating it changes nothing, so
            // its nonce need not be remembered for strangers.
            let create = Create::decode(&body).map_err(|_| Code::BadRequest)?;
            let params = verify(&create.admin_pub)?;
            if params.role != role {
                return Err(Code::NotAllowed.into());
            }
            check_time(&params, now_ms(), self.started_ms)?;
        }
        Ok(body)
    }

    /// The relay.
    async fn pass_on<B>(
        self: &Arc<App>,
        route: Route,
        request: Request<B>,
        peer: IpAddr,
    ) -> Result<Answer, StoreError>
    where
        B: Body<Data = Bytes> + Unpin,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        if !self.shared.get().relay {
            return Err(Code::NotFound.into());
        }
        let (head, body) = request.into_parts();
        let token = || {
            let text = head.headers.get(names::TOKEN).and_then(|t| t.to_str().ok());
            text.and_then(from_text).ok_or(Code::NotFound)
        };
        match route {
            Route::Connect | Route::Join => {
                let from = sender(&head.headers, peer, self.behind_proxy);
                let body = self.collect(body, 256).await?;
                let now = Instant::now();
                let bad = |_| Code::BadRequest;
                let ((session, expires_s), locator) = if route == Route::Connect {
                    let open = Open::decode(&body).map_err(bad)?;
                    self.limiter.spend(from, now)?;
                    self.relay
                        .open(open.join, open.token, open.digits, random(), now)?
                } else {
                    let Join { join, token } = Join::decode(&body).map_err(bad)?;
                    self.limiter.spend(from, now)?;
                    (self.relay.join(&join, token, now)?, None)
                };
                let exchange = Exchange {
                    session,
                    expires_s,
                    locator,
                };
                Answer::cbor(exchange.encode())
            }
            Route::Send(session, side, n) => {
                let token = token()?;
                // Nobody without a place here gets to send a body.
                self.relay
                    .receive(session, side, token, u32::MAX, Instant::now())?;
                let message = self.collect(body, relay::MAX_MESSAGE as u64).await?;
                self.relay
                    .send(session, side, token, n, message, Instant::now())?;
                Ok(Answer::done())
            }
            Route::Receive(session, side, n, wait_s) => {
                let token = token()?;
                let until = tokio::time::Instant::now() + Duration::from_secs(wait_s);
                let mut stop = self.stop.clone();
                loop {
                    let find = || self.relay.receive(session, side, token, n, Instant::now());
                    let (_, news) = find()?;
                    // Listening starts before looking, so nothing falls between the two.
                    let mut news = std::pin::pin!(news.notified_owned());
                    news.as_mut().enable();
                    let (message, _) = find()?;
                    let waited = message.is_some()
                        || tokio::select! {
                            () = news => false,
                            () = tokio::time::sleep_until(until) => true,
                            _ = stop.wait_for(|stop| *stop) => true,
                        };
                    if waited {
                        return Ok(Answer {
                            body: message.unwrap_or_default(),
                            content_type: "application/octet-stream",
                            policy: None,
                        });
                    }
                }
            }
            Route::End(session, side) => {
                self.relay.end(session, side, token()?, Instant::now())?;
                Ok(Answer::done())
            }
            _ => Err(Code::NotFound.into()),
        }
    }

    async fn info(self: &Arc<App>) -> Result<Answer, StoreError> {
        let live = self.shared.get();
        let limits = live.limits;
        let (default_vault_bytes, has_room) = self
            .read(move |db| {
                let default = store::server_policy(db)?.default_bytes();
                Ok((default, store::has_room(db, &limits)?))
            })
            .await?;
        // When it is full, devices know before their users compare anything.
        let create = match live.create {
            Creation::Open if !has_room => Creation::Key,
            other => other,
        };
        let info = Info {
            versions: vec![wire::VERSION],
            service: self.identity.service,
            cell: self.identity.cell,
            create: create.name().to_owned(),
            default_vault_bytes,
            max_batch_bytes: live.limits.fragment,
            max_page_bytes: live.limits.snapshot_page,
            max_wait_s: MAX_WAIT_S,
        };
        Answer::cbor(info.encode())
    }

    async fn read_log(
        self: &Arc<App>,
        id: VaultId,
        after: Option<Cursor>,
        wait_s: u64,
    ) -> Result<Answer, StoreError> {
        let limits = self.shared.get().limits;
        let read = move |db: &Connection| {
            let page = store::read(db, &limits, id, after)?;
            Ok((page, store::usage(db, id)?.policy_revision))
        };
        // Listening starts before reading, so nothing falls between the two.
        let waiting = if wait_s > 0 {
            self.waiters.join(id)
        } else {
            None
        };
        let mut news = waiting.as_ref().map(|w| Box::pin(w.notify.notified()));
        if let Some(news) = &mut news {
            news.as_mut().enable();
        }
        let (mut page, mut policy) = self.read(read).await?;
        if let Some(news) = news
            && page.entries.is_empty()
        {
            let mut stop = self.stop.clone();
            let woken = tokio::select! {
                () = news => true,
                () = tokio::time::sleep(Duration::from_secs(wait_s)) => false,
                _ = stop.wait_for(|stop| *stop) => false,
            };
            if woken {
                (page, policy) = self.read(read).await?;
            }
        }
        Ok(Answer::cbor(page.encode())?.with_policy(policy))
    }
}

/// Where a request comes from. A proxy adds that at the end of what the sender claims.
fn sender(headers: &HeaderMap, peer: IpAddr, behind_proxy: bool) -> IpAddr {
    let told = || {
        let last = headers.get_all("x-forwarded-for").iter().next_back()?;
        last.to_str().ok()?.rsplit(',').next()?.trim().parse().ok()
    };
    let told = if behind_proxy { told() } else { None };
    told.unwrap_or(peer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_proxy_is_believed_about_addresses() {
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        let from = |values: &[&str], behind_proxy| {
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append("x-forwarded-for", value.parse().unwrap());
            }
            sender(&headers, peer, behind_proxy).to_string()
        };
        assert_eq!(from(&["192.0.2.1"], false), "127.0.0.1");
        assert_eq!(from(&["192.0.2.1"], true), "192.0.2.1");
        // What the sender claimed itself comes first.
        assert_eq!(from(&["192.0.2.9, 192.0.2.1"], true), "192.0.2.1");
        assert_eq!(from(&["192.0.2.9", "2001:db8::1"], true), "2001:db8::1");
        assert_eq!(from(&["192.0.2.1, nonsense"], true), "127.0.0.1");
        assert_eq!(from(&[], true), "127.0.0.1");
    }

    #[test]
    fn routes_have_one_spelling() {
        let v = to_text(&[1; 16]);
        let s = to_text(&[2; 16]);
        let find = |method: &str, path: &str, query| {
            route(&Method::from_bytes(method.as_bytes()).unwrap(), path, query)
        };
        let page = format!("/v1/vaults/{v}/snapshots/{s}/pages/data/12");
        assert_eq!(
            find("GET", &page, None),
            Ok(Route::Vault(
                VaultId([1; 16]),
                Action::Page(SnapshotId([2; 16]), PageKind::Data, 12)
            ))
        );
        assert_eq!(find("GET", &page, Some("x=1")), Err(Code::BadRequest));
        assert_eq!(find("PUT", &page, None), Err(Code::NotFound));
        for bad in ["012", "+12", "-1", "4294967296", ""] {
            let path = page.replace("/12", &format!("/{bad}"));
            assert_eq!(find("GET", &path, None), Err(Code::BadRequest), "{bad}");
        }
        let vault = format!("/v1/vaults/{v}");
        let query = format!("after={s}&wait=99");
        let read = Action::Read {
            after: Some(Cursor([2; 16])),
            wait_s: MAX_WAIT_S,
        };
        assert_eq!(
            find("GET", &vault, Some(&query)),
            Ok(Route::Vault(VaultId([1; 16]), read))
        );
        assert_eq!(find("GET", &vault, Some("before=1")), Err(Code::BadRequest));
        for path in [
            "/",
            "/v1",
            "/v1/vaults/",
            "/v1/vaults/short",
            "//healthz",
            "/healthz/",
        ] {
            assert_eq!(find("GET", path, None), Err(Code::NotFound), "{path}");
        }
    }
}
