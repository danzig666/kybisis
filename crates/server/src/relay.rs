//! Passes messages between two devices that want to connect (`spec/PROTOCOL.md` section 14).
//!
//! Everything is in memory and gone after ten minutes. The messages are encrypted with keys this
//! service does not have. Each side proves with its token that it is the same side as before, so
//! a stranger can neither read, nor add messages, nor end an exchange.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use kybisis_core::wire::Code;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

pub const LIFETIME: Duration = Duration::from_secs(600);
pub const MAX_MESSAGE: usize = 4096;
const MESSAGES: usize = 8;
const SESSIONS: usize = 4096;
/// All messages together.
const MEMORY: usize = 16 << 20;
/// New exchanges and attempts to join one, from one address: this many at once,
const BURST: u32 = 20;
/// and then one in this time.
const REFILL: Duration = Duration::from_secs(3);
const ADDRESSES: usize = 1 << 16;

type Id = [u8; 16];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Display,
    Reader,
}

impl Side {
    fn other(self) -> Side {
        match self {
            Side::Display => Side::Reader,
            Side::Reader => Side::Display,
        }
    }
}

#[derive(Debug)]
struct Session {
    join: Id,
    /// Digests of the tokens. Comparing those takes a time that tells nothing about the tokens.
    tokens: [Option<[u8; 32]>; 2],
    messages: [Vec<Vec<u8>>; 2],
    expires: Instant,
    news: Arc<Notify>,
}

impl Session {
    fn size(&self) -> usize {
        self.messages.iter().flatten().map(Vec::len).sum()
    }
}

/// How many more calls an address may make, as the time at which it has all of them again.
type Budget = HashMap<IpAddr, Instant>;

#[derive(Debug, Default)]
struct State {
    sessions: HashMap<Id, Session>,
    joins: HashMap<Id, Id>,
    memory: usize,
    budget: Budget,
}

impl State {
    fn end(&mut self, id: Id) {
        if let Some(session) = self.sessions.remove(&id) {
            self.joins.remove(&session.join);
            self.memory -= session.size();
            session.news.notify_waiters();
        }
    }

    fn sweep(&mut self, now: Instant) {
        let over: Vec<Id> = self
            .sessions
            .iter()
            .filter(|(_, s)| s.expires <= now)
            .map(|(id, _)| *id)
            .collect();
        over.into_iter().for_each(|id| self.end(id));
        self.budget.retain(|_, full| *full > now);
    }

    fn spend(&mut self, from: IpAddr, now: Instant) -> Result<(), Code> {
        let from = subscriber(from);
        if self.budget.len() >= ADDRESSES && !self.budget.contains_key(&from) {
            self.sweep(now);
            if self.budget.len() >= ADDRESSES {
                return Err(Code::Busy);
            }
        }
        let full = self.budget.entry(from).or_insert(now);
        let next = (*full).max(now) + REFILL;
        if next > now + REFILL * BURST {
            return Err(Code::RateLimited);
        }
        *full = next;
        Ok(())
    }

    /// The session, if it exists and `token` belongs to that side of it.
    fn authorized(
        &mut self,
        id: Id,
        side: Side,
        token: Id,
        now: Instant,
    ) -> Result<&mut Session, Code> {
        let digest = Some(Sha256::digest(token).into());
        self.sessions
            .get_mut(&id)
            .filter(|s| s.expires > now && s.tokens[side as usize] == digest)
            .ok_or(Code::NotFound)
    }
}

/// An IPv6 subscriber usually has a whole /64 to choose addresses from.
fn subscriber(from: IpAddr) -> IpAddr {
    match from.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6((u128::from(v6) >> 64 << 64).into()),
        v4 => v4,
    }
}

#[derive(Debug, Default)]
pub struct Relay(Mutex<State>);

/// A place in an exchange, and the seconds until it is over.
pub type Seat = (Id, u64);

impl Relay {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().expect("nobody panics holding it")
    }

    pub fn sweep(&self, now: Instant) {
        self.state().sweep(now);
    }

    pub fn count(&self) -> usize {
        self.state().sessions.len()
    }

    /// Opens an exchange. `fresh` becomes its ID.
    pub fn open(
        &self,
        join: Id,
        token: Id,
        fresh: Id,
        from: IpAddr,
        now: Instant,
    ) -> Result<Seat, Code> {
        let mut state = self.state();
        state.spend(from, now)?;
        if let Some(id) = state.joins.get(&join).copied() {
            let session = state.authorized(id, Side::Display, token, now);
            return match session {
                Ok(session) => Ok((id, (session.expires - now).as_secs())),
                Err(_) => Err(Code::Conflict),
            };
        }
        if state.sessions.len() >= SESSIONS {
            state.sweep(now);
            if state.sessions.len() >= SESSIONS {
                return Err(Code::Busy);
            }
        }
        state.joins.insert(join, fresh);
        state.sessions.insert(
            fresh,
            Session {
                join,
                tokens: [Some(Sha256::digest(token).into()), None],
                messages: Default::default(),
                expires: now + LIFETIME,
                news: Arc::default(),
            },
        );
        Ok((fresh, LIFETIME.as_secs()))
    }

    /// Takes the reader's place.
    pub fn join(&self, join: Id, token: Id, from: IpAddr, now: Instant) -> Result<Seat, Code> {
        let mut state = self.state();
        state.spend(from, now)?;
        let id = *state.joins.get(&join).ok_or(Code::NotFound)?;
        let session = state
            .sessions
            .get_mut(&id)
            .filter(|s| s.expires > now)
            .ok_or(Code::NotFound)?;
        let digest = Sha256::digest(token).into();
        if *session.tokens[Side::Reader as usize].get_or_insert(digest) != digest {
            return Err(Code::Conflict);
        }
        Ok((id, (session.expires - now).as_secs()))
    }

    pub fn send(
        &self,
        id: Id,
        side: Side,
        token: Id,
        n: u32,
        message: Vec<u8>,
        now: Instant,
    ) -> Result<(), Code> {
        let mut state = self.state();
        let memory = state.memory;
        let session = state.authorized(id, side, token, now)?;
        let sent = &mut session.messages[side as usize];
        if let Some(earlier) = sent.get(n as usize) {
            return if *earlier == message {
                Ok(())
            } else {
                Err(Code::Conflict)
            };
        }
        if message.is_empty() || n as usize != sent.len() {
            return Err(Code::BadRequest);
        }
        if message.len() > MAX_MESSAGE || sent.len() >= MESSAGES {
            return Err(Code::TooLarge);
        }
        if memory + message.len() > MEMORY {
            return Err(Code::Busy);
        }
        let size = message.len();
        sent.push(message);
        session.news.notify_waiters();
        state.memory += size;
        Ok(())
    }

    /// The other side's message `n`, if there is one.
    pub fn receive(
        &self,
        id: Id,
        side: Side,
        token: Id,
        n: u32,
        now: Instant,
    ) -> Result<(Option<Vec<u8>>, Arc<Notify>), Code> {
        let mut state = self.state();
        let session = state.authorized(id, side, token, now)?;
        let message = session.messages[side.other() as usize].get(n as usize);
        Ok((message.cloned(), session.news.clone()))
    }

    pub fn end(&self, id: Id, side: Side, token: Id, now: Instant) -> Result<(), Code> {
        let mut state = self.state();
        state.authorized(id, side, token, now)?;
        state.end(id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1));

    fn connected() -> (Relay, Id, Instant) {
        let (relay, now) = (Relay::default(), Instant::now());
        let (id, left) = relay.open([1; 16], [2; 16], [3; 16], HOME, now).unwrap();
        assert_eq!(left, 600);
        assert_eq!(relay.join([1; 16], [4; 16], HOME, now).unwrap().0, id);
        (relay, id, now)
    }

    #[test]
    fn p01_only_the_two_sides_can_do_anything() {
        let (relay, id, now) = connected();
        relay
            .send(id, Side::Display, [2; 16], 0, vec![9], now)
            .unwrap();
        // The reader's token, a stranger's, and the public parts, for either side.
        for (side, token) in [
            (Side::Display, [4; 16]),
            (Side::Display, [1; 16]),
            (Side::Reader, [2; 16]),
            (Side::Reader, [3; 16]),
        ] {
            let send = relay.send(id, side, token, 0, vec![8], now);
            assert_eq!(send, Err(Code::NotFound));
            let read = relay.receive(id, side, token, 0, now);
            assert_eq!(read.unwrap_err(), Code::NotFound);
            assert_eq!(relay.end(id, side, token, now), Err(Code::NotFound));
        }
        assert_eq!(
            relay.join([1; 16], [5; 16], HOME, now),
            Err(Code::Conflict),
            "there is one reader"
        );
        assert_eq!(
            relay.open([1; 16], [5; 16], [6; 16], HOME, now),
            Err(Code::Conflict)
        );
        let read = relay.receive(id, Side::Reader, [4; 16], 0, now).unwrap();
        assert_eq!(read.0, Some(vec![9]));
    }

    #[test]
    fn repeating_a_call_changes_nothing() {
        let (relay, id, now) = connected();
        let again = relay.open([1; 16], [2; 16], [7; 16], HOME, now).unwrap();
        assert_eq!(again.0, id);
        assert_eq!(relay.join([1; 16], [4; 16], HOME, now).unwrap().0, id);
        let send =
            |n, message: &[u8]| relay.send(id, Side::Reader, [4; 16], n, message.to_vec(), now);
        assert_eq!(send(1, b"early"), Err(Code::BadRequest));
        assert_eq!(send(0, b"first"), Ok(()));
        assert_eq!(send(0, b"first"), Ok(()));
        assert_eq!(send(0, b"other"), Err(Code::Conflict));
        assert_eq!(send(1, b""), Err(Code::BadRequest));
        assert_eq!(send(1, &[0; MAX_MESSAGE + 1]), Err(Code::TooLarge));
        for n in 1..8 {
            assert_eq!(send(n, &[0; MAX_MESSAGE]), Ok(()));
        }
        assert_eq!(send(8, b"ninth"), Err(Code::TooLarge));
        assert_eq!(relay.state().memory, 5 + 7 * MAX_MESSAGE);
        relay.end(id, Side::Display, [2; 16], now).unwrap();
        assert_eq!(send(0, b"first"), Err(Code::NotFound));
        assert_eq!(relay.state().memory, 0);
        assert!(relay.state().joins.is_empty());
    }

    #[test]
    fn an_exchange_ends_by_itself() {
        let (relay, id, now) = connected();
        let later = now + LIFETIME;
        let read = relay.receive(id, Side::Reader, [4; 16], 0, later);
        assert_eq!(read.unwrap_err(), Code::NotFound);
        assert_eq!(
            relay.join([1; 16], [4; 16], HOME, later),
            Err(Code::NotFound)
        );
        relay.sweep(later + REFILL);
        assert_eq!(relay.count(), 0);
        assert!(relay.state().budget.is_empty());
    }

    #[test]
    fn an_address_gets_a_limited_number_of_attempts() {
        let (relay, now) = (Relay::default(), Instant::now());
        let attempt = |from: &str, now| relay.join([0; 16], [0; 16], from.parse().unwrap(), now);
        for _ in 0..BURST {
            assert_eq!(attempt("2001:db8::1", now), Err(Code::NotFound));
        }
        assert_eq!(attempt("2001:db8::1", now), Err(Code::RateLimited));
        assert_eq!(attempt("2001:db8::ffff:2", now), Err(Code::RateLimited));
        assert_eq!(attempt("2001:db8:0:1::1", now), Err(Code::NotFound));
        assert_eq!(attempt("2001:db8::1", now + REFILL), Err(Code::NotFound));
        assert_eq!(attempt("2001:db8::1", now + REFILL), Err(Code::RateLimited));
        // The same IPv4 address in both of its forms.
        for _ in 0..BURST {
            assert_eq!(attempt("192.0.2.7", now), Err(Code::NotFound));
        }
        assert_eq!(attempt("::ffff:192.0.2.7", now), Err(Code::RateLimited));
    }

    #[test]
    fn the_number_of_exchanges_is_limited() {
        let (relay, now) = (Relay::default(), Instant::now());
        for n in 0..=SESSIONS as u32 {
            let mut id = [0; 16];
            id[..4].copy_from_slice(&n.to_be_bytes());
            let result = relay.open(id, id, id, IpAddr::V4(n.into()), now);
            let expected = if n < SESSIONS as u32 {
                Ok((id, 600))
            } else {
                Err(Code::Busy)
            };
            assert_eq!(result, expected);
        }
        let new = relay.open([9; 16], [9; 16], [9; 16], HOME, now + LIFETIME);
        assert!(new.is_ok(), "the old ones are over");
    }
}
