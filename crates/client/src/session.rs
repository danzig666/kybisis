//! A device at work: edits, encryption and the exchange with the service.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use http::Method;
use kybisis_core::cbor::Value;
use kybisis_core::connect::Granted;
use kybisis_core::control::StoredRoster;
use kybisis_core::delivery::DeliveryKey;
use kybisis_core::envelope::Kind;
use kybisis_core::ids::{OpId, SnapshotId, VaultId};
use kybisis_core::pages::{PageKind, page_digest, pages_root};
use kybisis_core::replica::{Change, EditError, Pending, RecordKey, Replica, View};
use kybisis_core::roster::{Device, Roster};
use kybisis_core::sign::Role;
use kybisis_core::sync::{Batch, Changes, Cursor, Entry, PAGE, Reply, Request, Response, Status};
use kybisis_core::wire::{
    Append, Code, Create, Manifest, Page, Snapshot, Usage, decode_changes, encode_changes,
    from_text, password_key, to_text,
};

use crate::data::{Held, NOWHERE};
use crate::history::{Difference, Point};
use crate::http::{Dial, Error, Http, Reason, random};
use crate::local::Touched;
use crate::place::{Identity, Place};
use crate::steps::{self, Note};

/// Pins last ten minutes.
const RENEW_PIN: Duration = Duration::from_secs(5 * 60);
/// Compaction starts here for small vaults, and later for larger ones.
const TAIL_ENTRIES: u64 = 128;
const TAIL_BYTES: u64 = 64 * 1024;

/// What a synchronization achieved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Everything was sent and everything was read.
    Current,
    /// Everything was read. Edits are kept here because the vault is full.
    Full,
    /// Everything was read. The service was restored, and an administrator has to confirm it.
    ReadOnly,
    /// Everything was read. The vault is on its way to another service, and takes edits again when it is
    /// there or the move was given up.
    Moving,
    /// The service does not know this vault. The local copy stays as it is.
    Unknown,
    /// This device was removed. The local copy stays as it is.
    Removed,
}

/// Allowance revision and snapshot.
pub(crate) type FullUnder = (Option<String>, Option<SnapshotId>);

#[derive(Debug)]
pub struct Session {
    pub(crate) data: Held,
    pub(crate) http: Http,
    pub(crate) identity: Identity,
    /// The vault as it is now: its ID, generation and keys.
    pub(crate) place: Place,
    /// The device list as last seen.
    pub(crate) roster: Roster,
    /// The revision the service named last, for the present vault.
    pub(crate) roster_rev: u64,
    /// Whether the vault takes no writes because it is moving to another service.
    is_moving: bool,
    /// Whether this program asked for older transitions already.
    pub(crate) chain_asked: bool,
    /// What the present copy's manifest promises about its pages.
    pub(crate) pages_root: Option<[u8; 32]>,
    pinned: Option<Instant>,
    /// Sizes of the log and the snapshot in the last answer.
    tail: (u64, u64, u64),
    /// Allowance revision and snapshot when the vault was found full. A change of either is a
    /// reason to try again.
    pub(crate) full_under: Option<FullUnder>,
    /// The last situation in which this administrator tried to make room: `full_under`, and the
    /// size it would have led to.
    pub(crate) tried_room: Option<(Option<FullUnder>, usize)>,
    /// Interruptions that the caller had taken into account when it asked this session to wait.
    woken: Option<u64>,
}

/// What it takes to connect a device.
pub(crate) struct Entrance {
    http: Http,
    pub identity: Identity,
    place: Place,
    roster: Option<Roster>,
    /// The request to create the vault.
    create: Option<Vec<u8>>,
    /// Whether to forget what the device has.
    pub afresh: bool,
}

impl Entrance {
    /// To a new vault, which does not exist until [`Session::finish_creation`].
    pub fn found(
        dial: &Dial,
        origin: &str,
        app: &str,
        name: &str,
        delivery: DeliveryKey,
        token: Option<[u8; 16]>,
    ) -> Result<Entrance, Error> {
        let mut http = dial.http(origin)?;
        let info = http.info()?;
        if info.create == "closed" || (token.is_none() && info.create != "open") {
            return Err(Error::Refused(Code::NotAllowed.into()));
        }
        let vault = VaultId::new(info.cell, random())
            .ok_or_else(|| Error::Invalid("the service names an impossible cell".to_owned()))?;
        let (identity, place) = Identity::found(origin, app, delivery, vault);
        let roster = Roster {
            revision: 1,
            devices: vec![Device {
                key: identity.delivery.public(),
                name: name.to_owned(),
                is_admin: true,
            }],
            sheet: None,
        };
        let mut first = [0; 16];
        first[8..].copy_from_slice(&random::<8>());
        let create = Create {
            roster: place.seal_roster(&roster)?,
            authorization: token,
            ..place.creation(&identity, Cursor(first))?
        };
        Ok(Entrance {
            http,
            identity,
            place,
            roster: Some(roster),
            // Stored before it is sent, so an answer that gets lost does not lose the vault.
            create: Some(create.encode()?),
            afresh: false,
        })
    }

    /// To a vault that exists.
    pub fn join(
        dial: &Dial,
        app: &str,
        delivery: DeliveryKey,
        granted: &Granted,
    ) -> Result<Entrance, Error> {
        let http = dial.http(&granted.origin)?;
        let identity = Identity {
            origin: granted.origin.clone(),
            app: app.to_owned(),
            delivery,
            chain: Vec::new(),
        };
        let place = Place::new(
            granted.vault,
            granted.generation,
            granted.admin_pub,
            &granted.access,
        )?;
        Ok(Entrance {
            http,
            identity,
            place,
            roster: None,
            create: None,
            afresh: false,
        })
    }

    /// To a vault whose administrator secret is known.
    pub fn by_secret(http: Http, identity: Identity, place: Place) -> Entrance {
        Entrance {
            http,
            identity,
            place,
            roster: None,
            create: None,
            afresh: false,
        }
    }
}

/// The service and the permission in a setup link.
pub(crate) fn setup_link(link: &str) -> Result<(String, [u8; 16]), Error> {
    let bad = || Error::Connecting(Reason::NotACode);
    let (origin, token) = link.trim().split_once("/c#setup=").ok_or_else(bad)?;
    Ok((origin.to_owned(), from_text(token).ok_or_else(bad)?))
}

pub(crate) fn not_connected() -> Error {
    Error::Local("it is not connected to a vault".to_owned())
}

/// The device list as it is stored here.
pub(crate) fn sealed_list(place: &Place, roster: &Roster) -> Result<Vec<u8>, Error> {
    let stored = StoredRoster {
        revision: roster.revision,
        roster: place.seal_roster(roster)?,
        recovery: None,
    };
    Ok(stored.encode()?)
}

impl Session {
    /// Creates a vault with a setup link from the operator, or with nothing but the address of a
    /// service that lets anyone do so, or whose `password` this is. `name` is what the other devices
    /// call this one.
    pub fn create(
        dial: &Dial,
        path: &Path,
        link: &str,
        password: Option<&str>,
        app: &str,
        name: &str,
    ) -> Result<Session, Error> {
        let delivery = DeliveryKey::new(random());
        if link.starts_with("http") && !link.contains('#') {
            let origin = link.trim_end_matches('/');
            let wrong = || Error::Refused(Code::NotAllowed.into());
            let key = password.map(|p| password_key(origin, p).ok_or_else(wrong));
            return Session::found(dial, path, origin, app, name, delivery, key.transpose()?);
        }
        let (origin, token) = setup_link(link)?;
        Session::found(dial, path, &origin, app, name, delivery, Some(token))
    }

    /// Creates a vault at a service that lets anyone do so, or with the `token` of a setup link.
    pub(crate) fn found(
        dial: &Dial,
        path: &Path,
        origin: &str,
        app: &str,
        name: &str,
        delivery: DeliveryKey,
        token: Option<[u8; 16]>,
    ) -> Result<Session, Error> {
        let entrance = Entrance::found(dial, origin, app, name, delivery, token)?;
        Session::enter(Held::create(path)?, entrance)?.settled(path)
    }

    /// Completes a creation that was begun, also by an earlier attempt. If it was refused, there is
    /// no file any more.
    pub(crate) fn settled(mut self, path: &Path) -> Result<Session, Error> {
        let result = self.finish_creation();
        if self.vault() == NOWHERE {
            drop(self);
            let _ = std::fs::remove_file(path);
            return Err(result.err().unwrap_or_else(not_connected));
        }
        result.map(|()| self)
    }

    /// Connects this device to an existing vault.
    ///
    /// `delivery` is the key whose public half was given to the administrator.
    pub fn join(
        dial: &Dial,
        path: &Path,
        app: &str,
        delivery: DeliveryKey,
        granted: &Granted,
    ) -> Result<Session, Error> {
        let entrance = Entrance::join(dial, app, delivery, granted)?;
        Session::enter(Held::create(path)?, entrance)
    }

    /// Connects a device that is not connected. What it has becomes part of the vault, unless it is
    /// to start `afresh`. If this fails, nothing has changed.
    pub(crate) fn enter(mut data: Held, entrance: Entrance) -> Result<Session, Error> {
        let Entrance {
            http,
            identity,
            place,
            roster,
            create,
            afresh,
        } = entrance;
        let access = identity.encode(&place)?;
        let list = match &roster {
            Some(roster) => Some(sealed_list(&place, roster)?),
            None => None,
        };
        let meta = [
            ("identity", Some(&access[..])),
            ("roster", list.as_deref()),
            ("create", create.as_deref()),
        ];
        data.connect(place.vault, afresh, &meta)?;
        let mut session = Session::with(data, http, identity, place);
        session.roster = roster.unwrap_or_default();
        Ok(session)
    }

    /// With the network stack of this library.
    pub fn open(path: &Path) -> Result<Session, Error> {
        Session::open_by(&Dial::system()?, path)
    }

    pub fn open_by(dial: &Dial, path: &Path) -> Result<Session, Error> {
        Session::resume(dial, Held::open(path)?)
    }

    /// Goes on with a device that is connected.
    pub(crate) fn resume(dial: &Dial, mut data: Held) -> Result<Session, Error> {
        let (identity, place) =
            Identity::decode(&data.local.get("identity")?.ok_or_else(not_connected)?)?;
        if data.client.vault() != place.vault {
            // It moved to a successor and was stopped before the rest was stored.
            data.client.follow(place.vault);
            data.save(Touched::Keys(BTreeSet::new()))?;
        }
        // The allowance may have changed since. Asking once more costs one request.
        data.client.retry_space();
        let http = dial.http(&identity.origin)?;
        let mut session = Session::with(data, http, identity, place);
        session.pages_root = match session.data.local.get("pages_root")? {
            Some(root) => root.try_into().ok(),
            None => None,
        };
        if let Some(stored) = session.data.local.get("roster")? {
            let stored = StoredRoster::decode(&stored)?;
            // One of an earlier generation does not open, and is fetched again.
            if let Ok(roster) = session.place.open_roster(&stored) {
                session.roster_rev = roster.revision;
                session.roster = roster;
            }
        }
        Ok(session)
    }

    fn with(data: Held, http: Http, identity: Identity, place: Place) -> Session {
        Session {
            data,
            http,
            identity,
            place,
            roster: Roster::default(),
            roster_rev: 0,
            is_moving: false,
            chain_asked: false,
            pages_root: None,
            pinned: None,
            tail: (0, 0, 0),
            full_under: None,
            tried_room: None,
            woken: None,
        }
    }

    /// Completes a creation that was begun. If the service does not want it, this device is not
    /// connected any more.
    pub(crate) fn finish_creation(&mut self) -> Result<(), Error> {
        let Some(body) = self.data.local.get("create")? else {
            return Ok(());
        };
        let vault = self.data.client.vault();
        debug_assert_eq!(vault, self.place.vault);
        if let Err(error) = self.admin(&Method::POST, "", &body) {
            let refused = [Code::NotAllowed, Code::RateLimited];
            if matches!(&error, Error::Refused(f) if refused.contains(&f.code)) {
                // There is no such vault: repeating a request that had arrived succeeds. After any
                // other refusal there may be one. Then the keys must not get lost.
                self.data.disconnect()?;
            }
            return Err(error);
        }
        let create = Create::decode(&body)?;
        let time = self.http.time();
        self.data.client.adopt(
            vault,
            View::default(),
            create.cursor,
            create.snapshot,
            time,
            &mut random,
        );
        self.save(Touched::All)?;
        self.data.local.remove("create")
    }

    pub fn app(&self) -> &str {
        &self.identity.app
    }

    /// The service that has the vault.
    pub fn origin(&self) -> &str {
        &self.identity.origin
    }

    pub fn vault(&self) -> VaultId {
        self.data.client.vault()
    }

    // Records ----------------------------------------------------------------------------------

    /// Live records of a collection with their fields.
    pub fn list(&self, collection: &str) -> Vec<(String, BTreeMap<String, Value>)> {
        let view = self.data.client.replica.view();
        view.into_iter()
            .filter(|(key, _)| key.collection == collection)
            .filter_map(|(key, state)| Some((key.id, state.values()?)))
            .collect()
    }

    pub fn get(&self, collection: &str, id: &str) -> Option<BTreeMap<String, Value>> {
        self.data
            .client
            .replica
            .get(&RecordKey::new(collection, id))?
            .values()
    }

    /// Adds a record or changes the named fields. It is saved when this returns.
    pub fn put(
        &mut self,
        collection: &str,
        id: &str,
        fields: BTreeMap<String, Value>,
    ) -> Result<(), Error> {
        let key = RecordKey::new(collection, id);
        let time = self.http.time();
        self.edit(|replica, op| replica.put(key, fields, op, time))
    }

    pub fn clear(&mut self, collection: &str, id: &str, field: &str) -> Result<(), Error> {
        let key = RecordKey::new(collection, id);
        let time = self.http.time();
        self.edit(|replica, op| replica.clear_field(key, field, op, time))
    }

    pub fn delete(&mut self, collection: &str, id: &str) -> Result<(), Error> {
        let key = RecordKey::new(collection, id);
        self.edit(|replica, op| replica.delete(key, op))
    }

    /// Earlier times whose content can be restored, the newest first.
    pub fn points(&self) -> Result<Vec<Point>, Error> {
        self.data.points()
    }

    /// The records that were different at a restore point.
    pub fn differences(&self, point: i64) -> Result<Vec<Difference>, Error> {
        self.data.differences(point)
    }

    /// Makes these records what they were at a restore point. Returns how many were different.
    pub fn restore(&mut self, point: i64, keys: &BTreeSet<RecordKey>) -> Result<usize, Error> {
        let time = self.http.time();
        self.data.restore(point, keys, time)
    }

    fn edit(
        &mut self,
        edit: impl FnOnce(&mut Replica, OpId) -> Result<(), EditError>,
    ) -> Result<(), Error> {
        self.data.edit(|replica, op| edit(replica, op()))
    }

    /// Uses the network, and lets the app have the data meanwhile. Whatever the caller knows about
    /// edits is out of date afterwards. What came from the service only changes in this session.
    pub(crate) fn away<T>(&mut self, call: impl FnOnce(&mut Http, &Place, &Identity) -> T) -> T {
        self.data.lend();
        let result = call(&mut self.http, &self.place, &self.identity);
        self.data.take_back();
        result
    }

    pub(crate) fn save(&mut self, touched: Touched) -> Result<(), Error> {
        let saved = self.data.save(touched);
        if saved.is_err() && self.data.client.vault() != self.place.vault {
            // It is back at what is stored, and that can be from before this device moved to a successor.
            self.data.client.follow(self.place.vault);
        }
        saved
    }

    /// Edits that are not confirmed yet.
    pub fn waiting(&self) -> usize {
        self.data.client.replica.outbox().len()
    }

    /// Pages of a full copy that have arrived, and how many there are.
    pub fn progress(&self) -> Option<(usize, usize)> {
        self.data.client.progress()
    }

    // Synchronizing ----------------------------------------------------------------------------

    /// Sends and reads until there is nothing left to do.
    pub fn sync(&mut self) -> Result<Outcome, Error> {
        self.exchange(0)
    }

    /// Like [`Session::sync`], but first waits up to `seconds` for news from other devices, unless
    /// there is something to send.
    pub fn wait(&mut self, seconds: u64) -> Result<Outcome, Error> {
        self.exchange(seconds)
    }

    /// Like [`Session::wait`]. Interruptions after the first `since` end the wait, and this fails
    /// with [`Error::Interrupted`]. They end nothing else.
    pub(crate) fn wait_until(&mut self, seconds: u64, since: u64) -> Result<Outcome, Error> {
        self.woken = Some(since);
        let result = self.exchange(seconds);
        self.woken = None;
        result
    }

    fn exchange(&mut self, wait_s: u64) -> Result<Outcome, Error> {
        self.finish_creation()?;
        let mut outcome = self.converge(wait_s)?;
        if outcome == Outcome::Full && self.make_room()? {
            outcome = self.converge(0)?;
        }
        while !matches!(outcome, Outcome::Removed | Outcome::Unknown)
            && self.roster_rev > self.roster.revision
        {
            match self.fetch_roster() {
                Ok(_) => break,
                // Replaced just now.
                Err(Error::Refused(failure)) if failure.code == Code::Closed => {
                    outcome = self.converge(0)?;
                }
                Err(other) => return Err(other),
            }
        }
        if outcome == Outcome::Current {
            self.complete_chain()?;
        }
        Ok(outcome)
    }

    fn converge(&mut self, mut wait_s: u64) -> Result<Outcome, Error> {
        let mut compacted = false;
        loop {
            let time = self.http.time();
            let Some(request) = self.data.client.next_request(time, &mut random) else {
                return Ok(Outcome::Removed);
            };
            if !matches!(request, Request::Read { .. }) {
                wait_s = 0;
            }
            let makes_room = self.data.client.can_make_room();
            let caught_up = self.perform(&request, std::mem::take(&mut wait_s))?;
            if self.data.client.status() == Status::NeedsAdmin {
                return Ok(Outcome::Unknown);
            }
            if self.data.client.is_out_of_space() {
                let now = Some((self.http.policy.clone(), self.data.client.snapshot()));
                let before = std::mem::replace(&mut self.full_under, now);
                if before.is_some() && before != self.full_under {
                    self.data.client.retry_space();
                    self.save(Touched::Keys(BTreeSet::new()))?;
                    continue;
                }
            }
            if makes_room && !self.data.client.needs_successor() {
                // What was deleted takes up space until the next snapshot.
                compacted = false;
            }
            // Someone has to make room. The log may hold much that newer writes replaced.
            let (entries, bytes, snapshot) = self.tail;
            let stuck = self.data.client.compaction_required()
                || (self.data.client.is_out_of_space()
                    && !self.data.client.can_make_room()
                    && entries > 0);
            if !caught_up && !stuck {
                continue;
            }
            let large = bytes >= TAIL_BYTES.max(snapshot / 4)
                || (entries >= TAIL_ENTRIES && bytes >= snapshot / 16);
            if !compacted && (stuck || large) && !self.data.client.is_read_only() {
                if !caught_up {
                    // A snapshot covers what this device has read, so it reads everything first.
                    self.read_to_head()?;
                }
                compacted = true;
                self.compact()?;
                continue;
            }
            return Ok(if self.data.client.is_read_only() && self.is_moving {
                Outcome::Moving
            } else if self.data.client.is_read_only() {
                Outcome::ReadOnly
            } else if self.data.client.is_out_of_space() || self.data.client.compaction_required() {
                Outcome::Full
            } else {
                Outcome::Current
            });
        }
    }

    fn read_to_head(&mut self) -> Result<(), Error> {
        while !self.data.client.is_downloading() {
            let read = Request::Read {
                vault: self.data.client.vault(),
                after: self.data.client.cursor(),
            };
            if self.perform(&read, 0)? {
                break;
            }
        }
        Ok(())
    }

    /// Replaces snapshot and log with one new snapshot of what this device has confirmed. Returns
    /// false if another device was faster or there is nothing to publish.
    pub fn compact(&mut self) -> Result<bool, Error> {
        let Some(request) = self.data.client.compaction(PAGE, &mut random) else {
            return Ok(false);
        };
        let before = self.data.client.snapshot();
        self.perform(&request, 0)?;
        Ok(self.data.client.snapshot() != before)
    }

    /// Sends one request, applies the answer and stores the result. Returns whether this device is
    /// now at the head with nothing left to send that the service would take.
    fn perform(&mut self, request: &Request, wait_s: u64) -> Result<bool, Error> {
        let answer = self.send(request, wait_s);
        // Of the service that has answered. A note may lead to another one.
        let restore_id = self.http.restore_id;
        let reply = match answer {
            Ok(reply) => reply,
            Err(Error::Refused(failure)) => match failure.code {
                Code::FullRequired => Reply::FullRequired {
                    snapshot: failure
                        .snapshot
                        .ok_or_else(|| Error::Invalid("no snapshot named".to_owned()))?,
                },
                Code::Conflict => Reply::Conflict,
                Code::CompactionRequired => Reply::CompactionRequired,
                Code::SnapshotGone => Reply::SnapshotGone,
                Code::ReadOnly => Reply::ReadOnly,
                Code::UnknownVault => Reply::Unknown,
                Code::VaultQuota => Reply::NoSpace,
                Code::Closed => Reply::Closed(self.move_on(failure.note.as_deref())?),
                _ => return Err(Error::Refused(failure)),
            },
            Err(other) => return Err(other),
        };
        let restore_id = restore_id
            .ok_or_else(|| Error::Invalid("the answer names no restore ID".to_owned()))?;
        let at_head = matches!(&reply, Reply::Changes { changes, .. }
            if changes.through == changes.head);
        let was_downloading = self.data.client.is_downloading();
        let mut touched = match &reply {
            Reply::Changes { changes, .. } if !was_downloading => {
                let held = &self.data.client.replica.confirmed().held;
                let received = changes.entries.iter().flat_map(|e| &e.batch.changes);
                Touched::Keys(received.chain(held).map(|c| c.key.clone()).collect())
            }
            _ => Touched::Keys(BTreeSet::new()),
        };
        // Edits from here that this answer may replace.
        let replica = &self.data.client.replica;
        let at_stake: Vec<Pending> = match (&reply, &touched) {
            (Reply::Changes { .. }, Touched::Keys(keys)) => {
                let edits = replica.outbox().iter();
                edits
                    .filter(|p| was_downloading || keys.contains(&p.change.key))
                    .cloned()
                    .collect()
            }
            _ => Vec::new(),
        };
        let written = steps::written(&at_stake);
        let keys: BTreeSet<_> = written.keys().cloned().collect();
        let before = steps::seen(replica, &at_stake, keys.clone());
        let time = self.http.time();
        let response = Response { restore_id, reply };
        self.data
            .client
            .handle(request, response, time, &mut random);
        if self.data.client.vault() != self.place.vault {
            // The service was restored since the last answer, and the client did not look at this one.
            self.data.client.follow(self.place.vault);
        }
        if was_downloading && !self.data.client.is_downloading() {
            touched = Touched::All;
        }
        if !keys.is_empty() {
            let replica = &self.data.client.replica;
            let after = steps::seen(replica, replica.outbox(), keys);
            let lost = steps::compare(before, &after, Some(&written));
            self.data.local.note(Note::Replaced(lost));
        }
        self.save(touched)?;
        let blocked = self.data.client.is_read_only()
            || self.data.client.is_out_of_space()
            || self.data.client.compaction_required();
        let sent = !self.data.client.can_make_room()
            && (blocked || !self.data.client.replica.has_unsent());
        // An answer from a restored service makes the client forget its position and start again.
        let settled = self.data.client.cursor().is_some() && !self.data.client.is_downloading();
        Ok(at_head && sent && settled)
    }

    pub(crate) fn member(
        &mut self,
        method: &Method,
        rest: &str,
        body: &[u8],
    ) -> Result<Vec<u8>, Error> {
        self.away(|http, place, _| place.call(http, Role::Member, method, rest, body))
    }

    fn send(&mut self, request: &Request, wait_s: u64) -> Result<Reply, Error> {
        match request {
            Request::Read { after, .. } => {
                let mut rest = format!("?wait={wait_s}");
                if let Some(after) = after {
                    rest += &format!("&after={}", to_text(&after.0));
                }
                // Only this may be cut off. Everything else has a purpose of its own.
                self.http.since = if wait_s > 0 { self.woken } else { None };
                let answer = self.member(&Method::GET, &rest, &[]);
                self.http.since = None;
                self.changes(&answer?)
            }
            Request::Append { after, batch, .. } => {
                let append = Append {
                    after: *after,
                    op_id: batch.op_id,
                    batch: self.sealed_batch(batch)?,
                };
                let answer = self.member(&Method::POST, "/log", &append.encode()?)?;
                self.changes(&answer)
            }
            Request::Pin { snapshot, .. } => self.pin(*snapshot),
            Request::Page { snapshot, page, .. } => self.page(*snapshot, *page),
            Request::Publish {
                previous,
                snapshot,
                through,
                pages,
                ..
            } => self.publish(*previous, *snapshot, *through, pages),
        }
    }

    /// The batch in its envelope. A repeated batch has to be the same to the byte, so the envelope
    /// is stored before it is sent for the first time.
    fn sealed_batch(&mut self, batch: &Batch) -> Result<Vec<u8>, Error> {
        if let Some(stored) = self.data.local.get("batch")?
            && let Some((op_id, envelope)) = stored.split_first_chunk::<16>()
            && *op_id == batch.op_id.0
        {
            return Ok(envelope.to_vec());
        }
        // The operation ID and the stamps are final from here on, also for the next process.
        self.save(Touched::Keys(BTreeSet::new()))?;
        let envelope = self
            .place
            .seal(Kind::Batch(batch.op_id), &encode_changes(&batch.changes)?)?;
        let mut stored = batch.op_id.0.to_vec();
        stored.extend(&envelope);
        self.data.local.set("batch", &stored)?;
        Ok(envelope)
    }

    fn changes(&mut self, answer: &[u8]) -> Result<Reply, Error> {
        let page = Page::decode(answer)?;
        self.tail = (page.tail_count, page.tail_bytes, page.snapshot_bytes);
        self.roster_rev = page.roster_rev;
        self.is_moving = page.moving;
        let entries = page
            .entries
            .into_iter()
            .map(|entry| {
                let payload = self.place.open(Kind::Batch(entry.op_id), &entry.batch)?;
                Ok(Entry {
                    cursor: entry.cursor,
                    batch: Batch {
                        op_id: entry.op_id,
                        changes: decode_changes(&payload)?,
                    },
                })
            })
            .collect::<Result<_, Error>>()?;
        Ok(Reply::Changes {
            changes: Changes {
                entries,
                through: page.through,
                head: page.head,
                snapshot: page.snapshot,
                read_only: page.read_only,
            },
            receipt: page.receipt,
        })
    }

    fn pin(&mut self, snapshot: SnapshotId) -> Result<Reply, Error> {
        let rest = format!("/snapshots/{}/pin", to_text(&snapshot.0));
        let answer = Snapshot::decode(&self.member(&Method::POST, &rest, &[])?)?;
        let payload = self
            .place
            .open(Kind::Manifest(snapshot), &answer.manifest)?;
        let manifest = Manifest::decode(&payload)?;
        if manifest.app != self.identity.app {
            return Err(Error::Invalid(format!(
                "the vault belongs to {}",
                manifest.app
            )));
        }
        // The service's word counts only where the manifest confirms it.
        if (manifest.through, manifest.data_pages) != (answer.through, answer.data_pages) {
            return Err(Error::Damaged("the snapshot"));
        }
        if manifest.index_pages != 0 {
            return Err(Error::Invalid(
                "the snapshot needs a newer version of this program".to_owned(),
            ));
        }
        self.data.local.set("pages_root", &manifest.pages_root)?;
        self.pages_root = Some(manifest.pages_root);
        self.pinned = Some(Instant::now());
        Ok(Reply::Manifest {
            through: manifest.through,
            pages: manifest.data_pages,
        })
    }

    fn page(&mut self, snapshot: SnapshotId, number: u32) -> Result<Reply, Error> {
        if self.pinned.is_none_or(|at| at.elapsed() > RENEW_PIN) {
            self.pin(snapshot)?;
        }
        let rest = format!("/snapshots/{}/pages/data/{number}", to_text(&snapshot.0));
        let envelope = self.member(&Method::GET, &rest, &[])?;
        let payload = self
            .place
            .open(Kind::Page(snapshot, PageKind::Data, number), &envelope)?;
        let changes = decode_changes(&payload)?;
        let digest = page_digest(&envelope);
        let mut digests = self.data.local.page_digests()?;
        if let Some(slot) = digests.get_mut(number as usize) {
            *slot = Some(digest);
        }
        // With the last page, the whole can be compared with what the manifest promised.
        if let Some(all) = digests.into_iter().collect::<Option<Vec<_>>>()
            && self.pages_root != Some(pages_root(&all, &[]))
        {
            return Err(Error::Damaged("the snapshot"));
        }
        self.data.local.save_page(number, digest, &changes)?;
        Ok(Reply::Page { changes })
    }

    fn publish(
        &mut self,
        previous: SnapshotId,
        snapshot: SnapshotId,
        through: Cursor,
        pages: &[Vec<Change>],
    ) -> Result<Reply, Error> {
        let bytes = self.away(|http, place, identity| {
            place.publish(http, &identity.app, (previous, snapshot), through, pages)
        })?;
        self.tail = (0, 0, bytes);
        Ok(Reply::Published)
    }

    // The vault as a whole ---------------------------------------------------------------------

    pub fn usage(&mut self) -> Result<Usage, Error> {
        Ok(Usage::decode(&self.member(&Method::GET, "/usage", &[])?)?)
    }
}
