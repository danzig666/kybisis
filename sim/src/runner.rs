//! Running schedules: one, many at random, or all short ones.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::action::Action;
use crate::check::Violation;
use crate::scenario::{Bug, Scenario};
use crate::world::World;

/// Runs a schedule, then stops the faults and checks where everything ended up.
pub fn run(
    scenario: &'static Scenario,
    bug: Option<Bug>,
    actions: &[Action],
) -> Result<(), Violation> {
    let mut world = World::new(scenario, bug);
    for action in actions {
        world.step(*action)?;
    }
    world.finish()
}

#[derive(Clone, Debug)]
pub struct Failure {
    pub seed: u64,
    pub violation: Violation,
}

/// Runs the schedules of `count` consecutive seeds. Stops early at the first failure if asked;
/// otherwise returns up to 100 of them, lowest seeds first, and the total.
pub fn run_seeds(
    scenario: &'static Scenario,
    bug: Option<Bug>,
    first_seed: u64,
    count: u64,
    threads: usize,
    stop_at_first: bool,
) -> (Vec<Failure>, u64) {
    const CHUNK: u64 = 256;
    let next = AtomicU64::new(0);
    let total = AtomicU64::new(0);
    let stop = AtomicBool::new(false);
    let failures = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..threads.max(1) {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let start = next.fetch_add(CHUNK, Ordering::Relaxed);
                    if start >= count {
                        break;
                    }
                    for n in start..(start + CHUNK).min(count) {
                        let seed = first_seed.wrapping_add(n);
                        let Err(violation) = run(scenario, bug, &scenario.generate(seed)) else {
                            continue;
                        };
                        total.fetch_add(1, Ordering::Relaxed);
                        failures
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(Failure { seed, violation });
                        if stop_at_first {
                            stop.store(true, Ordering::Relaxed);
                            return;
                        }
                    }
                }
            });
        }
    });
    let mut failures = failures
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    failures.sort_by_key(|f| f.seed);
    failures.truncate(100);
    (failures, total.into_inner())
}

/// Runs every schedule of exactly `depth` actions from `alphabet`. Shorter ones are covered too,
/// because an action that does not apply does nothing. Returns how many ran.
pub fn run_all(
    scenario: &'static Scenario,
    bug: Option<Bug>,
    alphabet: &[Action],
    depth: u32,
    threads: usize,
) -> Result<u64, (Vec<Action>, Violation)> {
    let next = AtomicU64::new(0);
    let ran = AtomicU64::new(0);
    let failure = Mutex::new(None);
    let size = alphabet.len() as u64;
    // Threads take whole subtrees below the first two actions.
    let split = depth.min(2);
    std::thread::scope(|scope| {
        for _ in 0..threads.max(1) {
            scope.spawn(|| {
                loop {
                    let mut n = next.fetch_add(1, Ordering::Relaxed);
                    if n >= size.pow(split) {
                        return;
                    }
                    let mut path = Vec::new();
                    for _ in 0..split {
                        path.push(alphabet[(n % size) as usize]);
                        n /= size;
                    }
                    let mut world = World::new(scenario, bug);
                    let start = path.iter().try_for_each(|a| world.step(*a));
                    let result = match start {
                        Ok(()) => explore(&world, alphabet, depth - split, &mut path, &ran),
                        Err(violation) => Err(violation),
                    };
                    if let Err(violation) = result {
                        *failure.lock().unwrap_or_else(PoisonError::into_inner) =
                            Some((path, violation));
                        next.store(size.pow(split), Ordering::Relaxed);
                        return;
                    }
                }
            });
        }
    });
    match failure.into_inner().unwrap_or_else(PoisonError::into_inner) {
        Some(failure) => Err(failure),
        None => Ok(ran.into_inner()),
    }
}

fn explore(
    world: &World,
    alphabet: &[Action],
    depth: u32,
    path: &mut Vec<Action>,
    ran: &AtomicU64,
) -> Result<(), Violation> {
    if depth == 0 {
        ran.fetch_add(1, Ordering::Relaxed);
        return world.clone().finish();
    }
    for action in alphabet {
        path.push(*action);
        let mut next = world.clone();
        next.step(*action)?;
        explore(&next, alphabet, depth - 1, path, ran)?;
        path.pop();
    }
    Ok(())
}
