//! Running the service: start, connections, housekeeping, operator commands and stopping.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use kybisis_core::ids::VaultId;
use kybisis_core::quota::MIB;
use kybisis_core::wire::{from_text, to_text};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::{Semaphore, watch};
use tokio_rustls::TlsAcceptor;

use crate::backup;
use crate::config::{Config, Creation, Tls};
use crate::control;
use crate::files::{Lock, lock, private_dir};
use crate::http::{App, Waiters, now_ms, random};
use crate::linger::Lingering;
use crate::store::{self, Identity, StoreError};
use crate::tls::{ACME_ALPN, Acme, Certificates, server_config};
use crate::writer::{Shared, Writer};

/// Includes the wait for the processor. When very many devices come back at once, that is most of it, and
/// giving up would waste what was done already.
const HANDSHAKE_TIME: Duration = Duration::from_secs(60);
/// Longer than the longest wait, so a client that polls keeps its connection.
const IDLE_TIME: Duration = Duration::from_secs(75);
const DRAIN_TIME: Duration = Duration::from_secs(10);
const LINK_MINUTES: u64 = 15;
/// Connections that the operating system holds until they are accepted. With the usual 128, some
/// devices wait a second or longer when many come back at once. The system may allow fewer.
const BACKLOG: u32 = 4096;

#[derive(Debug)]
pub struct Service {
    pub app: Arc<App>,
    config_path: PathBuf,
    /// What is in effect. A reload replaces it.
    config: Mutex<Config>,
    certificates: Arc<Certificates>,
    stop: watch::Sender<bool>,
    _lock: Lock,
}

fn say(error: impl std::fmt::Display) -> String {
    error.to_string()
}

impl Service {
    /// Opens the data directory and starts everything except listening.
    pub async fn start(config_path: &Path) -> Result<Arc<Service>, String> {
        let config = Config::load(config_path)?;
        private_dir(&config.data_dir).map_err(|e| format!("{}: {e}", config.data_dir.display()))?;
        let held = lock(&config.data_dir)?;
        let path = config.database();
        let new = Identity {
            cell: 0,
            service: random(),
            restore_id: u64::from_be_bytes(random()),
        };
        let db = store::open_writer(&path, new).map_err(|e| format!("{}: {e}", path.display()))?;
        store::set_default(&db, config.storage.default_vault_mib).map_err(say)?;
        let identity = store::identity(&db).map_err(say)?;
        let shared = Shared::new(config.live());
        let waiters = Arc::new(Waiters::default());
        let (dir, waiting) = (config.data_dir.clone(), waiters.clone());
        let writer = Writer::start(
            db,
            shared.clone(),
            Box::new(move || fs4::available_space(&dir)),
            Box::new(move |changed| waiting.wake(&changed)),
        );
        let (stop, stopped) = watch::channel(false);
        let app = App::new(
            config.origin.clone(),
            identity,
            shared,
            path,
            writer,
            waiters,
            stopped,
            matches!(config.tls, Tls::Off { behind_proxy: true }),
        );
        let certificates = Arc::new(Certificates::default());
        match &config.tls {
            Tls::Files { certificate, key } => certificates.load_files(certificate, key)?,
            Tls::Acme {
                directory,
                directory_ca,
                contact,
                ..
            } => {
                let acme = Acme {
                    host: config.host().to_owned(),
                    directory: directory.clone(),
                    directory_ca: directory_ca.clone(),
                    contact: contact.clone(),
                    dir: config.data_dir.join("acme"),
                };
                tokio::spawn(acme.run(certificates.clone()));
            }
            Tls::Off { .. } => {}
        }
        let service = Arc::new(Service {
            app: Arc::new(app),
            config_path: config_path.to_owned(),
            config: Mutex::new(config),
            certificates,
            stop,
            _lock: held,
        });
        tokio::spawn(service.clone().sweep());
        tokio::spawn(service.clone().back_up_daily());
        control::listen(service.clone(), &service.config().data_dir)
            .await
            .map_err(|e| format!("control: {e}"))?;
        Ok(service)
    }

    pub fn config(&self) -> Config {
        self.config
            .lock()
            .expect("nobody panics holding it")
            .clone()
    }

    pub async fn bind(&self) -> Result<TcpListener, String> {
        let address = self.config().listen;
        listen(address).map_err(|e| format!("cannot listen on {address}: {e}"))
    }

    /// Serves until [`Service::stop`]. Then it finishes what is under way.
    pub async fn run(self: &Arc<Service>, listener: TcpListener) -> Result<(), String> {
        let config = self.config();
        let tls = match config.tls {
            Tls::Off { .. } => None,
            _ => Some(TlsAcceptor::from(Arc::new(server_config(
                self.certificates.clone(),
            )?))),
        };
        let most = config.max_connections;
        let slots = Arc::new(Semaphore::new(most as usize));
        let mut stopped = self.app.stop.clone();
        loop {
            // At the limit new connections wait in the operating system's queue.
            let slot = tokio::select! {
                slot = slots.clone().acquire_owned() => slot.map_err(say)?,
                () = until_stopped(&mut stopped) => break,
            };
            let (stream, peer) = tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok(accepted) => accepted,
                    Err(_) => {
                        // Out of file descriptors, most likely. Some will be closed soon.
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                },
                () = until_stopped(&mut stopped) => break,
            };
            let _ = stream.set_nodelay(true);
            let (app, tls) = (self.app.clone(), tls.clone());
            tokio::spawn(async move {
                let _slot = slot;
                let Some(tls) = tls else {
                    return serve_connection(app, stream, peer.ip()).await;
                };
                let handshake = tokio::time::timeout(HANDSHAKE_TIME, tls.accept(stream));
                let Ok(Ok(mut stream)) = handshake.await else {
                    return;
                };
                if stream.get_ref().1.alpn_protocol() == Some(ACME_ALPN) {
                    // The handshake was the whole test.
                    let _ = stream.shutdown().await;
                    return;
                }
                serve_connection(app, stream, peer.ip()).await;
            });
        }
        drop(listener);
        let drained = tokio::time::timeout(DRAIN_TIME, slots.acquire_many(most));
        let _ = drained.await;
        let app = self.app.clone();
        let _ = tokio::task::spawn_blocking(move || app.writer.stop()).await;
        let _ = std::fs::remove_file(control::file(&config.data_dir));
        Ok(())
    }

    pub fn stop(&self) {
        let _ = self.stop.send(true);
    }

    async fn sweep(self: Arc<Service>) {
        let dir = backup::notes_dir(&self.config().data_dir.join("backups"));
        let keep = move |db: &rusqlite::Connection| {
            backup::keep_notes(db, &dir).map_err(StoreError::Unusable)
        };
        if let Err(error) = self.app.read(keep).await {
            eprintln!("transitions are not kept with the backups: {error}");
        }
        let mut stopped = self.app.stop.clone();
        loop {
            let more = self
                .app
                .writer
                .run(|cell| store::sweep(cell.db, now_ms()))
                .await;
            self.app.replays.sweep(now_ms());
            self.app.relay.sweep(std::time::Instant::now());
            self.app.limiter.sweep(std::time::Instant::now());
            self.app.new_vaults.sweep(std::time::Instant::now());
            let pause = match more {
                Ok(true) => Duration::from_millis(20),
                _ => Duration::from_secs(10),
            };
            tokio::select! {
                () = tokio::time::sleep(pause) => {}
                () = until_stopped(&mut stopped) => return,
            }
        }
    }

    async fn back_up_daily(self: Arc<Service>) {
        let config = self.config();
        if config.backup.keep == 0 {
            return;
        }
        let dir = config.data_dir.join("backups");
        let mut stopped = self.app.stop.clone();
        loop {
            // Names sort by time, so comparing them tells whether the last one is a day old.
            let yesterday = format!(
                "kybisis-{}",
                crate::files::stamp(now_ms().saturating_sub(24 * 3600 * 1000))
            );
            let newest = backup::list(&dir).pop();
            let recent = newest
                .and_then(|p| Some(p.file_name()?.to_str()? > yesterday.as_str()))
                .unwrap_or(false);
            if !recent {
                let (database, file, dir) =
                    (config.database(), self.config_path.clone(), dir.clone());
                let keep = config.backup.keep as usize;
                let made = tokio::task::spawn_blocking(move || {
                    backup::create(&database, &file, &dir)?;
                    backup::prune(&dir, keep).map_err(say)
                });
                if let Err(error) = made.await.unwrap_or_else(|e| Err(say(e))) {
                    eprintln!("the daily backup failed: {error}");
                }
            }
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(3600)) => {}
                () = until_stopped(&mut stopped) => return,
            }
        }
    }

    // Commands --------------------------------------------------------------------------------

    pub async fn command(self: &Arc<Service>, words: &[&str]) -> Result<String, String> {
        let vault = |text: &str| {
            from_text(text)
                .map(VaultId)
                .ok_or_else(|| format!("{text} is not a vault ID"))
        };
        match words {
            ["status"] => self.status().await,
            ["ready"] => self.ready(),
            ["check"] => {
                let next = Config::load(&self.config_path)?;
                self.preview(&next).await
            }
            ["reload"] => self.reload().await,
            ["link"] => self.link(LINK_MINUTES).await,
            ["quota", "show"] => self.quotas().await,
            ["quota", "show", id] => {
                let id = vault(id)?;
                let usage = self.app.read(move |db| store::usage(db, id)).await;
                Ok(describe(&id, &usage.map_err(say)?))
            }
            ["quota", "set", id, mib] => {
                let mib = mib.parse().map_err(|_| format!("{mib} is not a number"))?;
                self.set_quota(vault(id)?, Some(mib)).await
            }
            ["quota", "clear", id] => self.set_quota(vault(id)?, None).await,
            _ => Err("this kybisis does not know that command".to_owned()),
        }
    }

    fn ready(&self) -> Result<String, String> {
        match self.config().tls {
            Tls::Off { .. } => Ok(String::new()),
            _ if self.certificates.is_ready() => Ok(String::new()),
            _ => Err(self.certificates.state()),
        }
    }

    async fn set_quota(&self, id: VaultId, mib: Option<i64>) -> Result<String, String> {
        let result = self.app.writer.run(move |cell| {
            // The refusal of an append says "out of space"; here the value itself is wrong.
            if let Some(mib) = mib {
                kybisis_core::quota::allowance_from_mib(mib)
                    .map_err(|e| StoreError::Unusable(e.to_string()))?;
            }
            cell.changed.vaults.insert(id);
            store::set_quota(cell.db, id, mib)
        });
        Ok(describe(&id, &result.await.map_err(say)?))
    }

    async fn quotas(self: &Arc<Service>) -> Result<String, String> {
        let list = self.app.read(|db| {
            let mut text = String::new();
            for id in store::vaults(db)? {
                text += &describe(&id, &store::usage(db, id)?);
            }
            Ok(text)
        });
        let text = list.await.map_err(say)?;
        Ok(if text.is_empty() {
            "There are no vaults yet.\n".to_owned()
        } else {
            text
        })
    }

    /// What a reload would do.
    async fn preview(self: &Arc<Service>, next: &Config) -> Result<String, String> {
        let fixed = next.needs_restart(&self.config());
        if !fixed.is_empty() {
            return Err(format!(
                "changing {} needs a restart. Nothing was changed.",
                fixed.join(", ")
            ));
        }
        let mib = next.storage.default_vault_mib;
        let bytes = mib as u64 * MIB;
        let read = self.app.read(move |db| {
            let default = store::server_policy(db)?.default_bytes();
            Ok((default, store::totals(db, bytes)?))
        });
        let (default, totals) = read.await.map_err(say)?;
        let mut text = "The configuration is valid.\n".to_owned();
        if default != bytes {
            text += &format!(
                "The default allowance changes from {} to {mib} MiB for {} of {} vaults.\n",
                default / MIB,
                totals.inheriting,
                totals.vaults
            );
        }
        if totals.inheriting_over > 0 {
            text += &format!(
                "{} of them hold more than that. They keep everything and cannot grow.\n",
                totals.inheriting_over
            );
        }
        Ok(text)
    }

    async fn reload(self: &Arc<Service>) -> Result<String, String> {
        let next = Config::load(&self.config_path)?;
        let text = self.preview(&next).await?;
        if let Tls::Files { certificate, key } = &next.tls {
            self.certificates.load_files(certificate, key)?;
        }
        let (live, mib) = (next.live(), next.storage.default_vault_mib);
        let switched = self.app.writer.run(move |cell| {
            cell.changed.everyone = store::set_default(cell.db, mib)?;
            cell.activate(live);
            Ok(())
        });
        switched.await.map_err(say)?;
        *self.config.lock().expect("nobody panics holding it") = next;
        Ok(format!("{text}It is in effect now.\n"))
    }

    pub async fn link(&self, minutes: u64) -> Result<String, String> {
        if self.app.shared.get().create == Creation::Closed {
            return Err("create = \"closed\" is set, so no vault can be created".to_owned());
        }
        let token: [u8; 16] = random();
        let until = now_ms() + minutes * 60_000;
        let stored = self
            .app
            .writer
            .run(move |cell| store::authorize(cell.db, token, until));
        stored.await.map_err(say)?;
        Ok(format!(
            "{}/c#setup={}\nIt creates one vault and works for {minutes} minutes.\n",
            self.app.origin,
            to_text(&token)
        ))
    }

    async fn status(self: &Arc<Service>) -> Result<String, String> {
        let config = self.config();
        let default = self
            .app
            .read(|db| {
                let default = store::server_policy(db)?.default_bytes();
                Ok((default, store::totals(db, default)?))
            })
            .await;
        let (default, totals) = default.map_err(say)?;
        let count = |n: &std::sync::atomic::AtomicU64| n.load(Ordering::Relaxed);
        let size = |suffix: &str| {
            let mut path = config.database().into_os_string();
            path.push(suffix);
            std::fs::metadata(path).map_or(0, |m| m.len())
        };
        let certificate = match config.tls {
            Tls::Off { .. } => "none, plain HTTP".to_owned(),
            _ => self.certificates.state(),
        };
        let backup = backup::list(&config.data_dir.join("backups"))
            .pop()
            .and_then(|p| {
                Some(
                    p.file_name()?
                        .to_str()?
                        .trim_start_matches("kybisis-")
                        .to_owned(),
                )
            })
            .unwrap_or_else(|| "none".to_owned());
        let counters = &self.app.counters;
        let lines = [
            ("version", env!("CARGO_PKG_VERSION").to_owned()),
            ("origin", config.origin.clone()),
            ("certificate", certificate),
            ("new vaults", config.create.name().to_owned()),
            ("vaults", totals.vaults.to_string()),
            ("awaiting confirmation", totals.held.to_string()),
            ("default allowance", mebibytes(default)),
            ("charged data", mebibytes(totals.charged_bytes)),
            ("reserved for uploads", mebibytes(totals.staging_bytes)),
            ("database", mebibytes(size(""))),
            ("write-ahead log", mebibytes(size("-wal"))),
            (
                "longest queue of writes",
                self.app.writer.longest_queue().to_string(),
            ),
            (
                "free on disk",
                fs4::available_space(&config.data_dir).map_or("unknown".to_owned(), mebibytes),
            ),
            ("last daily backup", backup),
            ("waiting readers", self.app.waiters.count().to_string()),
            ("requests", count(&counters.requests).to_string()),
            ("server errors", count(&counters.trouble).to_string()),
            (
                "allowance refusals",
                count(&counters.quota_refusals).to_string(),
            ),
        ];
        Ok(lines
            .iter()
            .map(|(name, value)| format!("{name:<22} {value}\n"))
            .collect())
    }
}

fn mebibytes(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / MIB as f64)
}

fn describe(id: &VaultId, usage: &kybisis_core::wire::Usage) -> String {
    format!(
        "{}  {} of {}{}{}\n",
        to_text(&id.0),
        mebibytes(usage.used_bytes),
        mebibytes(usage.limit_bytes),
        if usage.inherited { " (default)" } else { "" },
        if usage.over_quota {
            ", over its allowance"
        } else {
            ""
        }
    )
}

async fn until_stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stop| *stop).await;
}

async fn serve_connection(
    app: Arc<App>,
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    peer: std::net::IpAddr,
) {
    let mut stopped = app.stop.clone();
    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(IDLE_TIME)
        .max_buf_size(32 * 1024);
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(Duration::from_secs(30))
        .keep_alive_timeout(Duration::from_secs(20))
        .max_concurrent_streams(32)
        .max_header_list_size(16 * 1024);
    let service = service_fn(move |request| app.clone().handle(request, peer));
    let connection = builder.serve_connection(TokioIo::new(Lingering::new(stream)), service);
    tokio::pin!(connection);
    tokio::select! {
        _ = connection.as_mut() => {}
        () = until_stopped(&mut stopped) => {
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        }
    }
}

fn listen(address: SocketAddr) -> std::io::Result<TcpListener> {
    let socket = match address {
        SocketAddr::V4(_) => TcpSocket::new_v4()?,
        SocketAddr::V6(_) => TcpSocket::new_v6()?,
    };
    // As the standard library does it: a restart works right away. On Windows the option would let
    // another program take over the port.
    #[cfg(not(windows))]
    socket.set_reuseaddr(true)?;
    socket.bind(address)?;
    socket.listen(BACKLOG)
}
