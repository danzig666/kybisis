//! Connecting this device to another one through a relay (`spec/PROTOCOL.md` section 14).

use std::path::Path;
use std::time::{Duration, Instant};

use kybisis_core::connect::{
    Broken, ConnectCode, DigitReader, Digits, Held, Holding, Introduction, Invitation, Meeting,
    Message, Plan, Reader,
};
use kybisis_core::delivery::DeliveryKey;
use kybisis_core::wire::{Code, Exchange, Join, Open, Place, bytes_from_text, to_text};
use ureq::http::Method;

use crate::http::{Error, Http, random};
use crate::session::Session;

/// The relay answers a waiting request at the latest after this many seconds.
const WAIT_S: u64 = 20;
const PAUSE: Duration = Duration::from_millis(500);
/// For the first calls. Nobody has anything to look at before they succeed.
const PATIENCE: Duration = Duration::from_secs(20);
/// Longer than the relay takes to allow an address one more attempt.
const LONG_PAUSE: Duration = Duration::from_secs(5);

/// A device without a vault, and the key it will be known by.
#[derive(Debug)]
pub struct NewDevice {
    app: String,
    name: String,
    delivery: DeliveryKey,
    suited: u64,
}

impl NewDevice {
    /// `suited` tells how well this device can manage others, in case both are new:
    /// [`kybisis_core::connect::PERSONAL`] or [`kybisis_core::connect::SHARED`].
    pub fn new(app: &str, name: &str, suited: u64) -> NewDevice {
        NewDevice {
            app: app.to_owned(),
            name: name.to_owned(),
            delivery: DeliveryKey::new(random()),
            suited,
        }
    }

    pub fn introduce(&self) -> Introduction {
        Introduction {
            app: self.app.clone(),
            name: self.name.clone(),
            delivery_pub: self.delivery.public(),
            holds: Holding::Could(self.suited),
        }
    }
}

impl Session {
    /// What this device tells another one that wants to connect. `as_admin` is the role it offers.
    pub fn introduce(&self, as_admin: bool) -> Introduction {
        let key = self.device();
        let name = self.roster.get(&key).map(|d| d.name.clone());
        Introduction {
            app: self.identity.app.clone(),
            name: name.unwrap_or_default(),
            delivery_pub: key,
            holds: Holding::Vault(Held {
                vault: self.place.vault,
                generation: self.place.generation,
                gives: self.is_admin().then_some(as_admin),
            }),
        }
    }
}

/// What `own` can really offer at this relay. The vault would be made there.
fn at(relay: &str, own: Introduction) -> Result<Introduction, Error> {
    let could = matches!(own.holds, Holding::Could(_));
    if !could {
        return Ok(own);
    }
    let mut http = Http::new(relay)?;
    if persist(Instant::now() + PATIENCE, || http.info())?.create == "open" {
        return Ok(own);
    }
    let holds = Holding::Nothing;
    Ok(Introduction { holds, ..own })
}

/// One side of an exchange at the relay. The relay forgets it after ten minutes.
#[derive(Debug)]
struct Talk {
    http: Http,
    side: &'static str,
    session: [u8; 16],
    token: [u8; 16],
    sent: u32,
    received: u32,
    until: Instant,
}

/// Repeats what fails because of the connection, until `until`.
fn persist<T>(until: Instant, mut run: impl FnMut() -> Result<T, Error>) -> Result<T, Error> {
    loop {
        match run() {
            Err(Error::Offline(_)) if Instant::now() + PAUSE < until => std::thread::sleep(PAUSE),
            Err(Error::Refused(f))
                if f.code == Code::RateLimited && Instant::now() + LONG_PAUSE < until =>
            {
                std::thread::sleep(LONG_PAUSE);
            }
            result => return result,
        }
    }
}

impl Talk {
    /// The display's side, and the locator for its digits.
    fn open(relay: &str, join: [u8; 16]) -> Result<(Talk, Option<String>), Error> {
        let token = random();
        let digits = true;
        let open = Open {
            join,
            token,
            digits,
        };
        Talk::enter(relay, "display", "", token, &open.encode()?)
    }

    fn join(relay: &str, join: Place) -> Result<Talk, Error> {
        let token = random();
        let body = Join { join, token }.encode()?;
        Ok(Talk::enter(relay, "reader", "/join", token, &body)?.0)
    }

    fn enter(
        relay: &str,
        side: &'static str,
        path: &str,
        token: [u8; 16],
        body: &[u8],
    ) -> Result<(Talk, Option<String>), Error> {
        let mut http = Http::new(relay)?;
        let soon = Instant::now() + PATIENCE;
        let answer = persist(soon, || http.relay(&Method::POST, path, None, Some(body)));
        let exchange = match answer {
            Ok(answer) => Exchange::decode(&answer)?,
            Err(Error::Refused(f)) if f.code == Code::NotFound => return Err(expired()),
            Err(Error::Refused(f)) if f.code == Code::Conflict => {
                return Err(Error::Invalid(
                    "another device has used this code; show a new one".to_owned(),
                ));
            }
            Err(other) => return Err(other),
        };
        let talk = Talk {
            http,
            side,
            session: exchange.session,
            token,
            sent: 0,
            received: 0,
            until: Instant::now() + Duration::from_secs(exchange.expires_s),
        };
        Ok((talk, exchange.locator))
    }

    fn path(&self, rest: &str) -> String {
        format!("/{}/{}{rest}", to_text(&self.session), self.side)
    }

    fn call(&mut self, method: &Method, rest: &str, body: Option<&[u8]>) -> Result<Vec<u8>, Error> {
        let path = self.path(rest);
        let Talk { http, token, .. } = self;
        let answer = persist(self.until, || http.relay(method, &path, Some(token), body));
        match answer {
            // The other side ended it, or the time is up.
            Err(Error::Refused(f)) if f.code == Code::NotFound => Err(expired()),
            other => other,
        }
    }

    fn send(&mut self, message: &[u8]) -> Result<(), Error> {
        let rest = format!("/{}", self.sent);
        self.call(&Method::POST, &rest, Some(message))?;
        self.sent += 1;
        Ok(())
    }

    /// Lets the other side know at once that nothing more will come.
    fn end(&mut self) {
        let path = self.path("");
        let token = Some(&self.token);
        let _ = self.http.relay(&Method::DELETE, &path, token, None);
    }

    fn receive(&mut self) -> Result<Vec<u8>, Error> {
        while Instant::now() < self.until {
            let rest = format!("/{}?wait={WAIT_S}", self.received);
            let message = self.call(&Method::GET, &rest, None)?;
            if !message.is_empty() {
                self.received += 1;
                return Ok(message);
            }
        }
        Err(expired())
    }
}

fn expired() -> Error {
    Error::Invalid("the code has expired, or the other device stopped; show a new one".to_owned())
}

/// A code on this device's screen.
#[derive(Debug)]
pub struct Display {
    talk: Talk,
    invitation: Invitation,
    own: Introduction,
}

impl Display {
    /// Gets a place at the relay for a new code.
    pub fn new(relay: &str, own: Introduction) -> Result<Display, Error> {
        let own = at(relay, own)?;
        let invitation = Invitation::new(random(), random());
        let (talk, locator) = Talk::open(relay, invitation.code().join())?;
        let digits = locator.and_then(|locator| Digits::new(&locator, random()));
        Ok(Display {
            talk,
            invitation: match digits {
                Some(digits) => invitation.with_digits(digits),
                None => invitation,
            },
            own,
        })
    }

    /// For someone who cannot scan the code: digits to type on the other device. It also has to
    /// know the relay.
    pub fn digits(&self) -> Option<String> {
        let digits = self.invitation.digits()?;
        Some(digits.grouped().to_string())
    }

    pub fn relay(&self) -> &str {
        self.talk.http.origin()
    }

    /// The content of the QR code.
    pub fn link(&self) -> String {
        let code = to_text(self.invitation.code().expose());
        format!("{}/c#connect={code}", self.talk.http.origin())
    }

    /// Waits for a device that has read the code.
    pub fn wait(self) -> Result<Met, Error> {
        let Display {
            mut talk,
            invitation,
            own,
        } = self;
        // This was the only attempt, so the other side need not wait either.
        match respond(&mut talk, invitation, own) {
            Ok(meeting) => Ok(Met { talk, meeting }),
            Err(error) => {
                talk.end();
                Err(error)
            }
        }
    }
}

fn respond(talk: &mut Talk, shown: Invitation, own: Introduction) -> Result<Meeting, Error> {
    let first = talk.receive()?;
    let (answered, reply) = if shown.was_typed(&first) {
        let (doubting, point) = shown.exchange(&first, &random())?;
        talk.send(&point)?;
        let (channel, proof) = doubting.check(&talk.receive()?)?;
        talk.send(&proof)?;
        channel.answer(&talk.receive()?, own, random())?
    } else {
        shown.answer(&first, own, random())?
    };
    talk.send(&reply)?;
    Ok(answered.meet(&talk.receive()?)?)
}

/// Connects to the device that shows `link`.
pub fn read(link: &str, own: Introduction) -> Result<Met, Error> {
    let bad = || Error::Invalid("this is not a link to connect a device".to_owned());
    let (relay, code) = link.trim().split_once("/c#connect=").ok_or_else(bad)?;
    let bytes = bytes_from_text(code).ok_or_else(bad)?;
    let code = ConnectCode::new(bytes.try_into().map_err(|_| bad())?);
    let own = at(relay, own)?;
    let (reader, first) = Reader::new(&code, own, random(), random())?;
    let talk = Talk::join(relay, Place::Code(code.join()))?;
    greet(talk, reader, &first)
}

/// Connects to the device that shows `digits` and uses the same relay.
pub fn read_digits(relay: &str, digits: &Digits, own: Introduction) -> Result<Met, Error> {
    let own = at(relay, own)?;
    let (reader, point) = DigitReader::new(digits, &random());
    let mut talk = Talk::join(relay, Place::Locator(digits.locator().to_owned()))?;
    talk.send(&point)?;
    let (proving, proof) = reader.prove(&talk.receive()?)?;
    talk.send(&proof)?;
    let answer = talk.receive().map_err(|error| match error {
        // The display ends the exchange if the proof is wrong.
        Error::Invalid(_) => Broken::WrongDigits.into(),
        other => other,
    })?;
    let channel = proving.check(&answer).inspect_err(|_| talk.end())?;
    let (reader, hello) = channel.introduce(own, random())?;
    greet(talk, reader, &hello)
}

fn greet(mut talk: Talk, reader: Reader, hello: &[u8]) -> Result<Met, Error> {
    talk.send(hello)?;
    let (meeting, open) = reader.meet(&talk.receive()?).inspect_err(|_| talk.end())?;
    talk.send(&open)?;
    Ok(Met { talk, meeting })
}

/// The other device has answered. Show both users [`Met::value`] and [`Met::plan`], and go on only
/// if they say that the values are the same.
#[derive(Debug)]
pub struct Met {
    talk: Talk,
    meeting: Meeting,
}

impl Met {
    pub fn value(&self) -> String {
        self.meeting.value()
    }

    pub fn other(&self) -> &Introduction {
        self.meeting.other()
    }

    pub fn plan(&self) -> Plan {
        self.meeting.plan()
    }

    pub fn decline(self) -> Result<(), Error> {
        let Met { mut talk, meeting } = self;
        talk.send(&meeting.decline()?)
    }

    fn confirm(&mut self) -> Result<(), Error> {
        let yes = self.meeting.confirm()?;
        self.talk.send(&yes)?;
        match self.receive()? {
            Message::Yes => Ok(()),
            _ => Err(Broken::Unexpected.into()),
        }
    }

    fn receive(&mut self) -> Result<Message, Error> {
        let message = self.talk.receive()?;
        Ok(self.meeting.receive(&message)?)
    }

    /// The user agrees: adds the other device to this one's vault. Returns false if it is on the
    /// list and did not say in time that it has stored its access.
    pub fn give(mut self, session: &mut Session) -> Result<bool, Error> {
        let Plan::Give(is_admin) = self.plan() else {
            return Err(Error::Invalid("there is nothing to give".to_owned()));
        };
        self.confirm()?;
        self.hand_over(session, is_admin)
    }

    /// The user agrees, and both devices are new: makes a vault where they met, and adds the other
    /// device to it. The second value is what [`Met::give`] returns.
    pub fn found(mut self, path: &Path, device: NewDevice) -> Result<(Session, bool), Error> {
        if path.exists() {
            return Err(Error::Local("there is a device already".to_owned()));
        }
        if self.plan() != Plan::Found {
            return Err(Error::Invalid("one of the devices has a vault".to_owned()));
        }
        self.confirm()?;
        let relay = self.talk.http.origin().to_owned();
        let NewDevice {
            app,
            name,
            delivery,
            ..
        } = device;
        let made = persist(self.talk.until, || {
            let attempt = if path.exists() {
                // An earlier attempt got lost, or its answer did.
                Session::open(path).and_then(|session| session.settle(path))
            } else {
                let delivery = DeliveryKey::new(*delivery.expose());
                Session::found(path, &relay, &app, &name, delivery, None)
            };
            match attempt {
                // The next turn can be ten minutes away. Nobody waits that long.
                Err(Error::Refused(f)) if f.code == Code::RateLimited => Ok(Err(Error::Refused(f))),
                other => other.map(Ok),
            }
        });
        let mut session = match made.and_then(|made| made) {
            Ok(session) => session,
            Err(error) => {
                // The other side need not wait for something that will not come.
                let _ = self.decline();
                return Err(error);
            }
        };
        let done = self.hand_over(&mut session, false)?;
        Ok((session, done))
    }

    fn hand_over(mut self, session: &mut Session, is_admin: bool) -> Result<bool, Error> {
        let other = self.other().clone();
        let admit = || session.admit(&other.name, other.delivery_pub, is_admin);
        let granted = persist(self.talk.until, admit).inspect_err(|_| self.talk.end())?;
        // It is on the list now, whatever happens from here on.
        let grant = self.meeting.grant(&granted)?;
        let done = self.talk.send(&grant).is_ok() && matches!(self.receive(), Ok(Message::Done));
        // Nobody needs the relay any longer. It would forget this by itself, only later.
        self.talk.end();
        Ok(done)
    }

    /// The user agrees: connects this device to the other one's vault.
    pub fn take(mut self, path: &Path, device: NewDevice) -> Result<Session, Error> {
        let Plan::Take(_) = self.plan() else {
            return Err(Error::Invalid("there is nothing to receive".to_owned()));
        };
        self.confirm()?;
        let Message::Grant(granted) = self.receive()? else {
            return Err(Broken::Unexpected.into());
        };
        let session = Session::join(path, &device.app, device.delivery, &granted)
            .inspect_err(|_| self.talk.end())?;
        let done = self.meeting.done()?;
        // It is connected either way. The other side can see that in its list.
        let _ = self.talk.send(&done);
        Ok(session)
    }
}
