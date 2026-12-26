//! Limits how often one address may make calls that need no key.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use kybisis_core::wire::Code;

/// Calls from one address: this many at once,
const BURST: u32 = 20;
/// and then one in this time.
const REFILL: Duration = Duration::from_secs(3);
const ADDRESSES: usize = 1 << 16;

/// For each address, when it may make all of its calls again.
#[derive(Debug, Default)]
pub struct Limiter(Mutex<HashMap<IpAddr, Instant>>);

/// An IPv6 subscriber usually has a whole /64 to choose addresses from.
fn subscriber(from: IpAddr) -> IpAddr {
    match from.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6((u128::from(v6) >> 64 << 64).into()),
        v4 => v4,
    }
}

impl Limiter {
    pub fn spend(&self, from: IpAddr, now: Instant) -> Result<(), Code> {
        let from = subscriber(from);
        let mut budget = self.0.lock().expect("nobody panics holding it");
        if budget.len() >= ADDRESSES && !budget.contains_key(&from) {
            budget.retain(|_, full| *full > now);
            if budget.len() >= ADDRESSES {
                return Err(Code::Busy);
            }
        }
        let full = budget.entry(from).or_insert(now);
        let next = (*full).max(now) + REFILL;
        if next > now + REFILL * BURST {
            return Err(Code::RateLimited);
        }
        *full = next;
        Ok(())
    }

    pub fn sweep(&self, now: Instant) {
        let mut budget = self.0.lock().expect("nobody panics holding it");
        budget.retain(|_, full| *full > now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_gets_a_limited_number_of_calls() {
        let (limiter, now) = (Limiter::default(), Instant::now());
        let call = |from: &str, now| limiter.spend(from.parse().unwrap(), now);
        for _ in 0..BURST {
            assert_eq!(call("2001:db8::1", now), Ok(()));
        }
        assert_eq!(call("2001:db8::1", now), Err(Code::RateLimited));
        assert_eq!(call("2001:db8::ffff:2", now), Err(Code::RateLimited));
        assert_eq!(call("2001:db8:0:1::1", now), Ok(()));
        assert_eq!(call("2001:db8::1", now + REFILL), Ok(()));
        assert_eq!(call("2001:db8::1", now + REFILL), Err(Code::RateLimited));
        // The same IPv4 address in both of its forms.
        for _ in 0..BURST {
            assert_eq!(call("192.0.2.7", now), Ok(()));
        }
        assert_eq!(call("::ffff:192.0.2.7", now), Err(Code::RateLimited));
        limiter.sweep(now + REFILL * BURST * 2);
        assert!(limiter.0.lock().unwrap().is_empty());
    }
}
