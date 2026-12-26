//! Kybisis state transitions, with no I/O, no clock and no source of randomness of its own.
//!
//! The host passes in time, identifiers, entropy and network results, and stores what it is given
//! back. The same code therefore runs on phones, browsers, desktops and TVs, and inside the
//! deterministic simulator in `sim/`.

#[cfg(feature = "content")]
pub mod archive;
pub mod cbor;
#[cfg(feature = "content")]
pub mod connect;
#[cfg(feature = "sign")]
pub mod control;
#[cfg(feature = "content")]
pub mod delivery;
#[cfg(feature = "content")]
pub mod envelope;
pub mod hlc;
pub mod ids;
#[cfg(feature = "content")]
pub mod keys;
pub mod moving;
pub mod pages;
pub mod quota;
pub mod record;
#[cfg(feature = "content")]
pub mod recovery;
pub mod replica;
#[cfg(feature = "content")]
pub mod roster;
#[cfg(feature = "sign")]
pub mod sign;
#[cfg(feature = "content")]
pub mod spake2;
pub mod sync;
pub mod wire;
