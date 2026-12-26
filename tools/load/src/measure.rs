//! Numbers, and nothing that was not measured.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::net::Fault;

/// How long requests of one kind took, and what went wrong.
#[derive(Debug, Default)]
pub struct Times {
    micros: Vec<u32>,
    faults: BTreeMap<String, u64>,
}

impl Times {
    pub fn add<T>(&mut self, begun: Instant, result: Result<T, Fault>) -> Option<T> {
        self.add_until(begun, Instant::now(), result)
    }

    pub fn add_until<T>(
        &mut self,
        begun: Instant,
        end: Instant,
        result: Result<T, Fault>,
    ) -> Option<T> {
        match result {
            Ok(value) => {
                let micros = end.duration_since(begun).as_micros();
                self.micros.push(micros.try_into().unwrap_or(u32::MAX));
                Some(value)
            }
            Err(fault) => {
                *self.faults.entry(fault.name()).or_default() += 1;
                None
            }
        }
    }

    pub fn merge(&mut self, other: Times) {
        self.micros.extend(other.micros);
        for (name, count) in other.faults {
            *self.faults.entry(name).or_default() += count;
        }
    }

    pub fn len(&self) -> usize {
        self.micros.len()
    }

    pub fn has_faults(&self) -> bool {
        !self.faults.is_empty()
    }

    /// A row: count, rate, p50, p95, p99, longest, errors.
    pub fn row(&mut self, what: &str, time: Option<Duration>) -> String {
        self.micros.sort_unstable();
        let at = |share: f64| {
            let last = self.micros.len().checked_sub(1)?;
            Some(self.micros[(last as f64 * share).round() as usize])
        };
        let ms = |share| match at(share) {
            Some(micros) => format!("{:.1}", f64::from(micros) / 1000.0),
            None => "–".to_owned(),
        };
        let rate = time.map_or("–".to_owned(), |time| {
            format!("{:.0}", self.len() as f64 / time.as_secs_f64())
        });
        let faults: Vec<_> = self
            .faults
            .iter()
            .map(|(n, c)| format!("{c} {n}"))
            .collect();
        format!(
            "| {what} | {} | {rate} | {} | {} | {} | {} | {} |\n",
            self.len(),
            ms(0.5),
            ms(0.95),
            ms(0.99),
            ms(1.0),
            if faults.is_empty() {
                "none".to_owned()
            } else {
                faults.join(", ")
            }
        )
    }
}

pub const HEAD: &str = "| Request | Count | Per second | p50 ms | p95 ms | p99 ms | Longest ms | Errors |\n\
                        |---|---:|---:|---:|---:|---:|---:|---|\n";

/// What the system says about a process. Only on Linux.
#[derive(Clone, Copy, Debug, Default)]
struct Process {
    memory: u64,
    /// In hundredths of a second.
    processor: u64,
    /// Bytes that came from the disk and not from the system's cache.
    disk: Option<u64>,
}

fn process(id: u32) -> Option<Process> {
    let status = std::fs::read_to_string(format!("/proc/{id}/status")).ok()?;
    let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    let stat = std::fs::read_to_string(format!("/proc/{id}/stat")).ok()?;
    // The name before this can have spaces in it.
    let fields: Vec<_> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    let ticks = |n: usize| fields.get(n)?.parse::<u64>().ok();
    let io = std::fs::read_to_string(format!("/proc/{id}/io")).unwrap_or_default();
    let disk = io.lines().find_map(|l| l.strip_prefix("read_bytes: "));
    Some(Process {
        disk: disk.and_then(|n| n.parse().ok()),
        memory: kib * 1024,
        processor: ticks(11)? + ticks(12)?,
    })
}

#[derive(Debug, Default)]
struct Peaks {
    memory: Option<u64>,
    log: u64,
}

/// Looks at the server while something runs.
pub struct Watch {
    server: u32,
    before: [Option<Process>; 2],
    begun: Instant,
    peaks: Arc<Mutex<Peaks>>,
    is_over: Arc<AtomicBool>,
}

impl Watch {
    pub fn begin(server: u32, database: &Path) -> Watch {
        let peaks = Arc::new(Mutex::new(Peaks::default()));
        let is_over = Arc::new(AtomicBool::new(false));
        let mut log: PathBuf = database.to_owned();
        log.as_mut_os_string().push("-wal");
        let (seen, over) = (peaks.clone(), is_over.clone());
        std::thread::spawn(move || {
            while !over.load(Ordering::Relaxed) {
                let memory = process(server).map(|p| p.memory);
                let size = std::fs::metadata(&log).map_or(0, |m| m.len());
                {
                    let mut peaks = seen.lock().expect("nobody panics holding it");
                    peaks.memory = peaks.memory.max(memory);
                    peaks.log = peaks.log.max(size);
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        Watch {
            server,
            before: [process(server), process(std::process::id())],
            begun: Instant::now(),
            peaks,
            is_over,
        }
    }

    pub fn memory(&self) -> Option<u64> {
        process(self.server).map(|p| p.memory)
    }

    pub fn end(self) -> String {
        self.is_over.store(true, Ordering::Relaxed);
        let seconds = self.begun.elapsed().as_secs_f64();
        let now = [process(self.server), process(std::process::id())];
        let cores = |n: usize| match (self.before[n], now[n]) {
            (Some(a), Some(b)) => {
                let used = b.processor.saturating_sub(a.processor) as f64 / 100.0;
                format!("{:.1}", used / seconds)
            }
            _ => "not measured".to_owned(),
        };
        let disk = |n: Option<Process>| n.and_then(|p| p.disk);
        let read = match (disk(self.before[0]), disk(now[0])) {
            (Some(a), Some(b)) => mib(b.saturating_sub(a)),
            _ => "not measured".to_owned(),
        };
        let peaks = self.peaks.lock().expect("nobody panics holding it");
        format!(
            "\nServer: {} processor cores on average, {} of memory at most, write-ahead log up to {}, \
             {read} read from the disk. The load itself took {} cores.\n",
            cores(0),
            peaks.memory.map_or("not measured".to_owned(), mib),
            mib(peaks.log),
            cores(1),
        )
    }
}

pub fn mib(bytes: u64) -> String {
    format!("{:.0} MiB", bytes as f64 / f64::from(1 << 20))
}

/// The machine, as far as it says.
pub fn machine() -> String {
    let line = |file: &str, start: &str| {
        let text = std::fs::read_to_string(file).ok()?;
        let line = text.lines().find(|l| l.starts_with(start))?;
        Some(line.split_once(':')?.1.trim().to_owned())
    };
    let cores = std::thread::available_parallelism().map_or(0, |n| n.get());
    let model = line("/proc/cpuinfo", "model name").unwrap_or("processor not known".to_owned());
    let memory = line("/proc/meminfo", "MemTotal").unwrap_or("not known".to_owned());
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    format!(
        "{model}, {cores} cores, memory {memory}, {} {}",
        std::env::consts::OS,
        kernel.trim()
    )
}
