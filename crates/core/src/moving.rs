//! Moving a vault to another service (`spec/PROTOCOL.md`, section 17).
//!
//! The two services do not talk to each other. An administrator asks both and does the next step.
//! What to do follows from the two answers alone, so another administrator can go on after a crash,
//! and it does not matter how many try at the same time.
//!
//! The simulator goes through every order of events, see `sim/src/moving.rs`.

use crate::ids::OpId;

/// What the service that has the vault says about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// It takes writes.
    Open,
    /// It takes no writes, until this attempt succeeded or was given up.
    Frozen(OpId),
    /// It has published where the vault is now.
    Closed,
}

/// What the other service says about the new vault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Destination {
    /// It never came, waited for too long, or was withdrawn.
    Absent,
    /// It takes no writes yet. The attempt whose content is complete, if there is one.
    Waiting(Option<OpId>),
    /// It takes writes. That is final.
    Active(OpId),
}

/// What the user wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wish {
    Move,
    Stay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Announce the new vault to the other service. Only the device that has decided on the move can
    /// do that.
    Arrive,
    /// Copy the content for a new attempt, and freeze the source if nothing was written since.
    Copy,
    Activate(OpId),
    /// Close the source, which then tells every device where to go.
    Forward(OpId),
    /// Give the new vault up for good.
    Withdraw,
    Unfreeze(OpId),
    /// The vault has moved.
    Moved,
    /// The vault is where it was, and the new one is gone.
    Stayed,
}

/// The next step. The source has to be asked **before** the destination: a new vault that was not there
/// before the source was frozen can be there now.
pub fn next(wish: Wish, source: Source, destination: Destination) -> Step {
    match (source, destination) {
        (Source::Closed, _) => Step::Moved,
        // Also if the source is open, because its service was restored from a backup.
        (_, Destination::Active(attempt)) => Step::Forward(attempt),
        (Source::Frozen(attempt), Destination::Waiting(Some(ready)))
            if ready == attempt && wish == Wish::Move =>
        {
            Step::Activate(attempt)
        }
        // Without this, a late request could still activate it after the source is open again.
        (Source::Frozen(_), Destination::Waiting(_)) => Step::Withdraw,
        (Source::Frozen(attempt), Destination::Absent) => Step::Unfreeze(attempt),
        (Source::Open, Destination::Waiting(_)) if wish == Wish::Move => Step::Copy,
        (Source::Open, Destination::Waiting(_)) => Step::Withdraw,
        (Source::Open, Destination::Absent) if wish == Wish::Move => Step::Arrive,
        (Source::Open, Destination::Absent) => Step::Stayed,
    }
}
