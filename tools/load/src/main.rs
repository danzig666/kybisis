//! Fills a service with vaults, loads it over the network, and reports what it measured.
//!
//! Server and load run on the same machine and share it, so a server with a machine of its own does
//! better. Nothing in the report is an estimate.

mod measure;
mod net;
mod vaults;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use kybisis_core::ids::{OpId, SnapshotId};
use kybisis_core::quota::MIB;
use kybisis_core::sync::Cursor;
use kybisis_core::wire::{Append, Page, Snapshot, to_text};
use kybisis_server::http::{now_ms, random};
use kybisis_server::store::{self, Identity, Limits};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::crypto::aws_lc_rs::default_provider;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use measure::{HEAD, Times, Watch, machine, mib};
use net::{Connection, Fault, Network};
use vaults::{CELL, CHANGE, LARGE_BYTES, Vault, noise};

type Failure = Box<dyn std::error::Error + Send + Sync>;

#[derive(Parser)]
struct Options {
    /// The `kybisis` program to test
    #[arg(long)]
    server: PathBuf,
    /// Directory for the database. One that was filled before with the same number is used again
    #[arg(long)]
    dir: PathBuf,
    #[arg(long, default_value_t = 10_000)]
    vaults: u64,
    /// Devices that wait for news at the same time. Several numbers are tried one after the other
    #[arg(long, value_delimiter = ',', default_value = "1000")]
    waiters: Vec<u64>,
    /// Devices that ask at the same time, without a pause
    #[arg(long, default_value_t = 64)]
    busy: u64,
    /// How long each part takes
    #[arg(long, default_value_t = 20)]
    seconds: u64,
    /// Changes in each second while many wait
    #[arg(long, default_value_t = 100)]
    news: u64,
    /// Devices in each second that connect anew, ask for news once and leave, while many wait
    #[arg(long, default_value_t = 500)]
    checks: u64,
    /// Leave out everything but the devices that wait
    #[arg(long)]
    only_waiting: bool,
    /// HTTPS, as devices use it
    #[arg(long)]
    tls: bool,
    #[arg(long, default_value_t = 8790)]
    port: u16,
    /// Where the report goes
    #[arg(long)]
    report: PathBuf,
    /// What was tested, for the report
    #[arg(long, default_value = "not given")]
    version: String,
}

/// Ends the server with this program.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Server {
    /// A new process, so that nothing in its memory is from an earlier part.
    async fn start(options: &Options, network: &Network) -> Result<Server, Failure> {
        let child = Command::new(&options.server)
            .args(["serve", "--config"])
            .arg(options.dir.join("kybisis.toml"))
            .stdout(Stdio::null())
            .spawn()?;
        let server = Server(child);
        let begun = Instant::now();
        while let Err(fault) = network.connect().await {
            if begun.elapsed() > Duration::from_secs(60) {
                return Err(fault.name().into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Requests signed in the second before the start are refused.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        Ok(server)
    }

    /// The longest queue of writes, as the server itself reports it.
    fn queue(&self, options: &Options) -> Result<String, Failure> {
        let answer = Command::new(&options.server)
            .args(["status", "--config"])
            .arg(options.dir.join("kybisis.toml"))
            .output()?;
        let text = String::from_utf8_lossy(&answer.stdout).into_owned();
        let line = text.lines().find(|l| l.contains("longest queue of writes"));
        let number = line.and_then(|l| l.split_whitespace().last());
        Ok(match number {
            Some(number) => format!("At most {number} writes waited for their turn at once.\n"),
            None => "How many writes waited for their turn was not measured.\n".to_owned(),
        })
    }
}

struct World {
    network: Network,
    vaults: u64,
    /// Where a vault is now, if something was written after filling.
    heads: Mutex<HashMap<u64, Cursor>>,
}

impl World {
    fn head(&self, vault: Vault) -> Cursor {
        let heads = self.heads.lock().expect("nobody panics holding it");
        heads.get(&vault.0).copied().unwrap_or_else(|| vault.head())
    }

    async fn read(&self, at: &mut Connection, vault: Vault, wait: u64) -> Result<Page, Fault> {
        let after = to_text(&self.head(vault).0);
        let rest = match wait {
            0 => format!("?after={after}"),
            _ => format!("?after={after}&wait={wait}"),
        };
        let body = at.call(vault, "GET", &rest, None).await?;
        let page = Page::decode(&body).map_err(|e| Fault::Network(e.to_string()))?;
        if !page.entries.is_empty() {
            let mut heads = self.heads.lock().expect("nobody panics holding it");
            heads.insert(vault.0, page.through);
        }
        Ok(page)
    }

    async fn append(&self, at: &mut Connection, vault: Vault) -> Result<(), Fault> {
        let append = Append {
            after: self.head(vault),
            op_id: OpId(random()),
            batch: noise(vault.0, u64::from_be_bytes(random()), CHANGE),
        };
        let body = append.encode().map_err(|e| Fault::Network(e.to_string()))?;
        let answer = at.call(vault, "POST", "/log", Some(body)).await?;
        let page = Page::decode(&answer).map_err(|e| Fault::Network(e.to_string()))?;
        let mut heads = self.heads.lock().expect("nobody panics holding it");
        heads.insert(vault.0, page.through);
        Ok(())
    }

    /// Everything, as a new device does it. Returns the size of the snapshot.
    async fn download(&self, at: &mut Connection, vault: Vault) -> Result<u64, Fault> {
        let invalid = |e: kybisis_core::cbor::Error| Fault::Network(e.to_string());
        let page = self.read(at, vault, 0).await?;
        let SnapshotId(id) = page.snapshot;
        let rest = format!("/snapshots/{}", to_text(&id));
        let pin = format!("{rest}/pin");
        let pinned = at.call(vault, "POST", &pin, Some(Vec::new())).await?;
        let snapshot = Snapshot::decode(&pinned).map_err(invalid)?;
        for number in 0..snapshot.data_pages {
            at.call(vault, "GET", &format!("{rest}/pages/data/{number}"), None)
                .await?;
        }
        Ok(snapshot.bytes)
    }
}

fn fill(database: &Path, vaults: u64) -> Result<(), Failure> {
    let identity = Identity {
        cell: CELL,
        service: random(),
        restore_id: 1,
    };
    let limits = Limits {
        fragment: 256 * 1024,
        snapshot_page: 256 * 1024,
        read_entries: 256,
        read_bytes: MIB,
        tail_entries: 1024,
        staging_pool: 1 << 40,
        open_vaults: 0,
        password: None,
    };
    let db = store::open_writer(database, identity)?;
    // Nobody relies on it yet.
    db.execute_batch("PRAGMA synchronous = OFF; PRAGMA cache_size = -262144;")?;
    let begun = Instant::now();
    for start in (0..vaults).step_by(1000) {
        db.execute_batch("BEGIN IMMEDIATE")?;
        let now = now_ms();
        for n in start..vaults.min(start + 1000) {
            Vault(n).store(&db, &limits, now)?;
        }
        db.execute_batch("COMMIT")?;
        if start % 50_000 == 0 {
            eprintln!(
                "{start} vaults after {:.0} s",
                begun.elapsed().as_secs_f64()
            );
        }
    }
    // The empty snapshots that the first real one replaced.
    while store::sweep(&db, now_ms() + 3600 * 1000)? {}
    db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA synchronous = FULL;")?;
    Ok(())
}

fn configure(
    options: &Options,
    data: &Path,
    origin: &str,
) -> Result<Option<TlsConnector>, Failure> {
    let most = options.waiters.iter().max().copied().unwrap_or(0) + options.busy + 1000;
    let mut tls = "mode = \"off\"\n".to_owned();
    let mut connector = None;
    if options.tls {
        let made = rcgen::generate_simple_self_signed(["localhost".to_owned()])?;
        let (certificate, key) = (options.dir.join("cert.pem"), options.dir.join("key.pem"));
        std::fs::write(&certificate, made.cert.pem())?;
        std::fs::write(&key, made.signing_key.serialize_pem())?;
        PrivateKeyDer::from_pem_file(&key)?;
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from_pem_file(&certificate)?)?;
        let config = ClientConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        connector = Some(TlsConnector::from(Arc::new(config)));
        tls = "mode = \"files\"\ncertificate = \"cert.pem\"\nkey = \"key.pem\"\n".to_owned();
    }
    let text = format!(
        "origin = \"{origin}\"\nlisten = \"127.0.0.1:{}\"\ndata_dir = \"{}\"\n\
         max_connections = {most}\n[tls]\n{tls}[storage]\ndisk_reserve_mib = 16\n[backup]\nkeep = 0\n",
        options.port,
        data.display().to_string().replace('\\', "/"),
    );
    std::fs::write(options.dir.join("kybisis.toml"), text)?;
    Ok(connector)
}

/// So many devices ask one after the other without a pause.
async fn busy<F, R>(
    world: &Arc<World>,
    options: &Options,
    devices: u64,
    step: F,
) -> Result<Times, Failure>
where
    F: Fn(Arc<World>, Connection, u64, Instant) -> R,
    R: Future<Output = Times> + Send + 'static,
{
    let mut connections = Vec::new();
    for _ in 0..devices {
        let made = world.network.connect().await;
        connections.push(made.map_err(|f| f.name())?);
    }
    let until = Instant::now() + Duration::from_secs(options.seconds);
    let mut tasks = JoinSet::new();
    for (n, connection) in (0u64..).zip(connections) {
        tasks.spawn(step(world.clone(), connection, n, until));
    }
    let mut all = Times::default();
    while let Some(times) = tasks.join_next().await {
        all.merge(times?);
    }
    Ok(all)
}

/// A vault that no other busy device writes to.
fn any(world: &World, n: u64, of: u64) -> Vault {
    let any = u64::from_be_bytes(random()) % (world.vaults / of).max(1);
    Vault((any * of + n) % world.vaults)
}

/// Devices that wait for news, each in its own vault.
struct Crowd {
    waiting: AtomicUsize,
    /// When something was written to a vault that somebody waits for.
    written: Mutex<HashMap<u64, Instant>>,
    news: Mutex<Times>,
    back: Mutex<Times>,
    others: Mutex<Times>,
    /// Everybody loses the connection.
    cut: Notify,
    round: AtomicU64,
    is_over: AtomicBool,
}

async fn wait_for_news(world: Arc<World>, crowd: Arc<Crowd>, vault: Vault, door: Arc<Semaphore>) {
    let mut is_first = true;
    while !crowd.is_over.load(Ordering::Relaxed) {
        let round = crowd.round.load(Ordering::Relaxed);
        let begun = Instant::now();
        // The first time they come one after the other, and later all at once.
        let slot = match is_first {
            true => door.acquire().await.ok(),
            false => None,
        };
        let there = async {
            let mut connection = world.network.connect().await?;
            world.read(&mut connection, vault, 0).await?;
            Ok::<_, Fault>(connection)
        };
        let there = there.await;
        drop(slot);
        let list = if is_first { &crowd.others } else { &crowd.back };
        let there = list.lock().expect("whole").add(begun, there);
        let Some(mut connection) = there else {
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        };
        is_first = false;
        crowd.waiting.fetch_add(1, Ordering::Relaxed);
        while !crowd.is_over.load(Ordering::Relaxed) {
            let cut = crowd.cut.notified();
            if crowd.round.load(Ordering::Relaxed) != round {
                break;
            }
            let answer = tokio::select! {
                answer = world.read(&mut connection, vault, 25) => answer,
                () = cut => break,
            };
            match answer {
                Ok(page) => {
                    if page.entries.is_empty() {
                        continue;
                    }
                    let written = crowd.written.lock().expect("whole").remove(&vault.0);
                    if let Some(written) = written {
                        crowd.news.lock().expect("whole").add(written, Ok(()));
                    }
                }
                Err(fault) => {
                    let mut others = crowd.others.lock().expect("whole");
                    others.add::<()>(Instant::now(), Err(fault));
                    break;
                }
            }
        }
        crowd.waiting.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn settle(crowd: &Crowd, count: u64, most: Duration) -> bool {
    let begun = Instant::now();
    while crowd.waiting.load(Ordering::Relaxed) < count as usize {
        if begun.elapsed() > most {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    true
}

async fn crowd(
    world: &Arc<World>,
    options: &Options,
    database: &Path,
    count: u64,
    report: &mut String,
) -> Result<(), Failure> {
    let crowd = Arc::new(Crowd {
        waiting: AtomicUsize::new(0),
        written: Mutex::default(),
        news: Mutex::default(),
        back: Mutex::default(),
        others: Mutex::default(),
        cut: Notify::new(),
        round: AtomicU64::new(0),
        is_over: AtomicBool::new(false),
    });
    writeln!(report, "\n## {count} devices that wait for news\n")?;
    let running = Server::start(options, &world.network).await?;
    let server = running.0.id();
    let watch = Watch::begin(server, database);
    let empty = watch.memory();
    let door = Arc::new(Semaphore::new(200));
    let mut tasks = JoinSet::new();
    for n in 0..count {
        let (world, crowd, door) = (world.clone(), crowd.clone(), door.clone());
        tasks.spawn(wait_for_news(world, crowd, Vault::usual(n), door));
    }
    let begun = Instant::now();
    if !settle(&crowd, count, Duration::from_secs(300)).await {
        let there = crowd.waiting.load(Ordering::Relaxed);
        writeln!(report, "Only {there} of them were there after 300 s.\n")?;
    }
    let came = begun.elapsed().as_secs_f64();
    if let (Some(empty), Some(full)) = (empty, watch.memory()) {
        let each = full.saturating_sub(empty) as f64 / count as f64 / 1024.0;
        writeln!(
            report,
            "They came within {came:.1} s, 200 at a time. The server's memory went from {} to {}, which is \
             {each:.1} KiB for each.\n",
            mib(empty),
            mib(full)
        )?;
    }
    report.push_str(&watch.end());

    // Longer than one wait, so that all of them ask again.
    let watch = Watch::begin(server, database);
    let mut appends = Times::default();
    let mut connection = world.network.connect().await.map_err(|f| f.name())?;
    let begun = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_secs_f64(1.0 / options.news as f64));
    let checking = tokio::spawn(checks(
        world.clone(),
        options.checks,
        count,
        begun + Duration::from_secs(options.seconds.max(30)),
    ));
    let mut n = 0;
    while begun.elapsed() < Duration::from_secs(options.seconds.max(30)) {
        tick.tick().await;
        let vault = Vault::usual(n * 7919 % count);
        n += 1;
        let sent = Instant::now();
        crowd.written.lock().expect("whole").insert(vault.0, sent);
        let result = world.append(&mut connection, vault).await;
        appends.add(sent, result);
    }
    let time = begun.elapsed();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut checks = checking.await?;
    let missed = crowd.written.lock().expect("whole").len();
    writeln!(
        report,
        "\nMeanwhile, somebody else changes their vaults. And {} devices in each second connect, ask once \
         for news of another vault, and leave. Their time counts from when they should have begun:\n",
        options.checks
    )?;
    report.push_str(HEAD);
    report.push_str(&appends.row("Changes sent", Some(time)));
    let mut news = std::mem::take(&mut *crowd.news.lock().expect("whole"));
    report.push_str(&news.row(
        "From sending a change until the waiting device has it",
        None,
    ));
    report.push_str(&checks.row("Connecting, and asking once", Some(time)));
    if missed > 0 {
        writeln!(report, "\n{missed} changes were not seen within a second.")?;
    }
    report.push_str(&watch.end());

    let watch = Watch::begin(server, database);
    let begun = Instant::now();
    crowd.round.fetch_add(1, Ordering::Relaxed);
    crowd.cut.notify_waiters();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let all = loop {
        let back = crowd.back.lock().expect("whole").len();
        if back as u64 >= count {
            break true;
        }
        if begun.elapsed() > Duration::from_secs(120) {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let time = begun.elapsed();
    writeln!(
        report,
        "\nAll of them lose the connection and come back at once. {} after {:.1} s:\n",
        if all {
            "All were back"
        } else {
            "Not all were back"
        },
        time.as_secs_f64()
    )?;
    report.push_str(HEAD);
    let mut back = std::mem::take(&mut *crowd.back.lock().expect("whole"));
    report.push_str(&back.row("Connecting and asking for news", Some(time)));
    report.push_str(&watch.end());

    let mut others = std::mem::take(&mut *crowd.others.lock().expect("whole"));
    if others.has_faults() {
        writeln!(
            report,
            "\nWhat went wrong for the waiting devices otherwise:\n"
        )?;
        report.push_str(HEAD);
        report.push_str(&others.row("First connection, and waiting", None));
    }
    crowd.is_over.store(true, Ordering::Relaxed);
    report.push('\n');
    report.push_str(&running.queue(options)?);
    tasks.shutdown().await;
    Ok(())
}

/// Begins so many short visits in each second, whether or not the earlier ones are over.
async fn checks(world: Arc<World>, each_second: u64, waiting: u64, until: Instant) -> Times {
    let mut all = Times::default();
    if each_second == 0 {
        return all;
    }
    let usual = world.vaults - Vault::how_many_large(world.vaults);
    // Vaults that nobody waits for, if there are any.
    let first = if waiting < usual { waiting } else { 0 };
    let mut tick = tokio::time::interval(Duration::from_secs_f64(1.0 / each_second as f64));
    let mut visits = JoinSet::new();
    while Instant::now() < until {
        let due = tick.tick().await.into_std();
        let world = world.clone();
        let any = u64::from_be_bytes(random()) % (usual - first);
        visits.spawn(async move {
            let visit = async {
                let mut connection = world.network.connect().await?;
                world
                    .read(&mut connection, Vault::usual(first + any), 0)
                    .await
            };
            (due, visit.await.map(drop), Instant::now())
        });
        while let Some(done) = visits.try_join_next() {
            if let Ok((due, result, at)) = done {
                all.add_until(due, at, result);
            }
        }
    }
    while let Some(done) = visits.join_next().await {
        if let Ok((due, result, at)) = done {
            all.add_until(due, at, result);
        }
    }
    all
}

/// The nearest thing to the turn of a month: many receipts expire at the same moment. Nothing else
/// in the database depends on the date.
async fn expiry(
    world: &Arc<World>,
    options: &Options,
    database: &Path,
    report: &mut String,
) -> Result<(), Failure> {
    let db = rusqlite::Connection::open(database)?;
    let soon = now_ms() + 15_000;
    let many = db.execute(
        "UPDATE receipts SET expires_at = ? WHERE vid % 10 = 3",
        [soon],
    )?;
    db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    let left = "SELECT count(*) FROM receipts WHERE expires_at = ?";
    let running = Server::start(options, &world.network).await?;
    let watch = Watch::begin(running.0.id(), database);
    let mut times = appends(world, options).await?;
    let took = watch.end();
    let left: i64 = db.query_row(left, [soon], |r| r.get(0))?;
    writeln!(
        report,
        "\n## Many receipts expire at once\n\nThe service does nothing by month. But it forgets receipts after 30 \
         days, and here {many} of them expire within a second, while {} devices write without a pause. {left} \
         were still there at the end.\n",
        options.busy
    )?;
    report.push_str(HEAD);
    let time = Some(Duration::from_secs(options.seconds));
    report.push_str(&times.row("A change of 700 bytes", time));
    report.push_str(&took);
    Ok(())
}

/// Every device changes one vault after the other.
async fn appends(world: &Arc<World>, options: &Options) -> Result<Times, Failure> {
    let of = options.busy;
    busy(
        world,
        options,
        of,
        move |world, mut at, n, until| async move {
            let mut times = Times::default();
            while Instant::now() < until {
                let vault = any(&world, n, of);
                let begun = Instant::now();
                let result = world.append(&mut at, vault).await;
                times.add(begun, result);
            }
            times
        },
    )
    .await
}

async fn run(options: &Options, report: &mut String) -> Result<(), Failure> {
    let data = options.dir.join("data");
    std::fs::create_dir_all(&data)?;
    let database = data.join("cell-0.db");
    let marker = options.dir.join("filled");
    let is_filled = std::fs::read_to_string(&marker).is_ok_and(|n| n == options.vaults.to_string());
    if database.exists() && !is_filled {
        return Err(format!("{} is something else", database.display()).into());
    }
    let scheme = if options.tls { "https" } else { "http" };
    let origin = format!("{scheme}://localhost:{}", options.port);
    let tls = configure(options, &data, &origin)?;

    writeln!(report, "- Version: {}", options.version)?;
    writeln!(report, "- Machine: {}", machine())?;
    writeln!(
        report,
        "- Server and load share this machine. {}, HTTP/1.1, a connection for each device, no backups meanwhile.",
        if options.tls {
            "HTTPS"
        } else {
            "Without HTTPS"
        }
    )?;
    let begun = Instant::now();
    if !is_filled {
        fill(&database, options.vaults)?;
        std::fs::write(&marker, options.vaults.to_string())?;
    }
    let content: u64 = (0..options.vaults).map(|n| Vault(n).bytes() as u64).sum();
    writeln!(
        report,
        "- {} vaults with {} of content, one in 10,000 with {}. The database has {}. {}",
        options.vaults,
        mib(content),
        mib(LARGE_BYTES as u64),
        mib(std::fs::metadata(&database)?.len()),
        if is_filled {
            "It was used for another test before.".to_owned()
        } else {
            let time = begun.elapsed().as_secs_f64();
            format!("Filling took {time:.0} s, directly in the database.")
        }
    )?;
    let world = Arc::new(World {
        network: Network {
            origin,
            port: options.port,
            tls,
            count: Arc::default(),
        },
        vaults: options.vaults,
        heads: Mutex::default(),
    });
    if !options.only_waiting {
        everything(&world, options, &database, report).await?;
    }
    for count in &options.waiters {
        if *count >= options.vaults - Vault::how_many_large(options.vaults) {
            return Err("more waiting devices than vaults".into());
        }
        crowd(&world, options, &database, *count, report).await?;
    }
    writeln!(
        report,
        "\nDatabase after all this: {}.",
        mib(std::fs::metadata(&database)?.len())
    )?;
    Ok(())
}

/// What devices do that do not wait for each other, and housekeeping.
async fn everything(
    world: &Arc<World>,
    options: &Options,
    database: &Path,
    report: &mut String,
) -> Result<(), Failure> {
    let begun = Instant::now();
    let running = Server::start(options, &world.network).await?;
    let server = running.0.id();
    writeln!(
        report,
        "- The server took connections {:.1} s after its start.",
        begun.elapsed().as_secs_f64() - 1.1
    )?;

    writeln!(
        report,
        "\n## {} devices without a pause\n\nAll in random vaults, for {} s each.\n",
        options.busy, options.seconds
    )?;
    let time = Some(Duration::from_secs(options.seconds));
    let of = options.busy;
    let watch = Watch::begin(server, database);
    let mut times = busy(
        world,
        options,
        of,
        move |world, mut at, n, until| async move {
            let mut times = Times::default();
            while Instant::now() < until {
                let vault = any(&world, n, of);
                let begun = Instant::now();
                let result = world.read(&mut at, vault, 0).await;
                times.add(begun, result);
            }
            times
        },
    )
    .await?;
    report.push_str(HEAD);
    report.push_str(&times.row("Is there anything new? No", time));
    report.push_str(&watch.end());

    let watch = Watch::begin(server, database);
    let mut times = appends(world, options).await?;
    report.push('\n');
    report.push_str(HEAD);
    report.push_str(&times.row("A change of 700 bytes", time));
    report.push_str(&watch.end());

    let watch = Watch::begin(server, database);
    let begun = Instant::now();
    let bytes = Arc::new(AtomicU64::new(0));
    let large = Vault::how_many_large(options.vaults);
    let count = bytes.clone();
    // Every vault has a limit of requests in a minute, so each device has one to itself.
    let devices = large.min(16);
    let mut times = busy(world, options, devices, move |world, mut at, n, until| {
        let bytes = count.clone();
        async move {
            let mut times = Times::default();
            // The limit allows 122 of these, with 67 requests each.
            for turn in 0..120 {
                if Instant::now() >= until {
                    break;
                }
                let vault = Vault::large((n + turn * devices) % (large / devices * devices));
                let begun = Instant::now();
                let result = world.download(&mut at, vault).await;
                if let Some(size) = times.add(begun, result) {
                    bytes.fetch_add(size, Ordering::Relaxed);
                }
            }
            times
        }
    })
    .await?;
    let took = begun.elapsed();
    writeln!(report, "\n{devices} devices download large vaults:\n")?;
    report.push_str(HEAD);
    report.push_str(&times.row("Everything from a vault with 16 MiB", Some(took)));
    writeln!(
        report,
        "\nTogether {} in each second.",
        mib((bytes.load(Ordering::Relaxed) as f64 / took.as_secs_f64()) as u64)
    )?;
    report.push_str(&watch.end());

    report.push('\n');
    report.push_str(&running.queue(options)?);
    drop(running);

    expiry(world, options, database, report).await
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    let options = Options::parse();
    std::fs::create_dir_all(&options.dir)?;
    let mut report = "# Measured load\n\n".to_owned();
    let result = run(&options, &mut report).await;
    if let Err(error) = &result {
        // What was measured before that is still true.
        writeln!(report, "\n**It ended early: {error}**")?;
    }
    std::fs::write(&options.report, &report)?;
    print!("{report}");
    result
}
