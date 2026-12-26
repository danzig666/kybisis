//! Connecting devices through the relay of the real program (plan, section 17: P01).

mod common;

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use common::{Proxy, Server, dial, field, free_port, text};
use kybisis_client::{Display, Error, Met, NewDevice, Outcome, Reason, Session, read, read_digits};
use kybisis_core::cbor::Value;
use kybisis_core::connect::{Digits, Introduction, PERSONAL, Plan, SHARED};
use kybisis_core::wire::{Code, Exchange, Failure, Join, Open, Place, to_text};

/// Lets the owner of `display` show a code at `relay` and the owner of `reader` read it.
fn meet(relay: &str, display: Introduction, reader: Introduction) -> (Met, Met) {
    let display = Display::new(&dial(), relay, display).unwrap();
    let link = display.link();
    let waiting = thread::spawn(move || display.wait().unwrap());
    let reader = read(&dial(), &link, reader).unwrap();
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
    let taken = taking.take(&dial(), &server.path(name), new).unwrap();
    [giver.join().unwrap(), taken]
}

#[test]
fn either_device_can_show_the_code() {
    let server = Server::new();
    let mut a = server.create("a");
    write(&mut a, "1", "hello");
    a.sync().unwrap();
    // The device with the vault shows it.
    let new = NewDevice::new("test", "Phone", PERSONAL);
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
    let new = NewDevice::new("test", "Laptop", PERSONAL);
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
    let new = NewDevice::new("test", "Phone", PERSONAL);
    let (giver, taker) = meet(&server.origin, a.introduce(false), new.introduce());
    taker.decline().unwrap();
    assert!(giver.give(&mut a).is_err());
    assert_eq!(names(&mut a), ["a"]);

    let new = NewDevice::new("test", "Phone", PERSONAL);
    let (giver, taker) = meet(&server.origin, a.introduce(false), new.introduce());
    let path = server.path("phone");
    let taking = thread::spawn(move || taker.take(&dial(), &path, new).map(|_| ()));
    giver.decline().unwrap();
    assert!(taking.join().unwrap().is_err());
    assert_eq!(names(&mut a), ["a"]);
    assert!(!server.path("phone").exists());

    // A member cannot let anyone in.
    let b = server.join("b", &mut a);
    let new = NewDevice::new("test", "Phone", PERSONAL);
    let (b, _) = meet(&server.origin, b.introduce(true), new.introduce());
    assert_eq!(b.plan(), Plan::NoAdministrator);
}

#[test]
fn a_code_works_once() {
    let server = Server::new();
    let a = server.create("a");
    let display = Display::new(&dial(), &server.origin, a.introduce(false)).unwrap();
    let link = display.link();
    let waiting = thread::spawn(move || display.wait().map(|_| ()));
    let first = read(
        &dial(),
        &link,
        NewDevice::new("test", "first", PERSONAL).introduce(),
    )
    .unwrap();
    let second = read(
        &dial(),
        &link,
        NewDevice::new("test", "second", PERSONAL).introduce(),
    );
    assert!(second.unwrap_err().to_string().contains("show a new one"));
    drop(first);
    waiting.join().unwrap().unwrap();
    // One that was never shown.
    let mut other = link.clone();
    let last = if link.ends_with('A') { "Q" } else { "A" };
    let at = link.len() - 80;
    other.replace_range(at..=at, last);
    assert!(
        read(
            &dial(),
            &other,
            NewDevice::new("test", "third", PERSONAL).introduce()
        )
        .is_err()
    );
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
    let new = NewDevice::new("test", "Phone", PERSONAL);
    let display = Display::new(&dial(), &direct, a.introduce(false)).unwrap();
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
    let phone = read(&dial(), &link, new.introduce()).unwrap();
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
    let own = Open {
        join: [1; 16],
        token: [2; 16],
        digits: true,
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
            join: Place::Code([n; 16]),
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
    let new = || NewDevice::new("test", "x", PERSONAL).introduce();
    for link in [
        "",
        "https://sync.example.org/c#setup=AAAA",
        "https://sync.example.org/c#connect=AAAA",
    ] {
        let refused = read(&dial(), link, new());
        assert!(matches!(refused, Err(Error::Connecting(Reason::NotACode))));
    }
    let code = to_text(&[9; 64]);
    let insecure = format!("http://sync.example.org/c#connect={code}");
    assert!(matches!(
        read(&dial(), &insecure, new()),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn waiting_at_the_relay_ends() {
    let server = Server::new();
    let connect = format!("{}/v1/connect", server.origin);
    let token = [2; 16];
    let body = Open {
        join: [1; 16],
        token,
        digits: false,
    };
    let mut answer = ureq::post(&connect)
        .send(&body.encode().unwrap()[..])
        .unwrap();
    let exchange = Exchange::decode(&answer.body_mut().read_to_vec().unwrap()).unwrap();
    let side = format!("{connect}/{}/display", to_text(&exchange.session));
    let wait = |seconds: u32| {
        let begun = Instant::now();
        let mut answer = ureq::get(format!("{side}/0?wait={seconds}"))
            .config()
            .http_status_as_error(false)
            .build()
            .header("kybisis-token", to_text(&token))
            .call()
            .unwrap();
        let content = answer.body_mut().read_to_vec().unwrap();
        (answer.status().as_u16(), content, begun.elapsed())
    };
    // Nobody comes.
    let (status, content, took) = wait(1);
    assert_eq!((status, content.len()), (200, 0));
    assert!(took >= Duration::from_millis(900) && took < Duration::from_secs(10));
    // It is over while someone waits.
    thread::scope(|scope| {
        let waiting = scope.spawn(|| wait(30));
        thread::sleep(Duration::from_millis(500));
        assert_eq!(call("DELETE", &side, Some(&to_text(&token)), b""), None);
        let (status, content, took) = waiting.join().unwrap();
        assert_eq!(status, 404);
        assert_eq!(Failure::decode(&content).unwrap().code, Code::NotFound);
        assert!(took < Duration::from_secs(10));
    });
}

#[test]
fn a_device_that_got_no_answer_is_on_the_list() {
    let server = Server::new();
    let mut a = server.create("a");
    a.sync().unwrap();
    let new = NewDevice::new("test", "Phone", PERSONAL);
    let (giver, taker) = meet(&server.origin, a.introduce(false), new.introduce());
    // It agrees and is never heard of again, because it cannot store the vault.
    let nowhere = server.path("missing").join("phone");
    let taking = thread::spawn(move || taker.take(&dial(), &nowhere, new).map(|_| ()));
    let giving = thread::spawn(move || {
        let done = giver.give(&mut a);
        (a, done)
    });
    assert!(taking.join().unwrap().is_err());
    let (mut a, done) = giving.join().unwrap();
    assert!(!done.unwrap());
    assert_eq!(names(&mut a), ["a", "Phone"]);
}

/// The service refuses without reading the body. The device is still sending it.
#[test]
fn a_refusal_arrives_while_the_body_is_on_its_way() {
    use std::io::{Read, Write};
    let server = Server::new();
    let path = format!("/v1/connect/{}/display/0", to_text(&[7; 16]));
    for size in [1, 200_000] {
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", server.port)).unwrap();
        let head = format!("POST {path} HTTP/1.1\r\nhost: test\r\ncontent-length: {size}\r\n\r\n");
        stream.write_all(head.as_bytes()).unwrap();
        // By now it has answered.
        thread::sleep(Duration::from_millis(200));
        stream.write_all(&vec![0; size]).unwrap();
        thread::sleep(Duration::from_millis(200));
        let mut answer = Vec::new();
        let begun = Instant::now();
        stream.read_to_end(&mut answer).unwrap();
        assert!(answer.starts_with(b"HTTP/1.1 404"), "{size} bytes");
        assert!(begun.elapsed() < Duration::from_secs(1));
    }
}

#[test]
fn digits_connect_without_a_camera() {
    let server = Server::new();
    let mut a = server.create("a");
    write(&mut a, "1", "hello");
    a.sync().unwrap();
    for (name, vault_shows) in [("Phone", true), ("TV", false)] {
        let new = NewDevice::new("test", name, PERSONAL);
        let mut sides = [a.introduce(false), new.introduce()];
        if !vault_shows {
            sides.reverse();
        }
        let [shows, types] = sides;
        let display = Display::new(&dial(), &server.origin, shows).unwrap();
        let digits = display.digits().unwrap();
        assert_eq!(digits.len(), 11, "{digits}");
        let typed = Digits::parse(&digits.replace('-', " ")).unwrap();
        let waiting = thread::spawn(move || display.wait().unwrap());
        let reader = read_digits(&dial(), &server.origin, &typed, types).unwrap();
        let display = waiting.join().unwrap();
        assert_eq!(display.value(), reader.value());
        let sides = if vault_shows {
            (display, reader)
        } else {
            (reader, display)
        };
        let [giver, mut taken] = agree(&server, name, sides, a, new);
        a = giver;
        taken.sync().unwrap();
        assert_eq!(text(&taken, "1").unwrap(), "hello");
        // They work once.
        let again = read_digits(&dial(), &server.origin, &typed, a.introduce(false));
        assert!(matches!(again, Err(Error::Connecting(Reason::Expired))));
    }
    assert_eq!(names(&mut a), ["a", "Phone", "TV"]);
}

#[test]
fn wrong_digits_end_the_invitation() {
    let server = Server::new();
    let mut a = server.create("a");
    a.sync().unwrap();
    let new = || NewDevice::new("test", "Phone", PERSONAL).introduce();
    let display = Display::new(&dial(), &server.origin, a.introduce(false)).unwrap();
    let (digits, link) = (display.digits().unwrap(), display.link());
    let waiting = thread::spawn(move || display.wait().map(|_| ()));
    // The last one is wrong, as after a slip of the finger.
    let (start, last) = digits.split_at(10);
    let wrong = format!("{start}{}", if last == "0" { "1" } else { "0" });
    let begun = Instant::now();
    let refused = read_digits(
        &dial(),
        &server.origin,
        &Digits::parse(&wrong).unwrap(),
        new(),
    );
    let message = refused.unwrap_err().to_string();
    assert!(message.contains("digits were not the same"), "{message}");
    let message = waiting.join().unwrap().unwrap_err().to_string();
    assert!(message.contains("digits were not the same"), "{message}");
    // Nobody waits for the relay to forget it, and nobody gets another guess.
    assert!(begun.elapsed() < Duration::from_secs(10));
    assert!(
        read_digits(
            &dial(),
            &server.origin,
            &Digits::parse(&digits).unwrap(),
            new()
        )
        .is_err()
    );
    assert!(read(&dial(), &link, new()).is_err());
    assert_eq!(names(&mut a), ["a"]);
}

/// Someone who tries locators, or the relay itself, sends whatever it likes.
#[test]
fn a_stranger_in_the_readers_place_gets_nothing() {
    let server = Server::new();
    let connect = format!("{}/v1/connect", server.origin);
    let owner = NewDevice::new("test", "TV", PERSONAL);
    // Not a point, a point of another length, and a good point without the digits.
    let mut good = vec![4];
    good.extend(from_hex(
        "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296",
    ));
    good.extend(from_hex(
        "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5",
    ));
    for first in [vec![4; 65], good[..64].to_vec(), good] {
        let display = Display::new(&dial(), &server.origin, owner.introduce()).unwrap();
        let digits = Digits::parse(&display.digits().unwrap()).unwrap();
        let waiting = thread::spawn(move || display.wait().map(|_| ()));
        let token = [9; 16];
        let join = Join {
            join: Place::Locator(digits.locator().to_owned()),
            token,
        };
        let mut answer = ureq::post(format!("{connect}/join"))
            .send(&join.encode().unwrap()[..])
            .unwrap();
        let exchange = Exchange::decode(&answer.body_mut().read_to_vec().unwrap()).unwrap();
        assert_eq!(exchange.locator, None);
        let own = NewDevice::new("test", "Phone", PERSONAL).introduce();
        let taken = read_digits(&dial(), &server.origin, &digits, own).unwrap_err();
        assert!(taken.to_string().contains("another device has used"));
        let side = format!("{connect}/{}/reader", to_text(&exchange.session));
        let token = to_text(&token);
        assert_eq!(
            call("POST", &format!("{side}/0"), Some(&token), &first),
            None
        );
        // The display may have ended it already.
        call("POST", &format!("{side}/1"), Some(&token), &[7; 32]);
        assert!(waiting.join().unwrap().is_err());
    }
}

fn from_hex(text: &str) -> Vec<u8> {
    (0..text.len() / 2)
        .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

fn open_server(top: &str) -> Server {
    let port = free_port();
    open_server_at(port, format!("http://127.0.0.1:{port}"), top)
}

fn open_server_at(port: u16, origin: String, top: &str) -> Server {
    let server = Server::with(port, origin, "create = \"open\"");
    if !top.is_empty() {
        let path = server.path("kybisis.toml");
        let config = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            &path,
            config.replace("[storage]", &format!("[storage]\n{top}")),
        )
        .unwrap();
        server.command(&["reload"]).unwrap();
    }
    server
}

#[test]
fn two_new_devices_make_a_vault_while_they_connect() {
    let server = open_server("");
    // Two televisions: the one where someone types manages the other.
    for (shown, typed, typed_makes) in [
        (SHARED, SHARED, true),
        (PERSONAL, SHARED, false),
        (SHARED, PERSONAL, true),
    ] {
        let name = |side: &str| format!("{side}{shown}{typed}");
        let new = [
            NewDevice::new("test", "shown", shown),
            NewDevice::new("test", "typed", typed),
        ];
        let display = Display::new(&dial(), &server.origin, new[0].introduce()).unwrap();
        let digits = Digits::parse(&display.digits().unwrap()).unwrap();
        let waiting = thread::spawn(move || display.wait().unwrap());
        let reader = read_digits(&dial(), &server.origin, &digits, new[1].introduce()).unwrap();
        let display = waiting.join().unwrap();
        assert_eq!(display.value(), reader.value());
        let [shown, typed] = new;
        let mut sides = [(display, shown, name("s")), (reader, typed, name("t"))];
        if typed_makes {
            sides.reverse();
        }
        let [(makes, maker, made), (takes, taker, taken)] = sides;
        assert_eq!(makes.plan(), Plan::Found);
        assert_eq!(takes.plan(), Plan::Take(false));
        let (made, taken) = (server.path(&made), server.path(&taken));
        let making = thread::spawn(move || makes.found(&dial(), &made, maker).unwrap());
        let mut b = takes.take(&dial(), &taken, taker).unwrap();
        let (mut a, done) = making.join().unwrap();
        assert!(done && a.is_admin() && !b.is_admin());
        assert_eq!(a.vault(), b.vault());
        write(&mut a, "1", "from the first");
        a.sync().unwrap();
        assert_eq!(b.sync().unwrap(), Outcome::Current);
        assert_eq!(text(&b, "1").unwrap(), "from the first");
        assert_eq!(names(&mut a).len(), 2);
    }
}

#[test]
fn an_open_service_has_a_limit_and_others_ask_for_a_link() {
    let server = open_server("open_vaults = 1");
    let new = || NewDevice::new("test", "x", PERSONAL);
    let both = || {
        let (display, reader) = (new(), new());
        let sides = meet(&server.origin, display.introduce(), reader.introduce());
        (sides, display, reader)
    };
    let ((display, reader), shown, typed) = both();
    let late = both();
    let (first, second) = (server.path("1"), server.path("2"));
    let making = thread::spawn(move || reader.found(&dial(), &first, typed).unwrap());
    display.take(&dial(), &second, shown).unwrap();
    let (mut a, _) = making.join().unwrap();

    // Now it is full. New devices learn that at once, and those that met before when they go on.
    let ((display, reader), ..) = both();
    assert_eq!(
        (display.plan(), reader.plan()),
        (Plan::NoVault, Plan::NoVault)
    );
    let ((display, reader), shown, typed) = late;
    assert_eq!(reader.plan(), Plan::Found);
    let (third, fourth) = (server.path("3"), server.path("4"));
    let refused = thread::spawn({
        let third = third.clone();
        move || reader.found(&dial(), &third, typed).unwrap_err()
    });
    let told = display.take(&dial(), &fourth, shown).unwrap_err();
    assert!(told.to_string().contains("declined"), "{told}");
    assert!(matches!(refused.join().unwrap(), Error::Refused(f) if f.code == Code::NotAllowed));
    assert!(!third.exists() && !fourth.exists());
    // The one vault still works, also for replacing it, and a link still makes another one.
    let mut b = server.join("b", &mut a);
    let key = b.device();
    a.remove(&key).unwrap();
    assert_eq!(b.sync().unwrap(), Outcome::Removed);
    server.create("with a link");

    let closed = Server::new();
    let (display, reader) = meet(&closed.origin, new().introduce(), new().introduce());
    assert_eq!(display.plan(), Plan::NoVault);
    assert_eq!(reader.plan(), Plan::NoVault);
}

#[test]
fn a_vault_refused_at_the_second_attempt_leaves_no_file() {
    let port = free_port();
    let proxy = Proxy::new(port);
    let server = Arc::new(open_server_at(
        port,
        proxy.origin.clone(),
        "open_vaults = 1",
    ));
    let new = || NewDevice::new("test", "x", PERSONAL);
    let (shown, typed) = (new(), new());
    let (display, reader) = meet(&proxy.origin, shown.introduce(), typed.introduce());
    let (first, second) = (server.path("1"), server.path("2"));
    let other = server.clone();
    proxy.lose(b"POST /v1/vaults/", move || {
        // Someone else takes the last place meanwhile.
        other.create("other");
    });
    let making = thread::spawn({
        let first = first.clone();
        move || reader.found(&dial(), &first, typed).unwrap_err()
    });
    let taking = thread::spawn(move || display.take(&dial(), &second, shown).unwrap_err());
    let refused = making.join().unwrap();
    assert!(
        matches!(&refused, Error::Refused(f) if f.code == Code::NotAllowed),
        "{refused:?}"
    );
    assert!(taking.join().unwrap().to_string().contains("declined"));
    assert!(!first.exists());
}
