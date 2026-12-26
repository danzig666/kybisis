//! Random and recorded schedules. CI runs many more through the command line tool.

use kybisis_sim::action::Action;
use kybisis_sim::reduce::reduce;
use kybisis_sim::runner::{run, run_all, run_seeds};
use kybisis_sim::scenario::{Bug, SCENARIOS, Scenario};
use kybisis_sim::trace::Trace;

#[test]
fn every_scenario_holds() {
    for scenario in &SCENARIOS {
        let (failures, _) = run_seeds(scenario, None, 1, 3000, 4, true);
        assert!(failures.is_empty(), "{}: {failures:?}", scenario.name);
    }
}

#[test]
fn every_short_schedule_holds() {
    use Action::*;
    let alphabet = [Put(0, 0, 0, 1), Delete(1, 0), Go(0), Go(1), Backup, Restore];
    let scenario = Scenario::named("restore").unwrap();
    assert_eq!(run_all(scenario, None, &alphabet, 5, 4), Ok(6u64.pow(5)));
}

/// Each recorded trace fails with the bug it names, in the way it says, and passes without it.
#[test]
fn recorded_traces_still_tell_right_from_wrong() {
    let mut count = 0;
    for entry in std::fs::read_dir("regressions").unwrap() {
        let path = entry.unwrap().path();
        let name = path.display();
        let trace = Trace::parse(&std::fs::read_to_string(&path).unwrap()).expect("a valid trace");
        assert_eq!(run(trace.scenario, None, &trace.actions), Ok(()), "{name}");
        if trace.bug.is_some() {
            let got = run(trace.scenario, trace.bug, &trace.actions);
            let kind = got.err().map(|v| v.kind());
            assert_eq!(kind, trace.violation, "{name}");
        }
        count += 1;
    }
    assert!(count > 7);
}

#[test]
fn traces_survive_their_text_form() {
    let scenario = Scenario::named("everything").unwrap();
    let trace = Trace {
        scenario,
        bug: Some(Bug::ReuseReplicaId),
        seed: Some(7),
        violation: Some("Missing".to_owned()),
        actions: (0..50).flat_map(|seed| scenario.generate(seed)).collect(),
    };
    let back = Trace::parse(&trace.to_text()).unwrap();
    assert_eq!(back.actions, trace.actions);
    assert_eq!((back.bug, back.seed), (trace.bug, trace.seed));
    assert!(Trace::parse("kybisis-trace 1\nscenario normal\n---\nfly 1\n").is_err());
    assert!(Trace::parse("kybisis-trace 1\nscenario normal\n---\ngo 1 2\n").is_err());
}

/// The same seed gives the same schedule on every platform.
#[test]
fn the_generator_is_fixed() {
    let text: Vec<String> = Scenario::named("everything")
        .unwrap()
        .generate(1)
        .iter()
        .take(6)
        .map(Action::to_string)
        .collect();
    assert_eq!(
        text.join(", "),
        "recreate 3 0 0 3, go 1, go 2, compact 2, go 0, patch 0 1 1 2"
    );
}

#[test]
fn a_reduced_trace_has_nothing_to_spare() {
    let (bug, scenario) = (Bug::ReuseReplicaId, Bug::ReuseReplicaId.scenario());
    let (failures, _) = run_seeds(scenario, Some(bug), 1, 20_000, 4, true);
    let actions = scenario.generate(failures[0].seed);
    let kind = |a: &[Action]| run(scenario, Some(bug), a).err().map(|v| v.kind());
    let small = reduce(scenario, Some(bug), &actions);
    assert!(small.len() < actions.len());
    assert_eq!(kind(&small), kind(&actions));
    for skip in 0..small.len() {
        let mut fewer = small.clone();
        fewer.remove(skip);
        assert_ne!(kind(&fewer), kind(&small));
    }
}
