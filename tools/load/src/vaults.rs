//! Vaults that follow from their number, so that nothing about them has to be kept.

use kybisis_core::ids::{OpId, SnapshotId, VaultId};
use kybisis_core::pages::{PageKind, page_digest, pages_root};
use kybisis_core::quota::MIB;
use kybisis_core::sign::SigningKey;
use kybisis_core::sync::Cursor;
use kybisis_core::wire::{Append, Commit, Create, Upload};
use kybisis_server::store::{self, Limits, StoreError};
use rusqlite::Connection;
use sha2::{Digest, Sha256};

pub const CELL: u32 = 0;
const KIB: usize = 1024;
/// One change of an ordinary app, sealed.
pub const CHANGE: usize = 700;
/// A device makes a snapshot of more than this.
const TAIL: usize = 64 * KIB;
const PAGE: usize = 256 * KIB;
/// One vault in this many is large.
const LARGE: u64 = 10_000;
pub const LARGE_BYTES: usize = 16 * MIB as usize;

/// The same for the same number, and different for everything else.
fn derived(what: &str, n: u64, m: u64) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(what.as_bytes());
    hash.update(n.to_be_bytes());
    hash.update(m.to_be_bytes());
    hash.finalize().into()
}

fn short<const N: usize>(what: &str, n: u64, m: u64) -> [u8; N] {
    derived(what, n, m)[..N].try_into().expect("short enough")
}

/// Like sealed content, this cannot be compressed.
pub fn noise(n: u64, m: u64, size: usize) -> Vec<u8> {
    let mut state = u64::from_be_bytes(short("noise", n, m)) | 1;
    let mut bytes = Vec::with_capacity(size + 8);
    while bytes.len() < size {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(size);
    bytes
}

#[derive(Clone, Copy, Debug)]
pub struct Vault(pub u64);

impl Vault {
    /// The large ones, counted from zero.
    pub fn large(n: u64) -> Vault {
        Vault(n * LARGE)
    }

    pub fn how_many_large(vaults: u64) -> u64 {
        vaults.div_ceil(LARGE)
    }

    /// The others, counted from zero.
    pub fn usual(n: u64) -> Vault {
        Vault(n / (LARGE - 1) * LARGE + n % (LARGE - 1) + 1)
    }

    pub fn id(self) -> VaultId {
        VaultId::new(CELL, short("id", self.0, 0)).expect("the first cell")
    }

    pub fn member(self) -> SigningKey {
        SigningKey::from_bytes(&derived("member", self.0, 0))
    }

    /// How much is in it. Most apps store little, and a few store a lot.
    pub fn bytes(self) -> usize {
        if self.0.is_multiple_of(LARGE) {
            return LARGE_BYTES;
        }
        match derived("size", self.0, 0)[0] {
            0..=152 => CHANGE,
            153..=216 => 4 * KIB,
            217..=247 => 16 * KIB,
            _ => 96 * KIB,
        }
    }

    fn at(self, seq: u64) -> Cursor {
        store::cursor(seq, short("tag", self.0, seq))
    }

    /// The position after filling.
    pub fn head(self) -> Cursor {
        self.at(self.changes())
    }

    fn changes(self) -> u64 {
        // The content of a large one is in a snapshot.
        let size = self.bytes();
        let tail = if size > TAIL { 4 * KIB } else { size };
        tail.div_ceil(CHANGE) as u64
    }

    /// Creates it as devices would have done over the last month.
    pub fn store(self, db: &Connection, limits: &Limits, now: u64) -> Result<(), StoreError> {
        let id = self.id();
        let token = short("token", self.0, 0);
        store::authorize(db, token, u64::MAX >> 1)?;
        let empty = SnapshotId(short("empty", self.0, 0));
        let create = Create {
            admin_pub: SigningKey::from_bytes(&derived("admin", self.0, 0))
                .verifying_key()
                .to_bytes(),
            member_pub: self.member().verifying_key().to_bytes(),
            cursor: self.at(0),
            snapshot: empty,
            manifest: noise(self.0, 1, 150),
            roster: noise(self.0, 2, 500),
            authorization: Some(token),
        };
        store::create(db, limits, id, &create, now)?;
        let size = self.bytes();
        if size > TAIL {
            if size as u64 > MIB {
                store::set_quota(db, id, Some(64))?;
            }
            self.store_snapshot(db, limits, empty, size, now)?;
        }
        // Spread over the time that receipts are kept, so that they do not all expire at once.
        let age = u64::from(u16::from_be_bytes(short("age", self.0, 0)));
        let then = now - age * (29 * 24 * 3600 * 1000 / (1 << 16));
        for seq in 1..=self.changes() {
            let append = Append {
                after: self.at(seq - 1),
                op_id: OpId(short("op", self.0, seq)),
                batch: noise(self.0, 1000 + seq, CHANGE),
            };
            let tag = short("tag", self.0, seq);
            store::append(db, limits, id, &append, tag, then)?;
        }
        Ok(())
    }

    fn store_snapshot(
        self,
        db: &Connection,
        limits: &Limits,
        previous: SnapshotId,
        size: usize,
        now: u64,
    ) -> Result<(), StoreError> {
        let id = self.id();
        let manifest = noise(self.0, 3, 150);
        let upload = Upload {
            snapshot: SnapshotId(short("snapshot", self.0, 0)),
            previous,
            through: self.at(0),
            bytes: (size + manifest.len()) as u64,
        };
        store::begin_upload(db, limits, id, &upload, now)?;
        let mut digests = Vec::new();
        for (number, start) in (0u32..).zip((0..size).step_by(PAGE)) {
            let page = noise(self.0, 100_000 + u64::from(number), PAGE.min(size - start));
            let place = (PageKind::Data, number);
            store::put_page(db, limits, id, upload.snapshot, place, &page)?;
            digests.push(page_digest(&page));
        }
        let commit = Commit {
            data_pages: digests.len() as u32,
            index_pages: 0,
            pages_root: pages_root(&digests, &[]),
            manifest,
        };
        store::commit_upload(db, limits, id, upload.snapshot, &commit, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_vault_is_either_large_or_usual() {
        let many = 3 * LARGE;
        let mut all: Vec<_> = (0..Vault::how_many_large(many))
            .map(|n| Vault::large(n).0)
            .chain((0..many - 3).map(|n| Vault::usual(n).0))
            .collect();
        all.sort_unstable();
        assert!(all.into_iter().eq(0..many));
    }
}
