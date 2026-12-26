//! Connecting devices through the relay of the real program (plan, section 17: P01).

mod common;

use std::thread;

use common::{Proxy, Server, field, free_port, text};
use kybisis_client::{Display, Error, Met, NewDevice, Outcome, Session, read};
use kybisis_core::cbor::Value;
use kybisis_core::connect::{Introduction, Plan};
use kybisis_core::wire::{Code, Failure, Join, to_text};

/// Lets the owner of `display` show a code at `relay` and the owner of `reader` read it.
fn meet(relay: &str, display: Introduction, reader: Introduction) -> (Met, Met) {
    let display = Display::new(relay, display).unwrap();
    let link = display.link();
    let waiting = thread::spawn(move || display.wait().unwrap());
    let reader = read(&link, reader).unwrap();
    (waiting.join().unwrap(), reader)
}

fn write(session: &mut Session, id: &str, value: &str) {
    session.put("notes", id, field(Value::text(value))).unwrap();
}

fn names(session: &mut Session) -> Vec<String> {
    let devices = session.devices().unwrap();
    devices.iter().map(|d| d.name.clone()).collect()
}

/// Both users agree. Returns the giver's session and the new one.
fn agree(
    server: &Server,
    name: &str,
    sides: (Met, Met),
    mut by: Session,
    new: NewDevice,
) -> [Session; 2] {
    let (giving, taking) = sides;
    let giver = thread::spawn(move || {
        assert!(giving.give(&mut by).unwrap());
        by
    });
    let taken = taking.take(&server.path(name), new).unwrap();
    [giver.join().unwrap(), taken]
}

#[test]
fn either_device_can_show_the_code() {
    let server = Server::new();
    let mut a = server.create("a");
    write(&mut a, "1", "hello");
    a.sync().unwrap();
    // The device with the vault shows it.
    let new = NewDevice::new("test", "Phone");
    let (tv, phone) = meet(&server.origin, a.introduce(false), new.introduce());
    assert_eq!(tv.value(), phone.value());
    assert_eq!(
        (tv.plan(), phone.plan()),
        (Plan::Give(false), Plan::Take(false))
    );
    assert_eq!(tv.other().name, "Phone");
    assert_eq!(phone.other().name, "a");
    let [a, mut phone] = agree(&server, "phone", (tv, phone), a, new);
    assert_eq!(phone.sync().unwrap(), Outcome::Current);
    assert_eq!(text(&phone, "1").unwrap(), "hello");
    assert!(!phone.is_admin());

    // The device without one shows it, and gets to manage the vault.
    let new = NewDevice::new("test", "Laptop");
    let (laptop, tv) = meet(&server.origin, new.introduce(), a.introduce(true));
    assert_eq!(laptop.value(), tv.value());
    let [mut a, mut laptop] = agree(&server, "laptop", (tv, laptop), a, new);
    assert_eq!(laptop.sync().unwrap(), Outcome::Current);
    assert!(laptop.is_admin());
    assert_eq!(names(&mut laptop), ["a", "Phone", "Laptop"]);
    // It really manages: also the first device.
    let first = a.device();
    laptop.remove(&first).unwrap();
    assert_eq!(a.sync().unwrap(), Outcome::Removed);
    assert_eq!(phone.sync().unwrap(), Outcome::Current);
    assert_eq!(names(&mut phone), ["Phone", "Laptop"]);
}

#[test]
fn nothing_is_shared_unless_both_agree() {
    let server = Server::new();
    let mut a = server.create("a");
    a.sync().unwrap();
    let new = NewDevice::new("test", "Phone");
    let (giver, taker) = meet(&server.origin, a.introduce(false), new.introduce());
    taker.decline().unwrap();
    assert!(giver.give(&mut a).is_err());
    assert_eq!(names(&mut a), ["a"]);

    let new = NewDevice::new("test", "Phone");
    let (giver, taker) = meet(&server.origin, a.introduce(false), new.introduce());
    let path = server.path("phone");
    let taking = thread::spawn(move || taker.take(&path, new).map(|_| ()));
    giver.decline().unwrap();
    assert!(taking.join().unwrap().is_err());
    assert_eq!(names(&mut a), ["a"]);
    assert!(!server.path("phone").exists());

    // A member cannot let anyone in.
    let b = server.join("b", &mut a);
    let new = NewDevice::new("test", "Phone");
    let (b, _) = meet(&server.origin, b.introduce(true), new.introduce());
    assert_eq!(b.plan(), Plan::NoAdministrator);
}

#[test]
fn a_code_works_once() {
    let server = Server::new();
    let a = server.create("a");
    let display = Display::new(&server.origin, a.introduce(false)).unwrap();
    let link = display.link();
    let waiting = thread::spawn(move || display.wait().map(|_| ()));
    let first = read(&link, NewDevice::new("test", "first").introduce()).unwrap();
    let second = read(&link, NewDevice::new("test", "second").introduce());
    assert!(second.unwrap_err().to_string().contains("show a new one"));
    drop(first);
    waiting.join().unwrap().unwrap();
    // One that was never shown.
    let mut other = link.clone();
    let last = if link.ends_with('A') { "Q" } else { "A" };
    let at = link.len() - 80;
    other.replace_range(at..=at, last);
    assert!(read(&other, NewDevice::new("test", "third").introduce()).is_err());
}

#[test]
fn a_bad_connection_does_not_stop_it() {
    let port = free_port();
    let proxy = Proxy::new(port);
    let server = Server::with(port, proxy.origin.clone(), "");
    let mut a = server.create("a");
    a.sync().unwrap();
    // The phone's answers get lost again and again. The other device has a good connection.
    let direct = format!("http://127.0.0.1:{port}");
    let new = NewDevice::new("test", "Phone");
    let display = Display::new(&direct, a.introduce(false)).unwrap();
    let link = display.link().replace(&direct, &proxy.origin);
    let waiting = thread::spawn(move || display.wait().unwrap());
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (stop, budget) = (done.clone(), proxy.budget.clone());
    let trouble = thread::spawn(move || {
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            budget.store(700, std::sync::atomic::Ordering::Relaxed);
            thread::sleep(std::time::Duration::from_millis(150));
        }
        budget.store(i64::MAX, std::sync::atomic::Ordering::Relaxed);
    });
    let phone = read(&link, new.introduce()).unwrap();
    let tv = waiting.join().unwrap();
    assert_eq!(tv.value(), phone.value());
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    trouble.join().unwrap();
    let [mut a, mut phone] = agree(&server, "phone", (tv, phone), a, new);
    assert_eq!(phone.sync().unwrap(), Outcome::Current);
    assert_eq!(names(&mut a), ["a", "Phone"]);
}

fn call(method: &str, uri: &str, token: Option<&str>, body: &[u8]) -> Option<Code> {
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .allow_non_standard_methods(true)
        .build()
        .new_agent();
    let mut request = ureq::http::Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        request = request.header("kybisis-token", token);
    }
    let mut response = agent.run(request.body(body).unwrap()).unwrap();
    let content = response.body_mut().read_to_vec().unwrap();
    Failure::decode(&content).ok().map(|f| f.code)
}

#[test]
fn p01_a_stranger_cannot_use_the_relay_for_someone_elses_exchange() {
    let server = Server::new();
    let connect = format!("{}/v1/connect", server.origin);
    let own = Join {
        join: [1; 16],
        token: [2; 16],
    };
    let body = own.encode().unwrap();
    assert_eq!(call("POST", &connect, None, &body), None);
    // Everything about a session looks the same to someone without its token.
    let session = to_text(&[7; 16]);
    for token in [None, Some("AgICAgICAgICAgICAgICAg"), Some("nonsense")] {
        for (method, path) in [
            ("GET", "display/0"),
            ("POST", "display/0"),
            ("DELETE", "display"),
            ("GET", "reader/0?wait=1"),
        ] {
            let uri = format!("{connect}/{session}/{path}");
            assert_eq!(call(method, &uri, token, b"x"), Some(Code::NotFound));
        }
    }
    // It stops someone who tries codes, and says so.
    let guess = |n: u8| {
        let join = Join {
            join: [n; 16],
            token: [0; 16],
        };
        call(
            "POST",
            &format!("{connect}/join"),
            None,
            &join.encode().unwrap(),
        )
    };
    let answers: Vec<_> = (10..40).map(guess).collect();
    assert_eq!(answers[0], Some(Code::NotFound));
    assert_eq!(answers[29], Some(Code::RateLimited));

    let port = free_port();
    let origin = format!("http://127.0.0.1:{port}");
    let closed = Server::with(port, origin, "relay = false");
    let uri = format!("{}/v1/connect", closed.origin);
    assert_eq!(call("POST", &uri, None, &body), Some(Code::NotFound));
}

#[test]
fn an_administrator_who_joined_later_can_repair_the_vault_alone() {
    let mut server = Server::new();
    let mut a = server.create("a");
    let mut b = server.join("b", &mut a);
    write(&mut a, "1", "hello");
    a.sync().unwrap();
    b.sync().unwrap();
    let backups = server.path("elsewhere");
    let made = server
        .command(&["backup", backups.to_str().unwrap()])
        .unwrap();
    for name in ["c", "d"] {
        let gone = server.join(name, &mut a);
        a.remove(&gone.device()).unwrap();
    }
    // Two replacements happened before this one joins.
    let mut late = server.add("late", &mut a, true);
    late.sync().unwrap();
    drop(a);
    server.kill();
    std::fs::remove_dir_all(server.path("data")).unwrap();
    server.command(&["restore", "--from", made.trim()]).unwrap();
    server.start();
    assert_eq!(late.sync().unwrap(), Outcome::Unknown);
    assert_eq!(late.confirm().unwrap(), Outcome::Current);
    // Offline since before the first replacement.
    assert_eq!(b.sync().unwrap(), Outcome::Current);
    assert_eq!(b.vault(), late.vault());
    assert_eq!(text(&b, "1").unwrap(), "hello");
}

#[test]
fn links_that_are_something_else_are_refused() {
    let new = || NewDevice::new("test", "x").introduce();
    for link in [
        "",
        "https://sync.example.org/c#setup=AAAA",
        "https://sync.example.org/c#connect=AAAA",
    ] {
        assert!(matches!(read(link, new()), Err(Error::Invalid(_))));
    }
    let code = to_text(&[9; 64]);
    let insecure = format!("http://sync.example.org/c#connect={code}");
    assert!(matches!(read(&insecure, new()), Err(Error::Invalid(_))));
}
