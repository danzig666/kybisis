//! The real program, and a connection to it that can fail.
#![allow(dead_code)] // Every test program uses some of it.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kybisis_client::{Dial, Session};
use kybisis_core::cbor::Value;
use kybisis_core::connect::Granted;
use kybisis_core::delivery::DeliveryKey;
use kybisis_core::keys::{AdminSecret, MemberSecret};
use kybisis_core::sign::SigningKey;
use kybisis_core::wire::to_text;
use kybisis_server::http::random;
use tempfile::TempDir;

pub const PROGRAM: &str = env!("CARGO_BIN_EXE_kybisis");

/// macOS opens a socket first, and only then keeps it from programs that start. One that another test
/// starts in between would hold on to the port. So nothing starts while a port is tried.
static STARTING: Mutex<()> = Mutex::new(());

fn spawn(command: &mut Command) -> Child {
    let _alone = STARTING.lock().unwrap_or_else(|e| e.into_inner());
    command.spawn().unwrap()
}

/// A port for a server that starts later. It is below the ports that systems give to other
/// connections, so nothing takes it before the server does. Test programs start in different places.
pub fn free_port() -> u16 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let _alone = STARTING.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let n = std::process::id().wrapping_mul(97);
        let n = n.wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed));
        let port = 20_000 + (n % 12_000) as u16;
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

pub struct Server {
    dir: TempDir,
    pub port: u16,
    pub origin: String,
    pub child: Option<Child>,
}

impl Server {
    pub fn new() -> Server {
        let port = free_port();
        Server::with(port, format!("http://127.0.0.1:{port}"), "")
    }

    pub fn with(port: u16, origin: String, top: &str) -> Server {
        let dir = tempfile::tempdir().unwrap();
        let config = format!(
            "origin = \"{origin}\"\nlisten = \"127.0.0.1:{port}\"\ndata_dir = \"data\"\n{top}\n\
             [tls]\nmode = \"off\"\n[storage]\ndefault_vault_mib = 1\n[backup]\nkeep = 0\n"
        );
        std::fs::write(dir.path().join("kybisis.toml"), config).unwrap();
        let mut server = Server {
            dir,
            port,
            origin,
            child: None,
        };
        server.start();
        server
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn start(&mut self) {
        let mut command = Command::new(PROGRAM);
        command
            .args(["serve", "--config"])
            .arg(self.path("kybisis.toml"))
            .stderr(File::create(self.path("server.log")).unwrap());
        let child = spawn(&mut command);
        self.child = Some(child);
        let begun = Instant::now();
        // It writes this file before it opens the port.
        let control = self.path("data").join("control");
        while !control.exists() || TcpStream::connect(("127.0.0.1", self.port)).is_err() {
            let ended = self.child.as_mut().unwrap().try_wait().unwrap();
            assert!(ended.is_none(), "it stopped at once: {ended:?}");
            assert!(
                begun.elapsed() < Duration::from_secs(20),
                "it did not start"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Ends the process without any warning.
    pub fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }

    /// The most memory it has used, where the system says so.
    pub fn peak_memory(&self) -> Option<usize> {
        let id = self.child.as_ref()?.id();
        let status = std::fs::read_to_string(format!("/proc/{id}/status")).ok()?;
        let line = status.lines().find(|l| l.starts_with("VmHWM:"))?;
        Some(line.split_whitespace().nth(1)?.parse::<usize>().ok()? * 1024)
    }

    pub fn command(&self, args: &[&str]) -> Result<String, String> {
        let mut command = Command::new(PROGRAM);
        command
            .args(args)
            .arg("--config")
            .arg(self.path("kybisis.toml"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = spawn(&mut command).wait_with_output().unwrap();
        let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
        if output.status.success() {
            Ok(text(output.stdout))
        } else {
            let error = text(output.stderr);
            // Tests expect other errors. This one means that the server is gone.
            if error.contains("does not answer") {
                let log = std::fs::read_to_string(self.path("server.log"));
                eprintln!("the server on port {} said: {log:?}", self.port);
            }
            Err(error)
        }
    }

    pub fn create(&self, name: &str) -> Session {
        let link = self.command(&["link"]).unwrap();
        let link = link.lines().next().unwrap();
        Session::create(&dial(), &self.path(name), link, None, "test", name).unwrap()
    }

    /// Adds a device without the relay.
    pub fn join(&self, name: &str, other: &mut Session) -> Session {
        self.add(name, other, false)
    }

    pub fn add(&self, name: &str, other: &mut Session, is_admin: bool) -> Session {
        let key = DeliveryKey::new(random());
        let granted = other.admit(name, key.public(), is_admin).unwrap();
        Session::join(&dial(), &self.path(name), "test", key, &granted).unwrap()
    }

    pub fn quota(&self, session: &Session, mib: &str) {
        let vault = to_text(&session.vault().0);
        // An ID may start with a dash.
        self.command(&["quota", "set", &format!("--vault={vault}"), "--mib", mib])
            .unwrap();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.kill();
    }
}

pub fn field(value: Value) -> BTreeMap<String, Value> {
    BTreeMap::from([("value".to_owned(), value)])
}

pub fn text(session: &Session, id: &str) -> Option<String> {
    let fields = session.get("notes", id)?;
    Some(fields["value"].as_text().unwrap().to_owned())
}

pub fn noise(seed: usize, bytes: usize) -> Value {
    Value::bytes(
        (0..bytes)
            .map(|i| (i * 31 + seed * 7) as u8)
            .collect::<Vec<_>>(),
    )
}

/// Adds records of 30 KiB.
pub fn fill(session: &mut Session, from: usize, bytes: usize) -> usize {
    let count = bytes.div_ceil(30 * 1024);
    for n in from..from + count {
        session
            .put("blobs", &format!("{n:05}"), field(noise(n, 30 * 1024)))
            .unwrap();
    }
    count
}

type Loss = (&'static [u8], Box<dyn FnOnce() + Send>);

/// Passes connections on until its budget of response bytes is used up.
pub struct Proxy {
    pub origin: String,
    pub budget: Arc<AtomicI64>,
    lose: Arc<Mutex<Option<Loss>>>,
    stop: Arc<AtomicBool>,
}

impl Proxy {
    pub fn new(target: u16) -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let budget = Arc::new(AtomicI64::new(i64::MAX));
        let stop = Arc::new(AtomicBool::new(false));
        let lose: Arc<Mutex<Option<Loss>>> = Arc::default();
        let (left, stopped, losing) = (budget.clone(), stop.clone(), lose.clone());
        std::thread::spawn(move || {
            for client in listener.incoming() {
                if stopped.load(Ordering::Relaxed) {
                    return;
                }
                let client = client.unwrap();
                let Ok(server) = TcpStream::connect(("127.0.0.1", target)) else {
                    continue;
                };
                let (mut from, mut to) = (client.try_clone().unwrap(), server.try_clone().unwrap());
                let losing = losing.clone();
                std::thread::spawn(move || {
                    let mut buffer = [0; 8192];
                    while let Ok(n @ 1..) = from.read(&mut buffer) {
                        let part = &buffer[..n];
                        let lost = losing
                            .lock()
                            .unwrap()
                            .take_if(|(start, _)| part.starts_with(start));
                        if let Some((_, then)) = lost {
                            then();
                            let _ = from.shutdown(Shutdown::Both);
                            break;
                        }
                        if to.write_all(part).is_err() {
                            break;
                        }
                    }
                    let _ = to.shutdown(Shutdown::Write);
                });
                let left = left.clone();
                std::thread::spawn(move || {
                    let (mut from, mut to) = (server, client);
                    let mut buffer = [0; 8192];
                    while let Ok(n @ 1..) = from.read(&mut buffer) {
                        if left.fetch_sub(n as i64, Ordering::Relaxed) < n as i64 {
                            break;
                        }
                        if to.write_all(&buffer[..n]).is_err() {
                            break;
                        }
                    }
                    let _ = to.shutdown(Shutdown::Both);
                    let _ = from.shutdown(Shutdown::Both);
                });
            }
        });
        Proxy {
            origin,
            budget,
            lose,
            stop,
        }
    }

    /// Loses the next request that starts like this, after doing something else.
    pub fn lose(&self, start: &'static [u8], then: impl FnOnce() + Send + 'static) {
        *self.lose.lock().unwrap() = Some((start, Box::new(then)));
    }

    pub fn allow(&self, bytes: i64) {
        self.budget.store(bytes, Ordering::Relaxed);
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The key members sign with.
pub fn member_key(granted: &Granted) -> SigningKey {
    let secret = granted.access.secret;
    if granted.access.is_admin {
        AdminSecret::new(secret).member_secret().signing_key()
    } else {
        MemberSecret::new(secret).signing_key()
    }
}

/// The network stack of the library.
pub fn dial() -> Dial {
    Dial::system().unwrap()
}
