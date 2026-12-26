//! The Kybisis storage service.
//!
//! It keeps encrypted batches and snapshots in order, enforces allowances and hands both back. It
//! has no code that could decrypt them.

pub mod store;
pub mod writer;
