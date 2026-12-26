//! The text form of a failure: enough to run it again without the generator.

use std::fmt::Write;

use crate::action::Action;
use crate::scenario::{Bug, Scenario};

/// Raise when an action changes meaning, so old traces are not misread.
pub const FORMAT: u32 = 1;

#[derive(Clone, Debug)]
pub struct Trace {
    pub scenario: &'static Scenario,
    pub bug: Option<Bug>,
    pub seed: Option<u64>,
    /// The violation it produced when it was recorded.
    pub violation: Option<String>,
    pub actions: Vec<Action>,
}

impl Trace {
    pub fn to_text(&self) -> String {
        let mut out = format!("kybisis-trace {FORMAT}\nscenario {}\n", self.scenario.name);
        if let Some(bug) = self.bug {
            let _ = writeln!(out, "bug {}", bug.name());
        }
        if let Some(seed) = self.seed {
            let _ = writeln!(out, "seed {seed}");
        }
        if let Some(violation) = &self.violation {
            let _ = writeln!(out, "violation {violation}");
        }
        out.push_str("---\n");
        for action in &self.actions {
            let _ = writeln!(out, "{action}");
        }
        out
    }

    pub fn parse(text: &str) -> Result<Trace, String> {
        let (head, body) = text.split_once("---\n").ok_or("no --- line")?;
        let mut lines = head.lines();
        if lines.next() != Some(&format!("kybisis-trace {FORMAT}")) {
            return Err(format!("not a version {FORMAT} trace"));
        }
        let (mut scenario, mut bug, mut seed, mut violation) = (None, None, None, None);
        for line in lines.filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let (name, value) = line.split_once(' ').ok_or("bad header line")?;
            match name {
                "scenario" => scenario = Scenario::named(value),
                "bug" => bug = Some(Bug::from_name(value).ok_or("unknown bug")?),
                "seed" => seed = Some(value.parse().map_err(|_| "bad seed")?),
                "violation" => violation = Some(value.to_owned()),
                _ => return Err(format!("unknown header {name:?}")),
            }
        }
        let actions = body
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
            .map(str::parse)
            .collect::<Result<_, _>>()?;
        Ok(Trace {
            scenario: scenario.ok_or("unknown or missing scenario")?,
            bug,
            seed,
            violation,
            actions,
        })
    }
}
