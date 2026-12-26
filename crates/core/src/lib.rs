//! Kybisis state transitions, with no I/O, no clock and no source of randomness of its own.
//!
//! The host passes in time, identifiers, entropy and network results, and stores what it is given
//! back. The same code therefore runs on phones, browsers, desktops and TVs, and inside the
//! deterministic simulator in `sim/`.

pub mod cbor;
#[cfg(feature = "content")]
pub mod envelope;
pub mod hlc;
pub mod ids;
#[cfg(feature = "content")]
pub mod keys;
pub mod pages;
pub mod quota;
pub mod record;
pub mod replica;
#[cfg(feature = "sign")]
pub mod sign;
pub mod sync;
pub mod wire;
