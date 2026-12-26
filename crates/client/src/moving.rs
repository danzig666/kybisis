//! Moving the vault to another service (`spec/PROTOCOL.md`, section 17).
//!
//! What to do next always follows from what the two services say, see `kybisis_core::moving`. This device
//! only has to remember the secrets of the new vault, and that before it tells anyone about it.
//!
//! In the end the old service tells this device where the vault is, like every other device.

use std::collections::{BTreeMap, BTreeSet};

use http::Method;
use kybisis_core::cbor::{self, Value};
use kybisis_core::control::{
    Activate, Departure, Note, StoredRoster, Transition, decode_arrival, encode_notes,
};
use kybisis_core::ids::{OpId, SnapshotId, VaultId};
use kybisis_core::moving::{Destination, Source, Step, Wish, next};
use kybisis_core::roster::Roster;
use kybisis_core::sign::Role;
use kybisis_core::sync::{Closure, Cursor, PAGE, paginate};
use kybisis_core::wire::{Code, Create, to_text};

use crate::http::{Error, Http, random};
use crate::local::Touched;
use crate::members::{ATTEMPTS, blocked, too_busy};
use crate::place::{Place, not_admin};
use crate::session::{Outcome, Session, setup_link};

const KEY: &str = "move";

/// How a move ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moved {
    /// The vault has just moved to the other service, and this device with it.
    There,
    /// No move is under way. The vault is at [`Session::origin`].
    Not,
}

/// What this administrator decided, kept until the vault has moved or the move is given up.
struct Decision {
    /// The vault that is to move. It is another one after a device was removed.
    source: VaultId,
    origin: String,
    place: Place,
    /// The request that announces the new vault. Repeated, it has to be the same.
    create: Create,
    /// About the last attempt, stored before anybody gets it.
    note: Option<Note>,
    wish: Wish,
}

impl Decision {
    fn encode(&self) -> Result<Vec<u8>, Error> {
        let access = self.place.access(true).ok_or_else(not_admin)?;
        Ok(cbor::encode(&Value::Array(vec![
            Value::bytes(self.source.0),
            Value::text(&self.origin),
            Value::bytes(self.place.vault.0),
            Value::bytes(access.secret),
            Value::bytes(self.create.encode()?),
            self.note.as_ref().map_or(Value::Null, Note::to_value),
            Value::Bool(self.wish == Wish::Move),
        ]))?)
    }

    fn decode(bytes: &[u8]) -> Result<Decision, Error> {
        let value = cbor::decode(bytes)?;
        let [
            source,
            origin,
            vault,
            secret,
            Value::Bytes(create),
            note,
            Value::Bool(moves),
        ] = value.as_array()?
        else {
            return Err(Error::Local("a decision is damaged".to_owned()));
        };
        Ok(Decision {
            source: VaultId(source.as_fixed()?),
            origin: origin.as_text()?.to_owned(),
            place: Place::found(VaultId(vault.as_fixed()?), 0, secret.as_fixed()?),
            create: Create::decode(create)?,
            note: match note {
                Value::Null => None,
                note => Some(Note::from_value(note)?),
            },
            wish: if *moves { Wish::Move } else { Wish::Stay },
        })
    }
}

/// What the source's service keeps while the vault is frozen, checked.
struct Frozen {
    attempt: SnapshotId,
    origin: String,
    place: Place,
    roster: Vec<u8>,
}

/// The new vault, and how to reach it.
struct There {
    http: Http,
    place: Place,
}

impl Session {
    /// Moves the vault to another service. `link` is a setup link from its operator, or its address if
    /// it lets anyone create a vault. The devices follow by themselves.
    ///
    /// Whenever this fails, [`Session::resume_move`] goes on, on this device or, once the vault takes
    /// no more writes, on that of any other administrator.
    pub fn move_to(&mut self, link: &str) -> Result<Moved, Error> {
        if !self.is_admin() {
            return Err(not_admin());
        }
        if self.move_decision()?.is_some() {
            return Err(Error::Invalid(
                "a move has begun already; finish it or give it up first".to_owned(),
            ));
        }
        let (origin, token) = match setup_link(link) {
            Ok((origin, token)) => (origin, Some(token)),
            Err(_) => (link.trim().trim_end_matches('/').to_owned(), None),
        };
        let mut http = self.http.to(&origin)?;
        if origin == self.identity.origin {
            return Err(Error::Invalid("the vault is at this service".to_owned()));
        }
        match self.sync()? {
            Outcome::Current | Outcome::Full => {}
            outcome => return Err(blocked(outcome)),
        }
        let info = self.elsewhere(|| http.info())?;
        if info.create == "closed" || (token.is_none() && info.create != "open") {
            return Err(Error::Refused(Code::NotAllowed.into()));
        }
        let vault = VaultId::new(info.cell, random())
            .ok_or_else(|| Error::Invalid("the service names an impossible cell".to_owned()))?;
        let place = Place::found(vault, 0, random());
        let mut first = [0; 16];
        first[8..].copy_from_slice(&random::<8>());
        let create = Create {
            authorization: token,
            ..place.creation(&self.identity, Cursor(first))?
        };
        self.decide_move(&Decision {
            source: self.place.vault,
            origin,
            place,
            create,
            note: None,
            wish: Wish::Move,
        })?;
        self.resume_move()
    }

    /// Goes on with a move. If this device or its user has given it up, that is what goes on.
    pub fn resume_move(&mut self) -> Result<Moved, Error> {
        if !self.is_admin() {
            return Err(not_admin());
        }
        let wish = self.move_decision()?.map_or(Wish::Move, |d| d.wish);
        self.go_on(wish)
    }

    /// Gives a move up. If the new vault takes writes already, it is too late, and the move is finished.
    pub fn cancel_move(&mut self) -> Result<Moved, Error> {
        if !self.is_admin() {
            return Err(not_admin());
        }
        if let Some(mut decision) = self.move_decision()? {
            decision.wish = Wish::Stay;
            self.decide_move(&decision)?;
        }
        self.go_on(Wish::Stay)
    }

    /// Whether this device has begun a move that has not ended.
    pub fn is_mover(&self) -> bool {
        matches!(self.data.local.get(KEY), Ok(Some(_)))
    }

    fn move_decision(&self) -> Result<Option<Decision>, Error> {
        let stored = self.data.local.get(KEY)?;
        stored.map(|d| Decision::decode(&d)).transpose()
    }

    fn decide_move(&self, decision: &Decision) -> Result<(), Error> {
        self.data.local.set(KEY, &decision.encode()?)
    }

    /// Uses another service, and lets the app have the data meanwhile.
    fn elsewhere<T>(&mut self, call: impl FnOnce() -> T) -> T {
        self.away(|_, _, _| call())
    }

    fn ask_there(
        &mut self,
        there: &mut There,
        method: &Method,
        rest: &str,
        body: &[u8],
    ) -> Result<Vec<u8>, Error> {
        let There { http, place } = there;
        self.elsewhere(|| place.call(http, Role::Admin, method, rest, body))
    }

    /// The state of the new vault, and whether the service knows it at all.
    fn arrival(&mut self, there: &mut There) -> Result<(Destination, bool), Error> {
        match self.ask_there(there, &Method::GET, "/arrival", &[]) {
            Ok(answer) => Ok((decode_arrival(&answer)?, true)),
            Err(Error::Refused(f)) if f.code == Code::UnknownVault => {
                Ok((Destination::Absent, false))
            }
            Err(other) => Err(other),
        }
    }

    /// Whether the vault that this device meant to move takes writes at the other service. Then the one
    /// here must not take any, even if its service has forgotten that.
    pub(crate) fn has_arrived(&mut self) -> Result<bool, Error> {
        let Some(decision) = self.move_decision()? else {
            return Ok(false);
        };
        let mut there = There {
            http: self.http.to(&decision.origin)?,
            place: decision.place,
        };
        let (state, _) = self.arrival(&mut there)?;
        Ok(matches!(state, Destination::Active(_)))
    }

    fn go_on(&mut self, mut wish: Wish) -> Result<Moved, Error> {
        let from = self.identity.origin.clone();
        for _ in 0..4 * ATTEMPTS {
            // The source first. If it is closed, this follows its note.
            let outcome = self.sync()?;
            if self.identity.origin != from {
                return Ok(Moved::There);
            }
            let mut decision = self.move_decision()?;
            let is_overtaken = decision
                .as_ref()
                .is_some_and(|d| d.source != self.place.vault && d.note.is_some());
            if let Some(decision) = &mut decision
                && decision.source != self.place.vault
            {
                // A device was removed since. If it was an administrator, it may know the secrets of a new
                // vault that was tried already.
                match decision.note {
                    None => decision.source = self.place.vault,
                    Some(_) => decision.wish = Wish::Stay,
                }
                wish = decision.wish;
                self.decide_move(decision)?;
            }
            let frozen = match outcome {
                Outcome::Moving => match self.departing()? {
                    Some(frozen) => Some(frozen),
                    // Not any more.
                    None => continue,
                },
                Outcome::Current | Outcome::Full => None,
                Outcome::ReadOnly | Outcome::Unknown if decision.is_some() => None,
                other => return Err(blocked(other)),
            };
            let (origin, place) = match (&frozen, &decision) {
                (Some(frozen), _) => (&frozen.origin, frozen.place.again()),
                (None, Some(decision)) => (&decision.origin, decision.place.again()),
                (None, None) => return Ok(Moved::Not),
            };
            let mut there = There {
                http: self.http.to(origin)?,
                place,
            };
            let source = match &frozen {
                Some(frozen) => Source::Frozen(frozen.attempt),
                None => Source::Open,
            };
            let (destination, is_known) = self.arrival(&mut there)?;
            let step = next(wish, source, destination);
            let done = match (step, &frozen, decision) {
                (Step::Moved, ..) => return Ok(Moved::There),
                (Step::Stayed, ..) => {
                    self.data.local.remove(KEY)?;
                    return Ok(Moved::Not);
                }
                // It was withdrawn. Another one needs another permission.
                (Step::Arrive, ..) if is_known => {
                    self.data.local.remove(KEY)?;
                    return Ok(Moved::Not);
                }
                (Step::Arrive, _, Some(decision)) => {
                    let body = decision.create.encode()?;
                    let result = self.ask_there(&mut there, &Method::POST, "/arrival", &body);
                    if matches!(&result, Err(Error::Refused(f)) if f.code != Code::Conflict) {
                        // It never came, because repeating a request that had arrived succeeds.
                        self.data.local.remove(KEY)?;
                    }
                    result.map(|_| ())
                }
                (Step::Copy, _, Some(decision)) => match (outcome, destination) {
                    (Outcome::Current | Outcome::Full, Destination::Waiting(previous)) => {
                        self.copy(decision, &mut there, previous)
                    }
                    _ => return Err(blocked(outcome)),
                },
                (Step::Activate(snapshot), Some(frozen), _) => {
                    let roster = frozen.roster.clone();
                    let body = Activate { snapshot, roster }.encode()?;
                    let rest = "/arrival/activate";
                    self.ask_there(&mut there, &Method::POST, rest, &body)
                        .map(|_| ())
                }
                // The new vault was never announced to anyone, and there is another one here by now.
                (Step::Forward(_), None, _) if is_overtaken => {
                    self.data.local.remove(KEY)?;
                    return Ok(Moved::Not);
                }
                (Step::Forward(attempt), _, decision) => {
                    let note = decision.and_then(|d| d.note);
                    let note = note.filter(|_| frozen.is_none());
                    // Without a frozen vault, the service was restored and needs the note again.
                    let body = match &note {
                        Some(note) => encode_notes(std::slice::from_ref(note))?,
                        None => Vec::new(),
                    };
                    let rest = format!("/move/{}/finish", to_text(&attempt.0));
                    match (self.admin(&Method::POST, &rest, &body), note) {
                        (Err(Error::Refused(_)), Some(note)) if outcome == Outcome::Unknown => {
                            // It has nothing left that could take writes.
                            return self.go_there(&note);
                        }
                        (result, _) => result.map(|_| ()),
                    }
                }
                (Step::Withdraw, ..) => self
                    .ask_there(&mut there, &Method::DELETE, "/arrival", &[])
                    .map(|_| ()),
                (Step::Unfreeze(attempt), ..) => {
                    let rest = format!("/move/{}", to_text(&attempt.0));
                    self.admin(&Method::DELETE, &rest, &[]).map(|_| ())
                }
                (step, ..) => {
                    return Err(Error::Local(format!("the move cannot go on: {step:?}")));
                }
            };
            match done {
                // Something has changed since the two were asked.
                Err(Error::Refused(f))
                    if matches!(f.code, Code::Conflict | Code::Closed | Code::ReadOnly) => {}
                result => result?,
            }
        }
        Err(too_busy())
    }

    /// Fills the new vault with what is confirmed here, and freezes the source if that is all it has.
    fn copy(
        &mut self,
        mut decision: Decision,
        there: &mut There,
        previous: SnapshotId,
    ) -> Result<(), Error> {
        let Some(head) = self.data.client.cursor() else {
            return Ok(());
        };
        let attempt = SnapshotId(random());
        let pages = paginate(self.data.client.replica.confirmed(), PAGE);
        let start = decision.create.cursor;
        let app = self.identity.app.clone();
        let place = &decision.place;
        let ids = (previous, attempt);
        self.elsewhere(|| place.publish(&mut there.http, &app, ids, start, &pages))
            .map_err(|error| match error {
                Error::Refused(f) if f.code == Code::VaultQuota => Error::Invalid(
                    "the other service has too little room for this vault".to_owned(),
                ),
                other => other,
            })?;

        let mut grants = BTreeMap::new();
        for device in &self.roster.devices {
            let access = place.access(device.is_admin).ok_or_else(not_admin)?;
            let source = self.place.vault;
            let sealed = access.seal(source, place.vault, 0, &device.key, random())?;
            grants.insert(device.key, sealed);
        }
        let transition = Transition {
            source: self.place.vault,
            successor: place.vault,
            generation: 0,
            op_id: OpId(attempt.0),
            admin_pub: place.admin_pub,
            member_pub: place.member_pub(),
            grants,
            origin: Some(decision.origin.clone()),
        };
        let own = self.place.keys.admin.as_ref().ok_or_else(not_admin)?;
        let note = Note::new(&own.signing_key(), &transition)?;
        let roster = Roster {
            revision: 1,
            devices: self.roster.devices.clone(),
            // It names the old service.
            sheet: None,
        };
        let departure = Departure {
            position: Some((head, self.roster.revision)),
            note: note.clone(),
            roster: place.seal_roster(&roster)?,
        };
        decision.note = Some(note);
        self.decide_move(&decision)?;
        self.admin(&Method::POST, "/move", &departure.encode()?)?;
        Ok(())
    }

    /// The move for which the vault takes no writes. None if there is none any more.
    fn departing(&mut self) -> Result<Option<Frozen>, Error> {
        let answer = match self.admin(&Method::GET, "/move", &[]) {
            Err(Error::Refused(f)) if matches!(f.code, Code::NotFound | Code::Closed) => {
                return Ok(None);
            }
            other => other?,
        };
        let Departure { note, roster, .. } = Departure::decode(&answer)?;
        let transition = self.verified(&note)?;
        let origin = transition
            .origin
            .clone()
            .ok_or(Error::Damaged("the note about the move"))?;
        let place = self.granted(&transition)?;
        // The new vault gets it from this device, so this device has to know what it is.
        place.open_roster(&StoredRoster {
            revision: 1,
            roster: roster.clone(),
            recovery: None,
        })?;
        Ok(Some(Frozen {
            attempt: SnapshotId(transition.op_id.0),
            origin,
            place,
            roster,
        }))
    }

    /// Follows a note that the old service cannot give to anybody.
    fn go_there(&mut self, note: &Note) -> Result<Moved, Error> {
        let Closure::Successor(vault) = self.move_on(Some(&(note.body.clone(), note.signature)))?
        else {
            return Err(Error::Damaged("the note about the move"));
        };
        self.data.client.follow(vault);
        self.save(Touched::Keys(BTreeSet::new()))?;
        self.sync()?;
        Ok(Moved::There)
    }
}
