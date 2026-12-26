//! One device of a vault: a local copy that works offline, and synchronization with a service.
//!
//! The rules are in `kybisis_core::sync`. This crate adds storage, encryption and HTTP.

mod app;
#[cfg(feature = "archive")]
mod archive;
mod connect;
mod connecting;
mod data;
mod history;
mod http;
mod local;
mod members;
mod moving;
mod place;
mod recovery;
mod session;
mod steps;
mod transport;

pub use crate::http::{Dial, Error, Http, Interrupt, Reason};
pub use app::{App, Batch, DeviceInfo, Options, State, Status};
#[cfg(feature = "archive")]
pub use archive::{Import, read_archive};
pub use connect::{Display, Met, NewDevice, read, read_digits};
pub use connecting::{Connecting, Matrix, Shown, Step, Trouble};
pub use data::{Content, Item, Items};
pub use history::{Difference, Point, Why};
pub use kybisis_core::cbor::Value;
pub use kybisis_core::replica::RecordKey;
pub use moving::Moved;
pub use recovery::{Lost, NewSheet, read_sheet};
pub use session::{Outcome, Session};
pub use steps::{Changed, Recent};
pub use transport::{Transport, default_transport};

#[cfg(all(windows, feature = "ureq"))]
use aws_lc_rs as _;
