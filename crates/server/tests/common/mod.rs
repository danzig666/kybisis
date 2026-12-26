//! The real program, and a connection to it that can fail.
#![allow(dead_code)] // Every test program uses some of it.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, Instant};

use kybisis_client::Session;
use kybisis_core::cbor::Value;
use kybisis_core::connect::Granted;
use kybisis_core::delivery::DeliveryKey;
use kybisis_core::keys::{AdminSecret, MemberSecret};
use kybisis_core::sign::SigningKey;
use kybisis_core::wire::to_text;
use kybisis_server::http::random;
use tempfile::TempDir;

pub const PROGRAM: &str = env!("CARGO_BIN_EXE_kybisis");

pub fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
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
        let child = Command::new(PROGRAM)
            .args(["serve", "--config"])
            .arg(self.path("kybisis.toml"))
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.child = Some(child);
        let begun = Instant::now();
        while TcpStream::connect(("127.0.0.1", self.port)).is_err() {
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

    pub fn command(&self, args: &[&str]) -> Result<String, String> {
        let output = Command::new(PROGRAM)
            .args(args)
            .arg("--config")
            .arg(self.path("kybisis.toml"))
            .output()
            .unwrap();
        let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
        if output.status.success() {
            Ok(text(output.stdout))
        } else {
            Err(text(output.stderr))
        }
    }

    pub fn create(&self, name: &str) -> Session {
        let link = self.command(&["link"]).unwrap();
        let link = link.lines().next().unwrap();
        Session::create(&self.path(name), link, "test", name).unwrap()
    }

    /// Adds a device without the relay.
    pub fn join(&self, name: &str, other: &mut Session) -> Session {
        self.add(name, other, false)
    }

    pub fn add(&self, name: &str, other: &mut Session, is_admin: bool) -> Session {
        let key = DeliveryKey::new(random());
        let granted = other.admit(name, key.public(), is_admin).unwrap();
        Session::join(&self.path(name), "test", key, &granted).unwrap()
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

/// Passes connections on until its budget of response bytes is used up.
pub struct Proxy {
    pub origin: String,
    pub budget: Arc<AtomicI64>,
    stop: Arc<AtomicBool>,
}

impl Proxy {
    pub fn new(target: u16) -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let budget = Arc::new(AtomicI64::new(i64::MAX));
        let stop = Arc::new(AtomicBool::new(false));
        let (left, stopped) = (budget.clone(), stop.clone());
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
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut from, &mut to);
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
            stop,
        }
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
