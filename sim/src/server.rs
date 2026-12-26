//! A model of the storage service: cursors, receipts, snapshots with pins, generation changes and
//! the restore procedure. Content is opaque to it, except where a check looks inside.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use kybisis_core::ids::{OpId, SnapshotId, VaultId};
use kybisis_core::replica::{Change, View};
use kybisis_core::sync::{
    Batch, Budget, Changes, Closure, Cursor, Entry, Reply, Request, Response,
};

use crate::check::{self, Violation};
use crate::scenario::Bug;

/// Entries per response, kept small so paging happens constantly.
pub const READ_LIMIT: usize = 3;
/// Changes per page of a snapshot.
pub const PER_PAGE: Budget = Budget {
    changes: 2,
    bytes: usize::MAX,
};
/// Hard bound on the live tail.
pub const MAX_TAIL: usize = 12;
pub const PIN_MS: u64 = 10 * 60 * 1000;

#[derive(Clone, Debug, PartialEq)]
pub struct Roster {
    pub members: BTreeSet<usize>,
    pub admins: BTreeSet<usize>,
}

/// A signed transition as the model needs it.
#[derive(Clone, Debug, PartialEq)]
pub struct Note {
    pub op_id: OpId,
    pub successor: VaultId,
    pub roster: Roster,
}

/// Everything an administrator prepares to replace one generation with the next.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub op_id: OpId,
    pub source: VaultId,
    /// The exact head the state image was built from.
    pub head: Cursor,
    pub successor: VaultId,
    pub snapshot: SnapshotId,
    pub view: View,
    pub roster: Roster,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Message {
    Sync(Request),
    Replace(Plan),
    /// An administrator confirms that a restored vault is the latest generation.
    Confirm(VaultId),
    /// An administrator replaces a generation the restored service has never heard of, handing
    /// over the transitions that led to it.
    Repair {
        plan: Plan,
        chain: Vec<(VaultId, Note)>,
    },
}

#[derive(Clone, Debug)]
struct Image {
    id: SnapshotId,
    through: Cursor,
    pages: Vec<Vec<Change>>,
    pinned_until: u64,
}

#[derive(Clone, Debug)]
pub struct Vault {
    seq: u64,
    head: Cursor,
    log: VecDeque<Entry>,
    /// The active image is last.
    images: Vec<Image>,
    receipts: BTreeMap<OpId, (Batch, Option<Cursor>)>,
    closed: bool,
    /// Closed to writes until an administrator confirms the restored generation.
    held: bool,
    /// Everything ever appended, for the checks. A real service could not keep this.
    history: Vec<(Cursor, Vec<Change>)>,
}

impl Vault {
    fn new(view: &View, snapshot: SnapshotId, tag: [u8; 8]) -> Vault {
        let head = cursor(0, tag);
        let content: Vec<Change> = view.changes().collect();
        Vault {
            seq: 0,
            head,
            log: VecDeque::new(),
            images: vec![Image {
                id: snapshot,
                through: head,
                pages: kybisis_core::sync::paginate(view, PER_PAGE),
                pinned_until: 0,
            }],
            receipts: BTreeMap::new(),
            closed: false,
            held: false,
            history: vec![(head, content)],
        }
    }

    pub fn is_writable(&self) -> bool {
        !self.closed && !self.held
    }

    pub fn is_open(&self) -> bool {
        !self.closed
    }

    pub fn head(&self) -> Cursor {
        self.head
    }

    /// All content through `at`, or through the head.
    pub fn content(&self, at: Option<Cursor>) -> Vec<Change> {
        let mut out = Vec::new();
        for (cursor, changes) in &self.history {
            out.extend(changes.iter().cloned());
            if Some(*cursor) == at {
                break;
            }
        }
        out
    }

    fn active(&self) -> &Image {
        self.images.last().expect("a vault always has an image")
    }

    fn recognizes(&self, at: Cursor, bug: Option<Bug>) -> bool {
        if bug == Some(Bug::SkipCursorValidation) {
            return seq(at) <= self.seq && seq(at) >= seq(self.active().through);
        }
        // An older image's position stays valid because `reclaim` keeps the entries after it.
        let kept = if bug == Some(Bug::PruneIgnoresPins) {
            &self.images[self.images.len() - 1..]
        } else {
            &self.images[..]
        };
        kept.iter().any(|i| i.through == at) || self.log.iter().any(|e| e.cursor == at)
    }

    fn tail(&self) -> usize {
        let covered = seq(self.active().through);
        self.log.iter().filter(|e| seq(e.cursor) > covered).count()
    }

    fn after(&self, at: Cursor, receipt: Option<OpId>) -> Reply {
        let entries: Vec<Entry> = self
            .log
            .iter()
            .filter(|e| seq(e.cursor) > seq(at))
            .take(READ_LIMIT)
            .cloned()
            .collect();
        Reply::Changes {
            changes: Changes {
                through: entries.last().map_or(at, |e| e.cursor),
                head: self.head,
                snapshot: self.active().id,
                read_only: self.held,
                entries,
            },
            receipt,
        }
    }

    /// Drops retained images whose pins ran out, and the log entries nobody can need. A pinned
    /// image keeps the entries after it, because its reader continues there.
    fn reclaim(&mut self, now: u64, bug: Option<Bug>) {
        let active = self.active().id;
        self.images
            .retain(|i| i.id == active || i.pinned_until > now);
        let floor = if bug == Some(Bug::PruneIgnoresPins) {
            seq(self.active().through)
        } else {
            self.images
                .iter()
                .map(|i| seq(i.through))
                .min()
                .unwrap_or(0)
        };
        while self.log.front().is_some_and(|e| seq(e.cursor) <= floor) {
            self.log.pop_front();
        }
    }
}

fn cursor(seq: u64, tag: [u8; 8]) -> Cursor {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&seq.to_be_bytes());
    bytes[8..].copy_from_slice(&tag);
    Cursor(bytes)
}

fn seq(cursor: Cursor) -> u64 {
    let mut n = [0; 8];
    n.copy_from_slice(&cursor.0[..8]);
    u64::from_be_bytes(n)
}

#[derive(Clone, Debug)]
pub struct Server {
    pub vaults: BTreeMap<VaultId, Vault>,
    pub transitions: BTreeMap<VaultId, Note>,
    pub restore_id: u64,
    bug: Option<Bug>,
}

impl Server {
    pub fn new(first: VaultId, snapshot: SnapshotId, tag: [u8; 8], bug: Option<Bug>) -> Server {
        Server {
            vaults: BTreeMap::from([(first, Vault::new(&View::default(), snapshot, tag))]),
            transitions: BTreeMap::new(),
            restore_id: 1,
            bug,
        }
    }

    /// Starts from `backup` as the restore procedure requires: transitions known off the host are
    /// applied first, and nothing is writable until an administrator confirms it.
    pub fn restored(backup: &Server, journal: &BTreeMap<VaultId, Note>, restore_id: u64) -> Server {
        let mut server = backup.clone();
        server.restore_id = restore_id;
        for (source, note) in journal {
            server
                .transitions
                .entry(*source)
                .or_insert_with(|| note.clone());
        }
        for (id, vault) in &mut server.vaults {
            vault.closed |= server.transitions.contains_key(id);
            vault.held = server.bug != Some(Bug::ReopenAfterRestore);
        }
        server
    }

    pub fn reclaim(&mut self, now: u64) {
        for vault in self.vaults.values_mut() {
            vault.reclaim(now, self.bug);
        }
    }

    pub fn handle(
        &mut self,
        device: usize,
        message: &Message,
        now: u64,
        tag: [u8; 8],
    ) -> Result<Response, Violation> {
        let reply = match message {
            Message::Sync(request) => self.sync(device, request, now, tag)?,
            Message::Replace(plan) => self.replace(device, plan, &[], false, tag)?,
            Message::Repair { plan, chain } => self.replace(device, plan, chain, true, tag)?,
            Message::Confirm(id) => match self.find(device, *id) {
                Err(reply) => reply,
                Ok(vault) => {
                    vault.held = false;
                    vault.after(vault.head, None)
                }
            },
        };
        Ok(Response {
            restore_id: self.restore_id,
            reply,
        })
    }

    fn closure(note: &Note, device: usize) -> Reply {
        Reply::Closed(if note.roster.members.contains(&device) {
            Closure::Successor(note.successor)
        } else {
            Closure::Revoked
        })
    }

    fn find(&mut self, device: usize, id: VaultId) -> Result<&mut Vault, Reply> {
        if let Some(note) = self.transitions.get(&id) {
            return Err(Self::closure(note, device));
        }
        self.vaults.get_mut(&id).ok_or(Reply::Unknown)
    }

    fn sync(
        &mut self,
        device: usize,
        request: &Request,
        now: u64,
        tag: [u8; 8],
    ) -> Result<Reply, Violation> {
        let bug = self.bug;
        let (Request::Read { vault: id, .. }
        | Request::Append { vault: id, .. }
        | Request::Pin { vault: id, .. }
        | Request::Page { vault: id, .. }
        | Request::Publish { vault: id, .. }) = request;
        let vault = match self.find(device, *id) {
            Ok(vault) => vault,
            Err(reply) => return Ok(reply),
        };
        let full = Reply::FullRequired {
            snapshot: vault.active().id,
        };
        Ok(match request {
            Request::Read { after, .. } => match after {
                Some(at) if vault.recognizes(*at, bug) => vault.after(*at, None),
                _ => full,
            },
            Request::Append { after, batch, .. } => {
                if let Some((stored, at)) = vault.receipts.get(&batch.op_id) {
                    if stored != batch {
                        return Err(Violation::OperationIdReused);
                    }
                    if bug == Some(Bug::DigestCoversCursor) && *at != Some(*after) {
                        return Ok(Reply::Conflict);
                    }
                    return Ok(if vault.recognizes(*after, bug) {
                        vault.after(*after, Some(batch.op_id))
                    } else {
                        full
                    });
                }
                if vault.held {
                    return Ok(Reply::ReadOnly);
                }
                if !vault.recognizes(*after, bug) {
                    return Ok(full);
                }
                if vault.tail() >= MAX_TAIL {
                    return Ok(Reply::CompactionRequired);
                }
                vault.seq += 1;
                vault.head = cursor(vault.seq, tag);
                vault.log.push_back(Entry {
                    cursor: vault.head,
                    batch: batch.clone(),
                });
                vault.history.push((vault.head, batch.changes.clone()));
                vault
                    .receipts
                    .insert(batch.op_id, (batch.clone(), Some(*after)));
                vault.after(*after, Some(batch.op_id))
            }
            Request::Pin { snapshot, .. } => {
                match vault.images.iter_mut().find(|i| i.id == *snapshot) {
                    Some(image) => {
                        image.pinned_until = now + PIN_MS;
                        Reply::Manifest {
                            through: image.through,
                            pages: image.pages.len() as u32,
                        }
                    }
                    None => Reply::SnapshotGone,
                }
            }
            Request::Page { snapshot, page, .. } => vault
                .images
                .iter()
                .find(|i| i.id == *snapshot)
                .and_then(|i| i.pages.get(*page as usize))
                .map_or(Reply::SnapshotGone, |changes| Reply::Page {
                    changes: changes.clone(),
                }),
            Request::Publish {
                previous,
                snapshot,
                through,
                pages,
                ..
            } => {
                if vault.held {
                    return Ok(Reply::ReadOnly);
                }
                let known =
                    vault.recognizes(*through, bug) && seq(*through) >= seq(vault.active().through);
                if vault.active().id != *previous || !known {
                    return Ok(Reply::Conflict);
                }
                let published: Vec<Change> = pages.iter().flatten().cloned().collect();
                if check::evaluate(&published) != check::evaluate(&vault.content(Some(*through))) {
                    return Err(Violation::SnapshotDiffersFromHistory);
                }
                vault.images.push(Image {
                    id: *snapshot,
                    through: *through,
                    pages: pages.clone(),
                    pinned_until: 0,
                });
                vault.reclaim(now, bug);
                Reply::Published
            }
        })
    }

    /// The generation change, for an ordinary replacement and for a repair after a restore.
    fn replace(
        &mut self,
        device: usize,
        plan: &Plan,
        chain: &[(VaultId, Note)],
        repair: bool,
        tag: [u8; 8],
    ) -> Result<Reply, Violation> {
        if let Some(note) = self.transitions.get(&plan.source) {
            return Ok(if note.op_id == plan.op_id {
                self.committed(plan)
            } else {
                Self::closure(note, device)
            });
        }
        match self.vaults.get(&plan.source) {
            Some(_) if repair => return Ok(Reply::Conflict),
            Some(vault) if vault.held => return Ok(Reply::ReadOnly),
            Some(vault) if vault.head != plan.head => return Ok(Reply::Conflict),
            Some(vault) => {
                let image: Vec<Change> = plan.view.changes().collect();
                if check::evaluate(&image) != check::evaluate(&vault.content(None)) {
                    return Err(Violation::SnapshotDiffersFromHistory);
                }
            }
            None if repair || self.bug == Some(Bug::ReplaceUnknownSource) => {}
            None => return Ok(Reply::Unknown),
        }
        for (source, note) in chain {
            self.transitions
                .entry(*source)
                .or_insert_with(|| note.clone());
        }
        self.transitions.insert(
            plan.source,
            Note {
                op_id: plan.op_id,
                successor: plan.successor,
                roster: plan.roster.clone(),
            },
        );
        for (id, vault) in &mut self.vaults {
            vault.closed |= self.transitions.contains_key(id);
        }
        self.vaults
            .insert(plan.successor, Vault::new(&plan.view, plan.snapshot, tag));
        Ok(self.committed(plan))
    }

    /// The successor's first position, as the receipt of a committed plan.
    fn committed(&self, plan: &Plan) -> Reply {
        match self.vaults.get(&plan.successor) {
            Some(vault) => Reply::Manifest {
                through: vault.history[0].0,
                pages: 1,
            },
            // Committed, then lost in a restore. The administrator follows its own plan and
            // finds out there.
            None => Reply::Closed(Closure::Successor(plan.successor)),
        }
    }
}
