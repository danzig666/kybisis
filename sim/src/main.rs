use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use kybisis_sim::action::Action;
use kybisis_sim::reduce::reduce;
use kybisis_sim::runner::{run, run_all, run_seeds};
use kybisis_sim::scenario::{Bug, SCENARIOS, Scenario};
use kybisis_sim::trace::Trace;

const USAGE: &str = "\
usage: kybisis-sim random [--schedules N] [--seed N] [--scenario NAME] [--threads N]
       kybisis-sim exhaustive [--depth N] [--threads N]
       kybisis-sim bugs [--schedules N] [--seed N] [--threads N] [--save DIR]
       kybisis-sim replay FILE...

random      runs N schedules, divided over the scenarios
exhaustive  runs every schedule of N actions in a two-device world
bugs        breaks one rule at a time and shows the shortest schedule that exposes it
replay      runs recorded traces and prints what they do";

struct Options {
    schedules: u64,
    seed: u64,
    scenario: Option<String>,
    threads: usize,
    depth: u32,
    save: Option<String>,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((command, rest)) = args.split_first() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let result = match command.as_str() {
        "replay" => replay(rest),
        name => match parse(rest) {
            Ok(options) => match name {
                "random" => random(&options),
                "exhaustive" => exhaustive(&options),
                "bugs" => bugs(&options),
                _ => Err(USAGE.to_owned()),
            },
            Err(error) => Err(format!("{error}\n{USAGE}")),
        },
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(2)
        }
    }
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        schedules: 90_000,
        seed: 1,
        scenario: None,
        threads: std::thread::available_parallelism().map_or(1, usize::from),
        depth: 5,
        save: None,
    };
    let mut args = args.iter();
    while let Some(name) = args.next() {
        let value = args.next().ok_or_else(|| format!("{name} needs a value"))?;
        let number = || {
            value
                .replace('_', "")
                .parse::<u64>()
                .map_err(|_| format!("{name} needs a number"))
        };
        match name.as_str() {
            "--schedules" => options.schedules = number()?,
            "--seed" => options.seed = number()?,
            "--threads" => options.threads = number()? as usize,
            "--depth" => options.depth = number()? as u32,
            "--scenario" => options.scenario = Some(value.clone()),
            "--save" => options.save = Some(value.clone()),
            _ => return Err(format!("unknown option {name}")),
        }
    }
    Ok(options)
}

fn random(options: &Options) -> Result<bool, String> {
    let scenarios: Vec<&'static Scenario> = match &options.scenario {
        Some(name) => vec![Scenario::named(name).ok_or("unknown scenario")?],
        None => SCENARIOS.iter().collect(),
    };
    let each = options.schedules.div_ceil(scenarios.len() as u64);
    let mut clean = true;
    println!(
        "{:<18}{:>12}{:>10}{:>9}",
        "scenario", "schedules", "failures", "seconds"
    );
    for scenario in scenarios {
        let start = Instant::now();
        let (failures, total) =
            run_seeds(scenario, None, options.seed, each, options.threads, false);
        println!(
            "{:<18}{each:>12}{total:>10}{:>9.1}",
            scenario.name,
            start.elapsed().as_secs_f32()
        );
        if let Some(first) = failures.first() {
            clean = false;
            let actions = reduce(scenario, None, &scenario.generate(first.seed));
            let violation = run(scenario, None, &actions).err();
            let trace = Trace {
                scenario,
                bug: None,
                seed: Some(first.seed),
                violation: violation.map(|v| v.kind()),
                actions,
            };
            save(
                "sim/failures",
                &format!("{}-{}", scenario.name, first.seed),
                &trace,
            )?;
            println!("{}", trace.to_text());
        }
    }
    Ok(clean)
}

fn exhaustive(options: &Options) -> Result<bool, String> {
    use Action::*;
    let worlds: [(&str, &str, &[Action]); 3] = [
        (
            "edits",
            "faults",
            &[
                Put(0, 0, 0, 1),
                Put(1, 0, 0, 2),
                Delete(0, 0),
                Delete(1, 0),
                Go(0),
                Go(1),
                Lose(0),
                Compact(0),
            ],
        ),
        (
            "restore",
            "restore",
            &[
                Put(0, 0, 0, 1),
                Put(1, 0, 0, 2),
                Delete(1, 0),
                Go(0),
                Go(1),
                Compact(0),
                Backup,
                Restore,
            ],
        ),
        (
            "removal",
            "removal-restore",
            &[
                Put(0, 0, 0, 1),
                Put(1, 0, 0, 2),
                Go(0),
                Go(1),
                Lose(0),
                Remove(0, 1),
                Backup,
                Restore,
            ],
        ),
    ];
    let mut clean = true;
    for (name, scenario, alphabet) in worlds {
        let scenario = Scenario::named(scenario).ok_or("unknown scenario")?;
        let start = Instant::now();
        match run_all(scenario, None, alphabet, options.depth, options.threads) {
            Ok(ran) => println!(
                "{name:<10}{ran:>12} schedules of {} actions, no failures, {:.1} s",
                options.depth,
                start.elapsed().as_secs_f32()
            ),
            Err((actions, violation)) => {
                clean = false;
                let trace = Trace {
                    scenario,
                    bug: None,
                    seed: None,
                    violation: Some(violation.kind()),
                    actions: reduce(scenario, None, &actions),
                };
                save("sim/failures", &format!("exhaustive-{name}"), &trace)?;
                println!("{name}: {violation}\n{}", trace.to_text());
            }
        }
    }
    Ok(clean)
}

fn bugs(options: &Options) -> Result<bool, String> {
    let mut all_found = true;
    for bug in Bug::DETECTABLE {
        let scenario = bug.scenario();
        let (failures, _) = run_seeds(
            scenario,
            Some(bug),
            options.seed,
            options.schedules,
            options.threads,
            true,
        );
        let Some(first) = failures.first() else {
            println!("{:<22}{:<18}NOT FOUND", bug.name(), scenario.name);
            all_found = false;
            continue;
        };
        let actions = reduce(scenario, Some(bug), &scenario.generate(first.seed));
        let violation = run(scenario, Some(bug), &actions).err();
        let trace = Trace {
            scenario,
            bug: Some(bug),
            seed: Some(first.seed),
            violation: violation.map(|v| v.kind()),
            actions,
        };
        println!(
            "{:<22}{:<18}{} after {} actions",
            bug.name(),
            scenario.name,
            trace.violation.as_deref().unwrap_or("?"),
            trace.actions.len()
        );
        if let Some(dir) = &options.save {
            save(dir, &bug.name(), &trace)?;
        }
    }
    Ok(all_found)
}

fn replay(files: &[String]) -> Result<bool, String> {
    let mut clean = true;
    for file in files {
        let text = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
        let trace = Trace::parse(&text).map_err(|e| format!("{file}: {e}"))?;
        match run(trace.scenario, trace.bug, &trace.actions) {
            Ok(()) => println!("{file}: passes"),
            Err(violation) => {
                clean = false;
                println!("{file}: {violation}");
            }
        }
    }
    Ok(clean)
}

fn save(dir: &str, name: &str, trace: &Trace) -> Result<(), String> {
    let path = Path::new(dir).join(format!("{name}.trace"));
    std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&path, trace.to_text()))
        .map_err(|e| format!("{}: {e}", path.display()))
}
