//! Storage allowance rules (plan, section 6). Sizes are bytes in checked 64-bit arithmetic.
//!
//! A server default applies to every vault without an override, at once and without touching the
//! vaults. Lowering an allowance never removes anything; it only stops growth.

use std::fmt;

pub const MIB: u64 = 1 << 20;
/// Allowances are stored in a signed SQLite integer.
pub const MAX_BYTES: u64 = i64::MAX as u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaError {
    /// Zero, negative, or not a whole number of MiB. No value means "unlimited".
    Invalid,
    Overflow,
    /// The change does not fit. `needed` is the total the vault would have to hold.
    Exceeded {
        needed: u64,
        limit: u64,
    },
}

impl fmt::Display for QuotaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QuotaError::Invalid => f.write_str("the allowance must be a positive number of MiB"),
            QuotaError::Overflow => f.write_str("the size is too large to represent"),
            QuotaError::Exceeded { needed, limit } => {
                write!(f, "{needed} bytes do not fit in an allowance of {limit}")
            }
        }
    }
}

impl std::error::Error for QuotaError {}

/// Converts an operator's setting to bytes.
pub fn allowance_from_mib(mib: i64) -> Result<u64, QuotaError> {
    let mib = u64::try_from(mib)
        .ok()
        .filter(|m| *m > 0)
        .ok_or(QuotaError::Invalid)?;
    mib.checked_mul(MIB)
        .filter(|b| *b <= MAX_BYTES)
        .ok_or(QuotaError::Overflow)
}

/// The server-wide setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerPolicy {
    default_bytes: u64,
    revision: u64,
}

impl ServerPolicy {
    pub fn new(default_mib: i64) -> Result<ServerPolicy, QuotaError> {
        Ok(ServerPolicy {
            default_bytes: allowance_from_mib(default_mib)?,
            revision: 0,
        })
    }

    /// The policy as it was stored. `default_bytes` came out of `allowance_from_mib` once.
    pub fn from_stored(default_bytes: u64, revision: u64) -> ServerPolicy {
        ServerPolicy {
            default_bytes,
            revision,
        }
    }

    pub fn default_bytes(&self) -> u64 {
        self.default_bytes
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Changes the default. An invalid value leaves the policy as it was.
    pub fn set_default(&mut self, mib: i64) -> Result<(), QuotaError> {
        self.default_bytes = allowance_from_mib(mib)?;
        self.revision += 1;
        Ok(())
    }
}

/// One vault's setting. A same-cell successor starts with a copy of its override.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VaultPolicy {
    override_bytes: Option<u64>,
    revision: u64,
}

impl VaultPolicy {
    pub fn from_stored(override_bytes: Option<u64>, revision: u64) -> VaultPolicy {
        VaultPolicy {
            override_bytes,
            revision,
        }
    }

    pub fn override_bytes(&self) -> Option<u64> {
        self.override_bytes
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn set(&mut self, mib: i64) -> Result<(), QuotaError> {
        self.override_bytes = Some(allowance_from_mib(mib)?);
        self.revision += 1;
        Ok(())
    }

    /// Goes back to the server default.
    pub fn clear(&mut self) {
        self.override_bytes = None;
        self.revision += 1;
    }

    pub fn for_successor(&self) -> VaultPolicy {
        VaultPolicy {
            override_bytes: self.override_bytes,
            revision: 0,
        }
    }

    pub fn limit(&self, server: &ServerPolicy) -> u64 {
        self.override_bytes.unwrap_or(server.default_bytes)
    }

    pub fn usage(&self, server: &ServerPolicy, used_bytes: u64) -> Usage {
        let limit_bytes = self.limit(server);
        Usage {
            limit_bytes,
            used_bytes,
            remaining_bytes: limit_bytes.saturating_sub(used_bytes),
            over_quota: used_bytes > limit_bytes,
            inherited: self.override_bytes.is_none(),
            policy_revision: format!("{}:{}", server.revision, self.revision),
        }
    }
}

/// What a vault response reports. On the wire the byte counts are decimal strings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Usage {
    pub limit_bytes: u64,
    pub used_bytes: u64,
    pub remaining_bytes: u64,
    pub over_quota: bool,
    pub inherited: bool,
    /// `"<server revision>:<vault revision>"`. Compare for equality only.
    pub policy_revision: String,
}

/// Admits an append of `added` charged bytes and returns the new total.
pub fn admit_growth(used: u64, added: u64, limit: u64) -> Result<u64, QuotaError> {
    let needed = used.checked_add(added).ok_or(QuotaError::Overflow)?;
    if needed > limit {
        return Err(QuotaError::Exceeded { needed, limit });
    }
    Ok(needed)
}

/// Admits a compaction that leaves `new_used` bytes: it must fit, or at least shrink the vault,
/// so a vault over its allowance can work its way back.
pub fn admit_compaction(old_used: u64, new_used: u64, limit: u64) -> Result<u64, QuotaError> {
    if new_used <= limit || new_used < old_used {
        return Ok(new_used);
    }
    Err(QuotaError::Exceeded {
        needed: new_used,
        limit,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The worked example in section 6.
    #[test]
    fn changing_the_default_moves_only_inheriting_vaults() {
        let mut server = ServerPolicy::new(64).unwrap();
        let a = VaultPolicy::default();
        let mut b = VaultPolicy::default();
        b.set(256).unwrap();
        assert_eq!(a.limit(&server), 64 * MIB);
        assert_eq!(b.limit(&server), 256 * MIB);

        server.set_default(128).unwrap();
        let used = 160 * MIB;
        assert_eq!(a.usage(&server, 0).policy_revision, "1:0");
        assert_eq!(a.limit(&server), 128 * MIB);
        assert_eq!(b.limit(&server), 256 * MIB);
        assert!(!b.usage(&server, used).inherited);

        b.clear();
        let usage = b.usage(&server, used);
        assert_eq!(usage.policy_revision, "1:2");
        assert_eq!(usage.limit_bytes, 128 * MIB);
        assert_eq!(usage.used_bytes, used);
        assert_eq!(usage.used_bytes - usage.limit_bytes, 32 * MIB);
        assert_eq!(usage.remaining_bytes, 0);
        assert!(usage.over_quota && usage.inherited);
    }

    #[test]
    fn q01_the_exact_limit_fits_and_one_more_byte_does_not() {
        assert_eq!(admit_growth(MIB - 10, 10, MIB), Ok(MIB));
        assert_eq!(
            admit_growth(MIB, 1, MIB),
            Err(QuotaError::Exceeded {
                needed: MIB + 1,
                limit: MIB
            })
        );
        assert_eq!(admit_growth(u64::MAX, 1, MIB), Err(QuotaError::Overflow));
    }

    #[test]
    fn q04_an_over_quota_vault_may_shrink_but_not_grow() {
        let limit = 64 * MIB;
        assert!(admit_growth(100 * MIB, 1, limit).is_err());
        assert_eq!(admit_compaction(100 * MIB, 90 * MIB, limit), Ok(90 * MIB));
        assert!(admit_compaction(100 * MIB, 100 * MIB, limit).is_err());
        assert!(admit_compaction(100 * MIB, 101 * MIB, limit).is_err());
        assert!(admit_compaction(10 * MIB, 64 * MIB, limit).is_ok());
    }

    #[test]
    fn q08_a_successor_keeps_the_override() {
        let server = ServerPolicy::new(1).unwrap();
        let mut vault = VaultPolicy::default();
        vault.set(256).unwrap();
        assert_eq!(vault.for_successor().limit(&server), 256 * MIB);
        assert_eq!(VaultPolicy::default().for_successor().limit(&server), MIB);
    }

    #[test]
    fn q09_invalid_settings_change_nothing() {
        let mut server = ServerPolicy::new(1).unwrap();
        let mut vault = VaultPolicy::default();
        vault.set(2).unwrap();
        let before = (server, vault);
        for bad in [0, -1, i64::MIN] {
            assert_eq!(server.set_default(bad), Err(QuotaError::Invalid));
            assert_eq!(vault.set(bad), Err(QuotaError::Invalid));
        }
        assert_eq!(server.set_default(i64::MAX), Err(QuotaError::Overflow));
        assert_eq!(vault.set(1 << 43), Err(QuotaError::Overflow));
        assert_eq!((server, vault), before);
        assert_eq!(allowance_from_mib((1 << 43) - 1), Ok(MAX_BYTES - MIB + 1));
    }
}
