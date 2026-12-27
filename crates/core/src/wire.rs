//! What requests, responses and encrypted payloads contain (`spec/PROTOCOL.md` sections 5 and 12).
//!
//! Requests are read strictly: an unknown field is an error. Responses are read leniently, so a
//! service can add fields.

use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

use crate::cbor::{self, Error, Value};
use crate::ids::{OpId, SnapshotId};
use crate::replica::Change;
use crate::sync::Cursor;

/// The `authorization` of a creation with the password of the service at `origin`. No other service
/// can use it. None if it cannot be a password, which has 8 to 200 characters that every keyboard
/// has.
pub fn password_key(origin: &str, password: &str) -> Option<[u8; 16]> {
    let password = password.trim();
    let is_typable = password.bytes().all(|b| (0x20..0x7f).contains(&b));
    if !is_typable || !(8..=200).contains(&password.len()) {
        return None;
    }
    let digest = Sha256::new()
        .chain_update("kybisis/password/v1\0")
        .chain_update(origin)
        .chain_update("\0")
        .chain_update(password)
        .finalize();
    Some(digest[..16].try_into().expect("sixteen bytes"))
}

/// Protocol draft. Different drafts do not talk to each other.
pub const VERSION: u64 = 1;

pub mod header {
    /// The service's clock, in milliseconds since 1970.
    pub const TIME: &str = "kybisis-time";
    /// Changes when the service was restored from a backup.
    pub const RESTORE_ID: &str = "kybisis-restore-id";
    /// Allowance revision, on responses about a vault.
    pub const POLICY: &str = "kybisis-policy";
    /// Proves which side of an exchange at the relay the request comes from.
    pub const TOKEN: &str = "kybisis-token";
}

/// The form of binary values in paths and queries.
pub fn to_text(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn from_text<const N: usize>(text: &str) -> Option<[u8; N]> {
    bytes_from_text(text)?.try_into().ok()
}

pub fn bytes_from_text(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text).ok()
}

/// Reads a map field by field.
#[derive(Debug)]
pub struct Reader(BTreeMap<String, Value>);

impl Reader {
    pub fn new(bytes: &[u8]) -> Result<Reader, Error> {
        match cbor::decode(bytes)? {
            Value::Map(map) => Ok(Reader(map)),
            _ => Err(Error::Shape("expected a map")),
        }
    }

    pub fn optional(&mut self, name: &str) -> Option<Value> {
        self.0.remove(name)
    }

    pub fn take(&mut self, name: &'static str) -> Result<Value, Error> {
        self.optional(name).ok_or(Error::Shape(name))
    }

    pub fn fixed<const N: usize>(&mut self, name: &'static str) -> Result<[u8; N], Error> {
        self.take(name)?.as_fixed()
    }

    pub fn uint(&mut self, name: &'static str) -> Result<u64, Error> {
        self.take(name)?.as_uint()
    }

    pub fn text(&mut self, name: &'static str) -> Result<String, Error> {
        self.take(name)?.as_text().map(str::to_owned)
    }

    pub fn bytes(&mut self, name: &'static str) -> Result<Vec<u8>, Error> {
        match self.take(name)? {
            Value::Bytes(bytes) => Ok(bytes),
            _ => Err(Error::Shape(name)),
        }
    }

    pub fn flag(&mut self, name: &'static str) -> Result<bool, Error> {
        match self.take(name)? {
            Value::Bool(flag) => Ok(flag),
            _ => Err(Error::Shape(name)),
        }
    }

    /// Byte counts travel as decimal text, because JavaScript has no 64-bit integers.
    pub fn decimal(&mut self, name: &'static str) -> Result<u64, Error> {
        self.text(name)?.parse().map_err(|_| Error::Shape(name))
    }

    /// Fails if a field is left over.
    pub fn end(self) -> Result<(), Error> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(Error::Shape("unknown field"))
        }
    }
}

pub(crate) fn map(entries: Vec<(&str, Value)>) -> Result<Vec<u8>, Error> {
    cbor::encode(&Value::Map(
        entries
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    ))
}

fn decimal(n: u64) -> Value {
    Value::Text(n.to_string())
}

/// The payload of a batch and of a data page.
pub fn encode_changes(changes: &[Change]) -> Result<Vec<u8>, Error> {
    let items = changes
        .iter()
        .map(Change::to_value)
        .collect::<Result<_, _>>()?;
    cbor::encode(&Value::Array(items))
}

pub fn decode_changes(bytes: &[u8]) -> Result<Vec<Change>, Error> {
    cbor::decode(bytes)?
        .as_array()?
        .iter()
        .map(Change::from_value)
        .collect()
}

/// The payload of a snapshot's manifest. It commits to every page through the root digest, so a
/// service cannot leave one out or mix two snapshots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    /// Reverse-domain identifier of the application.
    pub app: String,
    pub through: Cursor,
    pub data_pages: u32,
    pub index_pages: u32,
    pub pages_root: [u8; 32],
}

impl Manifest {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        cbor::encode(&Value::Array(vec![
            Value::Int(1),
            Value::text(&self.app),
            Value::bytes(self.through.0),
            Value::Int(i64::from(self.data_pages)),
            Value::Int(i64::from(self.index_pages)),
            Value::bytes(self.pages_root),
        ]))
    }

    pub fn decode(bytes: &[u8]) -> Result<Manifest, Error> {
        let value = cbor::decode(bytes)?;
        let [Value::Int(1), app, through, data, index, root] = value.as_array()? else {
            return Err(Error::Shape("a manifest of version 1 has six parts"));
        };
        Ok(Manifest {
            app: app.as_text()?.to_owned(),
            through: Cursor(through.as_fixed()?),
            data_pages: count(data)?,
            index_pages: count(index)?,
            pages_root: root.as_fixed()?,
        })
    }
}

fn count(value: &Value) -> Result<u32, Error> {
    u32::try_from(value.as_uint()?).map_err(|_| Error::Shape("too many pages"))
}

/// `POST /v1/vaults/{V}`, signed by the new administrator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Create {
    pub admin_pub: [u8; 32],
    pub member_pub: [u8; 32],
    /// The first cursor. Its sequence number is zero and its tag is random.
    pub cursor: Cursor,
    pub snapshot: SnapshotId,
    /// Sealed manifest of an empty snapshot.
    pub manifest: Vec<u8>,
    /// The first device list, at revision 1. Empty for a successor, which gets its list when it
    /// takes over.
    pub roster: Vec<u8>,
    /// From a setup link or [`password_key`]. Not part of what makes two creations equal.
    pub authorization: Option<[u8; 16]>,
}

impl Create {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut entries = vec![
            ("admin_pub", Value::bytes(self.admin_pub)),
            ("member_pub", Value::bytes(self.member_pub)),
            ("cursor", Value::bytes(self.cursor.0)),
            ("snapshot", Value::bytes(self.snapshot.0)),
            ("manifest", Value::bytes(self.manifest.clone())),
            ("roster", Value::bytes(self.roster.clone())),
        ];
        entries.extend(
            self.authorization
                .map(|a| ("authorization", Value::bytes(a))),
        );
        map(entries)
    }

    pub fn decode(bytes: &[u8]) -> Result<Create, Error> {
        let mut r = Reader::new(bytes)?;
        let create = Create {
            admin_pub: r.fixed("admin_pub")?,
            member_pub: r.fixed("member_pub")?,
            cursor: Cursor(r.fixed("cursor")?),
            snapshot: SnapshotId(r.fixed("snapshot")?),
            manifest: r.bytes("manifest")?,
            roster: r.bytes("roster")?,
            authorization: r
                .optional("authorization")
                .map(|v| v.as_fixed())
                .transpose()?,
        };
        r.end()?;
        Ok(create)
    }
}

/// `POST /v1/vaults/{V}/log`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Append {
    pub after: Cursor,
    pub op_id: OpId,
    /// Sealed batch.
    pub batch: Vec<u8>,
}

impl Append {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        map(vec![
            ("after", Value::bytes(self.after.0)),
            ("op_id", Value::bytes(self.op_id.0)),
            ("batch", Value::bytes(self.batch.clone())),
        ])
    }

    pub fn decode(bytes: &[u8]) -> Result<Append, Error> {
        let mut r = Reader::new(bytes)?;
        let append = Append {
            after: Cursor(r.fixed("after")?),
            op_id: OpId(r.fixed("op_id")?),
            batch: r.bytes("batch")?,
        };
        r.end()?;
        Ok(append)
    }
}

/// A sealed batch at its position in the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealedEntry {
    pub cursor: Cursor,
    pub op_id: OpId,
    pub batch: Vec<u8>,
}

/// The answer to reading and to appending.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub entries: Vec<SealedEntry>,
    pub through: Cursor,
    pub head: Cursor,
    pub snapshot: SnapshotId,
    pub read_only: bool,
    /// The reason is that the vault moves to another service.
    pub moving: bool,
    /// Tells a device to fetch the device list again.
    pub roster_rev: u64,
    /// The appended operation, new or repeated.
    pub receipt: Option<OpId>,
    /// Size of the log since the active snapshot, for deciding when to compact.
    pub tail_count: u64,
    pub tail_bytes: u64,
    pub snapshot_bytes: u64,
}

impl Page {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let entries = self
            .entries
            .iter()
            .map(|e| {
                Value::Array(vec![
                    Value::bytes(e.cursor.0),
                    Value::bytes(e.op_id.0),
                    Value::bytes(e.batch.clone()),
                ])
            })
            .collect();
        let mut fields = vec![
            ("entries", Value::Array(entries)),
            ("through", Value::bytes(self.through.0)),
            ("head", Value::bytes(self.head.0)),
            ("snapshot", Value::bytes(self.snapshot.0)),
            ("read_only", Value::Bool(self.read_only)),
            ("roster_rev", Value::uint(self.roster_rev)?),
            ("tail_count", Value::uint(self.tail_count)?),
            ("tail_bytes", decimal(self.tail_bytes)),
            ("snapshot_bytes", decimal(self.snapshot_bytes)),
        ];
        fields.extend(self.receipt.map(|op| ("receipt", Value::bytes(op.0))));
        fields.extend(self.moving.then_some(("moving", Value::Bool(true))));
        map(fields)
    }

    pub fn decode(bytes: &[u8]) -> Result<Page, Error> {
        let mut r = Reader::new(bytes)?;
        let entries = r
            .take("entries")?
            .as_array()?
            .iter()
            .map(|entry| match entry.as_array()? {
                [cursor, op_id, Value::Bytes(batch)] => Ok(SealedEntry {
                    cursor: Cursor(cursor.as_fixed()?),
                    op_id: OpId(op_id.as_fixed()?),
                    batch: batch.clone(),
                }),
                _ => Err(Error::Shape("a log entry has three parts")),
            })
            .collect::<Result<_, _>>()?;
        Ok(Page {
            entries,
            through: Cursor(r.fixed("through")?),
            head: Cursor(r.fixed("head")?),
            snapshot: SnapshotId(r.fixed("snapshot")?),
            read_only: r.flag("read_only")?,
            moving: matches!(r.optional("moving"), Some(Value::Bool(true))),
            receipt: r
                .optional("receipt")
                .map(|v| v.as_fixed().map(OpId))
                .transpose()?,
            roster_rev: r.uint("roster_rev")?,
            tail_count: r.uint("tail_count")?,
            tail_bytes: r.decimal("tail_bytes")?,
            snapshot_bytes: r.decimal("snapshot_bytes")?,
        })
    }
}

/// The answer to reading or pinning a snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub through: Cursor,
    pub data_pages: u32,
    pub index_pages: u32,
    pub bytes: u64,
    pub manifest: Vec<u8>,
    /// Milliseconds since 1970, after pinning.
    pub pinned_until: Option<u64>,
}

impl Snapshot {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut entries = vec![
            ("through", Value::bytes(self.through.0)),
            ("data_pages", Value::Int(i64::from(self.data_pages))),
            ("index_pages", Value::Int(i64::from(self.index_pages))),
            ("bytes", decimal(self.bytes)),
            ("manifest", Value::bytes(self.manifest.clone())),
        ];
        if let Some(ms) = self.pinned_until {
            entries.push(("pinned_until", Value::uint(ms)?));
        }
        map(entries)
    }

    pub fn decode(bytes: &[u8]) -> Result<Snapshot, Error> {
        let mut r = Reader::new(bytes)?;
        Ok(Snapshot {
            through: Cursor(r.fixed("through")?),
            data_pages: count(&r.take("data_pages")?)?,
            index_pages: count(&r.take("index_pages")?)?,
            bytes: r.decimal("bytes")?,
            manifest: r.bytes("manifest")?,
            pinned_until: r
                .optional("pinned_until")
                .map(|v| v.as_uint())
                .transpose()?,
        })
    }
}

/// `POST /v1/vaults/{V}/uploads`. The upload is addressed by the new snapshot's ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upload {
    pub snapshot: SnapshotId,
    /// The active snapshot that the new one replaces.
    pub previous: SnapshotId,
    /// The position it covers.
    pub through: Cursor,
    /// Manifest and pages together.
    pub bytes: u64,
}

impl Upload {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        map(vec![
            ("snapshot", Value::bytes(self.snapshot.0)),
            ("previous", Value::bytes(self.previous.0)),
            ("through", Value::bytes(self.through.0)),
            ("bytes", decimal(self.bytes)),
        ])
    }

    pub fn decode(bytes: &[u8]) -> Result<Upload, Error> {
        let mut r = Reader::new(bytes)?;
        let upload = Upload {
            snapshot: SnapshotId(r.fixed("snapshot")?),
            previous: SnapshotId(r.fixed("previous")?),
            through: Cursor(r.fixed("through")?),
            bytes: r.decimal("bytes")?,
        };
        r.end()?;
        Ok(upload)
    }
}

/// `POST /v1/vaults/{V}/uploads/{S}/commit`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    pub data_pages: u32,
    pub index_pages: u32,
    pub pages_root: [u8; 32],
    pub manifest: Vec<u8>,
}

impl Commit {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        map(vec![
            ("data_pages", Value::Int(i64::from(self.data_pages))),
            ("index_pages", Value::Int(i64::from(self.index_pages))),
            ("pages_root", Value::bytes(self.pages_root)),
            ("manifest", Value::bytes(self.manifest.clone())),
        ])
    }

    pub fn decode(bytes: &[u8]) -> Result<Commit, Error> {
        let mut r = Reader::new(bytes)?;
        let commit = Commit {
            data_pages: count(&r.take("data_pages")?)?,
            index_pages: count(&r.take("index_pages")?)?,
            pages_root: r.fixed("pages_root")?,
            manifest: r.bytes("manifest")?,
        };
        r.end()?;
        Ok(commit)
    }
}

/// `POST /v1/connect`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Open {
    pub join: [u8; 16],
    /// Chosen by this side at random. It proves with it later that it is the same side.
    pub token: [u8; 16],
    /// Whether the exchange also needs a locator, for someone who types.
    pub digits: bool,
}

impl Open {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        map(vec![
            ("join", Value::bytes(self.join)),
            ("token", Value::bytes(self.token)),
            ("digits", Value::Bool(self.digits)),
        ])
    }

    pub fn decode(bytes: &[u8]) -> Result<Open, Error> {
        let mut r = Reader::new(bytes)?;
        let open = Open {
            join: r.fixed("join")?,
            token: r.fixed("token")?,
            digits: match r.take("digits")? {
                Value::Bool(digits) => digits,
                _ => return Err(Error::Shape("digits")),
            },
        };
        r.end()?;
        Ok(open)
    }
}

/// How a reader names an exchange.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// From the QR code.
    Code([u8; 16]),
    /// The first of the digits.
    Locator(String),
}

/// `POST /v1/connect/join`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Join {
    pub join: Place,
    pub token: [u8; 16],
}

impl Join {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        map(vec![
            (
                "join",
                match &self.join {
                    Place::Code(id) => Value::bytes(*id),
                    Place::Locator(digits) => Value::text(digits),
                },
            ),
            ("token", Value::bytes(self.token)),
        ])
    }

    pub fn decode(bytes: &[u8]) -> Result<Join, Error> {
        let mut r = Reader::new(bytes)?;
        let join = Join {
            join: match r.take("join")? {
                Value::Text(digits) => Place::Locator(digits),
                id => Place::Code(id.as_fixed()?),
            },
            token: r.fixed("token")?,
        };
        r.end()?;
        Ok(join)
    }
}

/// The answer to [`Open`] and [`Join`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exchange {
    pub session: [u8; 16],
    pub expires_s: u64,
    /// Only for the display, if it asked for one.
    pub locator: Option<String>,
}

impl Exchange {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut fields = vec![
            ("session", Value::bytes(self.session)),
            ("expires_s", Value::uint(self.expires_s)?),
        ];
        if let Some(locator) = &self.locator {
            fields.push(("locator", Value::text(locator)));
        }
        map(fields)
    }

    pub fn decode(bytes: &[u8]) -> Result<Exchange, Error> {
        let mut r = Reader::new(bytes)?;
        Ok(Exchange {
            session: r.fixed("session")?,
            expires_s: r.uint("expires_s")?,
            locator: match r.optional("locator") {
                Some(locator) => Some(locator.as_text()?.to_owned()),
                None => None,
            },
        })
    }
}

/// `GET /v1/vaults/{V}/usage`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Usage {
    pub limit_bytes: u64,
    pub used_bytes: u64,
    pub remaining_bytes: u64,
    pub over_quota: bool,
    pub inherited: bool,
    pub policy_revision: String,
}

impl Usage {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        map(vec![
            ("limit_bytes", decimal(self.limit_bytes)),
            ("used_bytes", decimal(self.used_bytes)),
            ("remaining_bytes", decimal(self.remaining_bytes)),
            ("over_quota", Value::Bool(self.over_quota)),
            ("inherited", Value::Bool(self.inherited)),
            ("policy_revision", Value::text(&self.policy_revision)),
        ])
    }

    pub fn decode(bytes: &[u8]) -> Result<Usage, Error> {
        let mut r = Reader::new(bytes)?;
        Ok(Usage {
            limit_bytes: r.decimal("limit_bytes")?,
            used_bytes: r.decimal("used_bytes")?,
            remaining_bytes: r.decimal("remaining_bytes")?,
            over_quota: r.flag("over_quota")?,
            inherited: r.flag("inherited")?,
            policy_revision: r.text("policy_revision")?,
        })
    }
}

/// `GET /v1/info`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    pub versions: Vec<u64>,
    /// Stays the same for the life of the installation, restores included.
    pub service: [u8; 16],
    /// Where new vaults go.
    pub cell: u32,
    /// `key` or `closed`.
    pub create: String,
    pub default_vault_bytes: u64,
    pub max_batch_bytes: u64,
    pub max_page_bytes: u64,
    pub max_wait_s: u64,
}

impl Info {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let versions = self
            .versions
            .iter()
            .map(|v| Value::uint(*v))
            .collect::<Result<_, _>>()?;
        map(vec![
            ("versions", Value::Array(versions)),
            ("service", Value::bytes(self.service)),
            ("cell", Value::Int(i64::from(self.cell))),
            ("create", Value::text(&self.create)),
            ("default_vault_bytes", decimal(self.default_vault_bytes)),
            ("max_batch_bytes", Value::uint(self.max_batch_bytes)?),
            ("max_page_bytes", Value::uint(self.max_page_bytes)?),
            ("max_wait_s", Value::uint(self.max_wait_s)?),
        ])
    }

    pub fn decode(bytes: &[u8]) -> Result<Info, Error> {
        let mut r = Reader::new(bytes)?;
        Ok(Info {
            versions: r
                .take("versions")?
                .as_array()?
                .iter()
                .map(Value::as_uint)
                .collect::<Result<_, _>>()?,
            service: r.fixed("service")?,
            cell: count(&r.take("cell")?)?,
            create: r.text("create")?,
            default_vault_bytes: r.decimal("default_vault_bytes")?,
            max_batch_bytes: r.uint("max_batch_bytes")?,
            max_page_bytes: r.uint("max_page_bytes")?,
            max_wait_s: r.uint("max_wait_s")?,
        })
    }
}

macro_rules! codes {
    ($($(#[$doc:meta])* $variant:ident $name:literal $status:literal;)*) => {
        /// The error registry, `spec/PROTOCOL.md` section 11.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Code { $($(#[$doc])* $variant,)* }

        impl Code {
            pub const ALL: &[Code] = &[$(Code::$variant),*];

            pub fn name(self) -> &'static str {
                match self { $(Code::$variant => $name,)* }
            }

            pub fn status(self) -> u16 {
                match self { $(Code::$variant => $status,)* }
            }
        }
    };
}
codes! {
    BadRequest "bad_request" 400;
    ClockSkew "clock_skew" 401;
    BadSignature "bad_signature" 401;
    /// The nonce was used before.
    Replayed "replayed" 401;
    NotAllowed "not_allowed" 403;
    NotFound "not_found" 404;
    UnknownVault "unknown_vault" 404;
    SnapshotGone "snapshot_gone" 404;
    FullRequired "full_required" 409;
    Conflict "conflict" 409;
    CompactionRequired "compaction_required" 409;
    OperationReused "operation_reused" 409;
    /// The vault was replaced. The signed note says by what, and for whom.
    Closed "closed" 410;
    TooLarge "too_large" 413;
    ReadOnly "read_only" 423;
    RateLimited "rate_limited" 429;
    Busy "busy" 503;
    Internal "internal" 500;
    VaultQuota "vault_quota" 507;
    StagingCapacity "staging_capacity" 507;
    HostDiskFull "host_disk_full" 507;
}

/// The body of every response that is not a success.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub code: Code,
    /// The active snapshot, with `full_required`.
    pub snapshot: Option<SnapshotId>,
    /// Bytes needed and allowed, with `vault_quota`.
    pub space: Option<(u64, u64)>,
    /// The transition, with `closed`: body and signature.
    pub note: Option<Box<(Vec<u8>, [u8; 64])>>,
}

impl From<Code> for Failure {
    fn from(code: Code) -> Failure {
        Failure {
            code,
            snapshot: None,
            space: None,
            note: None,
        }
    }
}

impl Failure {
    pub fn encode(&self) -> Vec<u8> {
        let mut entries = vec![("error", Value::text(self.code.name()))];
        entries.extend(self.snapshot.map(|s| ("snapshot", Value::bytes(s.0))));
        if let Some((needed, limit)) = self.space {
            entries.push(("needed_bytes", decimal(needed)));
            entries.push(("limit_bytes", decimal(limit)));
        }
        if let Some(note) = &self.note {
            let pair = vec![Value::bytes(note.0.clone()), Value::bytes(note.1)];
            entries.push(("note", Value::Array(pair)));
        }
        map(entries).expect("only text and bytes")
    }

    pub fn decode(bytes: &[u8]) -> Result<Failure, Error> {
        let mut r = Reader::new(bytes)?;
        let name = r.text("error")?;
        let code = Code::ALL
            .iter()
            .find(|c| c.name() == name)
            .ok_or(Error::Shape("unknown error"))?;
        Ok(Failure {
            code: *code,
            snapshot: r
                .optional("snapshot")
                .map(|v| v.as_fixed().map(SnapshotId))
                .transpose()?,
            space: match (r.decimal("needed_bytes"), r.decimal("limit_bytes")) {
                (Ok(needed), Ok(limit)) => Some((needed, limit)),
                _ => None,
            },
            note: match r.optional("note") {
                Some(note) => match note.as_array()? {
                    [Value::Bytes(body), signature] => {
                        Some(Box::new((body.clone(), signature.as_fixed()?)))
                    }
                    _ => return Err(Error::Shape("a note has two parts")),
                },
                None => None,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_survive_the_wire() {
        let cursor = Cursor([1; 16]);
        let snapshot = SnapshotId([2; 16]);
        let create = Create {
            admin_pub: [3; 32],
            member_pub: [4; 32],
            cursor,
            snapshot,
            manifest: vec![5; 300],
            roster: vec![1],
            authorization: Some([6; 16]),
        };
        assert_eq!(Create::decode(&create.encode().unwrap()), Ok(create));
        let append = Append {
            after: cursor,
            op_id: OpId([7; 16]),
            batch: vec![8; 10],
        };
        let bytes = append.encode().unwrap();
        assert_eq!(Append::decode(&bytes), Ok(append));
        assert!(Upload::decode(&bytes).is_err());
        let page = Page {
            entries: vec![SealedEntry {
                cursor,
                op_id: OpId([7; 16]),
                batch: vec![1, 2],
            }],
            through: cursor,
            head: cursor,
            snapshot,
            read_only: true,
            moving: false,
            roster_rev: 4,
            receipt: Some(OpId([9; 16])),
            tail_count: 3,
            tail_bytes: u64::MAX,
            snapshot_bytes: 0,
        };
        assert_eq!(Page::decode(&page.encode().unwrap()), Ok(page));
        let full = Failure {
            code: Code::FullRequired,
            snapshot: Some(snapshot),
            ..Code::FullRequired.into()
        };
        assert_eq!(Failure::decode(&full.encode()), Ok(full));
        let quota = Failure {
            space: Some((2, 1)),
            ..Code::VaultQuota.into()
        };
        assert_eq!(Failure::decode(&quota.encode()), Ok(quota));
        let closed = Failure {
            note: Some(Box::new((vec![1, 2, 3], [4; 64]))),
            ..Code::Closed.into()
        };
        assert_eq!(Failure::decode(&closed.encode()), Ok(closed));
    }

    #[test]
    fn requests_are_strict_and_responses_lenient() {
        let extra = |bytes: Vec<u8>| {
            let Value::Map(mut map) = cbor::decode(&bytes).unwrap() else {
                panic!()
            };
            map.insert("later".to_owned(), Value::Null);
            cbor::encode(&Value::Map(map)).unwrap()
        };
        let upload = Upload {
            snapshot: SnapshotId([1; 16]),
            previous: SnapshotId([2; 16]),
            through: Cursor([3; 16]),
            bytes: 10,
        };
        assert!(Upload::decode(&extra(upload.encode().unwrap())).is_err());
        assert!(Failure::decode(&extra(Failure::from(Code::Busy).encode())).is_ok());
    }

    #[test]
    fn a_password_works_at_one_service() {
        let key = password_key("https://sync.example.org", " correct horse\n");
        let expected = 0x7321_40f9_7609_0eed_b052_4fda_1ed2_50d1_u128;
        assert_eq!(key, Some(expected.to_be_bytes()));
        assert_ne!(
            key,
            password_key("https://other.example.org", "correct horse")
        );
        for bad in ["", "seven77", "corr\u{e9}ct horse", "two\nlines"] {
            assert_eq!(password_key("https://sync.example.org", bad), None);
        }
    }

    #[test]
    fn text_form_is_unique() {
        assert_eq!(from_text::<16>(&to_text(&[255; 16])), Some([255; 16]));
        for bad in [
            "",
            "AAAA",
            "/////////////////////w",
            "_____________________x",
            "_____________________w==",
        ] {
            assert_eq!(from_text::<16>(bad), None, "{bad}");
        }
    }
}
