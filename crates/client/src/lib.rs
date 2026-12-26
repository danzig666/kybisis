//! One device of a vault: a local copy that works offline, and synchronization with a service.
//!
//! The rules are in `kybisis_core::sync`. This crate adds storage, encryption and HTTP.

mod http;
mod local;
mod session;

pub use http::{Error, Http};
pub use session::{Grant, Outcome, Session};

#[cfg(windows)]
use aws_lc_rs as _;
