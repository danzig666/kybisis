//! The recovery sheet: making one, and using it when every device is lost (plan, section 9).

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};

use kybisis_core::delivery::DeliveryKey;
use kybisis_core::recovery::RecoveryCode;
use kybisis_core::wire::Code;

use crate::http::{Error, Http, random};
use crate::members::{ATTEMPTS, blocked, too_busy};
use crate::place::{Identity, Place, not_admin};
use crate::session::{Outcome, Session};

const MARK: &str = "/c#recover=";

/// What to print. It is shown once: nothing here keeps the code.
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

    /// Makes a recovery sheet. An earlier one stops working.
    pub fn new_recovery(&mut self) -> Result<NewSheet, Error> {
        let code = RecoveryCode::new(random(), self.vault().cell())
            .ok_or_else(|| Error::Invalid("the vault names an impossible cell".to_owned()))?;
        let replaced = self.set_sheet(Some(&code))?;
        // Before anyone relies on it.
        let kept = self.away(|http, _, _| http.recovery(&code))?;
        let entry = code.open(&kept)?;
        if entry.vault != self.vault()
            || Some(entry.secret) != self.place.access(true).map(|a| a.secret)
        {
            return Err(Error::Damaged("the recovery note"));
        }
        Ok(NewSheet {
            link: format!("{}{MARK}{}", self.origin(), *code.expose()),
            code,
            earlier_lingers: if replaced { self.renew().err() } else { None },
        })
    }

    /// Makes the recovery sheet useless. Returns whether there was one.
    pub fn remove_recovery(&mut self) -> Result<bool, Error> {
        let removed = self.set_sheet(None)?;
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
    /// restored from a backup has the right copy.
    pub fn recover(
        path: &Path,
        origin: &str,
        code: &RecoveryCode,
        name: &str,
        accept_restored: bool,
    ) -> Result<Session, Lost> {
        if path.exists() {
            return Err(Error::Local(format!("{} exists already", path.display())).into());
        }
        // Until the device is on the list, it lives beside its place. Whoever stops here starts over.
        let mut draft = path.as_os_str().to_owned();
        draft.push(".recovering");
        let draft = PathBuf::from(draft);
        clear(&draft)?;
        let result = connect(&draft, origin, code, name, accept_restored);
        if let Err(error) = result {
            clear(&draft)?;
            return Err(error);
        }
        std::fs::rename(&draft, path).map_err(|e| Error::Local(e.to_string()))?;
        Ok(Session::open(path)?)
    }
}

/// Reads a sheet: its link, or the code as someone typed it together with the service's address.
pub fn read_sheet(text: &str, origin: Option<&str>) -> Result<(String, RecoveryCode), Error> {
    let (origin, code) = match (text.trim().split_once(MARK), origin) {
        (Some(found), _) => found,
        (None, Some(origin)) => (origin.trim_end_matches('/'), text),
        (None, None) => {
            return Err(Error::Invalid(
                "the address of the service is missing; it is on the sheet too".to_owned(),
            ));
        }
    };
    let code = RecoveryCode::parse(code).map_err(|e| Error::Invalid(e.to_string()))?;
    Ok((origin.to_owned(), code))
}

fn clear(draft: &Path) -> Result<(), Error> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut file = draft.as_os_str().to_owned();
        file.push(suffix);
        match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(Error::Local(e.to_string()));
            }
            _ => {}
        }
    }
    Ok(())
}

fn connect(
    draft: &Path,
    origin: &str,
    code: &RecoveryCode,
    name: &str,
    accept_restored: bool,
) -> Result<(), Lost> {
    for _ in 0..ATTEMPTS {
        let mut http = Http::new(origin)?;
        let note = match http.recovery(code) {
            Err(Error::Refused(f)) if f.code == Code::NotFound => {
                return Err(Error::Invalid(
                    "the service does not know this sheet; it may have been replaced by a newer one"
                        .to_owned(),
                )
                .into());
            }
            other => other?,
        };
        let entry = code.open(&note)?;
        let identity = Identity {
            origin: origin.to_owned(),
            app: entry.app.clone(),
            delivery: DeliveryKey::new(random()),
            chain: Vec::new(),
        };
        let place = Place::found(entry.vault, entry.generation, entry.secret);
        let mut session = Session::start(draft, identity, place, http)?;
        match session.sync()? {
            Outcome::Current | Outcome::Full => {}
            Outcome::ReadOnly if accept_restored => {
                session.confirm()?;
            }
            Outcome::ReadOnly => return Err(Lost::Restored),
            // Replaced between the two calls. The service has another note now.
            Outcome::Removed => {
                drop(session);
                clear(draft)?;
                continue;
            }
            Outcome::Unknown => return Err(Error::Refused(Code::UnknownVault.into()).into()),
        }
        let own = session.device();
        session.admit(name, own, true)?;
        return Ok(());
    }
    Err(too_busy().into())
}
