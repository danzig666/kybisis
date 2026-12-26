//! Time and replay checks for signed requests (`spec/PROTOCOL.md` section 12).

use std::collections::HashMap;
use std::sync::Mutex;

use kybisis_core::ids::VaultId;
use kybisis_core::sign::{MAX_LIFETIME_S, Params};
use kybisis_core::wire::Code;

/// How far ahead a client's clock may be before it is told to correct it.
const AHEAD_S: u64 = 30;
/// Requests one vault can have in the replay window, and all vaults together.
const PER_VAULT: usize = 8192;
const TOTAL: usize = 1 << 20;

pub fn check_time(params: &Params, now_ms: u64, started_ms: u64) -> Result<(), Code> {
    let now = now_ms / 1000;
    let lifetime = params.expires.checked_sub(params.created);
    if !lifetime.is_some_and(|s| (1..=MAX_LIFETIME_S).contains(&s)) {
        return Err(Code::BadSignature);
    }
    // The list of used nonces does not survive a restart, so neither do older requests.
    if params.created > now + AHEAD_S || params.expires <= now || params.created < started_ms / 1000
    {
        return Err(Code::ClockSkew);
    }
    Ok(())
}

/// Nonces used within the window. Only requests with a valid signature get in.
#[derive(Debug, Default)]
pub struct Replays(Mutex<Used>);

#[derive(Debug, Default)]
struct Used {
    vaults: HashMap<VaultId, HashMap<[u8; 16], u64>>,
    total: usize,
}

impl Replays {
    pub fn check(&self, vault: VaultId, params: &Params, now_ms: u64) -> Result<(), Code> {
        let mut used = self.0.lock().expect("nobody panics holding it");
        if used.total >= TOTAL {
            return Err(Code::Busy);
        }
        let nonces = used.vaults.entry(vault).or_default();
        if nonces.contains_key(&params.nonce) {
            return Err(Code::Replayed);
        }
        if nonces.len() >= PER_VAULT {
            let before = nonces.len();
            nonces.retain(|_, expires| *expires > now_ms / 1000);
            let after = nonces.len();
            used.total -= before - after;
            if after >= PER_VAULT {
                return Err(Code::Busy);
            }
        }
        used.vaults
            .entry(vault)
            .or_default()
            .insert(params.nonce, params.expires);
        used.total += 1;
        Ok(())
    }

    pub fn sweep(&self, now_ms: u64) {
        let mut used = self.0.lock().expect("nobody panics holding it");
        used.vaults.retain(|_, nonces| {
            nonces.retain(|_, expires| *expires > now_ms / 1000);
            !nonces.is_empty()
        });
        used.total = used.vaults.values().map(HashMap::len).sum();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kybisis_core::sign::Role;

    fn params(created: u64, expires: u64, nonce: u64) -> Params {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&nonce.to_be_bytes());
        Params {
            created,
            expires,
            nonce: bytes,
            role: Role::Member,
        }
    }

    #[test]
    fn requests_are_valid_for_a_short_while() {
        let check = |created, expires| check_time(&params(created, expires, 0), 1_000_500, 900_000);
        assert_eq!(check(1000, 1060), Ok(()));
        assert_eq!(check(1030, 1090), Ok(()));
        assert_eq!(check(1031, 1090), Err(Code::ClockSkew));
        assert_eq!(check(940, 1000), Err(Code::ClockSkew));
        assert_eq!(check(941, 1001), Ok(()));
        assert_eq!(check(899, 1100), Err(Code::ClockSkew), "before the start");
        assert_eq!(check(1000, 1301), Err(Code::BadSignature));
        assert_eq!(check(1000, 1000), Err(Code::BadSignature));
        assert_eq!(check(1000, 999), Err(Code::BadSignature));
    }

    #[test]
    fn a_nonce_works_once_per_vault() {
        let replays = Replays::default();
        let (a, b) = (VaultId([1; 16]), VaultId([2; 16]));
        let p = params(1000, 1060, 1);
        assert_eq!(replays.check(a, &p, 1_000_000), Ok(()));
        assert_eq!(replays.check(a, &p, 1_000_000), Err(Code::Replayed));
        assert_eq!(replays.check(b, &p, 1_000_000), Ok(()));
        for n in 2..=PER_VAULT as u64 {
            replays.check(a, &params(1000, 1060, n), 1_000_000).unwrap();
        }
        let next = params(1060, 1120, 99_999);
        assert_eq!(replays.check(a, &next, 1_059_999), Err(Code::Busy));
        assert_eq!(replays.check(b, &next, 1_059_999), Ok(()));
        assert_eq!(
            replays.check(a, &next, 1_060_000),
            Ok(()),
            "the old ones ran out"
        );
        replays.sweep(1_120_000);
        assert_eq!(replays.0.lock().unwrap().total, 0);
    }
}
