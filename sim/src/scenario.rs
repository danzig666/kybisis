//! The fault matrix: which actions a schedule may contain and how often.

use crate::action::Action;
use crate::rng::Rng;

/// Rules that can be broken on purpose, to show that the checks notice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bug {
    /// The service accepts any cursor in the right numeric range.
    SkipCursorValidation,
    /// Snapshots include edits still in the outbox.
    PendingInSnapshot,
    /// The service replaces a vault it has never heard of.
    ReplaceUnknownSource,
    /// Sending a request counts as having it accepted.
    AcceptOnSend,
    /// The device does not notice that the service was restored.
    IgnoreRestoreId,
    /// A restored service is writable at once.
    ReopenAfterRestore,
    /// Stamps from the future are rewritten on arrival instead of held.
    ClampFutureStamps,
    /// A restored device keeps its old identity as an author.
    ReuseReplicaId,
    /// The retry check covers the read cursor as well as the content.
    DigestCoversCursor,
    /// Every attempt at a removal prepares a different successor.
    NewSuccessorPerAttempt,
    /// Compaction prunes entries that the reader of a pinned snapshot still needs. This costs
    /// progress, not data.
    PruneIgnoresPins,
}

impl Bug {
    /// The bugs random schedules expose. `tests/service.rs` covers the others, and says why each
    /// one needs a schedule of its own.
    pub const DETECTABLE: [Bug; 7] = [
        Bug::PendingInSnapshot,
        Bug::ReplaceUnknownSource,
        Bug::AcceptOnSend,
        Bug::IgnoreRestoreId,
        Bug::ClampFutureStamps,
        Bug::ReuseReplicaId,
        Bug::NewSuccessorPerAttempt,
    ];

    pub fn name(self) -> String {
        format!("{self:?}")
    }

    pub fn from_name(name: &str) -> Option<Bug> {
        Self::DETECTABLE
            .into_iter()
            .chain([
                Bug::SkipCursorValidation,
                Bug::ReopenAfterRestore,
                Bug::DigestCoversCursor,
                Bug::PruneIgnoresPins,
            ])
            .find(|b| b.name() == name)
    }

    /// The scenario most likely to expose it.
    pub fn scenario(self) -> &'static Scenario {
        let name = match self {
            Bug::SkipCursorValidation | Bug::IgnoreRestoreId => "restore",
            Bug::ReplaceUnknownSource | Bug::ReopenAfterRestore | Bug::NewSuccessorPerAttempt => {
                "removal-restore"
            }
            Bug::ClampFutureStamps => "clocks",
            Bug::ReuseReplicaId => "clones",
            _ => "faults",
        };
        Scenario::named(name).expect("scenario exists")
    }
}

#[derive(Debug)]
pub struct Scenario {
    pub name: &'static str,
    pub devices: usize,
    /// Devices `0..admins` are administrators.
    pub admins: usize,
    /// Every transition reaches the off-host journal at once. Otherwise only a backup copies
    /// them, which one administrator can repair and two that disagree cannot.
    pub journal_current: bool,
    pub removal: bool,
    pub restore: bool,
    pub clones: bool,
    faults: u64,
    clocks: u64,
}

const BASE: Scenario = Scenario {
    name: "normal",
    devices: 3,
    admins: 1,
    journal_current: true,
    removal: false,
    restore: false,
    clones: false,
    faults: 0,
    clocks: 0,
};

pub const SCENARIOS: [Scenario; 9] = [
    BASE,
    Scenario {
        name: "faults",
        faults: 10,
        ..BASE
    },
    Scenario {
        name: "clocks",
        faults: 4,
        clocks: 10,
        ..BASE
    },
    Scenario {
        name: "clones",
        faults: 6,
        clones: true,
        ..BASE
    },
    Scenario {
        name: "restore",
        faults: 6,
        restore: true,
        ..BASE
    },
    Scenario {
        name: "removal",
        removal: true,
        ..BASE
    },
    Scenario {
        name: "removal-faults",
        devices: 4,
        admins: 2,
        removal: true,
        faults: 10,
        ..BASE
    },
    Scenario {
        name: "removal-restore",
        devices: 4,
        removal: true,
        restore: true,
        faults: 6,
        journal_current: false,
        ..BASE
    },
    Scenario {
        name: "everything",
        devices: 4,
        admins: 2,
        removal: true,
        restore: true,
        clones: true,
        faults: 6,
        clocks: 3,
        ..BASE
    },
];

impl Scenario {
    pub fn named(name: &str) -> Option<&'static Scenario> {
        SCENARIOS.iter().find(|s| s.name == name)
    }

    /// The schedule for a seed.
    pub fn generate(&self, seed: u64) -> Vec<Action> {
        let mut rng = Rng::new(seed);
        let length = 20 + rng.below(100);
        (0..length).map(|_| self.pick(&mut rng)).collect()
    }

    fn pick(&self, rng: &mut Rng) -> Action {
        let when = |on: bool, weight: u64| if on { weight } else { 0 };
        let weights = [
            100,
            22,
            4,
            self.faults,
            self.faults,
            self.clocks,
            when(self.removal, 3),
            when(self.restore, 5),
            when(self.clones, 4),
        ];
        let mut at = rng.below(weights.iter().sum());
        let mut group = 0;
        while at >= weights[group] {
            at -= weights[group];
            group += 1;
        }
        let d = rng.below(self.devices as u64) as u8;
        let r = rng.below(2) as u8;
        let f = rng.below(2) as u8;
        let v = rng.below(4) as u8;
        match group {
            0 => Action::Go(d),
            1 => match rng.below(8) {
                0..=2 => Action::Put(d, r, f, v),
                3 => Action::Patch(d, r, f, v),
                4 => Action::Clear(d, r, f),
                5 | 6 => Action::Delete(d, r),
                _ => Action::Recreate(d, r, f, v),
            },
            2 => Action::Compact(d),
            3 => match rng.below(3) {
                0 => Action::Lose(d),
                1 => Action::Copy(d),
                _ => Action::Crash(d),
            },
            4 => match rng.below(2) {
                0 => Action::ArriveLate,
                _ => Action::Tick(rng.below(900) as u16),
            },
            5 => match rng.below(3) {
                0 => Action::Rogue(d),
                _ => Action::Clock(d, v),
            },
            6 => Action::Remove(rng.below(self.admins as u64) as u8, d),
            7 => match rng.below(2) {
                0 => Action::Backup,
                _ => Action::Restore,
            },
            _ => match rng.below(2) {
                0 => Action::SaveLocal(d),
                _ => Action::LoadLocal(d),
            },
        }
    }
}
