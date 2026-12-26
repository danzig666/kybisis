//! Deterministic simulator.
//!
//! A schedule is a plain list of [`action::Action`]s. Running it needs no random numbers, every
//! action is legal in every state, and any sublist is a schedule too. That makes a failure
//! replayable from its text form and reducible by deleting lines.
//!
//! Devices run the real `kybisis_core` client. The service in [`server`] is a model of the rules in
//! `spec/PROTOCOL.md`, not the future server. [`check`] judges the result with its own evaluation
//! of the merge definition instead of calling the merge under test.

pub mod action;
pub mod check;
pub mod moving;
pub mod reduce;
pub mod rng;
pub mod runner;
pub mod scenario;
pub mod server;
pub mod trace;
pub mod world;
