//! A device at work: edits, encryption and the exchange with the service.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
use std::time::{Duration, Instant};

use kybisis_core::cbor::{self, Value};
use kybisis_core::envelope::{Context, Kind, open, seal};
use kybisis_core::ids::{OpId, ReplicaId, SnapshotId, VaultId};
use kybisis_core::keys::{AdminSecret, DataKey, MemberSecret};
use kybisis_core::pages::{PageKind, page_digest, pages_root};
use kybisis_core::record::{FieldOp, RecordState};
use kybisis_core::replica::{Change, EditError, RecordKey, Replica, View};
use kybisis_core::sign::Role;
use kybisis_core::sync::{
    Batch, Changes, Client, Cursor, Entry, PAGE, Reply, Request, Response, Status,
};
use kybisis_core::wire::{
    Append, Code, Commit, Create, Manifest, Page, Snapshot, Upload, Usage, bytes_from_text,
    decode_changes, encode_changes, from_text, to_text,
};
use ureq::http::Method;

use crate::http::{Error, Http, Keys, random};
use crate::local::{Local, Touched};

/// Every service accepts envelopes of this size.
const MAX_ENVELOPE: usize = 256 * 1024;
/// Pins last ten minutes.
const RENEW_PIN: Duration = Duration::from_secs(5 * 60);
/// Compaction starts here for small vaults, and later for larger ones.
const TAIL_ENTRIES: u64 = 128;
const TAIL_BYTES: u64 = 64 * 1024;

/// Access to a vault for another device.
///
/// This is a stand-in until devices connect by QR code or digits. Whoever has it has the vault, so
/// it must travel over a channel the user trusts.
pub struct Grant {
    origin: String,
    vault: VaultId,
    app: String,
    secret: [u8; 32],
    is_admin: bool,
}

impl fmt::Debug for Grant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Grant(..)")
    }
}

const GRANT: &str = "kybisis-grant-1:";

impl Grant {
    pub fn encode(&self) -> Result<String, Error> {
        let bytes = cbor::encode(&Value::Array(vec![
            Value::text(&self.origin),
            Value::bytes(self.vault.0),
            Value::text(&self.app),
            Value::bytes(self.secret),
            Value::Bool(self.is_admin),
        ]))?;
        Ok(format!("{GRANT}{}", to_text(&bytes)))
    }

    pub fn decode(text: &str) -> Result<Grant, Error> {
        let bad = || Error::Invalid("this is not a grant".to_owned());
        let text = text.trim().strip_prefix(GRANT).ok_or_else(bad)?;
        let value = cbor::decode(&bytes_from_text(text).ok_or_else(bad)?).map_err(|_| bad())?;
        let [origin, vault, app, secret, Value::Bool(is_admin)] =
            value.as_array().map_err(|_| bad())?
        else {
            return Err(bad());
        };
        Ok(Grant {
            origin: origin.as_text()?.to_owned(),
            vault: VaultId(vault.as_fixed()?),
            app: app.as_text()?.to_owned(),
            secret: secret.as_fixed()?,
            is_admin: *is_admin,
        })
    }

    fn keys(&self) -> Keys {
        if self.is_admin {
            let admin = AdminSecret::new(self.secret);
            Keys {
                member: admin.member_secret(),
                admin: Some(admin),
            }
        } else {
            Keys {
                member: MemberSecret::new(self.secret),
                admin: None,
            }
        }
    }
}

/// What a synchronization achieved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Everything was sent and everything was read.
    Current,
    /// Everything was read. Edits are kept here because the vault is full.
    Full,
    /// Everything was read. The service was restored, and an administrator has to confirm it.
    ReadOnly,
    /// The service does not know this vault. The local copy stays as it is.
    Unknown,
    /// This device was removed. The local copy stays as it is.
    Removed,
}

#[derive(Debug)]
pub struct Session {
    local: Local,
    http: Http,
    client: Client,
    keys: Keys,
    data_key: DataKey,
    app: String,
    /// What the present copy's manifest promises about its pages.
    pages_root: Option<[u8; 32]>,
    pinned: Option<Instant>,
    /// Sizes of the log and the snapshot in the last answer.
    tail: (u64, u64, u64),
    /// Allowance revision and snapshot when the vault was found full. A change of either is a
    /// reason to try again.
    full_under: Option<(Option<String>, Option<SnapshotId>)>,
}

impl Session {
    /// Creates a vault with a setup link from the operator.
    pub fn create(path: &Path, link: &str, app: &str) -> Result<Session, Error> {
        let bad = || Error::Invalid("this is not a setup link".to_owned());
        let (origin, token) = link.trim().split_once("/c#setup=").ok_or_else(bad)?;
        let token = from_text(token).ok_or_else(bad)?;
        let mut http = Http::new(origin)?;
        let info = http.info()?;
        if info.create == "closed" {
            return Err(Error::Refused(Code::NotAllowed.into()));
        }
        let vault = VaultId::new(info.cell, random())
            .ok_or_else(|| Error::Invalid("the service names an impossible cell".to_owned()))?;
        let grant = Grant {
            origin: origin.to_owned(),
            vault,
            app: app.to_owned(),
            secret: random(),
            is_admin: true,
        };
        let mut session = Session::start(path, &grant, http)?;
        let mut first = [0; 16];
        first[8..].copy_from_slice(&random::<8>());
        let (cursor, snapshot) = (Cursor(first), SnapshotId(random()));
        let manifest = session.manifest(snapshot, cursor, &[])?;
        let admin = session.keys.admin.as_ref().expect("made above");
        let create = Create {
            admin_pub: admin.signing_key().verifying_key().to_bytes(),
            member_pub: session.keys.member.signing_key().verifying_key().to_bytes(),
            cursor,
            snapshot,
            manifest,
            authorization: Some(token),
        };
        let body = create.encode()?;
        // Stored before it is sent, so an answer that gets lost does not lose the vault.
        session.local.set("create", &body)?;
        if let Err(error) = session.finish_creation() {
            if matches!(error, Error::Refused(_)) {
                // There is no such vault and never will be.
                drop(session);
                let _ = std::fs::remove_file(path);
            }
            return Err(error);
        }
        Ok(session)
    }

    /// Connects this device to an existing vault.
    pub fn join(path: &Path, grant: &Grant) -> Result<Session, Error> {
        let http = Http::new(&grant.origin)?;
        Session::start(path, grant, http)
    }

    fn start(path: &Path, grant: &Grant, http: Http) -> Result<Session, Error> {
        let mut local = Local::create(path)?;
        local.set("grant", grant.encode()?.as_bytes())?;
        let client = Client::new(Replica::new(ReplicaId(random())), grant.vault);
        local.save(&client, &Touched::All)?;
        Ok(Session::with(local, http, client, grant))
    }

    pub fn open(path: &Path) -> Result<Session, Error> {
        let mut local = Local::open(path)?;
        let grant = local.get("grant")?;
        let grant = grant
            .and_then(|g| String::from_utf8(g).ok())
            .ok_or_else(|| Error::Local("it is incomplete".to_owned()))?;
        let grant = Grant::decode(&grant)?;
        let mut client = local.load()?;
        // The allowance may have changed since. Asking once more costs one request.
        client.retry_space();
        let http = Http::new(&grant.origin)?;
        let mut session = Session::with(local, http, client, &grant);
        session.pages_root = match session.local.get("pages_root")? {
            Some(root) => root.try_into().ok(),
            None => None,
        };
        Ok(session)
    }

    fn with(local: Local, http: Http, client: Client, grant: &Grant) -> Session {
        let keys = grant.keys();
        Session {
            local,
            http,
            client,
            data_key: keys.member.data_key(),
            keys,
            app: grant.app.clone(),
            pages_root: None,
            pinned: None,
            tail: (0, 0, 0),
            full_under: None,
        }
    }

    fn finish_creation(&mut self) -> Result<(), Error> {
        let Some(body) = self.local.get("create")? else {
            return Ok(());
        };
        let vault = self.client.vault();
        self.http
            .call(&self.keys, Role::Admin, &Method::POST, vault, "", &body)?;
        let create = Create::decode(&body)?;
        let time = self.http.time();
        self.client.adopt(
            vault,
            View::default(),
            create.cursor,
            create.snapshot,
            time,
            &mut random,
        );
        self.save(&Touched::All)?;
        self.local.remove("create")
    }

    /// Access for another device, with or without the right to manage the vault.
    pub fn grant(&self, admin: bool) -> Result<Grant, Error> {
        let secret = match (&self.keys.admin, admin) {
            (Some(own), true) => *own.expose(),
            (None, true) => return Err(Error::Refused(Code::NotAllowed.into())),
            (_, false) => *self.keys.member.expose(),
        };
        Ok(Grant {
            origin: self.http.origin().to_owned(),
            vault: self.client.vault(),
            app: self.app.clone(),
            secret,
            is_admin: admin,
        })
    }

    pub fn vault(&self) -> VaultId {
        self.client.vault()
    }

    // Records ----------------------------------------------------------------------------------

    /// Live records of a collection with their fields.
    pub fn list(&self, collection: &str) -> Vec<(String, BTreeMap<String, Value>)> {
        let view = self.client.replica.view();
        view.into_iter()
            .filter(|(key, _)| key.collection == collection)
            .filter_map(|(key, state)| Some((key.id, fields(&state)?)))
            .collect()
    }

    pub fn get(&self, collection: &str, id: &str) -> Option<BTreeMap<String, Value>> {
        fields(&self.client.replica.get(&RecordKey::new(collection, id))?)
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

    fn edit(
        &mut self,
        edit: impl FnOnce(&mut Replica, OpId) -> Result<(), EditError>,
    ) -> Result<(), Error> {
        edit(&mut self.client.replica, OpId(random()))?;
        self.save(&Touched::Keys(BTreeSet::new()))
    }

    fn save(&mut self, touched: &Touched) -> Result<(), Error> {
        self.local.save(&self.client, touched)
    }

    /// Edits that are not confirmed yet.
    pub fn waiting(&self) -> usize {
        self.client.replica.outbox().len()
    }

    /// Pages of a full copy that have arrived, and how many there are.
    pub fn progress(&self) -> Option<(usize, usize)> {
        self.client.progress()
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

    fn exchange(&mut self, mut wait_s: u64) -> Result<Outcome, Error> {
        self.finish_creation()?;
        let mut compacted = false;
        loop {
            let time = self.http.time();
            let Some(request) = self.client.next_request(time, &mut random) else {
                return Ok(Outcome::Removed);
            };
            if !matches!(request, Request::Read { .. }) {
                wait_s = 0;
            }
            let caught_up = self.perform(&request, std::mem::take(&mut wait_s))?;
            if self.client.status() == Status::NeedsAdmin {
                return Ok(Outcome::Unknown);
            }
            if self.client.is_out_of_space() {
                let now = Some((self.http.policy.clone(), self.client.snapshot()));
                let before = std::mem::replace(&mut self.full_under, now);
                if before.is_some() && before != self.full_under {
                    self.client.retry_space();
                    self.save(&Touched::Keys(BTreeSet::new()))?;
                    continue;
                }
            }
            // Someone has to make room. The log may hold much that newer writes replaced.
            let (entries, bytes, snapshot) = self.tail;
            let stuck =
                self.client.compaction_required() || (self.client.is_out_of_space() && entries > 0);
            if !caught_up && !stuck {
                continue;
            }
            let large = bytes >= TAIL_BYTES.max(snapshot / 4)
                || (entries >= TAIL_ENTRIES && bytes >= snapshot / 16);
            if !compacted && (stuck || large) && !self.client.is_read_only() {
                if !caught_up {
                    // A snapshot covers what this device has read, so it reads everything first.
                    self.read_to_head()?;
                }
                compacted = true;
                self.compact()?;
                continue;
            }
            return Ok(if self.client.is_read_only() {
                Outcome::ReadOnly
            } else if self.client.is_out_of_space() || self.client.compaction_required() {
                Outcome::Full
            } else {
                Outcome::Current
            });
        }
    }

    fn read_to_head(&mut self) -> Result<(), Error> {
        while !self.client.is_downloading() {
            let read = Request::Read {
                vault: self.client.vault(),
                after: self.client.cursor(),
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
        let Some(request) = self.client.compaction(PAGE, &mut random) else {
            return Ok(false);
        };
        let before = self.client.snapshot();
        self.perform(&request, 0)?;
        Ok(self.client.snapshot() != before)
    }

    /// Sends one request, applies the answer and stores the result. Returns whether this device is
    /// now at the head with nothing left to send that the service would take.
    fn perform(&mut self, request: &Request, wait_s: u64) -> Result<bool, Error> {
        let reply = match self.send(request, wait_s) {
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
                _ => return Err(Error::Refused(failure)),
            },
            Err(other) => return Err(other),
        };
        let restore_id = self
            .http
            .restore_id
            .ok_or_else(|| Error::Invalid("the answer names no restore ID".to_owned()))?;
        let at_head = matches!(&reply, Reply::Changes { changes, .. }
            if changes.through == changes.head);
        let was_downloading = self.client.is_downloading();
        let mut touched = match &reply {
            Reply::Changes { changes, .. } if !was_downloading => {
                let held = &self.client.replica.confirmed().held;
                let received = changes.entries.iter().flat_map(|e| &e.batch.changes);
                Touched::Keys(received.chain(held).map(|c| c.key.clone()).collect())
            }
            _ => Touched::Keys(BTreeSet::new()),
        };
        let time = self.http.time();
        let response = Response { restore_id, reply };
        self.client.handle(request, response, time, &mut random);
        if was_downloading && !self.client.is_downloading() {
            touched = Touched::All;
        }
        self.save(&touched)?;
        let blocked = self.client.is_read_only()
            || self.client.is_out_of_space()
            || self.client.compaction_required();
        let sent = blocked || !self.client.replica.has_unsent();
        // An answer from a restored service makes the client forget its position and start again.
        let settled = self.client.cursor().is_some() && !self.client.is_downloading();
        Ok(at_head && sent && settled)
    }

    fn member(&mut self, method: &Method, rest: &str, body: &[u8]) -> Result<Vec<u8>, Error> {
        let vault = self.client.vault();
        self.http
            .call(&self.keys, Role::Member, method, vault, rest, body)
    }

    fn context(&self, kind: Kind) -> Context {
        Context {
            vault: self.client.vault(),
            // Counts replacements of the vault, which come with removing devices.
            generation: 0,
            kind,
        }
    }

    fn seal(&self, kind: Kind, payload: &[u8]) -> Result<Vec<u8>, Error> {
        let context = self.context(kind);
        Ok(seal(
            &self.data_key,
            &context,
            random(),
            payload,
            MAX_ENVELOPE,
        )?)
    }

    fn open_sealed(&self, kind: Kind, envelope: &[u8]) -> Result<Vec<u8>, Error> {
        Ok(open(&self.data_key, &self.context(kind), envelope)?.1)
    }

    fn send(&mut self, request: &Request, wait_s: u64) -> Result<Reply, Error> {
        match request {
            Request::Read { after, .. } => {
                let mut rest = format!("?wait={wait_s}");
                if let Some(after) = after {
                    rest += &format!("&after={}", to_text(&after.0));
                }
                let answer = self.member(&Method::GET, &rest, &[])?;
                self.changes(&answer)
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
        if let Some(stored) = self.local.get("batch")?
            && let Some((op_id, envelope)) = stored.split_first_chunk::<16>()
            && *op_id == batch.op_id.0
        {
            return Ok(envelope.to_vec());
        }
        // The operation ID and the stamps are final from here on, also for the next process.
        self.save(&Touched::Keys(BTreeSet::new()))?;
        let envelope = self.seal(Kind::Batch(batch.op_id), &encode_changes(&batch.changes)?)?;
        let mut stored = batch.op_id.0.to_vec();
        stored.extend(&envelope);
        self.local.set("batch", &stored)?;
        Ok(envelope)
    }

    fn changes(&mut self, answer: &[u8]) -> Result<Reply, Error> {
        let page = Page::decode(answer)?;
        self.tail = (page.tail_count, page.tail_bytes, page.snapshot_bytes);
        let entries = page
            .entries
            .into_iter()
            .map(|entry| {
                let payload = self.open_sealed(Kind::Batch(entry.op_id), &entry.batch)?;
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
        let payload = self.open_sealed(Kind::Manifest(snapshot), &answer.manifest)?;
        let manifest = Manifest::decode(&payload)?;
        if manifest.app != self.app {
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
        self.local.set("pages_root", &manifest.pages_root)?;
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
        let payload = self.open_sealed(Kind::Page(snapshot, PageKind::Data, number), &envelope)?;
        let changes = decode_changes(&payload)?;
        let digest = page_digest(&envelope);
        let mut digests = self.local.page_digests()?;
        if let Some(slot) = digests.get_mut(number as usize) {
            *slot = Some(digest);
        }
        // With the last page, the whole can be compared with what the manifest promised.
        if let Some(all) = digests.into_iter().collect::<Option<Vec<_>>>()
            && self.pages_root != Some(pages_root(&all, &[]))
        {
            return Err(Error::Damaged("the snapshot"));
        }
        self.local.save_page(number, digest, &changes)?;
        Ok(Reply::Page { changes })
    }

    fn manifest(
        &self,
        snapshot: SnapshotId,
        through: Cursor,
        digests: &[[u8; 32]],
    ) -> Result<Vec<u8>, Error> {
        let manifest = Manifest {
            app: self.app.clone(),
            through,
            data_pages: digests.len() as u32,
            index_pages: 0,
            pages_root: pages_root(digests, &[]),
        };
        self.seal(Kind::Manifest(snapshot), &manifest.encode()?)
    }

    fn publish(
        &mut self,
        previous: SnapshotId,
        snapshot: SnapshotId,
        through: Cursor,
        pages: &[Vec<Change>],
    ) -> Result<Reply, Error> {
        let mut sealed = Vec::new();
        for (n, page) in pages.iter().filter(|p| !p.is_empty()).enumerate() {
            let kind = Kind::Page(snapshot, PageKind::Data, n as u32);
            sealed.push(self.seal(kind, &encode_changes(page)?)?);
        }
        let digests: Vec<_> = sealed.iter().map(|p| page_digest(p)).collect();
        let manifest = self.manifest(snapshot, through, &digests)?;
        let bytes = sealed.iter().map(Vec::len).sum::<usize>() + manifest.len();
        let upload = Upload {
            snapshot,
            previous,
            through,
            bytes: bytes as u64,
        };
        self.member(&Method::POST, "/uploads", &upload.encode()?)?;
        let id = to_text(&snapshot.0);
        for (n, page) in sealed.iter().enumerate() {
            let rest = format!("/uploads/{id}/pages/data/{n}");
            self.member(&Method::PUT, &rest, page)?;
        }
        let commit = Commit {
            data_pages: digests.len() as u32,
            index_pages: 0,
            pages_root: pages_root(&digests, &[]),
            manifest,
        };
        let rest = format!("/uploads/{id}/commit");
        self.member(&Method::POST, &rest, &commit.encode()?)?;
        self.tail = (0, 0, bytes as u64);
        Ok(Reply::Published)
    }

    // The vault as a whole ---------------------------------------------------------------------

    pub fn usage(&mut self) -> Result<Usage, Error> {
        Ok(Usage::decode(&self.member(&Method::GET, "/usage", &[])?)?)
    }

    /// Confirms after a restore that this vault is the right one, so that it takes writes again.
    pub fn confirm(&mut self) -> Result<(), Error> {
        let vault = self.client.vault();
        self.http
            .call(
                &self.keys,
                Role::Admin,
                &Method::POST,
                vault,
                "/confirm",
                &[],
            )
            .map(|_| ())
    }
}

fn fields(state: &RecordState) -> Option<BTreeMap<String, Value>> {
    let set = state.fields()?.iter().filter_map(|(name, write)| {
        let FieldOp::Set(value) = &write.op else {
            return None;
        };
        Some((name.clone(), value.clone()))
    });
    Some(set.collect())
}
