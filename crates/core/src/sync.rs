//! The client side of ordinary sync: which request to make next, and what a response means.
//!
//! No I/O happens here. The host performs one [`Request`] at a time, encrypts and decrypts around
//! it, verifies signatures, and hands the [`Response`] back. A request whose response never came
//! is simply asked for again. All of [`Client`] is durable state: persist it as one unit before
//! sending a request and after handling a response.

use crate::cbor::{Error, Value};
use crate::hlc::{Hlc, TimeSource};
use crate::ids::{OpId, ReplicaId, SnapshotId, VaultId};
use crate::replica::{Change, MAX_CHANGE_BYTES, Pending, Replica, View};

/// Source of random identifiers, supplied by the host.
pub type Ids<'a> = &'a mut dyn FnMut() -> [u8; 16];

/// A position in a vault's history. Only the service can interpret it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Cursor(pub [u8; 16]);

/// How much goes into one batch or one page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    pub changes: usize,
    pub bytes: usize,
}

/// Every service accepts envelopes of 256 KiB, so this fits everywhere.
pub const BATCH: Budget = Budget {
    changes: 64,
    bytes: 192 * 1024,
};
/// Snapshot pages. A page is read as a whole, so many small records share one.
pub const PAGE: Budget = Budget {
    changes: usize::MAX,
    bytes: 240 * 1024,
};

#[derive(Clone, Debug, PartialEq)]
pub struct Batch {
    pub op_id: OpId,
    pub changes: Vec<Change>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    Read {
        vault: VaultId,
        after: Option<Cursor>,
    },
    Append {
        vault: VaultId,
        after: Cursor,
        batch: Batch,
    },
    /// Reads the manifest and pins the snapshot, or renews the pin.
    Pin {
        vault: VaultId,
        snapshot: SnapshotId,
    },
    Page {
        vault: VaultId,
        snapshot: SnapshotId,
        page: u32,
    },
    /// Replaces the active snapshot in the same generation.
    Publish {
        vault: VaultId,
        previous: SnapshotId,
        snapshot: SnapshotId,
        through: Cursor,
        pages: Vec<Vec<Change>>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub cursor: Cursor,
    pub batch: Batch,
}

/// A bounded run of changes after the cursor in the request.
#[derive(Clone, Debug, PartialEq)]
pub struct Changes {
    pub entries: Vec<Entry>,
    /// Position after the last entry returned, not the newest one that exists.
    pub through: Cursor,
    pub head: Cursor,
    pub snapshot: SnapshotId,
    /// The vault accepts no writes at the moment.
    pub read_only: bool,
}

/// What a verified closure note means for this device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Closure {
    /// Replaced, and the note carries a grant for this device.
    Successor(VaultId),
    /// Replaced, with no grant for this device.
    Revoked,
    /// Closed for good.
    Shutdown,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    Changes {
        changes: Changes,
        /// The appended operation, new or repeated.
        receipt: Option<OpId>,
    },
    /// The cursor is missing, compacted or not from this history. Nothing was appended.
    FullRequired {
        snapshot: SnapshotId,
    },
    Manifest {
        through: Cursor,
        pages: u32,
    },
    Page {
        changes: Vec<Change>,
    },
    Published,
    /// The head, the previous snapshot or the covered position moved. Read again.
    Conflict,
    /// The tail is at its hard bound. Someone has to compact before anything can be appended.
    CompactionRequired,
    /// The snapshot, or the pin that kept it, is gone.
    SnapshotGone,
    /// Writes are paused.
    ReadOnly,
    /// The append does not fit the vault's allowance. Reading goes on.
    NoSpace,
    Closed(Closure),
    /// The service does not know this vault. Never a reason to create it again.
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Response {
    /// Changes when the service was restored from a backup. Every response has to carry it: a
    /// cursor from before the lost changes is still valid afterwards, so nothing else would tell
    /// the device that edits it saw acknowledged are missing.
    pub restore_id: u64,
    pub reply: Reply,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Connected,
    /// The service does not know the vault. The local copy stays; an administrator repairs it.
    NeedsAdmin,
    /// Removed, or the vault was closed. The local copy stays.
    Disconnected,
}

/// A full copy in progress, kept apart from the live view until complete.
#[derive(Clone, Debug, PartialEq)]
struct Download {
    snapshot: SnapshotId,
    /// Known once the manifest has been read.
    pages: Option<Vec<Option<Vec<Change>>>>,
    /// The pages merged, plus the log read since. Built when the first part of the log arrives:
    /// after a restart that is also the first moment with a verified time.
    staged: Option<View>,
    /// Position the staged view has reached.
    /// Position the pages stand for.
    through: Option<Cursor>,
    cursor: Option<Cursor>,
    /// The head when the tail read began. The copy is complete there, however busy the vault is.
    target: Option<Cursor>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Client {
    pub replica: Replica,
    vault: VaultId,
    cursor: Option<Cursor>,
    snapshot: Option<SnapshotId>,
    restore_id: Option<u64>,
    /// The batch being submitted. It is repeated byte for byte until its fate is known.
    batch: Option<Batch>,
    download: Option<Download>,
    read_only: bool,
    compaction_required: bool,
    no_space: bool,
    /// Not even a deletion fits.
    is_full: bool,
    status: Status,
}

/// A copy in progress as it has to be stored. What was read after the pages is read again.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredDownload {
    pub snapshot: SnapshotId,
    pub through: Option<Cursor>,
    pub pages: Option<Vec<Option<Vec<Change>>>>,
}

impl Client {
    pub fn new(replica: Replica, vault: VaultId) -> Client {
        Client {
            replica,
            vault,
            cursor: None,
            snapshot: None,
            restore_id: None,
            batch: None,
            download: None,
            read_only: false,
            compaction_required: false,
            no_space: false,
            is_full: false,
            status: Status::Connected,
        }
    }

    pub fn vault(&self) -> VaultId {
        self.vault
    }

    pub fn status(&self) -> Status {
        self.status
    }

    /// The position `replica.confirmed()` corresponds to, unless a full copy is needed.
    pub fn cursor(&self) -> Option<Cursor> {
        self.cursor
    }

    pub fn snapshot(&self) -> Option<SnapshotId> {
        self.snapshot
    }

    /// The allowance is used up: compact, or wait for the operator to raise it.
    pub fn is_out_of_space(&self) -> bool {
        self.no_space
    }

    /// Tries appending again, because the policy changed or someone made room.
    pub fn retry_space(&mut self) {
        self.no_space = false;
        self.is_full = false;
    }

    /// There is no space, but deletions wait that may still fit. They come first then.
    pub fn can_make_room(&self) -> bool {
        self.no_space && !self.is_full && self.replica.has_unsent_deletions()
    }

    /// Not even deletions fit, and some wait. An administrator can still make room, with a
    /// successor that is made without what they delete.
    pub fn needs_successor(&self) -> bool {
        self.no_space && self.is_full && self.replica.has_unsent_deletions()
    }

    pub fn is_downloading(&self) -> bool {
        self.download.is_some()
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// The tail reached its hard bound: compact before trying to append again.
    pub fn compaction_required(&self) -> bool {
        self.compaction_required
    }

    /// Pages of the current copy that are already stored, and how many there are.
    pub fn progress(&self) -> Option<(usize, usize)> {
        let pages = self.download.as_ref()?.pages.as_ref()?;
        Some((pages.iter().flatten().count(), pages.len()))
    }

    /// Continues as a new author after this state was restored or cloned. The service position is
    /// forgotten because the batch in progress may have been resolved since.
    pub fn restored_locally(&mut self, id: crate::ids::ReplicaId) {
        self.replica.adopt_fresh_identity(id);
        self.restart();
    }

    /// Moves to a vault this device was granted access to by a verified transition.
    pub fn follow(&mut self, successor: VaultId) {
        self.vault = successor;
        self.status = Status::Connected;
        self.restart();
    }

    /// Moves to a vault whose content through `cursor` is exactly `view`, because this device
    /// just created it.
    pub fn adopt(
        &mut self,
        vault: VaultId,
        view: View,
        cursor: Cursor,
        snapshot: SnapshotId,
        time: TimeSource,
        ids: Ids<'_>,
    ) {
        self.follow(vault);
        self.replica
            .replace_confirmed(view, time.horizon().unwrap_or(0), || OpId(ids()));
        self.cursor = Some(cursor);
        self.snapshot = Some(snapshot);
    }

    /// Forgets the position, keeping the local data.
    fn restart(&mut self) {
        self.cursor = None;
        self.snapshot = None;
        self.batch = None;
        self.download = None;
        self.read_only = false;
        self.compaction_required = false;
        self.retry_space();
    }

    /// The next request, or `None` when there is nothing this device can usefully ask.
    pub fn next_request(&mut self, time: TimeSource, ids: Ids<'_>) -> Option<Request> {
        if self.status == Status::Disconnected {
            return None;
        }
        let vault = self.vault;
        if let Some(download) = &self.download {
            let snapshot = download.snapshot;
            let Some(pages) = &download.pages else {
                return Some(Request::Pin { vault, snapshot });
            };
            return Some(match pages.iter().position(Option::is_none) {
                Some(page) => Request::Page {
                    vault,
                    snapshot,
                    page: page as u32,
                },
                None => Request::Read {
                    vault,
                    after: download.cursor,
                },
            });
        }
        if let Some(after) = self.cursor
            && !self.read_only
            && !self.compaction_required
            && (!self.no_space || self.can_make_room())
            && let Some(batch) = self.batch(time, ids)
        {
            return Some(Request::Append {
                vault,
                after,
                batch,
            });
        }
        Some(Request::Read {
            vault,
            after: self.cursor,
        })
    }

    fn batch(&mut self, time: TimeSource, ids: Ids<'_>) -> Option<Batch> {
        if self.batch.is_none() && self.replica.has_unsent() && self.replica.settle_drafts(time) {
            let changes: Vec<Change> = self
                .replica
                .take_batch(BATCH.changes, BATCH.bytes, self.no_space)
                .into_iter()
                .map(|p: Pending| p.change)
                .collect();
            self.batch = Some(Batch {
                op_id: OpId(ids()),
                changes,
            });
        }
        self.batch.clone()
    }

    /// A same-generation snapshot of what this device has confirmed, or `None` if it has no
    /// settled position. Local edits that are still in the outbox are never included.
    pub fn compaction(&self, page: Budget, ids: Ids<'_>) -> Option<Request> {
        if self.download.is_some() || self.read_only || self.status != Status::Connected {
            return None;
        }
        Some(Request::Publish {
            vault: self.vault,
            previous: self.snapshot?,
            snapshot: SnapshotId(ids()),
            through: self.cursor?,
            pages: paginate(self.replica.confirmed(), page),
        })
    }

    /// Handles the response to `request`, which must be the latest one this client issued.
    pub fn handle(
        &mut self,
        request: &Request,
        response: Response,
        time: TimeSource,
        ids: Ids<'_>,
    ) {
        let previous = self.restore_id.replace(response.restore_id);
        if previous.is_some_and(|id| id != response.restore_id) {
            // The history may differ from here on, even though the cursor is still recognized.
            self.restart();
            return;
        }
        // Only a clock that has never been usable leaves this at zero, and then every stamped
        // field waits. Reading a response gives the host a verified time first.
        let horizon = time.horizon().unwrap_or(0);
        match response.reply {
            Reply::Changes { changes, receipt } => {
                self.status = Status::Connected;
                self.read_only = changes.read_only;
                self.snapshot = Some(changes.snapshot);
                if self.download.is_some() {
                    self.stage_tail(changes, horizon, ids);
                    return;
                }
                if let Some(op_id) = receipt {
                    self.accept(op_id);
                }
                let received: Vec<Change> = changes
                    .entries
                    .into_iter()
                    .flat_map(|e| e.batch.changes)
                    .collect();
                self.replica.receive(&received, horizon);
                self.cursor = Some(changes.through);
            }
            Reply::FullRequired { snapshot } => {
                self.status = Status::Connected;
                self.start_download(snapshot);
            }
            Reply::Manifest { through, pages } => {
                if let Some(download) = &mut self.download {
                    download.through = Some(through);
                    download.cursor = Some(through);
                    download
                        .pages
                        .get_or_insert_with(|| vec![None; pages as usize]);
                }
            }
            Reply::Page { changes } => {
                if let (Some(download), Request::Page { page, .. }) = (&mut self.download, request)
                    && let Some(slot) = download
                        .pages
                        .as_mut()
                        .and_then(|p| p.get_mut(*page as usize))
                {
                    *slot = Some(changes);
                }
            }
            // Pages of one snapshot are useless for the next: identifiers and nonces differ.
            Reply::SnapshotGone => self.restart(),
            Reply::Published => {
                self.compaction_required = false;
                self.retry_space();
                if let Request::Publish { snapshot, .. } = request {
                    self.snapshot = Some(*snapshot);
                }
            }
            Reply::Conflict => self.compaction_required = false,
            Reply::CompactionRequired => self.compaction_required = true,
            Reply::ReadOnly => self.read_only = true,
            Reply::NoSpace => {
                // It was not accepted, now or earlier. What it held can go in other batches.
                self.batch = None;
                self.is_full = self.no_space;
                self.no_space = true;
            }
            Reply::Closed(Closure::Successor(id)) => self.follow(id),
            Reply::Closed(Closure::Revoked | Closure::Shutdown) => {
                self.status = Status::Disconnected;
                self.restart();
            }
            Reply::Unknown => self.status = Status::NeedsAdmin,
        }
    }

    fn accept(&mut self, op_id: OpId) {
        let Some(batch) = self.batch.take_if(|b| b.op_id == op_id) else {
            return;
        };
        let accepted: Vec<OpId> = self
            .replica
            .outbox()
            .iter()
            .filter(|p| batch.changes.contains(&p.change))
            .map(|p| p.op_id)
            .collect();
        for op_id in accepted {
            self.replica.accepted(op_id);
        }
    }

    fn start_download(&mut self, snapshot: SnapshotId) {
        self.cursor = None;
        self.batch = None;
        self.download = Some(Download {
            snapshot,
            pages: None,
            staged: None,
            through: None,
            cursor: None,
            target: None,
        });
    }

    fn stage_tail(&mut self, changes: Changes, horizon: u64, ids: Ids<'_>) {
        let Some(download) = &mut self.download else {
            return;
        };
        let target = *download.target.get_or_insert(changes.head);
        let staged = download.staged.get_or_insert_with(|| {
            let mut view = View::default();
            for change in download.pages.iter().flatten().flatten().flatten() {
                view.apply(change, horizon);
            }
            view
        });
        let mut complete = changes.through == target || changes.through == changes.head;
        for entry in &changes.entries {
            complete |= entry.cursor == target;
            for change in &entry.batch.changes {
                staged.apply(change, horizon);
            }
        }
        download.cursor = Some(changes.through);
        if complete {
            let view = std::mem::take(staged);
            self.download = None;
            self.cursor = Some(changes.through);
            self.compaction_required = false;
            self.replica
                .replace_confirmed(view, horizon, || OpId(ids()));
        }
    }
}

/// Splits a view at change boundaries. An empty view still has one page.
pub fn paginate(view: &View, page: Budget) -> Vec<Vec<Change>> {
    let mut pages = vec![Vec::new()];
    let mut used = 0;
    for change in view.changes().flat_map(|c| c.split(MAX_CHANGE_BYTES)) {
        // The array head and the frame of the page fit in what a budget leaves unused.
        let size = change.size();
        let last = pages.last_mut().expect("there is always a page");
        if !last.is_empty() && (last.len() >= page.changes || used + size > page.bytes) {
            pages.push(vec![change]);
            used = size;
        } else {
            last.push(change);
            used += size;
        }
    }
    pages
}

/// Storing. The records, the outbox and the pages are large and change a little at a time, so the
/// host stores them itself. Everything else is one small value.
impl Client {
    /// Everything except the confirmed view, the outbox and the download.
    pub fn small_state(&self) -> Value {
        let id = |bytes: Option<[u8; 16]>| bytes.map_or(Value::Null, Value::bytes);
        let clock = |c: Hlc| {
            Value::Array(vec![
                Value::uint(c.ms).unwrap_or(Value::Null),
                Value::Int(i64::from(c.counter)),
            ])
        };
        let (settled, now) = self.replica.clocks();
        let batch = match &self.batch {
            None => Value::Null,
            Some(batch) => Value::Array(vec![
                Value::bytes(batch.op_id.0),
                Value::Array(
                    batch
                        .changes
                        .iter()
                        .map(|c| c.to_value().unwrap_or(Value::Null))
                        .collect(),
                ),
            ]),
        };
        let status = match self.status {
            Status::Connected => 0,
            Status::NeedsAdmin => 1,
            Status::Disconnected => 2,
        };
        Value::Array(vec![
            Value::Int(1),
            Value::bytes(self.replica.id().0),
            clock(settled),
            clock(now),
            Value::bytes(self.vault.0),
            id(self.cursor.map(|c| c.0)),
            id(self.snapshot.map(|s| s.0)),
            self.restore_id
                .map_or(Value::Null, |n| Value::bytes(n.to_be_bytes())),
            batch,
            Value::Bool(self.read_only),
            Value::Bool(self.compaction_required),
            Value::Bool(self.no_space),
            Value::Int(status),
            Value::Bool(self.is_full),
        ])
    }

    pub fn download(&self) -> Option<StoredDownload> {
        self.download.as_ref().map(|d| StoredDownload {
            snapshot: d.snapshot,
            through: d.through,
            pages: d.pages.clone(),
        })
    }

    /// The copy in progress without its content: snapshot, position and number of pages.
    pub fn download_head(&self) -> Option<(SnapshotId, Option<Cursor>, usize)> {
        let d = self.download.as_ref()?;
        Some((d.snapshot, d.through, d.pages.as_ref().map_or(0, Vec::len)))
    }

    /// Continues from what was stored.
    pub fn from_stored(
        small: &Value,
        confirmed: View,
        outbox: Vec<Pending>,
        download: Option<StoredDownload>,
    ) -> Result<Client, Error> {
        let bad = || Error::Shape("stored state");
        let [
            Value::Int(1),
            replica,
            settled,
            clock,
            vault,
            cursor,
            snapshot,
            restore_id,
            batch,
            Value::Bool(read_only),
            Value::Bool(compaction_required),
            Value::Bool(no_space),
            Value::Int(status),
            rest @ ..,
        ] = small.as_array()?
        else {
            return Err(bad());
        };
        let read_clock = |v: &Value| match v.as_array()? {
            [ms, counter] => Ok(Hlc {
                ms: ms.as_uint()?,
                counter: u32::try_from(counter.as_uint()?).map_err(|_| bad())?,
            }),
            _ => Err(bad()),
        };
        let clocks = (read_clock(settled)?, read_clock(clock)?);
        let optional = |v: &Value| match v {
            Value::Null => Ok(None),
            v => v.as_fixed::<16>().map(Some),
        };
        let batch = match batch {
            Value::Null => None,
            v => match v.as_array()? {
                [op_id, changes] => Some(Batch {
                    op_id: OpId(op_id.as_fixed()?),
                    changes: changes
                        .as_array()?
                        .iter()
                        .map(Change::from_value)
                        .collect::<Result<_, Error>>()?,
                }),
                _ => return Err(bad()),
            },
        };
        let replica =
            Replica::from_stored(ReplicaId(replica.as_fixed()?), clocks, confirmed, outbox);
        let mut client = Client::new(replica, VaultId(vault.as_fixed()?));
        client.cursor = optional(cursor)?.map(Cursor);
        client.snapshot = optional(snapshot)?.map(SnapshotId);
        client.restore_id = match restore_id {
            Value::Null => None,
            v => Some(u64::from_be_bytes(v.as_fixed()?)),
        };
        client.batch = batch;
        client.read_only = *read_only;
        client.compaction_required = *compaction_required;
        client.no_space = *no_space;
        client.is_full = match rest {
            // From before this was stored.
            [] => false,
            [Value::Bool(is_full)] => *is_full,
            _ => return Err(bad()),
        };
        client.status = match status {
            0 => Status::Connected,
            1 => Status::NeedsAdmin,
            2 => Status::Disconnected,
            _ => return Err(bad()),
        };
        client.download = download.map(|d| Download {
            snapshot: d.snapshot,
            pages: d.pages,
            staged: None,
            through: d.through,
            cursor: d.through,
            target: None,
        });
        Ok(client)
    }
}
