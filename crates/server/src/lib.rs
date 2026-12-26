//! The Kybisis storage service.
//!
//! It keeps encrypted batches and snapshots in order, enforces allowances and hands both back. It
//! has no code that could decrypt them.

pub mod auth;
pub mod backup;
pub mod config;
pub mod control;
pub mod files;
pub mod home_assistant;
pub mod http;
pub mod install;
pub mod limiter;
mod linger;
pub mod relay;
pub mod serve;
pub mod store;
pub mod tls;
pub mod writer;

#[cfg(windows)]
use aws_lc_rs as _;
