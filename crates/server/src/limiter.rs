//! Limits how often one address may make calls that need no key.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use kybisis_core::wire::Code;

const ADDRESSES: usize = 1 << 16;

#[derive(Debug)]
pub struct Limiter {
    /// Calls from one address: this many at once,
    burst: u32,
    /// and then one in this time.
    refill: Duration,
    /// For each address, when it may make all of its calls again.
    full: Mutex<HashMap<IpAddr, Instant>>,
}

/// An IPv6 subscriber usually has a whole /64 to choose addresses from.
fn subscriber(from: IpAddr) -> IpAddr {
    match from.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6((u128::from(v6) >> 64 << 64).into()),
        v4 => v4,
    }
}

impl Limiter {
    pub fn new(burst: u32, refill: Duration) -> Limiter {
        Limiter {
            burst,
            refill,
            full: Mutex::default(),
        }
    }

    /// For calls about connecting devices.
    pub fn calls() -> Limiter {
        Limiter::new(20, Duration::from_secs(3))
    }

    /// For new vaults without a link, and so also for wrong passwords. A household needs a few at a
    /// time, one for each app.
    pub fn vaults() -> Limiter {
        Limiter::new(10, Duration::from_secs(10 * 60))
    }

    pub fn spend(&self, from: IpAddr, now: Instant) -> Result<(), Code> {
        let from = subscriber(from);
        let mut budget = self.full.lock().expect("nobody panics holding it");
        if budget.len() >= ADDRESSES && !budget.contains_key(&from) {
            budget.retain(|_, full| *full > now);
            if budget.len() >= ADDRESSES {
                return Err(Code::Busy);
            }
        }
        let full = budget.entry(from).or_insert(now);
        let next = (*full).max(now) + self.refill;
        if next > now + self.refill * self.burst {
            return Err(Code::RateLimited);
        }
        *full = next;
        Ok(())
    }

    pub fn sweep(&self, now: Instant) {
        let mut budget = self.full.lock().expect("nobody panics holding it");
        budget.retain(|_, full| *full > now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_gets_a_limited_number_of_calls() {
        let (limiter, now) = (Limiter::calls(), Instant::now());
        let Limiter { burst, refill, .. } = limiter;
        let call = |from: &str, now| limiter.spend(from.parse().unwrap(), now);
        for _ in 0..burst {
            assert_eq!(call("2001:db8::1", now), Ok(()));
        }
        assert_eq!(call("2001:db8::1", now), Err(Code::RateLimited));
        assert_eq!(call("2001:db8::ffff:2", now), Err(Code::RateLimited));
        assert_eq!(call("2001:db8:0:1::1", now), Ok(()));
        assert_eq!(call("2001:db8::1", now + refill), Ok(()));
        assert_eq!(call("2001:db8::1", now + refill), Err(Code::RateLimited));
        // The same IPv4 address in both of its forms.
        for _ in 0..burst {
            assert_eq!(call("192.0.2.7", now), Ok(()));
        }
        assert_eq!(call("::ffff:192.0.2.7", now), Err(Code::RateLimited));
        limiter.sweep(now + refill * burst * 2);
        assert!(limiter.full.lock().unwrap().is_empty());
    }
}
