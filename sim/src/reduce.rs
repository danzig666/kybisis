//! Makes a failing schedule small.

use crate::action::Action;
use crate::runner::run;
use crate::scenario::{Bug, Scenario};

/// Deletes as many actions as possible while the same kind of violation remains. In the result,
/// no single action can be left out.
pub fn reduce(scenario: &'static Scenario, bug: Option<Bug>, actions: &[Action]) -> Vec<Action> {
    let Err(original) = run(scenario, bug, actions) else {
        return actions.to_vec();
    };
    let kind = original.kind();
    let still_fails =
        |candidate: &[Action]| run(scenario, bug, candidate).is_err_and(|v| v.kind() == kind);

    let mut current = actions.to_vec();
    let mut chunk = current.len().div_ceil(2);
    loop {
        let before = current.len();
        let mut at = 0;
        while at < current.len() {
            let mut candidate = current.clone();
            candidate.drain(at..(at + chunk).min(current.len()));
            if still_fails(&candidate) {
                current = candidate;
            } else {
                at += chunk;
            }
        }
        if chunk > 1 {
            chunk = chunk.div_ceil(2);
        } else if current.len() == before {
            return current;
        }
    }
}
