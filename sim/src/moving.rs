//! Every order of events while a vault moves to another service.
//!
//! The administrators follow `kybisis_core::moving`. The services are a model of section 17 of
//! `spec/PROTOCOL.md`. A request that was sent can arrive at any time, any number of times, or never,
//! so a crash and a lost answer need no events of their own: an administrator who stops there and
//! begins anew by asking both services is one of the orders.

use std::collections::{BTreeSet, HashSet, VecDeque};

use kybisis_core::ids::SnapshotId;
use kybisis_core::moving::{Destination, Source, Step, Wish, next};

/// The rules that make it safe. Without any one of them, something goes wrong.
#[derive(Clone, Copy, Debug)]
pub struct Rules {
    /// Freezing fails if something was written after the copy was made.
    pub freeze_checks_head: bool,
    /// A vault that was withdrawn cannot come back.
    pub withdrawn_for_good: bool,
    /// Only the attempt whose content is complete can be activated.
    pub activate_checks_attempt: bool,
    /// Reopening names the attempt that froze the source.
    pub unfreeze_checks_attempt: bool,
    /// The source is asked before the destination.
    pub source_first: bool,
}

pub const ALL: Rules = Rules {
    freeze_checks_head: true,
    withdrawn_for_good: true,
    activate_checks_attempt: true,
    unfreeze_checks_attempt: true,
    source_first: true,
};

/// How far the search goes.
#[derive(Clone, Copy, Debug)]
pub struct Bounds {
    /// New vaults that the first administrator tries one after the other.
    pub vaults: usize,
    pub attempts: u8,
    pub writes: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Request {
    Arrive(usize),
    /// The content of an attempt is complete: vault, attempt, and what was in the source.
    Ready(usize, u8, u8),
    Freeze(usize, u8, u8),
    Activate(usize, u8),
    Withdraw(usize),
    Unfreeze(u8),
    Forward(u8),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Place {
    #[default]
    Absent,
    /// The attempt whose content it has, and what was in the source then.
    Waiting(u8, u8),
    Active(u8, u8),
    Withdrawn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Old {
    Open,
    /// The attempt and the vault it leads to.
    Frozen(u8, usize),
    Closed(u8, usize),
}

/// What an administrator has heard since it began to look.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
struct Admin {
    source: Option<(Old, u8)>,
    destination: Option<Place>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct State {
    old: Old,
    /// Writes that the source has accepted.
    written: u8,
    new: Vec<Place>,
    /// Sent and still able to arrive.
    sent: BTreeSet<Request>,
    /// The first one has decided on the move and knows the new vault. The other one learns about it
    /// from the frozen source.
    admins: [Admin; 2],
    /// Where the first one wants to go.
    vault: usize,
    attempts: u8,
}

/// Attempts begin with 1. 0 is the empty snapshot of a new vault.
fn op(attempt: u8) -> SnapshotId {
    SnapshotId([attempt; 16])
}

fn seen(place: Place) -> Destination {
    match place {
        Place::Absent | Place::Withdrawn => Destination::Absent,
        Place::Waiting(attempt, _) => Destination::Waiting(op(attempt)),
        Place::Active(attempt, _) => Destination::Active(op(attempt)),
    }
}

impl State {
    fn begin(bounds: Bounds) -> State {
        State {
            old: Old::Open,
            written: 0,
            new: vec![Place::Absent; bounds.vaults],
            sent: BTreeSet::new(),
            admins: [Admin::default(); 2],
            vault: 0,
            attempts: 0,
        }
    }

    fn arrive(&mut self, request: Request, rules: Rules) {
        match request {
            Request::Arrive(v) => {
                let returns = self.new[v] == Place::Withdrawn && !rules.withdrawn_for_good;
                if self.new[v] == Place::Absent || returns {
                    self.new[v] = Place::Waiting(0, 0);
                }
            }
            Request::Ready(v, attempt, content) => {
                if let Place::Waiting(..) = self.new[v] {
                    self.new[v] = Place::Waiting(attempt, content);
                }
            }
            Request::Freeze(v, attempt, head) => {
                if self.old == Old::Open && (head == self.written || !rules.freeze_checks_head) {
                    self.old = Old::Frozen(attempt, v);
                }
            }
            Request::Activate(v, attempt) => {
                if let Place::Waiting(ready, content) = self.new[v]
                    && (ready == attempt || !rules.activate_checks_attempt)
                {
                    self.new[v] = Place::Active(ready, content);
                }
            }
            Request::Withdraw(v) => {
                if let Place::Waiting(..) = self.new[v] {
                    self.new[v] = Place::Withdrawn;
                }
            }
            Request::Unfreeze(attempt) => {
                if let Old::Frozen(present, _) = self.old
                    && (present == attempt || !rules.unfreeze_checks_attempt)
                {
                    self.old = Old::Open;
                }
            }
            Request::Forward(attempt) => {
                if let Old::Frozen(present, v) = self.old
                    && present == attempt
                {
                    self.old = Old::Closed(attempt, v);
                }
            }
        }
    }

    /// The vault that an administrator means, given what the source told.
    fn target(&self, admin: usize, old: Old) -> Option<usize> {
        match old {
            Old::Frozen(_, v) | Old::Closed(_, v) => Some(v),
            Old::Open => (admin == 0).then_some(self.vault),
        }
    }

    /// Does what follows from what the administrator has heard, and forgets that. `None` if there is
    /// nothing to do.
    fn act(&mut self, admin: usize, wish: Wish, bounds: Bounds) -> Option<Step> {
        let Admin {
            source: Some((old, head)),
            destination: Some(place),
        } = self.admins[admin]
        else {
            return None;
        };
        let v = self.target(admin, old)?;
        let source = match old {
            Old::Open => Source::Open,
            Old::Frozen(attempt, _) => Source::Frozen(op(attempt)),
            Old::Closed(..) => Source::Closed,
        };
        let step = next(wish, source, seen(place));
        self.admins[admin] = Admin::default();
        let first = |op: SnapshotId| op.0[0];
        match step {
            Step::Arrive if place == Place::Withdrawn => {
                // The service says that this one cannot come back. Another one can.
                if self.vault == v && v + 1 < bounds.vaults {
                    self.vault += 1;
                }
            }
            Step::Arrive => {
                self.sent.insert(Request::Arrive(v));
            }
            Step::Copy => {
                if self.attempts < bounds.attempts {
                    self.attempts += 1;
                    self.sent.insert(Request::Ready(v, self.attempts, head));
                    self.sent.insert(Request::Freeze(v, self.attempts, head));
                }
            }
            Step::Activate(a) => {
                self.sent.insert(Request::Activate(v, first(a)));
            }
            Step::Forward(a) => {
                self.sent.insert(Request::Forward(first(a)));
            }
            Step::Withdraw => {
                self.sent.insert(Request::Withdraw(v));
            }
            Step::Unfreeze(a) => {
                self.sent.insert(Request::Unfreeze(first(a)));
            }
            Step::Moved | Step::Stayed => {}
        }
        Some(step)
    }

    fn successors(&self, rules: Rules, bounds: Bounds) -> Vec<(String, State)> {
        let mut all = Vec::new();
        let mut add = |what: String, change: &dyn Fn(&mut State)| {
            let mut next = self.clone();
            change(&mut next);
            if next != *self {
                all.push((what, next));
            }
        };
        if self.old == Old::Open && self.written < bounds.writes {
            add("a device writes".to_owned(), &|s| s.written += 1);
        }
        for request in &self.sent {
            add(format!("{request:?} arrives"), &|s| {
                s.arrive(*request, rules)
            });
        }
        for v in 0..self.new.len() {
            if let Place::Waiting(..) = self.new[v] {
                add(format!("vault {v} waited for too long"), &|s| {
                    s.new[v] = Place::Withdrawn;
                });
            }
        }
        for n in 0..2 {
            let admin = self.admins[n];
            if admin.source.is_none() && (admin.destination.is_some() || rules.source_first) {
                add(format!("administrator {n} asks the source"), &|s| {
                    s.admins[n].source = Some((s.old, s.written));
                });
            }
            if admin.destination.is_none() {
                let v = match admin.source {
                    Some((old, _)) => self.target(n, old),
                    // Only without the rule. It has heard about the vault earlier.
                    None if !rules.source_first => Some(self.vault),
                    None => None,
                };
                if let Some(v) = v {
                    add(format!("administrator {n} asks about vault {v}"), &|s| {
                        s.admins[n].destination = Some(s.new[v]);
                    });
                }
            }
        }
        for n in 0..2 {
            for wish in [Wish::Move, Wish::Stay] {
                let mut next = self.clone();
                if let Some(step) = next.act(n, wish, bounds) {
                    all.push((format!("administrator {n}: {step:?}"), next));
                }
            }
        }
        all
    }

    fn wrong(&self) -> Option<&'static str> {
        let active: Vec<u8> = self
            .new
            .iter()
            .filter_map(|p| match p {
                Place::Active(_, content) => Some(*content),
                _ => None,
            })
            .collect();
        if active.len() + usize::from(self.old == Old::Open) > 1 {
            return Some("two vaults take writes");
        }
        if active.iter().any(|content| *content != self.written) {
            return Some("the new vault lacks what the old one had accepted");
        }
        if matches!(self.old, Old::Closed(..)) && active.is_empty() {
            return Some("the old vault leads nowhere");
        }
        None
    }

    /// Nothing is on its way any more, and one administrator goes on alone. Does that end with exactly
    /// one vault that takes writes?
    fn can_end(&self, admin: usize, wish: Wish, rules: Rules, bounds: Bounds) -> bool {
        let mut state = self.clone();
        state.admins = [Admin::default(); 2];
        // It is not held back by how far the search goes.
        let bounds = Bounds {
            attempts: state.attempts + 9,
            vaults: state.new.len() + 1,
            ..bounds
        };
        state.new.push(Place::Absent);
        for _ in 0..30 {
            state.sent.clear();
            let source = (state.old, state.written);
            let Some(v) = state.target(admin, state.old) else {
                // The other administrator sees an open vault, and needs nothing else.
                return state.old == Old::Open;
            };
            state.admins[admin] = Admin {
                source: Some(source),
                destination: Some(state.new[v]),
            };
            match state.act(admin, wish, bounds) {
                Some(Step::Moved) => return state.wrong().is_none(),
                Some(Step::Stayed) => return state.old == Old::Open,
                _ => {}
            }
            // In the order in which they are sent.
            for request in state.sent.clone() {
                state.arrive(request, rules);
            }
        }
        false
    }
}

#[derive(Debug)]
pub struct Found {
    pub states: usize,
    /// What went wrong, and the events that led there.
    pub problem: Option<(String, Vec<String>)>,
}

/// Goes through all states within the bounds, the ones with the fewest events first.
pub fn explore(rules: Rules, bounds: Bounds) -> Found {
    let begin = State::begin(bounds);
    let mut known = HashSet::from([begin.clone()]);
    // Each state with the event that led there and the place of the one before.
    let mut all: Vec<(usize, String)> = vec![(0, String::new())];
    let mut open = VecDeque::from([(0, begin)]);
    while let Some((n, state)) = open.pop_front() {
        let stuck = || {
            let ends = (0..2).all(|admin| {
                [Wish::Move, Wish::Stay]
                    .iter()
                    .all(|wish| state.can_end(admin, *wish, rules, bounds))
            });
            (!ends).then_some("an administrator cannot finish")
        };
        if let Some(problem) = state.wrong().or_else(stuck) {
            let mut events = Vec::new();
            let mut at = n;
            while at != 0 {
                events.push(all[at].1.clone());
                at = all[at].0;
            }
            events.reverse();
            return Found {
                states: known.len(),
                problem: Some((problem.to_owned(), events)),
            };
        }
        for (event, next) in state.successors(rules, bounds) {
            if known.insert(next.clone()) {
                all.push((n, event));
                open.push_back((all.len() - 1, next));
            }
        }
    }
    Found {
        states: known.len(),
        problem: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMALL: Bounds = Bounds {
        vaults: 2,
        attempts: 2,
        writes: 1,
    };

    #[test]
    fn a_vault_never_takes_writes_in_two_places() {
        let found = explore(ALL, SMALL);
        println!("{} states", found.states);
        assert!(found.problem.is_none(), "{:#?}", found.problem);
    }

    #[test]
    fn every_rule_is_needed() {
        for (name, rules) in [
            (
                "head",
                Rules {
                    freeze_checks_head: false,
                    ..ALL
                },
            ),
            (
                "withdrawn",
                Rules {
                    withdrawn_for_good: false,
                    ..ALL
                },
            ),
            (
                "activate",
                Rules {
                    activate_checks_attempt: false,
                    ..ALL
                },
            ),
            (
                "unfreeze",
                Rules {
                    unfreeze_checks_attempt: false,
                    ..ALL
                },
            ),
            (
                "order",
                Rules {
                    source_first: false,
                    ..ALL
                },
            ),
        ] {
            let found = explore(rules, SMALL);
            println!("{name}: {} states, {:#?}", found.states, found.problem);
            assert!(
                found.problem.is_some(),
                "nothing goes wrong without: {name}"
            );
        }
    }
}
