//! The real program and real clients over real connections.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, Instant};

use kybisis_client::{Error, Outcome, Session};
use kybisis_core::cbor::Value;
use kybisis_core::keys::AdminSecret;
use kybisis_core::sign::{Params, Role, Target, content_digest, sign_request};
use kybisis_core::wire::{Code, Failure, to_text};
use tempfile::TempDir;

const PROGRAM: &str = env!("CARGO_BIN_EXE_kybisis");
const MIB: usize = 1 << 20;

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

struct Server {
    dir: TempDir,
    port: u16,
    origin: String,
    child: Option<Child>,
}

impl Server {
    fn new() -> Server {
        let port = free_port();
        Server::with(port, format!("http://127.0.0.1:{port}"), "")
    }

    fn with(port: u16, origin: String, top: &str) -> Server {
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

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn start(&mut self) {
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
    fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }

    fn command(&self, args: &[&str]) -> Result<String, String> {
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

    fn create(&self, name: &str) -> Session {
        let link = self.command(&["link"]).unwrap();
        let link = link.lines().next().unwrap();
        Session::create(&self.path(name), link, "test").unwrap()
    }

    fn join(&self, name: &str, other: &Session) -> Session {
        Session::join(&self.path(name), &other.grant(false).unwrap()).unwrap()
    }

    fn quota(&self, session: &Session, mib: &str) {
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

fn field(value: Value) -> BTreeMap<String, Value> {
    BTreeMap::from([("value".to_owned(), value)])
}

fn text(session: &Session, id: &str) -> Option<String> {
    let fields = session.get("notes", id)?;
    Some(fields["value"].as_text().unwrap().to_owned())
}

fn noise(seed: usize, bytes: usize) -> Value {
    Value::bytes(
        (0..bytes)
            .map(|i| (i * 31 + seed * 7) as u8)
            .collect::<Vec<_>>(),
    )
}

/// Adds records of 30 KiB.
fn fill(session: &mut Session, from: usize, bytes: usize) -> usize {
    let count = bytes.div_ceil(30 * 1024);
    for n in from..from + count {
        session
            .put("blobs", &format!("{n:05}"), field(noise(n, 30 * 1024)))
            .unwrap();
    }
    count
}

#[test]
fn two_devices_change_the_same_vault() {
    let server = Server::new();
    let mut a = server.create("a.db");
    a.put("notes", "1", field(Value::text("from a"))).unwrap();
    assert_eq!(a.sync().unwrap(), Outcome::Current);
    let mut b = server.join("b.db", &a);
    assert_eq!(b.sync().unwrap(), Outcome::Current);
    assert_eq!(text(&b, "1").unwrap(), "from a");

    // `a` waits for news while `b` writes.
    let waiting = std::thread::spawn(move || {
        let begun = Instant::now();
        a.wait(20).unwrap();
        (a, begun.elapsed())
    });
    std::thread::sleep(Duration::from_millis(500));
    b.put("notes", "2", field(Value::text("from b"))).unwrap();
    b.put("notes", "1", field(Value::text("changed by b")))
        .unwrap();
    b.sync().unwrap();
    let (mut a, waited) = waiting.join().unwrap();
    assert!(waited < Duration::from_secs(5), "news took {waited:?}");
    assert_eq!(text(&a, "2").unwrap(), "from b");
    assert_eq!(text(&a, "1").unwrap(), "changed by b");
    a.delete("notes", "2").unwrap();
    a.sync().unwrap();
    b.sync().unwrap();
    assert_eq!(text(&b, "2"), None);

    // Everything survives closing the program.
    drop(b);
    let mut b = Session::open(&server.path("b.db")).unwrap();
    assert_eq!(text(&b, "1").unwrap(), "changed by b");
    b.put("notes", "3", field(Value::text("written offline")))
        .unwrap();
    drop(b);
    let mut b = Session::open(&server.path("b.db")).unwrap();
    assert_eq!((b.waiting(), b.sync().unwrap()), (1, Outcome::Current));
    assert_eq!(b.waiting(), 0);
}

#[test]
fn a_vault_grows_past_its_allowance_while_devices_are_connected() {
    let server = Server::new();
    let mut a = server.create("a.db");
    let mut b = server.join("b.db", &a);
    b.sync().unwrap();
    let count = fill(&mut a, 0, 3 * MIB / 2);
    assert_eq!(a.sync().unwrap(), Outcome::Full);
    assert!(a.waiting() > 0);
    let usage = a.usage().unwrap();
    assert!(usage.used_bytes <= MIB as u64 && usage.used_bytes > MIB as u64 / 2);
    // Reading goes on, and nothing changes by asking again.
    assert_eq!(b.sync().unwrap(), Outcome::Current);
    assert!(b.list("blobs").len() < count);
    assert_eq!(a.sync().unwrap(), Outcome::Full);

    // The same process and the same connections notice the new allowance, also while waiting.
    let vault = to_text(&a.vault().0);
    let waiting = std::thread::spawn(move || {
        let begun = Instant::now();
        let outcome = a.wait(20).unwrap();
        (a, outcome, begun.elapsed())
    });
    std::thread::sleep(Duration::from_millis(500));
    server
        .command(&["quota", "set", &format!("--vault={vault}"), "--mib=4"])
        .unwrap();
    let (mut a, outcome, waited) = waiting.join().unwrap();
    assert_eq!(outcome, Outcome::Current);
    assert!(waited < Duration::from_secs(10), "it took {waited:?}");
    assert_eq!(a.waiting(), 0);
    assert!(a.usage().unwrap().used_bytes > MIB as u64);
    b.sync().unwrap();
    assert_eq!(b.list("blobs"), a.list("blobs"));
    assert_eq!(b.list("blobs").len(), count);

    // Back to the default: everything stays readable and nothing can be added.
    server
        .command(&["quota", "clear", &format!("--vault={vault}")])
        .unwrap();
    a.put("notes", "1", field(Value::text("too much"))).unwrap();
    assert_eq!(a.sync().unwrap(), Outcome::Full);
    let mut c = server.join("c.db", &a);
    assert_eq!(c.sync().unwrap(), Outcome::Current);
    assert_eq!(c.list("blobs").len(), count);
    // Deleting makes room, once the snapshot no longer contains it.
    for n in 0..count - 5 {
        a.delete("blobs", &format!("{n:05}")).unwrap();
    }
    server.quota(&a, "2");
    assert_eq!(a.sync().unwrap(), Outcome::Current);
    a.compact().unwrap();
    assert!(a.usage().unwrap().used_bytes < MIB as u64 / 2);
}

/// Passes connections on until its budget of response bytes is used up.
struct Proxy {
    origin: String,
    budget: Arc<AtomicI64>,
    stop: Arc<AtomicBool>,
}

impl Proxy {
    fn new(target: u16) -> Proxy {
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

    fn allow(&self, bytes: i64) {
        self.budget.store(bytes, Ordering::Relaxed);
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[test]
fn sixteen_mebibytes_arrive_over_a_connection_that_keeps_failing() {
    let port = free_port();
    let proxy = Proxy::new(port);
    let server = Server::with(port, proxy.origin.clone(), "");
    let mut a = server.create("a.db");
    server.quota(&a, "64");
    let count = fill(&mut a, 0, 16 * MIB);
    assert_eq!(a.sync().unwrap(), Outcome::Current);
    a.compact().unwrap();
    a.put("notes", "1", field(Value::text("after the snapshot")))
        .unwrap();
    a.sync().unwrap();

    let grant = a.grant(false).unwrap();
    let path = server.path("b.db");
    drop(Session::join(&path, &grant).unwrap());
    let (mut failures, mut most) = (0, 0);
    loop {
        // Too little for the whole copy, enough for some pages.
        proxy.allow(3 * MIB as i64);
        // A new process every time.
        let mut b = Session::open(&path).unwrap();
        match b.sync() {
            Ok(outcome) => {
                assert_eq!(outcome, Outcome::Current);
                proxy.allow(i64::MAX);
                assert_eq!(b.list("blobs").len(), count);
                assert_eq!(b.list("blobs"), a.list("blobs"));
                assert_eq!(text(&b, "1").unwrap(), "after the snapshot");
                break;
            }
            Err(Error::Offline(_)) => {
                failures += 1;
                assert!(failures < 30, "it makes no progress");
                assert!(b.list("blobs").is_empty(), "half a copy is never shown");
                let (done, _) = b.progress().unwrap_or_default();
                assert!(done >= most, "pages were lost");
                most = done;
            }
            Err(other) => panic!("{other}"),
        }
    }
    assert!(failures >= 4, "only {failures} interruptions");
}

#[test]
fn an_answer_that_gets_lost_does_not_repeat_the_edit() {
    let port = free_port();
    let proxy = Proxy::new(port);
    let server = Server::with(port, proxy.origin.clone(), "");
    let mut a = server.create("a.db");
    a.sync().unwrap();
    let mut b = server.join("b.db", &a);
    for n in 0..10 {
        let value = format!("edit {n}");
        a.put("notes", "1", field(Value::text(&value))).unwrap();
        // The request arrives. The answer does not.
        proxy.allow(0);
        assert!(matches!(a.sync(), Err(Error::Offline(_))));
        // A new process has to repeat exactly the same bytes.
        drop(a);
        a = Session::open(&server.path("a.db")).unwrap();
        assert_eq!(a.waiting(), 1);
        proxy.allow(i64::MAX);
        let stored = a.usage().unwrap().used_bytes;
        assert_eq!(a.sync().unwrap(), Outcome::Current);
        assert_eq!(a.usage().unwrap().used_bytes, stored, "it was stored twice");
        assert_eq!(a.waiting(), 0);
        b.sync().unwrap();
        assert_eq!(text(&b, "1").unwrap(), value);
    }
}

#[test]
fn a_lost_answer_does_not_lose_a_new_vault() {
    let port = free_port();
    let proxy = Proxy::new(port);
    let server = Server::with(port, proxy.origin.clone(), "");
    let link = server.command(&["link"]).unwrap();
    let link = link.lines().next().unwrap();
    // Enough for the first answer, which is about the service, and not for the second.
    proxy.allow(600);
    let path = server.path("a.db");
    assert!(matches!(
        Session::create(&path, link, "test"),
        Err(Error::Offline(_))
    ));
    proxy.allow(i64::MAX);
    let mut a = Session::open(&path).unwrap();
    a.put("notes", "1", field(Value::text("hello"))).unwrap();
    assert_eq!(a.sync().unwrap(), Outcome::Current);
    // The link is used up, and a refused creation leaves nothing behind.
    let other = server.path("other.db");
    let refused = Session::create(&other, link, "test");
    assert!(matches!(refused, Err(Error::Refused(f)) if f.code == Code::NotAllowed));
    assert!(!other.exists());
}

#[test]
fn confirmed_edits_survive_the_death_of_the_server() {
    let mut server = Server::new();
    let mut a = server.create("a.db");
    server.quota(&a, "64");
    let mut confirmed = 0;
    for round in 0..8 {
        let mut child = server.child.take().unwrap();
        // Counts edits, because a time says little about how far a slow machine gets.
        let (enough, wait) = std::sync::mpsc::channel();
        let killer = std::thread::spawn(move || {
            wait.recv().unwrap();
            std::thread::sleep(Duration::from_millis(3 * round));
            child.kill().unwrap();
            child.wait().unwrap();
        });
        let mut n = confirmed;
        let third = n + 3;
        loop {
            a.put("notes", &format!("{n}"), field(Value::text(format!("{n}"))))
                .unwrap();
            n += 1;
            match a.sync() {
                Ok(_) => {
                    confirmed = n;
                    if n == third {
                        enough.send(()).unwrap();
                    }
                }
                Err(Error::Offline(_)) => break,
                Err(other) => panic!("{other}"),
            }
        }
        killer.join().unwrap();
        server.start();
        // A new device sees only what the server has.
        let mut fresh = server.join(&format!("fresh-{round}.db"), &a);
        fresh.sync().unwrap();
        for id in 0..confirmed {
            assert_eq!(text(&fresh, &format!("{id}")), Some(format!("{id}")));
        }
        a.sync().unwrap();
        confirmed = n;
    }
    assert!(confirmed >= 24, "only {confirmed} edits");
}

#[test]
fn a_restored_server_waits_for_the_administrator() {
    let mut server = Server::new();
    let mut a = server.create("a.db");
    let mut b = server.join("b.db", &a);
    a.put("notes", "1", field(Value::text("before"))).unwrap();
    a.sync().unwrap();
    b.sync().unwrap();
    // Its position is in the backup, so the restored service still recognizes it.
    let mut idle = server.join("idle.db", &a);
    idle.sync().unwrap();
    let backups = server.path("backups");
    let made = server
        .command(&["backup", backups.to_str().unwrap()])
        .unwrap();
    a.put("notes", "2", field(Value::text("after the backup")))
        .unwrap();
    a.sync().unwrap();
    b.sync().unwrap();
    let from = ["restore", "--from", made.trim()];
    assert!(server.command(&from).unwrap_err().contains("in use"));
    server.kill();
    server.command(&from).unwrap();
    server.start();

    // A device with nothing to send notices as well, in its first exchange.
    assert_eq!(idle.sync().unwrap(), Outcome::ReadOnly);
    assert_eq!(text(&idle, "1").unwrap(), "before");

    // The devices still have the later edit and offer it again after the confirmation.
    b.put("notes", "3", field(Value::text("meanwhile")))
        .unwrap();
    assert_eq!(b.sync().unwrap(), Outcome::ReadOnly);
    assert_eq!(text(&b, "1").unwrap(), "before");
    assert!(b.waiting() > 0);
    assert!(b.confirm().is_err(), "only administrators confirm");
    a.confirm().unwrap();
    assert_eq!(a.sync().unwrap(), Outcome::Current);
    assert_eq!(b.sync().unwrap(), Outcome::Current);
    a.sync().unwrap();
    for (id, value) in [
        ("1", "before"),
        ("2", "after the backup"),
        ("3", "meanwhile"),
    ] {
        assert_eq!(text(&a, id).as_deref(), Some(value));
        assert_eq!(text(&b, id).as_deref(), Some(value));
    }
}

struct Answer {
    code: Option<Code>,
    headers: ureq::http::HeaderMap,
}

fn send(method: &str, uri: &str, headers: &[(&str, &str)], body: &[u8]) -> Answer {
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .allow_non_standard_methods(true)
        .build()
        .new_agent();
    let mut request = ureq::http::Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut response = agent.run(request.body(body).unwrap()).unwrap();
    let content = response.body_mut().read_to_vec().unwrap();
    Answer {
        code: Failure::decode(&content).ok().map(|f| f.code),
        headers: response.headers().clone(),
    }
}

#[test]
fn requests_that_are_not_signed_right_are_refused() {
    let port = free_port();
    let origin = format!("http://127.0.0.1:{port}");
    let site = "https://app.example";
    let server = Server::with(port, origin, &format!("browser_origins = [\"{site}\"]"));
    let mut a = server.create("a.db");
    a.sync().unwrap();
    let grant = server.path("grant");
    std::fs::write(&grant, a.grant(true).unwrap().encode().unwrap()).unwrap();
    let uri = format!("{}/v1/vaults/{}", server.origin, to_text(&a.vault().0));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // Another vault's administrator.
    let stranger = AdminSecret::new([7; 32]).member_secret().signing_key();
    let own = own_member_key(&grant);
    let sign = |key, method: &str, uri: &str, body: Option<&[u8]>, created: u64, nonce: u8| {
        let digest = body.map(content_digest);
        let target = Target {
            method,
            uri,
            digest: digest.as_deref(),
        };
        let params = Params {
            created,
            expires: created + 60,
            nonce: [nonce; 16],
            role: Role::Member,
        };
        let (input, signature) = sign_request(key, &target, &params);
        (input, signature, digest)
    };
    let get = |uri: &str, input: &str, signature: &str| {
        send(
            "GET",
            uri,
            &[("signature-input", input), ("signature", signature)],
            &[],
        )
    };

    assert_eq!(send("GET", &uri, &[], &[]).code, Some(Code::BadSignature));
    let (input, signature, _) = sign(&stranger, "GET", &uri, None, now, 1);
    assert_eq!(get(&uri, &input, &signature).code, Some(Code::BadSignature));
    let (input, signature, _) = sign(&own, "GET", &uri, None, now, 2);
    let altered = format!("{uri}?wait=1");
    assert_eq!(
        get(&altered, &input, &signature).code,
        Some(Code::BadSignature)
    );
    // Accepted: a device without a position is told to fetch a full copy.
    assert_eq!(get(&uri, &input, &signature).code, Some(Code::FullRequired));
    assert_eq!(get(&uri, &input, &signature).code, Some(Code::Replayed));
    let (input, signature, _) = sign(&own, "GET", &uri, None, now - 3600, 3);
    let late = get(&uri, &input, &signature);
    assert_eq!(late.code, Some(Code::ClockSkew));
    assert!(late.headers.contains_key("kybisis-time"));

    // The body belongs to the signature.
    let log = format!("{uri}/log");
    for (nonce, body, expected) in [
        (4, b"two", Code::BadSignature),
        // Accepted, and only then found to be no message.
        (5, b"one", Code::BadRequest),
    ] {
        let (input, signature, digest) = sign(&own, "POST", &log, Some(b"one"), now, nonce);
        let digest = digest.unwrap();
        let headers = [
            ("signature-input", input.as_str()),
            ("signature", signature.as_str()),
            ("content-digest", digest.as_str()),
        ];
        assert_eq!(send("POST", &log, &headers, body).code, Some(expected));
    }

    // Browsers: only the configured site may read answers.
    let preflight = |site: &str| {
        let answer = send(
            "OPTIONS",
            &uri,
            &[("origin", site), ("access-control-request-method", "GET")],
            &[],
        );
        answer.headers.get("access-control-allow-origin").cloned()
    };
    assert_eq!(preflight(site).unwrap(), site);
    assert_eq!(preflight("https://other.example"), None);
}

fn own_member_key(grant: &Path) -> kybisis_core::sign::SigningKey {
    let text = std::fs::read_to_string(grant).unwrap();
    let text = text.trim().rsplit(':').next().unwrap().to_owned();
    let bytes = kybisis_core::wire::bytes_from_text(&text).unwrap();
    let value = kybisis_core::cbor::decode(&bytes).unwrap();
    let secret = value.as_array().unwrap()[3].as_fixed().unwrap();
    AdminSecret::new(secret).member_secret().signing_key()
}
