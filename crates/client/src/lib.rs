//! One device of a vault: a local copy that works offline, and synchronization with a service.
//!
//! The rules are in `kybisis_core::sync`. This crate adds storage, encryption and HTTP.

#[cfg(feature = "archive")]
mod archive;
mod connect;
mod http;
mod local;
mod members;
mod place;
mod recovery;
mod session;

#[cfg(feature = "archive")]
pub use archive::{Import, read_archive};
pub use connect::{Display, Met, NewDevice, read, read_digits};
pub use http::{Error, Http};
pub use recovery::{Lost, NewSheet, read_sheet};
pub use session::{Outcome, Session};

#[cfg(windows)]
use aws_lc_rs as _;
