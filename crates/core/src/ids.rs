//! Fixed-size identifiers. They are random and carry no meaning, except that the first four bytes
//! of a vault ID name its cell.

use std::fmt;

macro_rules! id {
    ($(#[$doc:meta])* $name:ident, $len:literal) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
        pub struct $name(pub [u8; $len]);

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "("))?;
                for b in &self.0 {
                    write!(f, "{b:02x}")?;
                }
                f.write_str(")")
            }
        }
    };
}

id!(
    /// One installation's identity as an author. Never reused after a restore or a clone.
    ReplicaId,
    16
);
id!(
    /// One submitted batch, stable across retries.
    OpId,
    16
);
id!(
    /// One generation of a dataset.
    VaultId,
    16
);
id!(SnapshotId, 16);

impl VaultId {
    /// Cells are limited to 20 bits so a recovery sheet can name them.
    pub const MAX_CELL: u32 = (1 << 20) - 1;

    pub fn new(cell: u32, random: [u8; 12]) -> Option<VaultId> {
        if cell > Self::MAX_CELL {
            return None;
        }
        let mut id = [0; 16];
        id[..4].copy_from_slice(&cell.to_be_bytes());
        id[4..].copy_from_slice(&random);
        Some(VaultId(id))
    }

    pub fn cell(&self) -> u32 {
        u32::from_be_bytes([self.0[0], self.0[1], self.0[2], self.0[3]])
    }
}
