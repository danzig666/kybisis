//! The steps of connecting a device, without any drawing. An app shows [`Connecting::step`] and
//! passes on what the user does.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use kybisis_core::connect::{ANY, Digits, Introduction, PERSONAL, Plan, SHARED};
use kybisis_core::delivery::DeliveryKey;
use kybisis_core::recovery::RecoveryCode;
use kybisis_core::wire::{Code, password_key};
use qrcodegen::{QrCode, QrCodeEcc};

use crate::app::{Inner, State};
use crate::connect::{Display, Met, NewDevice, read, read_digits};
use crate::http::{Dial, Error, Interrupt, Reason};
use crate::recovery::{Lost, read_sheet, recover};
use crate::session::setup_link;

/// Light modules around a QR code.
const MARGIN: i32 = 2;

/// What went wrong, for the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    Because(Reason),
    /// The service or the relay cannot be reached.
    Offline,
    /// This device was not allowed to connect others.
    NotAdmin,
    /// Neither device is connected yet. One of them has to be the first, see [`Connecting::create`].
    NoVault,
    /// The service makes a vault only for whoever has its password or a setup link. Or there is no
    /// service yet, and it takes a link. Either can be entered now.
    NeedsLink,
    /// The service has another password, or none. The right one can be entered now.
    WrongPassword,
    TwoVaults,
    SameVault,
    /// The setup link was used already or is too old.
    SetupRefused,
    /// The service lets this address make no more vaults for now.
    TooMany,
    Failed,
}

/// A code for another device to read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    /// The content of the QR code.
    pub link: String,
    /// To be typed on a device that uses the same relay.
    pub digits: Option<String>,
    /// There is another one after this.
    pub until: Instant,
    pub matrix: Matrix,
}

/// A QR code with its margin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Matrix {
    pub width: usize,
    /// True where it is dark, row by row.
    pub modules: Vec<bool>,
}

impl Matrix {
    fn new(text: &str) -> Option<Matrix> {
        let code = QrCode::encode_text(text, QrCodeEcc::Low).ok()?;
        let range = -MARGIN..code.size() + MARGIN;
        Some(Matrix {
            width: range.len(),
            modules: range
                .clone()
                .flat_map(|y| range.clone().map(move |x| (x, y)))
                .map(|(x, y)| code.get_module(x, y))
                .collect(),
        })
    }
}

#[derive(Clone, Debug)]
pub enum Step {
    Opening,
    /// Show the code, and take one from another device.
    Code {
        /// Absent if this app has no relay. Then the user can only enter something.
        code: Option<Arc<Shown>>,
        /// Why the last attempt ended.
        trouble: Option<Trouble>,
        /// This is another code than before, and nobody asked for that.
        is_renewed: bool,
        /// A vault was just made with a setup link, and other devices can connect.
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
        /// Neither has a vault. This device makes one, and manages the other.
        makes: bool,
        /// The new device will manage devices too.
        as_admin: bool,
        /// Records on this device.
        count: usize,
    },
    Waiting {
        value: String,
        other: String,
    },
    /// The first copy is on its way. [`crate::Status`] has the progress.
    Copying,
    Done {
        count: usize,
        state: State,
    },
    /// The sheet leads to a service that was restored from a backup. Is its copy the right one?
    Restored,
    Failed {
        trouble: Trouble,
        error: Option<Error>,
    },
}

/// Connects a device with others. It ends when this goes away.
///
/// No call here waits for the network. The app hears about the next step like about any other
/// change.
pub struct Connecting(Arc<Flow>);

impl fmt::Debug for Connecting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Connecting({:?})", self.step())
    }
}

impl Drop for Connecting {
    fn drop(&mut self) {
        self.0.end();
    }
}

impl Connecting {
    pub(crate) fn new(flow: Arc<Flow>) -> Connecting {
        Connecting(flow)
    }

    pub fn step(&self) -> Step {
        self.0.present().step.clone()
    }

    /// Shows a code. `as_admin`: a device that uses it will manage devices too, if this one has a
    /// vault already.
    pub fn start(&self, as_admin: bool) {
        self.0.present().as_admin = as_admin;
        self.0.next(Step::Opening).spawn(|run| {
            run.show(About::default());
            Ok(())
        });
    }

    /// Makes a vault at the service that the app's options name, for the first device. Ask the user
    /// before whether there is another one: two vaults do not become one by themselves. It ends with
    /// [`Step::Done`], or with [`Step::Code`] and [`Trouble::NeedsLink`]. If there is a vault
    /// already, that stays.
    pub fn create(&self) {
        self.0.next(Step::Checking).spawn(Run::create);
    }

    /// Something the user typed, pasted or scanned: digits, or any link that this library makes.
    /// After [`Trouble::NeedsLink`] and [`Trouble::WrongPassword`], a password or a setup link.
    pub fn enter(&self, text: &str) {
        let text = text.trim().to_owned();
        let is_first = self.0.present().is_asking();
        self.0.next(Step::Checking).spawn(move |run| {
            if is_first && !text.contains("/c#") {
                return run.use_password(&text);
            }
            run.enter(&text, is_first)
        });
    }

    /// The user has compared the values. If this device is let in, `merge` tells whether its records
    /// are added to the vault. Otherwise the vault's replace them.
    pub fn confirm(&self, merge: bool) {
        if let Some((run, meeting)) = self.0.confirmed() {
            run.spawn(move |run| run.connect(meeting, merge));
        }
    }

    /// The user does not want this, or the values are different. Shows a new code.
    pub fn decline(&self) {
        let as_admin = self.0.present().as_admin;
        self.start(as_admin);
    }

    /// The user's answer to [`Step::Restored`].
    pub fn accept_restored(&self) {
        self.0.next(Step::Checking).spawn(|run| run.use_sheet(true));
    }
}

#[derive(Clone, Copy, Default)]
struct About {
    trouble: Option<Trouble>,
    is_renewed: bool,
    is_created: bool,
}

impl About {
    fn trouble(trouble: Trouble) -> About {
        About {
            trouble: Some(trouble),
            ..About::default()
        }
    }
}

/// Two devices that have found each other, and this one's key if it is new.
type Meeting = (Met, Option<NewDevice>);

pub(crate) struct Flow {
    inner: Arc<Inner>,
    present: Mutex<Present>,
}

struct Present {
    step: Step,
    /// Whatever belongs to an earlier number must not change anything any more.
    number: u64,
    interrupt: Interrupt,
    meeting: Option<Meeting>,
    /// What the user entered to use a recovery sheet.
    sheet: Option<String>,
    as_admin: bool,
}

impl Flow {
    pub fn new(inner: Arc<Inner>) -> Arc<Flow> {
        Arc::new(Flow {
            inner,
            present: Mutex::new(Present {
                step: Step::Opening,
                number: 0,
                interrupt: Interrupt::default(),
                meeting: None,
                sheet: None,
                as_admin: false,
            }),
        })
    }

    fn present(&self) -> MutexGuard<'_, Present> {
        self.present.lock().expect("nobody panics holding it")
    }

    /// Ends everything. The other device learns that it need not wait.
    pub fn end(&self) {
        self.present().move_on();
    }

    /// Ends what went on before, and goes to `step`.
    fn next(self: &Arc<Self>, step: Step) -> Run {
        let run = {
            let mut present = self.present();
            present.move_on();
            present.step = step;
            self.run(&present)
        };
        self.inner.tell();
        run
    }

    fn run(self: &Arc<Self>, present: &Present) -> Run {
        Run {
            flow: self.clone(),
            number: present.number,
            interrupt: present.interrupt.clone(),
        }
    }

    fn confirmed(self: &Arc<Self>) -> Option<(Run, Meeting)> {
        let result = {
            let mut present = self.present();
            let Step::Confirm { value, other, .. } = &present.step else {
                return None;
            };
            let step = Step::Waiting {
                value: value.clone(),
                other: other.clone(),
            };
            let meeting = present.meeting.take()?;
            present.step = step;
            (self.run(&present), meeting)
        };
        self.inner.tell();
        Some(result)
    }
}

impl Present {
    /// Whether the first device is asked for a password or a link.
    fn is_asking(&self) -> bool {
        use Trouble::{NeedsLink, WrongPassword};
        matches!(
            self.step,
            Step::Code {
                trouble: Some(NeedsLink | WrongPassword),
                ..
            }
        )
    }

    fn move_on(&mut self) {
        self.number += 1;
        let interrupt = std::mem::take(&mut self.interrupt);
        match self.meeting.take() {
            // This has to get through before everything else is stopped.
            Some((met, _)) => {
                let _ = std::thread::Builder::new()
                    .name("kybisis-decline".to_owned())
                    .spawn(move || {
                        let _ = met.decline_soon();
                        interrupt.stop();
                    });
            }
            None => interrupt.stop(),
        }
    }
}

/// What goes on since the user's last decision.
struct Run {
    flow: Arc<Flow>,
    number: u64,
    interrupt: Interrupt,
}

impl Run {
    fn spawn(self, run: impl FnOnce(&Run) -> Result<(), Error> + Send + 'static) {
        let (flow, number) = (self.flow.clone(), self.number);
        let started = std::thread::Builder::new()
            .name("kybisis-connect".to_owned())
            .spawn(move || {
                if let Err(error) = run(&self)
                    && let Some(about) = self.failed(error)
                {
                    self.show(about);
                }
            });
        if let Err(error) = started {
            let run = Run {
                flow,
                number,
                interrupt: Interrupt::default(),
            };
            run.set(Step::Failed {
                trouble: Trouble::Failed,
                error: Some(Error::Local(error.to_string())),
            });
        }
    }

    /// Changes the present step, if this is what goes on.
    fn with<T>(&self, change: impl FnOnce(&mut Present) -> T) -> Option<T> {
        let result = {
            let mut present = self.flow.present();
            if present.number != self.number {
                return None;
            }
            change(&mut present)
        };
        self.flow.inner.tell();
        Some(result)
    }

    fn set(&self, step: Step) {
        self.with(|present| present.step = step);
    }

    fn dial(&self) -> Dial {
        self.flow.inner.dial.until(&self.interrupt)
    }

    fn inner(&self) -> &Arc<Inner> {
        &self.flow.inner
    }

    fn relay(&self) -> Option<String> {
        let relay = self.inner().options.relay.as_ref();
        let relay = relay.map(|r| r.trim_end_matches('/').to_owned());
        relay.or_else(|| self.inner().origin())
    }

    fn introduce(&self) -> (Introduction, Option<NewDevice>) {
        let as_admin = self.flow.present().as_admin;
        if let Some(own) = self.inner().introduce(as_admin) {
            return (own, None);
        }
        let options = &self.inner().options;
        let suited = if options.is_shared { SHARED } else { PERSONAL };
        let device = NewDevice::new(&options.app, &options.device_name, suited);
        (device.introduce(), Some(device))
    }

    /// Shows codes, one after the other, until a device has read one or something else goes on.
    fn show(&self, mut about: About) {
        let mut run = Run {
            flow: self.flow.clone(),
            number: self.number,
            interrupt: self.interrupt.clone(),
        };
        loop {
            // The user keeps seeing the code until there is a new one.
            let renewed = run.flow.renew(run.number);
            let Some(next) = renewed else { return };
            run = next;
            match run.show_one(about) {
                Ok(()) => return,
                Err(error) => match run.failed(error) {
                    Some(next) => about = next,
                    None => return,
                },
            }
        }
    }

    fn show_one(&self, about: About) -> Result<(), Error> {
        let About {
            trouble,
            is_renewed,
            is_created,
        } = about;
        let inner = self.inner();
        let step = |code| Step::Code {
            code,
            trouble,
            is_renewed,
            is_created,
        };
        if inner.origin().is_some() && !inner.status().is_admin {
            self.set(Step::Failed {
                trouble: Trouble::NotAdmin,
                error: None,
            });
            return Ok(());
        }
        let Some(relay) = self.relay() else {
            self.set(step(None));
            return Ok(());
        };
        let (own, device) = self.introduce();
        let display = Display::new(&self.dial(), &relay, own)?;
        let link = display.link();
        let too_long = || Error::Invalid("the relay's address is too long".to_owned());
        self.set(step(Some(Arc::new(Shown {
            matrix: Matrix::new(&link).ok_or_else(too_long)?,
            link,
            digits: display.digits(),
            until: display.until(),
        }))));
        // This takes as long as the user does.
        let met = display.wait()?;
        self.meet(met, device);
        Ok(())
    }

    fn create(&self) -> Result<(), Error> {
        let inner = self.inner();
        // An earlier attempt may have made it, or will once the service can be reached.
        if inner.origin().is_none() {
            let Some(origin) = self.relay() else {
                self.ask(Trouble::NeedsLink);
                return Ok(());
            };
            // The password only goes to a service that wants one.
            if !self.found(origin.clone(), None)? {
                let password = inner.options.password.as_deref();
                let key = password.and_then(|p| password_key(&origin, p));
                if key.is_none() || !self.found(origin, key)? {
                    self.ask(Trouble::NeedsLink);
                    return Ok(());
                }
            }
        }
        self.finish()
    }

    /// Whether the service has made a vault. It refuses if it wants something else than `token`.
    fn found(&self, origin: String, token: Option<[u8; 16]>) -> Result<bool, Error> {
        let key = DeliveryKey::new(crate::http::random());
        let made = self
            .inner()
            .call(move |worker| worker.found(&origin, key, token))?;
        match made {
            Err(Error::Refused(f)) if f.code == Code::NotAllowed => Ok(false),
            other => other.map(|()| true),
        }
    }

    /// Has the user enter a password or a link. A code would not help the first device.
    fn ask(&self, trouble: Trouble) {
        self.set(Step::Code {
            code: None,
            trouble: Some(trouble),
            is_renewed: false,
            is_created: false,
        });
    }

    fn use_password(&self, password: &str) -> Result<(), Error> {
        let Some(origin) = self.relay() else {
            self.ask(Trouble::NeedsLink);
            return Ok(());
        };
        let key = password_key(&origin, password);
        if key.is_none() || !self.found(origin, key)? {
            self.ask(Trouble::WrongPassword);
            return Ok(());
        }
        self.finish()
    }

    /// `is_first`: the user has said that there is no other device.
    fn enter(&self, text: &str, is_first: bool) -> Result<(), Error> {
        if text.contains("/c#setup=") {
            let (origin, token) = setup_link(text)?;
            if !self.found(origin, Some(token))? {
                self.show(About::trouble(Trouble::SetupRefused));
                return Ok(());
            }
            if is_first {
                return self.finish();
            }
            self.show(About {
                is_created: true,
                ..About::default()
            });
            return Ok(());
        }
        let digits = Digits::parse(text);
        if text.contains("/c#recover=") || (digits.is_none() && RecoveryCode::parse(text).is_ok()) {
            self.with(|present| present.sheet = Some(text.to_owned()));
            return self.use_sheet(false);
        }
        let (own, device) = self.introduce();
        let met = match digits {
            Some(digits) => {
                let relay = self.relay().ok_or(Error::Connecting(Reason::NoRelay))?;
                read_digits(&self.dial(), &relay, &digits, own)?
            }
            None => read(&self.dial(), text, own)?,
        };
        self.meet(met, device);
        Ok(())
    }

    fn meet(&self, met: Met, device: Option<NewDevice>) {
        let trouble = match met.plan() {
            Plan::Give(_) | Plan::Take(_) | Plan::Found => None,
            Plan::DifferentApps => Some(Trouble::Because(Reason::OtherApp)),
            Plan::NoVault => Some(Trouble::NoVault),
            Plan::SameVault => Some(Trouble::SameVault),
            Plan::TwoVaults => Some(Trouble::TwoVaults),
            _ => Some(Trouble::NotAdmin),
        };
        if let Some(trouble) = trouble {
            self.set(Step::Failed {
                trouble,
                error: None,
            });
            let _ = met.decline_soon();
            return;
        }
        let plan = met.plan();
        let step = Step::Confirm {
            value: met.value(),
            other: met.other().name.clone(),
            gives: !matches!(plan, Plan::Take(_)),
            makes: plan == Plan::Found,
            as_admin: matches!(plan, Plan::Give(true) | Plan::Take(true)),
            // One that manages brings nothing along.
            count: match self.inner().options.app.as_str() {
                ANY => 0,
                _ => self.inner().count(),
            },
        };
        let mut meeting = Some((met, device));
        self.with(|present| {
            present.meeting = meeting.take();
            present.step = step;
        });
        if let Some((met, _)) = meeting {
            // The user went on to something else.
            let _ = met.decline_soon();
        }
    }

    /// Both users agree, as far as this one is concerned.
    fn connect(&self, (mut met, device): Meeting, merge: bool) -> Result<(), Error> {
        let inner = self.inner();
        if let Plan::Take(_) = met.plan() {
            let device = device.expect("only a new device is let in");
            let key = device.into_key();
            let app = met.other().app.clone();
            met.take_by(|granted| {
                let granted = granted.clone();
                inner.call(move |worker| worker.join(&app, key, &granted, merge))?
            })?;
        } else {
            let origin = met.relay().to_owned();
            met.give_by(
                || {
                    let device = device.as_ref().expect("only a new device makes a vault");
                    let (origin, key) = (origin.clone(), device.key());
                    inner.call(move |worker| worker.found(&origin, key, None))?
                },
                |other, is_admin| {
                    let (name, key) = (other.name.clone(), other.delivery_pub);
                    inner.call(move |worker| worker.work(|s| s.admit(&name, key, is_admin)))?
                },
            )?;
        }
        self.finish()
    }

    fn use_sheet(&self, accept_restored: bool) -> Result<(), Error> {
        let Some(sheet) = self.flow.present().sheet.clone() else {
            return Ok(());
        };
        let relay = self.relay();
        if relay.is_none() && !sheet.contains('#') {
            return Err(Error::Connecting(Reason::NoRelay));
        }
        let not_a_code = |_| Error::Connecting(Reason::NotACode);
        let (origin, code) = read_sheet(&sheet, relay.as_deref()).map_err(not_a_code)?;
        let inner = self.inner();
        if inner.origin().is_some() {
            return Err(Error::Invalid("this app is connected already".to_owned()));
        }
        let (app, name) = (&inner.options.app, &inner.options.device_name);
        let found = recover(
            &self.dial(),
            &origin,
            &code,
            name,
            accept_restored,
            (app != ANY).then_some(app),
        );
        let found = match found {
            Ok(found) => found,
            Err(Lost::Restored) => {
                self.set(Step::Restored);
                return Ok(());
            }
            Err(Lost::Failed(error)) => return Err(error),
        };
        inner.call(move |worker| {
            worker.join(&found.app, found.delivery, &found.granted, true)?;
            worker.work(|session| session.hold(&code))
        })??;
        self.with(|present| present.sheet = None);
        self.finish()
    }

    fn finish(&self) -> Result<(), Error> {
        self.set(Step::Copying);
        self.inner().call(|worker| worker.sync())?;
        self.set(Step::Done {
            count: self.inner().count(),
            state: self.inner().status().state,
        });
        Ok(())
    }

    /// Shows what went wrong. If the user can try again at once, that comes with a new code.
    fn failed(&self, error: Error) -> Option<About> {
        let shows = matches!(self.flow.present().step, Step::Code { .. });
        let is_new = self.inner().origin().is_none();
        let trouble = match &error {
            Error::Interrupted => return None,
            // A code that nobody has used in time is no trouble.
            Error::Connecting(Reason::Expired) if shows => {
                return Some(About {
                    is_renewed: true,
                    ..About::default()
                });
            }
            Error::Connecting(reason) => return Some(About::trouble(Trouble::Because(*reason))),
            // The service lets nobody make a vault any more, or not from here. Nothing else is
            // refused so.
            Error::Refused(f) if is_new && f.code == Code::NotAllowed => Trouble::NoVault,
            Error::Refused(f) if is_new && f.code == Code::RateLimited => Trouble::TooMany,
            Error::Offline(_) => Trouble::Offline,
            _ => Trouble::Failed,
        };
        self.set(Step::Failed {
            trouble,
            error: Some(error),
        });
        None
    }
}

impl Flow {
    /// Like [`Flow::next`] for a new code, if `number` is what goes on.
    fn renew(self: &Arc<Self>, number: u64) -> Option<Run> {
        let run = {
            let mut present = self.present();
            if present.number != number {
                return None;
            }
            present.move_on();
            if !matches!(present.step, Step::Code { .. }) {
                present.step = Step::Opening;
            }
            self.run(&present)
        };
        self.inner.tell();
        Some(run)
    }
}
