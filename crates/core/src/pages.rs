//! The digest a snapshot commit is checked against (plan, section 6).

use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PageKind {
    Data,
    Index,
}

impl PageKind {
    pub fn code(self) -> u8 {
        match self {
            PageKind::Data => 0,
            PageKind::Index => 1,
        }
    }
}

/// SHA-256 over the stored bytes of one page.
pub fn page_digest(envelope: &[u8]) -> [u8; 32] {
    Sha256::digest(envelope).into()
}

/// SHA-256 over `kind_u8 || page_no_u64be || digest_32` for every data page from zero, then every
/// index page from zero.
pub fn pages_root(data: &[[u8; 32]], index: &[[u8; 32]]) -> [u8; 32] {
    let mut hash = Sha256::new();
    for (kind, digests) in [(PageKind::Data, data), (PageKind::Index, index)] {
        for (number, digest) in (0u64..).zip(digests) {
            hash.update([kind.code()]);
            hash.update(number.to_be_bytes());
            hash.update(digest);
        }
    }
    hash.finalize().into()
}
