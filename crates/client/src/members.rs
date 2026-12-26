//! Managing the devices of a vault: adding, removing, and repairing after a restore
//! (plan, section 9).
//!
//! Removing a device replaces the vault. The administrator copies the content into a new one with
//! new keys, and signs a note that sends every remaining device there. The note is the only thing
//! that counts: whatever gets lost on the way, a device that asks for the old vault receives it.

use std::collections::{BTreeMap, BTreeSet};

use http::Method;
use kybisis_core::cbor::{self, Value};
use kybisis_core::connect::Granted;
use kybisis_core::control::{
    Note, Replace, StoredRoster, Successor, Transition, decode_notes, encode_notes,
};
use kybisis_core::delivery::Access;
use kybisis_core::ids::{OpId, SnapshotId, VaultId};
use kybisis_core::replica::View;
use kybisis_core::roster::{Device, Roster};
use kybisis_core::sign::Role;
use kybisis_core::sync::{Closure, Cursor, PAGE, paginate};
use kybisis_core::wire::{Code, Create, Page, to_text};

use crate::http::{Error, random};
use crate::local::Touched;
use crate::place::{Place, not_admin};
use crate::session::{Outcome, Session, sealed_list};

/// Attempts at a change while other devices keep changing things too.
pub(crate) const ATTEMPTS: usize = 10;

/// What this administrator decided about one generation, kept until that generation is replaced.
///
/// The successor's identity and secrets belong to the decision and not to one attempt at it. An
/// attempt may have been committed and then lost with the service's disk. If the next one led to
/// another vault, devices that had already moved would be stranded.
struct Decision {
    source: VaultId,
    place: Place,
    /// The request that creates the successor. Repeated, it has to be the same.
    create: Create,
    /// Delivery keys of the devices to leave behind.
    remove: BTreeSet<[u8; 32]>,
}

impl Decision {
    fn encode(&self) -> Result<Vec<u8>, Error> {
        let access = self.place.access(true).ok_or_else(not_admin)?;
        Ok(cbor::encode(&Value::Array(vec![
            Value::bytes(self.source.0),
            Value::bytes(self.place.vault.0),
            Value::uint(self.place.generation)?,
            Value::bytes(access.secret),
            Value::bytes(self.create.encode()?),
            Value::Array(self.remove.iter().map(|key| Value::bytes(*key)).collect()),
        ]))?)
    }

    fn decode(bytes: &[u8]) -> Result<Decision, Error> {
        let value = cbor::decode(bytes)?;
        let [
            source,
            vault,
            generation,
            secret,
            Value::Bytes(create),
            remove,
        ] = value.as_array()?
        else {
            return Err(Error::Local("a decision is damaged".to_owned()));
        };
        Ok(Decision {
            source: VaultId(source.as_fixed()?),
            place: Place::found(
                VaultId(vault.as_fixed()?),
                generation.as_uint()?,
                secret.as_fixed()?,
            ),
            create: Create::decode(create)?,
            remove: remove
                .as_array()?
                .iter()
                .map(Value::as_fixed)
                .collect::<Result<_, _>>()?,
        })
    }
}

impl Session {
    pub fn is_admin(&self) -> bool {
        self.place.keys.admin.is_some()
    }

    /// The key that stands for this device in the list.
    pub fn device(&self) -> [u8; 32] {
        self.identity.delivery.public()
    }

    /// The vault's devices, from the service if it can be reached.
    pub fn devices(&mut self) -> Result<&[Device], Error> {
        match self.sync() {
            Ok(_) | Err(Error::Offline(_)) => Ok(&self.roster.devices),
            Err(other) => Err(other),
        }
    }

    pub(crate) fn keep_roster(&mut self, roster: Roster) -> Result<(), Error> {
        let stored = sealed_list(&self.place, &roster)?;
        self.data.local.set("roster", &stored)?;
        self.roster = roster;
        Ok(())
    }

    /// Reads the device list. What this device knows already is only replaced by something newer:
    /// a restored service may have an old one. Returns the revision the service has.
    pub(crate) fn fetch_roster(&mut self) -> Result<u64, Error> {
        let answer = self.member(&Method::GET, "/roster", &[])?;
        let stored = StoredRoster::decode(&answer)?;
        if stored.revision > self.roster.revision {
            self.roster = self.place.open_roster(&stored)?;
            self.data.local.set("roster", &answer)?;
        }
        Ok(stored.revision)
    }

    pub(crate) fn write_roster(&mut self, roster: Roster) -> Result<(), Error> {
        let mut stored = self.place.store_roster(&self.identity.app, &roster)?;
        self.admin(&Method::PUT, "/roster", &stored.encode()?)?;
        stored.recovery = None;
        self.data.local.set("roster", &stored.encode()?)?;
        self.roster = roster;
        Ok(())
    }

    pub(crate) fn admin(
        &mut self,
        method: &Method,
        rest: &str,
        body: &[u8],
    ) -> Result<Vec<u8>, Error> {
        self.away(|http, place, _| place.call(http, Role::Admin, method, rest, body))
    }

    /// Adds a device to the list and returns what it needs to connect. Repeating it for the same
    /// key changes nothing.
    pub fn admit(&mut self, name: &str, key: [u8; 32], is_admin: bool) -> Result<Granted, Error> {
        if !self.is_admin() {
            return Err(not_admin());
        }
        let device = Device {
            key,
            name: name.to_owned(),
            is_admin,
        };
        for _ in 0..ATTEMPTS {
            match self.sync()? {
                Outcome::Current | Outcome::Full => {}
                outcome => return Err(blocked(outcome)),
            }
            match self.roster.get(&key) {
                Some(known) if known.is_admin != is_admin => {
                    return Err(Error::Invalid(
                        "the device is connected already, in another role".to_owned(),
                    ));
                }
                Some(_) => {}
                None => {
                    let mut roster = self.roster.clone();
                    roster.revision += 1;
                    roster.devices.push(device.clone());
                    match self.write_roster(roster) {
                        Ok(()) => {}
                        // Another administrator was faster, or an answer got lost.
                        Err(Error::Refused(f))
                            if matches!(f.code, Code::Conflict | Code::Closed) =>
                        {
                            continue;
                        }
                        Err(other) => return Err(other),
                    }
                }
            }
            return Ok(Granted {
                origin: self.identity.origin.clone(),
                vault: self.place.vault,
                generation: self.place.generation,
                admin_pub: self.place.admin_pub,
                access: self.place.access(is_admin).ok_or_else(not_admin)?,
            });
        }
        Err(too_busy())
    }

    /// Asks for the transitions from before this administrator joined.
    pub(crate) fn complete_chain(&mut self) -> Result<(), Error> {
        let known = self.identity.chain.len() as u64;
        if !self.is_admin() || known >= self.place.generation || self.chain_asked {
            return Ok(());
        }
        self.chain_asked = true;
        let mut earlier = Vec::new();
        for back in known..self.place.generation {
            let answer = match self.member(&Method::GET, &format!("/history/{back}"), &[]) {
                Ok(answer) => answer,
                // Replaced just now. The next start asks again.
                Err(Error::Refused(_)) => return Ok(()),
                Err(other) => return Err(other),
            };
            // Whether they are right is for the service to check, if it ever needs them.
            match decode_notes(&answer)?.pop() {
                Some(note) => earlier.insert(0, note),
                None => break,
            }
        }
        earlier.append(&mut self.identity.chain);
        self.identity.chain = earlier;
        let identity = self.identity.encode(&self.place)?;
        self.data.local.set("identity", &identity)
    }

    /// Removes a device. It keeps what it has, and gets nothing that is written from now on.
    pub fn remove(&mut self, device: &[u8; 32]) -> Result<(), Error> {
        if !self.is_admin() {
            return Err(not_admin());
        }
        if *device == self.device() {
            return Err(Error::Invalid(
                "a device cannot remove itself; use another administrator".to_owned(),
            ));
        }
        for _ in 0..ATTEMPTS {
            // Also finds out whether an earlier attempt succeeded.
            match self.sync()? {
                Outcome::Current | Outcome::Full => {}
                outcome => return Err(blocked(outcome)),
            }
            if self.roster.get(device).is_none() {
                return Ok(());
            }
            // This may complete an earlier removal instead. Then the next round does this one.
            self.replace(BTreeSet::from([*device]), false)?;
        }
        Err(too_busy())
    }

    /// Makes room in a vault so full that not even a deletion fits: puts a successor in its place
    /// that is made without what this administrator has deleted. Returns whether anything changed.
    pub(crate) fn make_room(&mut self) -> Result<bool, Error> {
        if !self.is_admin() || !self.data.client.needs_successor() {
            return Ok(false);
        }
        let replica = &self.data.client.replica;
        let size = |view: &View| -> usize { view.changes().map(|c| c.size()).sum() };
        let after = size(&replica.confirmed_after_deletions());
        let now = (self.full_under.clone(), after);
        // One attempt for each situation, because it sends the whole content.
        if after >= size(replica.confirmed()) || self.tried_room.as_ref() == Some(&now) {
            return Ok(false);
        }
        self.tried_room = Some(now);
        let before = self.place.vault;
        match self.replace(BTreeSet::new(), false) {
            Ok(()) => Ok(true),
            // It would not have become smaller, or the service has no room to prepare it.
            Err(Error::Refused(f))
                if matches!(
                    f.code,
                    Code::VaultQuota | Code::StagingCapacity | Code::HostDiskFull
                ) =>
            {
                Ok(before != self.place.vault)
            }
            Err(other) => Err(other),
        }
    }

    /// Accepts a restored service: confirms that its copy of the vault is the right one, or puts a
    /// new one in its place if the copy is gone.
    pub fn confirm(&mut self) -> Result<Outcome, Error> {
        if !self.is_admin() {
            return Err(not_admin());
        }
        for _ in 0..ATTEMPTS {
            let outcome = self.sync()?;
            if matches!(outcome, Outcome::ReadOnly | Outcome::Unknown) && self.has_arrived()? {
                // From before the vault moved. There must not be two of them.
                self.resume_move()?;
                continue;
            }
            match outcome {
                Outcome::ReadOnly => {
                    if self.fetch_roster()? < self.roster.revision {
                        // Devices were added after the backup.
                        self.write_roster(self.roster.clone())?;
                    }
                    self.admin(&Method::POST, "/confirm", &[])?;
                }
                Outcome::Unknown => {
                    let notes = encode_notes(&self.identity.chain)?;
                    if !self.identity.chain.is_empty() {
                        self.away(|http, _, _| http.hand_over(&notes))?;
                    }
                    self.replace(BTreeSet::new(), true)?;
                }
                outcome => return Ok(outcome),
            }
        }
        Err(too_busy())
    }

    /// One attempt to replace the vault by one without `remove`. `lost` says that the service does
    /// not have the vault any longer.
    ///
    /// An unfinished decision is carried out as it is. An earlier attempt may have reached the
    /// other devices before a restore, so every device it kept may already have the successor's
    /// keys. Leaving one more device out of the same successor would not keep it out.
    ///
    /// If something changed in the meantime, nothing happens, and the caller looks again.
    pub(crate) fn replace(&mut self, remove: BTreeSet<[u8; 32]>, lost: bool) -> Result<(), Error> {
        let source = self.place.vault;
        let stored = self.data.local.get("decision")?;
        let stored = stored.map(|d| Decision::decode(&d)).transpose()?;
        let decision = match stored.filter(|d| d.source == source) {
            Some(decision) => decision,
            None => {
                let decision = self.decide(remove)?;
                self.data.local.set("decision", &decision.encode()?)?;
                decision
            }
        };
        let head = match (lost, self.data.client.cursor()) {
            (true, _) => None,
            (false, Some(cursor)) => Some(cursor),
            (false, None) => return Ok(()),
        };
        match self.attempt(&decision, head) {
            // The last means that the prepared successor is gone: another administrator was faster,
            // or preparing it took more than a day.
            Err(Error::Refused(f))
                if matches!(f.code, Code::Conflict | Code::Closed | Code::UnknownVault) =>
            {
                Ok(())
            }
            result => result,
        }
    }

    fn decide(&self, remove: BTreeSet<[u8; 32]>) -> Result<Decision, Error> {
        let source = self.place.vault;
        let vault = VaultId::new(source.cell(), random())
            .ok_or_else(|| Error::Invalid("the vault names an impossible cell".to_owned()))?;
        let place = Place::found(vault, self.place.generation + 1, random());
        let mut first = [0; 16];
        first[8..].copy_from_slice(&random::<8>());
        Ok(Decision {
            source,
            create: place.creation(&self.identity, Cursor(first))?,
            place,
            remove,
        })
    }

    fn attempt(&mut self, decision: &Decision, head: Option<Cursor>) -> Result<(), Error> {
        let next = &decision.place;
        let key = next.keys.admin.as_ref().ok_or_else(not_admin)?;
        let successor = Successor::new(
            decision.source,
            next.vault,
            decision.create.clone(),
            &key.signing_key(),
        )?;
        self.admin(&Method::POST, "/successors", &successor.encode()?)?;

        let start = decision.create.cursor;
        let snapshot = SnapshotId(random());
        let after = format!("?after={}", to_text(&start.0));
        let answer =
            self.away(|http, _, _| next.call(http, Role::Member, &Method::GET, &after, &[]))?;
        // An earlier attempt may have left its snapshot.
        let previous = Page::decode(&answer)?.snapshot;
        let replica = &self.data.client.replica;
        let view = if self.data.client.needs_successor() {
            replica.confirmed_after_deletions()
        } else {
            replica.confirmed().clone()
        };
        let pages = paginate(&view, PAGE);
        self.away(|http, _, identity| {
            next.publish(http, &identity.app, (previous, snapshot), start, &pages)
        })?;

        let mut roster = self.roster.clone();
        roster.devices.retain(|d| !decision.remove.contains(&d.key));
        let mut grants = BTreeMap::new();
        for device in &roster.devices {
            let access = next.access(device.is_admin).ok_or_else(not_admin)?;
            let sealed = access.seal(
                decision.source,
                next.vault,
                next.generation,
                &device.key,
                random(),
            )?;
            grants.insert(device.key, sealed);
        }
        let transition = Transition {
            source: decision.source,
            successor: next.vault,
            generation: next.generation,
            op_id: OpId(random()),
            admin_pub: next.admin_pub,
            member_pub: next.member_pub(),
            grants,
            origin: None,
        };
        let own = self.place.keys.admin.as_ref().ok_or_else(not_admin)?;
        let note = Note::new(&own.signing_key(), &transition)?;
        let roster_rev = roster.revision;
        roster.revision += 1;
        let stored = next.store_roster(&self.identity.app, &roster)?;
        let request = Replace {
            head,
            roster_rev,
            roster: stored.roster,
            recovery: stored.recovery,
            snapshot,
            note: note.clone(),
        };
        self.admin(&Method::POST, "/replace", &request.encode()?)?;

        // From here on this is the same as for every other device, except that the content is here
        // already.
        self.follow(&transition, note)?;
        self.keep_roster(roster)?;
        let time = self.http.time();
        self.data
            .client
            .adopt(self.place.vault, view, start, snapshot, time, &mut random);
        self.save(Touched::All)
    }

    /// What a note says, if this vault's administrator signed it about this vault.
    pub(crate) fn verified(&self, note: &Note) -> Result<Transition, Error> {
        note.verified(&self.place.admin_pub)
            .filter(|t| t.follows(self.place.vault, self.place.generation))
            .ok_or(Error::Damaged("the note about the closed vault"))
    }

    /// Finds out from a closed vault's note where this device belongs now.
    pub(crate) fn move_on(&mut self, note: Option<&(Vec<u8>, [u8; 64])>) -> Result<Closure, Error> {
        let forged = || Error::Damaged("the note about the closed vault");
        let (body, signature) = note.cloned().ok_or_else(forged)?;
        let note = Note { body, signature };
        let transition = self.verified(&note)?;
        if !transition.grants.contains_key(&self.device()) {
            return Ok(Closure::Revoked);
        }
        self.follow(&transition, note)?;
        Ok(Closure::Successor(self.place.vault))
    }

    /// Takes the keys to the successor out of a verified transition.
    pub(crate) fn granted(&self, transition: &Transition) -> Result<Place, Error> {
        let damaged = || Error::Damaged("the access to the new vault");
        let sealed = transition.grants.get(&self.device()).ok_or_else(damaged)?;
        let access = Access::open(
            &self.identity.delivery,
            transition.source,
            transition.successor,
            transition.generation,
            sealed,
        )?;
        let place = Place::new(
            transition.successor,
            transition.generation,
            transition.admin_pub,
            &access,
        )?;
        if place.member_pub() != transition.member_pub {
            return Err(damaged());
        }
        Ok(place)
    }

    /// Goes to the successor that a verified transition names, and stores that.
    fn follow(&mut self, transition: &Transition, note: Note) -> Result<(), Error> {
        let place = self.granted(transition)?;
        let mut identity = self.identity.clone();
        // Another service begins to count anew, and needs none of the notes from before.
        let http = match &transition.origin {
            Some(origin) => {
                identity.origin.clone_from(origin);
                identity.chain.clear();
                Some(self.http.to(origin)?)
            }
            None => None,
        };
        if place.keys.admin.is_some() && http.is_none() {
            identity.chain.push(note);
        }
        // If the program stops before the rest is stored, opening the file again starts from the
        // new vault with the old content and reads the difference.
        self.data
            .local
            .enter(&identity.encode(&place)?, http.is_some())?;
        if let Some(http) = http {
            self.http = http;
            self.full_under = None;
        }
        self.identity = identity;
        self.place = place;
        self.roster = Roster::default();
        self.roster_rev = 0;
        self.pages_root = None;
        Ok(())
    }
}

pub(crate) fn blocked(outcome: Outcome) -> Error {
    Error::Refused(
        match outcome {
            Outcome::ReadOnly | Outcome::Moving => Code::ReadOnly,
            Outcome::Unknown => Code::UnknownVault,
            _ => Code::NotAllowed,
        }
        .into(),
    )
}

pub(crate) fn too_busy() -> Error {
    Error::Offline("other devices keep changing the vault; try again".to_owned())
}
