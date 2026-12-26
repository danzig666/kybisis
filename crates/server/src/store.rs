//! One cell: a SQLite database with the vaults of one storage area (plan, section 12).
//!
//! Everything here is a plain function over a connection. The caller provides time, randomness and
//! the transaction, so the simulator can drive the same code the service runs.

use std::fmt;
use std::path::Path;

use kybisis_core::ids::{OpId, SnapshotId, VaultId};
use kybisis_core::pages::{PageKind, page_digest};
use kybisis_core::quota::{
    QuotaError, ServerPolicy, VaultPolicy, admit_compaction, admit_growth, allowance_from_mib,
};
use kybisis_core::sync::Cursor;
use kybisis_core::wire::{
    Append, Code, Commit, Create, Failure, Page, SealedEntry, Snapshot, Upload, Usage,
};
use rusqlite::types::FromSql;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, Row, params};
use sha2::{Digest, Sha256};

/// Database layout this build reads and writes.
const SCHEMA: i64 = 1;
/// Older versions can corrupt a WAL database that is reset while it is being checkpointed.
const OLDEST_SQLITE: i32 = 3_051_003;

pub const PIN_MS: u64 = 10 * 60 * 1000;
const UPLOAD_MS: u64 = 60 * 60 * 1000;
/// After this a repeated append is stored again. That costs space and changes nothing, because
/// merging the same edit twice gives the same result.
const RECEIPT_MS: u64 = 30 * 24 * 60 * 60 * 1000;
/// Superseded snapshots kept for readers that pinned them.
const MAX_RETAINED: i64 = 4;
const MAX_UPLOADS: i64 = 4;
/// Pages deleted in one transaction.
const DELETE_AT_ONCE: i64 = 32;

#[derive(Debug)]
pub enum StoreError {
    /// A definite answer for the client.
    Refused(Failure),
    Sqlite(rusqlite::Error),
    /// The database is not what this build expects.
    Unusable(String),
}

impl StoreError {
    pub fn code(&self) -> Code {
        match self {
            StoreError::Refused(failure) => failure.code,
            _ => Code::Internal,
        }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Refused(failure) => write!(f, "refused: {}", failure.code.name()),
            StoreError::Sqlite(error) => write!(f, "database: {error}"),
            StoreError::Unusable(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> StoreError {
        match error.sqlite_error_code() {
            Some(ErrorCode::DiskFull) => Code::HostDiskFull.into(),
            Some(ErrorCode::DatabaseBusy) => Code::Busy.into(),
            _ => StoreError::Sqlite(error),
        }
    }
}

impl From<Code> for StoreError {
    fn from(code: Code) -> StoreError {
        StoreError::Refused(code.into())
    }
}

impl From<QuotaError> for StoreError {
    fn from(error: QuotaError) -> StoreError {
        let space = match error {
            QuotaError::Exceeded { needed, limit } => Some((needed, limit)),
            QuotaError::Overflow | QuotaError::Invalid => None,
        };
        StoreError::Refused(Failure {
            space,
            ..Code::VaultQuota.into()
        })
    }
}

type Result<T> = std::result::Result<T, StoreError>;

/// Bounds of single requests and of what all vaults share. None of them caps the size of a vault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Largest sealed batch or manifest.
    pub fragment: u64,
    pub snapshot_page: u64,
    /// Entries and bytes in one answer. There is always room for one entry.
    pub read_entries: u64,
    pub read_bytes: u64,
    pub tail_entries: u64,
    /// Reserved by all unfinished uploads together.
    pub staging_pool: u64,
}

pub fn cursor(seq: u64, tag: [u8; 8]) -> Cursor {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&seq.to_be_bytes());
    bytes[8..].copy_from_slice(&tag);
    Cursor(bytes)
}

fn parts(cursor: Cursor) -> (u64, [u8; 8]) {
    let (seq, tag) = cursor.0.split_at(8);
    (
        u64::from_be_bytes(seq.try_into().expect("eight bytes")),
        tag.try_into().expect("eight bytes"),
    )
}

/// The cell a vault belongs to is part of its identifier.
pub fn cell_of(vault: VaultId) -> u32 {
    u32::from_be_bytes(vault.0[..4].try_into().expect("four bytes"))
}

// Opening ------------------------------------------------------------------------------------

/// What a new database starts with.
#[derive(Clone, Copy, Debug)]
pub struct Identity {
    pub cell: u32,
    pub service: [u8; 16],
    pub restore_id: u64,
}

fn check_sqlite() -> Result<()> {
    if rusqlite::version_number() < OLDEST_SQLITE {
        return Err(StoreError::Unusable(format!(
            "SQLite {} is too old",
            rusqlite::version()
        )));
    }
    Ok(())
}

/// Opens the one connection that writes. A new database gets `new`; an existing one keeps what it
/// has.
pub fn open_writer(path: &Path, new: Identity) -> Result<Connection> {
    check_sqlite()?;
    let mut db = Connection::open(path)?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    db.set_prepared_statement_cache_capacity(64);
    db.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         PRAGMA foreign_keys = ON;
         PRAGMA journal_size_limit = 67108864;",
    )?;
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    match version {
        0 => {
            let tx = db.transaction()?;
            tx.execute_batch(include_str!("schema.sql"))?;
            let mut set = tx.prepare("INSERT INTO meta VALUES (?, ?)")?;
            set.execute(params!["cell", new.cell])?;
            set.execute(params!["service", new.service])?;
            set.execute(params!["restore_id", new.restore_id.to_be_bytes()])?;
            set.execute(params!["default_bytes", kybisis_core::quota::MIB])?;
            set.execute(params!["policy_rev", 0])?;
            drop(set);
            tx.pragma_update(None, "user_version", SCHEMA)?;
            tx.commit()?;
        }
        SCHEMA => {}
        newer => {
            return Err(StoreError::Unusable(format!(
                "the database has layout {newer} and this version of kybisis knows only {SCHEMA}"
            )));
        }
    }
    Ok(db)
}

pub fn open_reader(path: &Path) -> Result<Connection> {
    check_sqlite()?;
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    db.set_prepared_statement_cache_capacity(64);
    Ok(db)
}

pub fn identity(db: &Connection) -> Result<Identity> {
    Ok(Identity {
        cell: meta(db, "cell")?,
        service: meta(db, "service")?,
        restore_id: u64::from_be_bytes(meta(db, "restore_id")?),
    })
}

fn meta<T: FromSql>(db: &Connection, key: &str) -> Result<T> {
    Ok(db
        .prepare_cached("SELECT value FROM meta WHERE key = ?")?
        .query_row([key], |r| r.get(0))?)
}

// Vaults -------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Keys {
    pub member: [u8; 32],
    pub admin: [u8; 32],
}

pub fn keys(db: &Connection, vault: VaultId) -> Result<Keys> {
    db.prepare_cached("SELECT member_pub, admin_pub FROM vaults WHERE id = ?")?
        .query_row([vault.0], |r| {
            Ok(Keys {
                member: r.get(0)?,
                admin: r.get(1)?,
            })
        })
        .optional()?
        .ok_or_else(|| Code::UnknownVault.into())
}

#[derive(Clone, Copy, Debug)]
struct Vault {
    vid: i64,
    held: bool,
    head: Cursor,
    policy: VaultPolicy,
    snapshot_bytes: u64,
    tail_bytes: u64,
    tail_count: u64,
}

impl Vault {
    fn used(&self) -> u64 {
        self.snapshot_bytes + self.tail_bytes
    }

    fn check_writable(&self) -> Result<()> {
        if self.held {
            return Err(Code::ReadOnly.into());
        }
        Ok(())
    }
}

fn vault(db: &Connection, id: VaultId) -> Result<Vault> {
    db.prepare_cached(
        "SELECT vid, held, seq, tag, quota_bytes, policy_rev, snapshot_bytes, tail_bytes, tail_count
         FROM vaults WHERE id = ?",
    )?
    .query_row([id.0], |r| {
        Ok(Vault {
            vid: r.get(0)?,
            held: r.get(1)?,
            head: cursor(r.get(2)?, r.get(3)?),
            policy: VaultPolicy::from_stored(
                r.get(4)?,
                r.get(5)?,
            ),
            snapshot_bytes: r.get(6)?,
            tail_bytes: r.get(7)?,
            tail_count: r.get(8)?,
        })
    })
    .optional()?
    .ok_or_else(|| Code::UnknownVault.into())
}

#[derive(Clone, Copy, Debug)]
struct Image {
    iid: i64,
    id: SnapshotId,
    through: Cursor,
}

fn active(db: &Connection, vid: i64) -> Result<Image> {
    Ok(db
        .prepare_cached(
            "SELECT iid, image_id, through_seq, through_tag FROM images
             WHERE vid = ? AND phase = 'active'",
        )?
        .query_row([vid], |r| {
            Ok(Image {
                iid: r.get(0)?,
                id: SnapshotId(r.get(1)?),
                through: cursor(r.get(2)?, r.get(3)?),
            })
        })?)
}

/// Whether the position is one this vault's current history went through and still has.
fn recognizes(db: &Connection, vid: i64, at: Cursor) -> Result<bool> {
    let (seq, tag) = parts(at);
    if i64::try_from(seq).is_err() {
        return Ok(false);
    }
    // The entries after a retained snapshot are kept, so its position stays valid.
    Ok(db
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM log WHERE vid = ?1 AND seq = ?2 AND tag = ?3)
                 OR EXISTS (SELECT 1 FROM images WHERE vid = ?1 AND through_seq = ?2
                            AND through_tag = ?3 AND phase IN ('active','retained'))",
        )?
        .query_row(params![vid, seq, tag], |r| r.get(0))?)
}

fn check_size(bytes: &[u8], max: u64) -> Result<()> {
    if bytes.is_empty() {
        return Err(Code::BadRequest.into());
    }
    if bytes.len() as u64 > max {
        return Err(Code::TooLarge.into());
    }
    Ok(())
}

// Creating -----------------------------------------------------------------------------------

/// Allows one vault to be created with this secret until `expires_at`.
pub fn authorize(db: &Connection, token: [u8; 16], expires_at: u64) -> Result<()> {
    db.execute(
        "INSERT INTO authorizations VALUES (?, ?)",
        params![token_digest(token), expires_at],
    )?;
    Ok(())
}

fn token_digest(token: [u8; 16]) -> [u8; 32] {
    Sha256::digest(token).into()
}

/// Repeating the same creation succeeds without another permission, so a lost answer is harmless.
pub fn create(
    db: &Connection,
    limits: &Limits,
    id: VaultId,
    request: &Create,
    now: u64,
) -> Result<()> {
    let digest: [u8; 32] = Sha256::new()
        .chain_update(request.admin_pub)
        .chain_update(request.member_pub)
        .chain_update(request.cursor.0)
        .chain_update(request.snapshot.0)
        .chain_update(&request.manifest)
        .finalize()
        .into();
    let existing: Option<[u8; 32]> = db
        .prepare_cached("SELECT create_digest FROM vaults WHERE id = ?")?
        .query_row([id.0], |r| r.get(0))
        .optional()?;
    if let Some(existing) = existing {
        return if existing == digest {
            Ok(())
        } else {
            Err(Code::Conflict.into())
        };
    }
    check_size(&request.manifest, limits.fragment)?;
    let (seq, tag) = parts(request.cursor);
    if seq != 0 || cell_of(id) != meta::<u32>(db, "cell")? {
        return Err(Code::BadRequest.into());
    }
    let token = request.authorization.ok_or(Code::NotAllowed)?;
    let used = db.execute(
        "DELETE FROM authorizations WHERE token_digest = ? AND expires_at > ?",
        params![token_digest(token), now],
    )?;
    if used == 0 {
        return Err(Code::NotAllowed.into());
    }
    let bytes = request.manifest.len() as u64;
    let limit = VaultPolicy::default().limit(&server_policy(db)?);
    admit_growth(0, bytes, limit)?;
    db.execute(
        "INSERT INTO vaults (id, state, member_pub, admin_pub, create_digest, seq, tag, snapshot_bytes)
         VALUES (?, 'active', ?, ?, ?, 0, ?, ?)",
        params![id.0, request.member_pub, request.admin_pub, digest, tag, bytes],
    )?;
    let vid = db.last_insert_rowid();
    db.execute(
        "INSERT INTO images (vid, image_id, phase, through_seq, through_tag, manifest, stored_bytes)
         VALUES (?, ?, 'active', 0, ?, ?, ?)",
        params![vid, request.snapshot.0, tag, request.manifest, bytes],
    )
    .map_err(taken_is_conflict)?;
    Ok(())
}

fn taken_is_conflict(error: rusqlite::Error) -> StoreError {
    match error.sqlite_error_code() {
        Some(ErrorCode::ConstraintViolation) => Code::Conflict.into(),
        _ => error.into(),
    }
}

// Ordinary sync ------------------------------------------------------------------------------

fn full_required(db: &Connection, vid: i64) -> Result<StoreError> {
    Ok(StoreError::Refused(Failure {
        snapshot: Some(active(db, vid)?.id),
        ..Code::FullRequired.into()
    }))
}

/// The entries after a position the vault recognizes.
fn after(
    db: &Connection,
    limits: &Limits,
    vault: &Vault,
    at: Cursor,
    receipt: Option<OpId>,
) -> Result<Page> {
    let mut entries: Vec<SealedEntry> = Vec::new();
    let mut statement = db.prepare_cached(
        "SELECT seq, tag, op_id, length(body), body FROM log
         WHERE vid = ? AND seq > ? ORDER BY seq LIMIT ?",
    )?;
    let mut rows = statement.query(params![vault.vid, parts(at).0, limits.read_entries])?;
    let mut bytes = 0;
    while let Some(row) = rows.next()? {
        bytes += row.get::<_, u64>(3)?;
        if bytes > limits.read_bytes && !entries.is_empty() {
            break;
        }
        entries.push(SealedEntry {
            cursor: cursor(row.get(0)?, row.get(1)?),
            op_id: OpId(row.get(2)?),
            batch: row.get(4)?,
        });
    }
    Ok(Page {
        through: entries.last().map_or(at, |e| e.cursor),
        entries,
        head: vault.head,
        snapshot: active(db, vault.vid)?.id,
        read_only: vault.held,
        receipt,
        tail_count: vault.tail_count,
        tail_bytes: vault.tail_bytes,
        snapshot_bytes: vault.snapshot_bytes,
    })
}

/// Call this inside a transaction, so that the parts of the answer belong together.
pub fn read(db: &Connection, limits: &Limits, id: VaultId, at: Option<Cursor>) -> Result<Page> {
    let vault = vault(db, id)?;
    match at {
        Some(at) if recognizes(db, vault.vid, at)? => after(db, limits, &vault, at, None),
        _ => Err(full_required(db, vault.vid)?),
    }
}

pub fn append(
    db: &Connection,
    limits: &Limits,
    id: VaultId,
    request: &Append,
    tag: [u8; 8],
    now: u64,
) -> Result<Page> {
    let vault_before = vault(db, id)?;
    let vid = vault_before.vid;
    let digest: [u8; 32] = Sha256::digest(&request.batch).into();
    let stored: Option<[u8; 32]> = db
        .prepare_cached("SELECT body_digest FROM receipts WHERE vid = ? AND op_id = ?")?
        .query_row(params![vid, request.op_id.0], |r| r.get(0))
        .optional()?;
    if let Some(stored) = stored {
        if stored != digest {
            return Err(Code::OperationReused.into());
        }
        // The position may have moved on since the first attempt. Only the content counts.
        if !recognizes(db, vid, request.after)? {
            return Err(full_required(db, vid)?);
        }
        return after(
            db,
            limits,
            &vault_before,
            request.after,
            Some(request.op_id),
        );
    }
    check_size(&request.batch, limits.fragment)?;
    vault_before.check_writable()?;
    if !recognizes(db, vid, request.after)? {
        return Err(full_required(db, vid)?);
    }
    if vault_before.tail_count >= limits.tail_entries {
        return Err(Code::CompactionRequired.into());
    }
    let bytes = request.batch.len() as u64;
    let limit = vault_before.policy.limit(&server_policy(db)?);
    admit_growth(vault_before.used(), bytes, limit)?;

    let seq = parts(vault_before.head).0 + 1;
    db.prepare_cached("INSERT INTO log (vid, seq, tag, op_id, body) VALUES (?, ?, ?, ?, ?)")?
        .execute(params![vid, seq, tag, request.op_id.0, request.batch])?;
    db.prepare_cached("INSERT INTO receipts VALUES (?, ?, ?, ?)")?
        .execute(params![vid, request.op_id.0, digest, now + RECEIPT_MS])?;
    db.prepare_cached(
        "UPDATE vaults SET seq = ?, tag = ?, tail_bytes = tail_bytes + ?, tail_count = tail_count + 1
         WHERE vid = ?",
    )?
    .execute(params![seq, tag, bytes, vid])?;
    after(
        db,
        limits,
        &vault(db, id)?,
        request.after,
        Some(request.op_id),
    )
}

/// An administrator confirms that a restored vault is the latest generation.
pub fn confirm(db: &Connection, id: VaultId) -> Result<()> {
    let vault = vault(db, id)?;
    db.execute("UPDATE vaults SET held = 0 WHERE vid = ?", [vault.vid])?;
    Ok(())
}

// Snapshots ----------------------------------------------------------------------------------

const READABLE: &str = "phase IN ('active','retained')";

pub fn snapshot(db: &Connection, id: VaultId, snapshot: SnapshotId) -> Result<Snapshot> {
    let vid = vault(db, id)?.vid;
    db.prepare_cached(&format!(
        "SELECT through_seq, through_tag, data_pages, index_pages, stored_bytes, manifest
         FROM images WHERE vid = ? AND image_id = ? AND {READABLE}"
    ))?
    .query_row(params![vid, snapshot.0], |r| {
        Ok(Snapshot {
            through: cursor(r.get(0)?, r.get(1)?),
            data_pages: r.get(2)?,
            index_pages: r.get(3)?,
            bytes: r.get(4)?,
            manifest: r.get(5)?,
            pinned_until: None,
        })
    })
    .optional()?
    .ok_or_else(|| Code::SnapshotGone.into())
}

/// Keeps the snapshot and the log after it for a reader.
pub fn pin(db: &Connection, id: VaultId, snap: SnapshotId, now: u64) -> Result<Snapshot> {
    let found = snapshot(db, id, snap)?;
    let until = now + PIN_MS;
    db.prepare_cached("UPDATE images SET expires_at = max(expires_at, ?) WHERE image_id = ?")?
        .execute(params![until, snap.0])?;
    Ok(Snapshot {
        pinned_until: Some(until),
        ..found
    })
}

pub fn page(
    db: &Connection,
    id: VaultId,
    snapshot: SnapshotId,
    kind: PageKind,
    number: u32,
) -> Result<Vec<u8>> {
    let vid = vault(db, id)?.vid;
    db.prepare_cached(&format!(
        "SELECT body FROM pages WHERE kind = ? AND page_no = ? AND iid =
             (SELECT iid FROM images WHERE vid = ? AND image_id = ? AND {READABLE})"
    ))?
    .query_row(params![kind.code(), number, vid, snapshot.0], |r| r.get(0))
    .optional()?
    .ok_or_else(|| Code::SnapshotGone.into())
}

// Uploading ----------------------------------------------------------------------------------

/// The log a snapshot through `through` leaves: bytes and entries.
fn tail_after(db: &Connection, vid: i64, through: Cursor) -> Result<(u64, u64)> {
    Ok(db
        .prepare_cached(
            "SELECT coalesce(sum(length(body)), 0), count(*) FROM log WHERE vid = ? AND seq > ?",
        )?
        .query_row(params![vid, parts(through).0], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?)
}

/// Whether a snapshot that replaces `previous` and covers `through` may be published now.
fn check_basis(
    db: &Connection,
    vault: &Vault,
    previous: SnapshotId,
    through: Cursor,
) -> Result<Image> {
    vault.check_writable()?;
    let active = active(db, vault.vid)?;
    if active.id != previous
        || parts(through).0 < parts(active.through).0
        || !recognizes(db, vault.vid, through)?
    {
        return Err(Code::Conflict.into());
    }
    Ok(active)
}

/// Starts an upload, or continues the same one.
pub fn begin_upload(
    db: &Connection,
    limits: &Limits,
    id: VaultId,
    request: &Upload,
    now: u64,
) -> Result<()> {
    let vault = vault(db, id)?;
    check_basis(db, &vault, request.previous, request.through)?;
    let (tail, _) = tail_after(db, vault.vid, request.through)?;
    let total = request
        .bytes
        .checked_add(tail)
        .ok_or(QuotaError::Overflow)?;
    admit_compaction(vault.used(), total, vault.policy.limit(&server_policy(db)?))?;
    let (seq, tag) = parts(request.through);
    let renewed = db.execute(
        "UPDATE images SET expires_at = ? WHERE vid = ? AND image_id = ? AND phase = 'staging'
             AND previous_id = ? AND through_seq = ? AND through_tag = ? AND reserved_bytes = ?",
        params![
            now + UPLOAD_MS,
            vault.vid,
            request.snapshot.0,
            request.previous.0,
            seq,
            tag,
            request.bytes
        ],
    )?;
    if renewed > 0 {
        return Ok(());
    }
    let (reserved, own): (u64, i64) = db.query_row(
        "SELECT coalesce(sum(reserved_bytes), 0), count(*) FILTER (WHERE vid = ?)
         FROM images WHERE phase = 'staging'",
        [vault.vid],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let fits = reserved
        .checked_add(request.bytes)
        .is_some_and(|sum| sum <= limits.staging_pool);
    if own >= MAX_UPLOADS || !fits {
        return Err(Code::StagingCapacity.into());
    }
    db.execute(
        "INSERT INTO images (vid, image_id, phase, previous_id, through_seq, through_tag,
                             reserved_bytes, expires_at)
         VALUES (?, ?, 'staging', ?, ?, ?, ?, ?)",
        params![
            vault.vid,
            request.snapshot.0,
            request.previous.0,
            seq,
            tag,
            request.bytes,
            now + UPLOAD_MS
        ],
    )
    .map_err(taken_is_conflict)?;
    Ok(())
}

#[derive(Debug)]
struct Staged {
    iid: i64,
    previous: SnapshotId,
    through: Cursor,
    stored: u64,
    reserved: u64,
}

fn staged(db: &Connection, vid: i64, snapshot: SnapshotId) -> Result<Staged> {
    db.prepare_cached(
        "SELECT iid, previous_id, through_seq, through_tag, stored_bytes, reserved_bytes
         FROM images WHERE vid = ? AND image_id = ? AND phase = 'staging'",
    )?
    .query_row(params![vid, snapshot.0], |r| {
        Ok(Staged {
            iid: r.get(0)?,
            previous: SnapshotId(r.get(1)?),
            through: cursor(r.get(2)?, r.get(3)?),
            stored: r.get(4)?,
            reserved: r.get(5)?,
        })
    })
    .optional()?
    .ok_or_else(|| Code::NotFound.into())
}

/// Stores one page. The same page may be sent again.
pub fn put_page(
    db: &Connection,
    limits: &Limits,
    id: VaultId,
    snapshot: SnapshotId,
    (kind, number): (PageKind, u32),
    body: &[u8],
) -> Result<()> {
    check_size(body, limits.snapshot_page)?;
    let staged = staged(db, vault(db, id)?.vid, snapshot)?;
    let kind = kind.code();
    let digest = page_digest(body);
    let old: Option<([u8; 32], u64)> = db
        .prepare_cached(
            "SELECT digest, length(body) FROM pages WHERE iid = ? AND kind = ? AND page_no = ?",
        )?
        .query_row(params![staged.iid, kind, number], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    if old.as_ref().is_some_and(|(d, _)| *d == digest) {
        return Ok(());
    }
    let stored = staged.stored - old.map_or(0, |(_, n)| n) + body.len() as u64;
    if stored > staged.reserved {
        return Err(Code::TooLarge.into());
    }
    db.prepare_cached(
        "INSERT OR REPLACE INTO pages (iid, kind, page_no, digest, body) VALUES (?, ?, ?, ?, ?)",
    )?
    .execute(params![staged.iid, kind, number, digest, body])?;
    db.prepare_cached("UPDATE images SET stored_bytes = ? WHERE iid = ?")?
        .execute(params![stored, staged.iid])?;
    Ok(())
}

/// Digest over the pages of one image, which must be numbered without gaps.
fn stored_root(db: &Connection, iid: i64, counts: [u32; 2]) -> Result<Option<[u8; 32]>> {
    let mut digests = [Vec::new(), Vec::new()];
    let mut statement = db.prepare_cached(
        "SELECT kind, page_no, digest FROM pages WHERE iid = ? ORDER BY kind, page_no",
    )?;
    let mut rows = statement.query([iid])?;
    while let Some(row) = rows.next()? {
        let list = &mut digests[usize::from(row.get::<_, u8>(0)?)];
        if row.get::<_, u64>(1)? != list.len() as u64 {
            return Ok(None);
        }
        list.push(row.get::<_, [u8; 32]>(2)?);
    }
    let [data, index] = &digests;
    let complete = data.len() == counts[0] as usize && index.len() == counts[1] as usize;
    Ok(complete.then(|| kybisis_core::pages::pages_root(data, index)))
}

/// Makes an uploaded snapshot the active one, in one step.
pub fn commit_upload(
    db: &Connection,
    limits: &Limits,
    id: VaultId,
    snapshot: SnapshotId,
    request: &Commit,
    now: u64,
) -> Result<()> {
    let vault = vault(db, id)?;
    let staged = staged(db, vault.vid, snapshot)?;
    let old = check_basis(db, &vault, staged.previous, staged.through)?;
    check_size(&request.manifest, limits.fragment)?;
    let counts = [request.data_pages, request.index_pages];
    if stored_root(db, staged.iid, counts)? != Some(request.pages_root) {
        return Err(Code::BadRequest.into());
    }
    let bytes = staged.stored + request.manifest.len() as u64;
    if bytes > staged.reserved {
        return Err(Code::TooLarge.into());
    }
    let (tail_bytes, tail_count) = tail_after(db, vault.vid, staged.through)?;
    let limit = vault.policy.limit(&server_policy(db)?);
    admit_compaction(vault.used(), bytes + tail_bytes, limit)?;

    // The old one first: only one image may be active.
    db.execute(
        "UPDATE images SET phase = 'retained' WHERE iid = ?",
        [old.iid],
    )?;
    db.execute(
        "UPDATE images SET phase = 'active', manifest = ?, data_pages = ?, index_pages = ?,
                stored_bytes = ?, reserved_bytes = 0, expires_at = 0 WHERE iid = ?",
        params![
            request.manifest,
            request.data_pages,
            request.index_pages,
            bytes,
            staged.iid
        ],
    )?;
    db.execute(
        "UPDATE vaults SET snapshot_bytes = ?, tail_bytes = ?, tail_count = ? WHERE vid = ?",
        params![bytes, tail_bytes, tail_count, vault.vid],
    )?;
    reclaim(db, vault.vid, now)
}

pub fn discard_upload(db: &Connection, id: VaultId, snapshot: SnapshotId) -> Result<()> {
    let staged = staged(db, vault(db, id)?.vid, snapshot)?;
    db.execute(DROP_IMAGE, [staged.iid])?;
    Ok(())
}

// Making room --------------------------------------------------------------------------------

const DROP_IMAGE: &str = "UPDATE images SET phase = 'dropped', reserved_bytes = 0 WHERE iid = ?";

/// Lets go of superseded snapshots whose readers are done, and of the log nobody can need.
fn reclaim(db: &Connection, vid: i64, now: u64) -> Result<()> {
    db.prepare_cached(
        "UPDATE images SET phase = 'dropped' WHERE vid = ?1 AND phase = 'retained'
         AND (expires_at <= ?2 OR iid NOT IN (SELECT iid FROM images
              WHERE vid = ?1 AND phase = 'retained' ORDER BY through_seq DESC, iid DESC LIMIT ?3))",
    )?
    .execute(params![vid, now, MAX_RETAINED])?;
    db.prepare_cached(&format!(
        "DELETE FROM log WHERE vid = ?1 AND seq <=
             (SELECT min(through_seq) FROM images WHERE vid = ?1 AND {READABLE})"
    ))?
    .execute([vid])?;
    Ok(())
}

/// Housekeeping in small steps. Returns whether there is more to do right away.
pub fn sweep(db: &Connection, now: u64) -> Result<bool> {
    db.execute(
        "UPDATE images SET phase = 'dropped', reserved_bytes = 0
         WHERE phase = 'staging' AND expires_at <= ?",
        [now],
    )?;
    let vaults: Vec<i64> = db
        .prepare_cached(
            "SELECT DISTINCT vid FROM images WHERE phase = 'retained' AND expires_at <= ? LIMIT 100",
        )?
        .query_map([now], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for vid in &vaults {
        reclaim(db, *vid, now)?;
    }
    let mut more = vaults.len() == 100;
    more |= 1000
        == db.execute(
            "DELETE FROM receipts WHERE (vid, op_id) IN
                 (SELECT vid, op_id FROM receipts WHERE expires_at <= ? LIMIT 1000)",
            [now],
        )?;
    db.execute("DELETE FROM authorizations WHERE expires_at <= ?", [now])?;
    let dropped: Option<i64> = db
        .query_row(
            "SELECT iid FROM images WHERE phase = 'dropped' LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(iid) = dropped {
        more = true;
        let deleted = db.execute(
            "DELETE FROM pages WHERE pid IN (SELECT pid FROM pages WHERE iid = ? LIMIT ?)",
            params![iid, DELETE_AT_ONCE],
        )?;
        if (deleted as i64) < DELETE_AT_ONCE {
            db.execute("DELETE FROM images WHERE iid = ?", [iid])?;
        }
    }
    Ok(more)
}

/// Bytes inside the database file that new data can use before the file grows.
pub fn reusable_bytes(db: &Connection) -> Result<u64> {
    let pages: u64 = db.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
    let size: u64 = db.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    Ok(pages * size)
}

// Allowances ---------------------------------------------------------------------------------

pub fn server_policy(db: &Connection) -> Result<ServerPolicy> {
    Ok(ServerPolicy::from_stored(
        meta(db, "default_bytes")?,
        meta(db, "policy_rev")?,
    ))
}

/// Applies the configured default. Returns whether it changed.
pub fn set_default(db: &Connection, mib: i64) -> Result<bool> {
    let mut policy = server_policy(db)?;
    if policy.default_bytes() == allowance_from_mib(mib)? {
        return Ok(false);
    }
    policy.set_default(mib)?;
    let mut set = db.prepare_cached("UPDATE meta SET value = ? WHERE key = ?")?;
    set.execute(params![policy.default_bytes(), "default_bytes"])?;
    set.execute(params![policy.revision(), "policy_rev"])?;
    Ok(true)
}

/// Sets a vault's own allowance, or with `None` returns it to the default.
pub fn set_quota(db: &Connection, id: VaultId, mib: Option<i64>) -> Result<Usage> {
    let mut vault = vault(db, id)?;
    match mib {
        Some(mib) => vault.policy.set(mib)?,
        None => vault.policy.clear(),
    }
    db.execute(
        "UPDATE vaults SET quota_bytes = ?, policy_rev = ? WHERE vid = ?",
        params![
            vault.policy.override_bytes(),
            vault.policy.revision(),
            vault.vid
        ],
    )?;
    usage(db, id)
}

pub fn usage(db: &Connection, id: VaultId) -> Result<Usage> {
    let vault = vault(db, id)?;
    let usage = vault.policy.usage(&server_policy(db)?, vault.used());
    Ok(Usage {
        limit_bytes: usage.limit_bytes,
        used_bytes: usage.used_bytes,
        remaining_bytes: usage.remaining_bytes,
        over_quota: usage.over_quota,
        inherited: usage.inherited,
        policy_revision: usage.policy_revision,
    })
}

pub fn vaults(db: &Connection) -> Result<Vec<VaultId>> {
    Ok(db
        .prepare("SELECT id FROM vaults ORDER BY vid")?
        .query_map([], |r| r.get(0).map(VaultId))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Numbers for the operator.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub vaults: u64,
    /// Waiting for an administrator's confirmation after a restore.
    pub held: u64,
    /// Following the server default.
    pub inheriting: u64,
    /// Inheriting vaults that already hold more than the default.
    pub inheriting_over: u64,
    pub charged_bytes: u64,
    pub staging_bytes: u64,
}

/// `default_bytes` is the allowance to count [`Totals::inheriting_over`] against.
pub fn totals(db: &Connection, default_bytes: u64) -> Result<Totals> {
    let get = |r: &Row<'_>, n| r.get::<_, u64>(n);
    let mut totals = db.query_row(
        "SELECT count(*), coalesce(sum(held), 0), count(*) FILTER (WHERE quota_bytes IS NULL),
                count(*) FILTER (WHERE quota_bytes IS NULL AND snapshot_bytes + tail_bytes > ?),
                coalesce(sum(snapshot_bytes + tail_bytes), 0) FROM vaults",
        [default_bytes],
        |r| {
            Ok(Totals {
                vaults: get(r, 0)?,
                held: get(r, 1)?,
                inheriting: get(r, 2)?,
                inheriting_over: get(r, 3)?,
                charged_bytes: get(r, 4)?,
                staging_bytes: 0,
            })
        },
    )?;
    totals.staging_bytes = db.query_row(
        "SELECT coalesce(sum(reserved_bytes), 0) FROM images WHERE phase = 'staging'",
        [],
        |r| get(r, 0),
    )?;
    Ok(totals)
}

// Checking and restoring ---------------------------------------------------------------------

/// Compares the running totals and digests with what is stored. Returns a line per problem.
pub fn audit(db: &Connection) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    let check: String = db.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    if check != "ok" {
        problems.push(format!("SQLite: {check}"));
    }
    if db.prepare("PRAGMA foreign_key_check")?.exists([])? {
        problems.push("rows without an owner".to_owned());
    }
    let mut wrong = |what: &str, sql: &str| -> Result<()> {
        let mut statement = db.prepare(sql)?;
        let ids = statement.query_map([], |r| r.get::<_, [u8; 16]>(0))?;
        for id in ids {
            let id = kybisis_core::wire::to_text(&id?);
            problems.push(format!("vault {id}: {what}"));
        }
        Ok(())
    };
    wrong(
        "the counted snapshot size is wrong",
        "SELECT v.id FROM vaults v LEFT JOIN images i ON i.vid = v.vid AND i.phase = 'active'
         WHERE i.iid IS NULL OR v.snapshot_bytes <> i.stored_bytes OR i.stored_bytes <>
             length(i.manifest) + (SELECT coalesce(sum(length(body)), 0) FROM pages p WHERE p.iid = i.iid)",
    )?;
    wrong(
        "the counted log size is wrong",
        "SELECT v.id FROM vaults v JOIN images i ON i.vid = v.vid AND i.phase = 'active'
         LEFT JOIN log l ON l.vid = v.vid AND l.seq > i.through_seq GROUP BY v.vid
         HAVING v.tail_count <> count(l.n) OR v.tail_bytes <> coalesce(sum(length(l.body)), 0)
             OR v.seq <> i.through_seq + count(l.n)",
    )?;
    Ok(problems)
}

/// Turns a copy of the database into the start of a new history: a new restore ID, and no writes
/// until each vault's administrator confirms it.
pub fn mark_restored(db: &Connection, restore_id: u64) -> Result<()> {
    db.execute(
        "UPDATE meta SET value = ? WHERE key = 'restore_id'",
        [restore_id.to_be_bytes()],
    )?;
    db.execute("UPDATE vaults SET held = 1", [])?;
    db.execute("DELETE FROM authorizations", [])?;
    Ok(())
}
