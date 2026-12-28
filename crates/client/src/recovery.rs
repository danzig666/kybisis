//! The recovery sheet: making one, and using it when every device is lost (plan, section 9).

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use kybisis_core::connect::Granted;
use kybisis_core::delivery::DeliveryKey;
use kybisis_core::recovery::{RecoveryCode, Sheet};
use kybisis_core::wire::Code;

use crate::data::{Held, SHEET};
use crate::http::{Dial, Error, Reason, random};
use crate::local::Local;
use crate::members::{ATTEMPTS, blocked, too_busy};
use crate::place::{Identity, Place, not_admin};
use crate::session::{Entrance, Outcome, Session};

const MARK: &str = "/c#recover=";

/// What to show or print.
#[derive(Debug)]
pub struct NewSheet {
    pub code: RecoveryCode,
    /// The content of the QR code.
    pub link: String,
    /// There was a sheet before, and the vault's keys could not be changed. The service forgot what
    /// that sheet opened, but someone who used it earlier, or an operator with a backup, could
    /// still get in with it until a device is removed or another sheet is made.
    pub earlier_lingers: Option<Error>,
}

/// How a recovery ended without a connection.
#[derive(Debug)]
pub enum Lost {
    /// The service was restored from a backup. What it has may be older than what was lost.
    /// Try again and accept that.
    Restored,
    Failed(Error),
}

impl fmt::Display for Lost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Lost::Restored => f.write_str("the service was restored from a backup"),
            Lost::Failed(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Lost {}

/// The code of the vault's present sheet, if this device has it. Another administrator may have
/// replaced it, and a code that opens nothing must not be shown.
pub(crate) fn held(local: &Local, sheet: &Sheet) -> Result<Option<RecoveryCode>, Error> {
    let stored = local.get(SHEET)?.unwrap_or_default();
    let codes = String::from_utf8_lossy(&stored);
    let mut codes = codes
        .split_whitespace()
        .filter_map(|code| RecoveryCode::parse(code).ok());
    Ok(codes.find(|code| code.sheet() == *sheet))
}

impl NewSheet {
    pub(crate) fn of(origin: &str, code: RecoveryCode) -> NewSheet {
        NewSheet {
            link: format!("{origin}{MARK}{}", *code.expose()),
            code,
            earlier_lingers: None,
        }
    }
}

impl<E: Into<Error>> From<E> for Lost {
    fn from(error: E) -> Lost {
        Lost::Failed(error.into())
    }
}

impl Session {
    /// Whether someone with a sheet can get in, as far as this device knows.
    pub fn has_recovery(&self) -> bool {
        self.roster.sheet.is_some()
    }

    /// The present sheet, if this device made it or was connected with it.
    pub fn recovery(&self) -> Result<Option<NewSheet>, Error> {
        let Some(sheet) = self.roster.sheet.as_ref().filter(|_| self.is_admin()) else {
            return Ok(None);
        };
        let code = held(&self.data.local, sheet)?;
        Ok(code.map(|code| NewSheet::of(self.origin(), code)))
    }

    /// Keeps the code on this device, which has the administrator secret in the same place. The
    /// present one stays beside it, because replacing it can fail.
    pub(crate) fn hold(&self, code: &RecoveryCode) -> Result<(), Error> {
        let sheet = self.roster.sheet.as_ref();
        let present = sheet.map(|s| held(&self.data.local, s)).transpose()?;
        let mut codes = code.expose();
        if let Some(present) = present.flatten().filter(|p| p != code) {
            codes.push(' ');
            codes.push_str(&present.expose());
        }
        self.data.local.set(SHEET, codes.as_bytes())
    }

    /// Makes a recovery sheet. An earlier one stops working.
    pub fn new_recovery(&mut self) -> Result<NewSheet, Error> {
        let code = RecoveryCode::new(random(), self.vault().cell())
            .ok_or_else(|| Error::Invalid("the vault names an impossible cell".to_owned()))?;
        self.hold(&code)?;
        let replaced = self.set_sheet(Some(&code))?;
        self.hold(&code)?;
        // Before anyone relies on it.
        let kept = self.away(|http, _, _| http.recovery(&code))?;
        let entry = code.open(&kept)?;
        if entry.vault != self.vault()
            || Some(entry.secret) != self.place.access(true).map(|a| a.secret)
        {
            return Err(Error::Damaged("the recovery note"));
        }
        let mut new = NewSheet::of(self.origin(), code);
        if replaced {
            new.earlier_lingers = self.renew().err();
        }
        Ok(new)
    }

    /// Makes the recovery sheet useless. Returns whether there was one.
    pub fn remove_recovery(&mut self) -> Result<bool, Error> {
        let removed = self.set_sheet(None)?;
        self.data.local.remove(SHEET)?;
        if removed {
            self.renew()?;
        }
        Ok(removed)
    }

    fn set_sheet(&mut self, code: Option<&RecoveryCode>) -> Result<bool, Error> {
        if !self.is_admin() {
            return Err(not_admin());
        }
        let sheet = code.map(RecoveryCode::sheet);
        let mut had = false;
        for _ in 0..ATTEMPTS {
            match self.sync()? {
                Outcome::Current | Outcome::Full => {}
                outcome => return Err(blocked(outcome)),
            }
            if self.roster.sheet == sheet {
                return Ok(had);
            }
            had |= self.roster.sheet.is_some();
            let mut roster = self.roster.clone();
            roster.revision += 1;
            roster.sheet = sheet.clone();
            match self.write_roster(roster) {
                Ok(()) => return Ok(had),
                // Another administrator was faster, or an answer got lost.
                Err(Error::Refused(f)) if matches!(f.code, Code::Conflict | Code::Closed) => {}
                Err(other) => return Err(other),
            }
        }
        Err(too_busy())
    }

    /// Gives the vault new keys and keeps every device.
    fn renew(&mut self) -> Result<(), Error> {
        let before = self.place.generation;
        for _ in 0..ATTEMPTS {
            match self.sync()? {
                _ if self.place.generation > before => return Ok(()),
                Outcome::Current | Outcome::Full => self.replace(BTreeSet::new(), false)?,
                outcome => return Err(blocked(outcome)),
            }
        }
        Err(too_busy())
    }

    /// Connects this device with a recovery sheet: its link, or the service's address and the code.
    /// It becomes an administrator. `accept_restored` is the user's word that a service that was
    /// restored from a backup has the right copy. The content comes with the next synchronization.
    pub fn recover(
        dial: &Dial,
        path: &Path,
        origin: &str,
        code: &RecoveryCode,
        name: &str,
        accept_restored: bool,
    ) -> Result<Session, Lost> {
        if path.exists() {
            return Err(Error::Local(format!("{} exists already", path.display())).into());
        }
        let found = recover(dial, origin, code, name, accept_restored, None)?;
        let session = Session::join(dial, path, &found.app, found.delivery, &found.granted)?;
        session.hold(code)?;
        Ok(session)
    }
}

/// Access to a vault, from a recovery sheet.
pub(crate) struct Recovered {
    pub app: String,
    pub delivery: DeliveryKey,
    pub granted: Granted,
}

/// Reads a sheet: its link, or the code as someone typed it together with the service's address.
pub fn read_sheet(text: &str, origin: Option<&str>) -> Result<(String, RecoveryCode), Error> {
    let (origin, code) = match (text.trim().split_once(MARK), origin) {
        (Some(found), _) => found,
        (None, Some(origin)) => (origin.trim_end_matches('/'), text),
        (None, None) => {
            return Err(Error::Invalid(
                "the address of the service is missing; it was shown with the code".to_owned(),
            ));
        }
    };
    let code = RecoveryCode::parse(code).map_err(|e| Error::Invalid(e.to_string()))?;
    Ok((origin.to_owned(), code))
}

/// Adds a new device to the vault of a sheet, if that belongs to `app`.
pub(crate) fn recover(
    dial: &Dial,
    origin: &str,
    code: &RecoveryCode,
    name: &str,
    accept_restored: bool,
    app: Option<&str>,
) -> Result<Recovered, Lost> {
    for _ in 0..ATTEMPTS {
        let mut http = dial.http(origin)?;
        let note = match http.recovery(code) {
            Err(Error::Refused(f)) if f.code == Code::NotFound => {
                return Err(Error::Connecting(Reason::OldSheet).into());
            }
            other => other?,
        };
        let entry = code.open(&note)?;
        if app.is_some_and(|app| app != entry.app) {
            return Err(Error::Connecting(Reason::OtherApp).into());
        }
        let delivery = DeliveryKey::new(random());
        let identity = Identity {
            origin: origin.to_owned(),
            app: entry.app.clone(),
            delivery: DeliveryKey::new(*delivery.expose()),
            chain: Vec::new(),
        };
        let place = Place::found(entry.vault, entry.generation, entry.secret);
        // Until the device is on the list, its access lives in memory only. Whoever stops here
        // starts over.
        let entrance = Entrance::by_secret(http, identity, place);
        let mut session = Session::enter(Held::in_memory()?, entrance)?;
        match session.sync()? {
            Outcome::Current | Outcome::Full => {}
            Outcome::ReadOnly if accept_restored => {
                session.confirm()?;
            }
            Outcome::ReadOnly => return Err(Lost::Restored),
            Outcome::Moving => return Err(blocked(Outcome::Moving).into()),
            // Replaced between the two calls. The service has another note now.
            Outcome::Removed => continue,
            Outcome::Unknown => return Err(Error::Refused(Code::UnknownVault.into()).into()),
        }
        let own = session.device();
        return Ok(Recovered {
            app: entry.app,
            delivery,
            granted: session.admit(name, own, true)?,
        });
    }
    Err(too_busy().into())
}
