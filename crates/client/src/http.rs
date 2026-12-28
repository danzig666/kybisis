//! Signed requests, `spec/PROTOCOL.md` section 12.

use std::fmt;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http::{Method, Request, Response};
use kybisis_core::cbor;
use kybisis_core::connect::Broken;
use kybisis_core::delivery::Rejected;
use kybisis_core::envelope::EnvelopeError;
use kybisis_core::hlc::TimeSource;
use kybisis_core::ids::VaultId;
use kybisis_core::keys::AdminSecret;
use kybisis_core::keys::MemberSecret;
use kybisis_core::recovery::RecoveryCode;
use kybisis_core::replica::EditError;
use kybisis_core::roster::RosterError;
use kybisis_core::sign::{Params, Role, Target, content_digest, sign_request};
use kybisis_core::wire::{Code, Failure, Info, from_text, header, to_text};

use crate::transport::{Network, Transport, default_transport};

const LIFETIME_S: u64 = 60;

#[derive(Clone, Debug)]
pub enum Error {
    /// The service cannot be reached. Nothing is lost; try again later.
    Offline(String),
    /// The service refused in a way that synchronization does not resolve by itself.
    Refused(Failure),
    /// An answer or a stored value breaks the protocol.
    Invalid(String),
    /// Content that does not decrypt, or a snapshot that does not match its manifest.
    Damaged(&'static str),
    Local(String),
    Edit(EditError),
    /// Connecting devices did not work, for a reason that the user can do something about.
    Connecting(Reason),
    /// Someone ended it on purpose.
    Interrupted,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Offline(why) => write!(f, "the service cannot be reached: {why}"),
            Error::Refused(failure) => match failure.space {
                Some((needed, limit)) => write!(
                    f,
                    "the vault is full: {needed} bytes needed, {limit} allowed"
                ),
                None => write!(f, "the service refused: {}", failure.code.name()),
            },
            Error::Invalid(why) => write!(f, "invalid data: {why}"),
            Error::Damaged(what) => write!(f, "{what} cannot be trusted"),
            Error::Local(why) => write!(f, "local copy: {why}"),
            Error::Connecting(reason) => reason.fmt(f),
            Error::Interrupted => f.write_str("interrupted"),
            Error::Edit(EditError::NotLive) => f.write_str("there is no such record"),
            Error::Edit(EditError::NotDeleted) => f.write_str("the record is not deleted"),
            Error::Edit(EditError::TooLarge { bytes }) => {
                write!(f, "a change of {bytes} bytes is too large")
            }
            Error::Edit(EditError::Unencodable(why)) => write!(f, "{why:?}"),
        }
    }
}

impl std::error::Error for Error {}

/// Why devices were not connected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// Nothing that leads to a device, a service or an access code.
    NotACode,
    /// Too old, or the other device stopped.
    Expired,
    Used,
    WrongDigits,
    Declined,
    /// Digits need to be looked up somewhere.
    NoRelay,
    /// The code or sheet is for another app.
    OtherApp,
    OldSheet,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Reason::NotACode => "this does not lead to a device or a service",
            Reason::Expired => "the code has expired, or the other device stopped; show a new one",
            Reason::Used => "another device has used this code; show a new one",
            Reason::WrongDigits => "the digits were not the same; show new ones",
            Reason::Declined => "the other device declined",
            Reason::NoRelay => "a service where the devices can meet is missing",
            Reason::OtherApp => "it belongs to another application",
            Reason::OldSheet => {
                "the service does not know this access code; it may have been replaced by a newer one"
            }
        })
    }
}

impl From<cbor::Error> for Error {
    fn from(error: cbor::Error) -> Error {
        Error::Invalid(format!("{error:?}"))
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Error {
        Error::Local(error.to_string())
    }
}

impl From<EnvelopeError> for Error {
    fn from(_: EnvelopeError) -> Error {
        Error::Damaged("encrypted content")
    }
}

impl From<Rejected> for Error {
    fn from(_: Rejected) -> Error {
        Error::Damaged("sealed access")
    }
}

impl From<RosterError> for Error {
    fn from(error: RosterError) -> Error {
        match error {
            RosterError::Rejected => Error::Damaged("the device list"),
            other => Error::Invalid(other.to_string()),
        }
    }
}

impl From<Broken> for Error {
    fn from(error: Broken) -> Error {
        match error {
            Broken::WrongDigits => Error::Connecting(Reason::WrongDigits),
            Broken::Declined => Error::Connecting(Reason::Declined),
            other => Error::Invalid(other.to_string()),
        }
    }
}

impl From<EditError> for Error {
    fn from(error: EditError) -> Error {
        Error::Edit(error)
    }
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).expect("the operating system provides randomness");
    bytes
}

pub fn wall_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |d| d.as_millis() as u64)
}

/// The keys this device signs with.
pub struct Keys {
    pub member: MemberSecret,
    pub admin: Option<AdminSecret>,
}

impl fmt::Debug for Keys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Keys(..)")
    }
}

/// Ends requests and pauses from another thread.
#[derive(Clone, Default)]
pub struct Interrupt(Arc<(Mutex<Running>, Condvar)>);

#[derive(Default)]
struct Running {
    /// Interruptions so far. One that comes before a wait has begun counts too.
    count: u64,
    /// Nothing may begin any more.
    stopped: bool,
    /// The request that is on its way, and whether it only waits for news.
    request: Option<(Sender<Option<Answer>>, bool)>,
}

type Answer = Result<Response<Vec<u8>>, String>;

impl fmt::Debug for Interrupt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Interrupt(..)")
    }
}

impl Interrupt {
    fn running(&self) -> MutexGuard<'_, Running> {
        self.0.0.lock().expect("nobody panics holding it")
    }

    pub fn count(&self) -> u64 {
        self.running().count
    }

    pub fn is_stopped(&self) -> bool {
        self.running().stopped
    }

    /// Ends a wait for news. Everything else goes on.
    pub fn interrupt(&self) {
        let mut running = self.running();
        running.count += 1;
        if let Some((request, true)) = &running.request {
            let _ = request.send(None);
        }
        self.0.1.notify_all();
    }

    /// Ends everything, for good.
    pub fn stop(&self) {
        let mut running = self.running();
        running.stopped = true;
        if let Some((request, _)) = &running.request {
            let _ = request.send(None);
        }
        self.0.1.notify_all();
    }

    /// Pauses. Returns false if it was stopped.
    pub fn pause(&self, time: Duration) -> bool {
        let running = self.running();
        let goes_on = |running: &mut Running| !running.stopped;
        let result = self.0.1.wait_timeout_while(running, time, goes_on);
        !result.expect("nobody panics holding it").0.stopped
    }

    /// Waits for an interruption after the first `since`, for `time` at most.
    pub fn rest(&self, since: u64, time: Option<Duration>) {
        let running = self.running();
        let goes_on = |running: &mut Running| !running.stopped && running.count == since;
        let ended = "nobody panics holding it";
        match time {
            Some(time) => drop(
                self.0
                    .1
                    .wait_timeout_while(running, time, goes_on)
                    .expect(ended),
            ),
            None => drop(self.0.1.wait_while(running, goes_on).expect(ended)),
        }
    }

    /// Runs a request on a thread of its own, and gives up on it when it was stopped. One that waits
    /// for news also ends if there was an interruption after the first `since`.
    ///
    /// Nothing stops the request itself. It ends at the latest when the service is tired of
    /// waiting, and at once if this device writes something.
    fn run(
        &self,
        network: &Network,
        request: Request<Vec<u8>>,
        since: Option<u64>,
    ) -> Option<Answer> {
        let (answers, answer) = channel();
        {
            let mut running = self.running();
            if running.stopped || since.is_some_and(|since| running.count != since) {
                return None;
            }
            running.request = Some((answers.clone(), since.is_some()));
        }
        let network = network.clone();
        let started = std::thread::Builder::new()
            .name("kybisis-request".to_owned())
            .spawn(move || {
                let run = std::panic::AssertUnwindSafe(|| network.run(request));
                let answer = std::panic::catch_unwind(run);
                let failed = |_| Err("the network stack failed".to_owned());
                let _ = answers.send(Some(answer.unwrap_or_else(failed)));
            });
        let answer = match started {
            Ok(_) => answer.recv().unwrap_or_default(),
            Err(error) => Some(Err(error.to_string())),
        };
        self.running().request = None;
        answer
    }
}

/// The service's clock minus this device's, once an answer has told.
///
/// Every connection has its own. A relay that someone's code names must not set the time of edits.
pub type Offset = Arc<Mutex<Option<i64>>>;

pub fn time(offset: &Offset) -> TimeSource {
    TimeSource {
        wall_ms: wall_ms(),
        offset_ms: *offset.lock().expect("nobody panics holding it"),
    }
}

/// How this program connects to services.
#[derive(Clone, Debug)]
pub struct Dial {
    network: Network,
    interrupt: Option<Interrupt>,
}

impl Dial {
    pub fn new(network: Network) -> Dial {
        Dial {
            network,
            interrupt: None,
        }
    }

    pub fn system() -> Result<Dial, Error> {
        Ok(Dial::new(default_transport()?))
    }

    /// The same, for requests that end when `interrupt` says so.
    pub fn until(&self, interrupt: &Interrupt) -> Dial {
        Dial {
            interrupt: Some(interrupt.clone()),
            ..self.clone()
        }
    }

    pub fn http(&self, origin: &str) -> Result<Http, Error> {
        Http::check(origin)?;
        Ok(Http {
            interrupt: self.interrupt.clone(),
            ..Http::unchecked(origin, self.network.clone())
        })
    }
}

/// A connection to one service.
#[derive(Debug)]
pub struct Http {
    network: Network,
    origin: String,
    pub(crate) offset: Offset,
    /// Without it, requests cannot be ended early.
    pub(crate) interrupt: Option<Interrupt>,
    /// Set for a request that may wait: the interruptions that were taken into account already.
    pub(crate) since: Option<u64>,
    pub restore_id: Option<u64>,
    /// Allowance revision named by the last answer about the vault.
    pub policy: Option<String>,
}

impl Http {
    pub fn new(origin: &str) -> Result<Http, Error> {
        Http::with(origin, default_transport()?)
    }

    pub fn with(origin: &str, network: Arc<dyn Transport>) -> Result<Http, Error> {
        Dial::new(network).http(origin)
    }

    fn unchecked(origin: &str, network: Network) -> Http {
        Http {
            network,
            origin: origin.to_owned(),
            offset: Offset::default(),
            interrupt: None,
            since: None,
            restore_id: None,
            policy: None,
        }
    }

    /// A connection to another service, over the same network.
    pub fn to(&self, origin: &str) -> Result<Http, Error> {
        Http::check(origin)?;
        Ok(Http {
            interrupt: self.interrupt.clone(),
            ..Http::unchecked(origin, self.network.clone())
        })
    }

    fn check(origin: &str) -> Result<(), Error> {
        let (scheme, rest) = origin
            .split_once("://")
            .ok_or_else(|| Error::Invalid(format!("{origin} is not an address")))?;
        let host = rest
            .rsplit_once(':')
            .map_or(rest, |(h, p)| if p.ends_with(']') { rest } else { h });
        let local = matches!(host, "127.0.0.1" | "[::1]" | "localhost");
        if rest.is_empty() || rest.contains(['/', '?', '#', '@']) {
            return Err(Error::Invalid(format!("{origin} is not an address")));
        }
        // The service's time is only believed over a verified connection.
        if scheme != "https" && !(scheme == "http" && local) {
            return Err(Error::Invalid(format!("{origin} does not use https")));
        }
        Ok(())
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn time(&self) -> TimeSource {
        time(&self.offset)
    }

    pub fn info(&mut self) -> Result<Info, Error> {
        let request = Request::builder()
            .method(Method::GET)
            .uri(format!("{}/v1/info", self.origin));
        let info = Info::decode(&self.send(request, None)?)?;
        if !info.versions.contains(&kybisis_core::wire::VERSION) {
            return Err(Error::Invalid(
                "the service speaks another version of the protocol".to_owned(),
            ));
        }
        Ok(info)
    }

    /// Hands over transitions, whose signatures speak for themselves.
    pub fn hand_over(&mut self, notes: &[u8]) -> Result<(), Error> {
        let request = Request::builder()
            .method(Method::POST)
            .uri(format!("{}/v1/transitions", self.origin))
            .header("content-type", "application/cbor");
        self.send(request, Some(notes)).map(|_| ())
    }

    /// What the service keeps for an access code.
    pub fn recovery(&mut self, code: &RecoveryCode) -> Result<Vec<u8>, Error> {
        let lookup = to_text(&code.sheet().lookup);
        let request = Request::builder().method(Method::GET).uri(format!(
            "{}/v1/recovery/{}/{lookup}",
            self.origin,
            code.cell(),
        ));
        self.send(request, None)
    }

    /// Sends one request to the relay, for one side of an exchange or, without a token, to get there.
    pub fn relay(
        &mut self,
        method: &Method,
        rest: &str,
        token: Option<&[u8; 16]>,
        body: Option<&[u8]>,
    ) -> Result<Vec<u8>, Error> {
        let mut request = Request::builder()
            .method(method.clone())
            .uri(format!("{}/v1/connect{rest}", self.origin));
        if let Some(token) = token {
            request = request.header(header::TOKEN, to_text(token));
        }
        self.send(request, body)
    }

    /// Sends one signed request below `/v1/vaults/{vault}`.
    pub fn call(
        &mut self,
        keys: &Keys,
        role: Role,
        method: &Method,
        vault: VaultId,
        rest: &str,
        body: &[u8],
    ) -> Result<Vec<u8>, Error> {
        match self.signed(keys, role, method, vault, rest, body) {
            // That answer carried the right time, so one more try can succeed. A request that was
            // used before was delivered twice by something on the way, and the first answer is
            // lost. Every request can be repeated.
            Err(Error::Refused(failure))
                if matches!(failure.code, Code::ClockSkew | Code::Replayed) =>
            {
                self.signed(keys, role, method, vault, rest, body)
            }
            other => other,
        }
    }

    fn signed(
        &mut self,
        keys: &Keys,
        role: Role,
        method: &Method,
        vault: VaultId,
        rest: &str,
        body: &[u8],
    ) -> Result<Vec<u8>, Error> {
        let key = match (role, &keys.admin) {
            (Role::Member, _) => keys.member.signing_key(),
            (Role::Admin, Some(admin)) => admin.signing_key(),
            (Role::Admin, None) => return Err(Error::Refused(Code::NotAllowed.into())),
        };
        let uri = format!("{}/v1/vaults/{}{rest}", self.origin, to_text(&vault.0));
        let has_body = matches!(*method, Method::POST | Method::PUT);
        let digest = has_body.then(|| content_digest(body));
        let time = self.time();
        let created = time.adjusted().unwrap_or(time.wall_ms) / 1000;
        let params = Params {
            created,
            expires: created + LIFETIME_S,
            nonce: random(),
            role,
        };
        let target = Target {
            method: method.as_str(),
            uri: &uri,
            digest: digest.as_deref(),
        };
        let (input, signature) = sign_request(&key, &target, &params);
        let mut request = Request::builder()
            .method(method.clone())
            .uri(&uri)
            .header("signature-input", input)
            .header("signature", signature);
        if let Some(digest) = digest {
            request = request
                .header("content-digest", digest)
                .header("content-type", "application/cbor");
        }
        self.send(request, has_body.then_some(body))
    }

    fn send(
        &mut self,
        request: http::request::Builder,
        body: Option<&[u8]>,
    ) -> Result<Vec<u8>, Error> {
        let request = request
            .body(body.unwrap_or_default().to_vec())
            .map_err(|e| Error::Invalid(e.to_string()))?;
        let sent = wall_ms();
        let answer = match &self.interrupt {
            Some(interrupt) => interrupt
                .run(&self.network, request, self.since)
                .ok_or(Error::Interrupted)?,
            None => self.network.run(request),
        };
        let response = answer.map_err(Error::Offline)?;
        self.note(&response, sent);
        let status = response.status();
        let content = response.into_body();
        if status.is_success() {
            return Ok(content);
        }
        match Failure::decode(&content) {
            // Being busy is no different from being away.
            Ok(failure) if matches!(failure.code, Code::Busy | Code::Internal) => {
                Err(Error::Offline(failure.code.name().to_owned()))
            }
            Ok(failure) => Err(Error::Refused(failure)),
            // A proxy, a captive portal or something else that is not the service.
            Err(_) => Err(Error::Offline(format!("unexpected answer {status}"))),
        }
    }

    fn note<B>(&mut self, response: &Response<B>, sent: u64) {
        let text = |name| response.headers().get(name)?.to_str().ok();
        if let Some(ms) = text(header::TIME).and_then(|t| t.parse::<i64>().ok()) {
            // The answer was written somewhere between sending and now. Long waits end at once
            // when it is written, so the present moment is the better guess for them.
            let now = wall_ms();
            let guess = if now.saturating_sub(sent) > 2000 {
                now
            } else {
                sent.midpoint(now)
            };
            *self.offset.lock().expect("nobody panics holding it") = Some(ms - guess as i64);
        }
        if let Some(id) = text(header::RESTORE_ID).and_then(from_text::<8>) {
            self.restore_id = Some(u64::from_be_bytes(id));
        }
        if let Some(policy) = text(header::POLICY) {
            self.policy = Some(policy.to_owned());
        }
    }
}
