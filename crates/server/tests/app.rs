//! Native apps with the real server.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Server, dial, field, free_port, text};
use kybisis_client::{
    App, Batch, Connecting, Error, Moved, Options, Reason, RecordKey, Session, State, Status, Step,
    Transport, Trouble, Value, Why, default_transport, read, read_archive,
};
use kybisis_core::wire::Code;
use ureq::http::{Request, Response};

/// The real network, which a test can cut or slow down.
struct Wire {
    real: Arc<dyn Transport>,
    is_cut: AtomicBool,
    /// How long answers to anything but a wait take longer.
    delay: Mutex<Duration>,
    /// Loses the answer to the next request with this method and end of its path.
    lose: Mutex<Option<(&'static str, &'static str)>>,
    /// Whether nothing works any more after that.
    cut_then: AtomicBool,
    seen: Mutex<Vec<(String, Vec<u8>)>>,
    open: AtomicUsize,
}

impl Wire {
    fn new() -> Arc<Wire> {
        Arc::new(Wire {
            real: default_transport().unwrap(),
            is_cut: AtomicBool::new(false),
            delay: Mutex::default(),
            lose: Mutex::default(),
            cut_then: AtomicBool::new(false),
            seen: Mutex::default(),
            open: AtomicUsize::new(0),
        })
    }

    fn cut(&self, is_cut: bool) {
        self.is_cut.store(is_cut, Ordering::Relaxed);
    }

    /// Requests so far that start like this, such as `POST`.
    fn seen(&self, start: &str) -> Vec<(String, Vec<u8>)> {
        let seen = self.seen.lock().unwrap();
        let found = seen.iter().filter(|(line, _)| line.starts_with(start));
        found.cloned().collect()
    }
}

impl Transport for Wire {
    fn run(&self, request: Request<Vec<u8>>) -> Result<Response<Vec<u8>>, String> {
        let line = format!("{} {}", request.method(), request.uri());
        let is_wait = line.contains("wait=") && !line.contains("wait=0");
        self.seen
            .lock()
            .unwrap()
            .push((line.clone(), request.body().clone()));
        if self.is_cut.load(Ordering::Relaxed) {
            return Err("cut".to_owned());
        }
        self.open.fetch_add(usize::from(is_wait), Ordering::Relaxed);
        let answer = self.real.run(request);
        self.open.fetch_sub(usize::from(is_wait), Ordering::Relaxed);
        if !is_wait {
            std::thread::sleep(*self.delay.lock().unwrap());
        }
        let lost = self
            .lose
            .lock()
            .unwrap()
            .take_if(|(method, end)| line.starts_with(*method) && line.ends_with(*end));
        match lost {
            Some(_) => {
                self.cut(self.cut_then.load(Ordering::Relaxed));
                Err("lost".to_owned())
            }
            None => answer,
        }
    }
}

struct Device {
    app: App,
    wire: Arc<Wire>,
    options: Options,
}

impl Device {
    fn new(server: &Server, name: &str) -> Device {
        Device::with(server, name, |_| ())
    }

    fn with(server: &Server, name: &str, change: impl FnOnce(&mut Options)) -> Device {
        let wire = Wire::new();
        let mut options = Options::new(server.path(name), "test");
        options.device_name = name.to_owned();
        options.relay = Some(server.origin.clone());
        options.is_shared = name.starts_with("TV");
        options.is_live = true;
        options.transport = Some(wire.clone());
        change(&mut options);
        let app = App::open(options.clone(), || {}).unwrap();
        Device { app, wire, options }
    }

    /// As after switching it off and on.
    fn restart(&mut self) {
        self.app.close();
        self.app = App::open(self.options.clone(), || {}).unwrap();
    }

    fn put(&self, id: &str, value: &str) {
        self.app
            .put("notes", id, field(Value::text(value)))
            .unwrap();
    }

    fn notes(&self) -> BTreeMap<String, String> {
        let notes = self.app.list("notes");
        let text = |fields: &BTreeMap<String, Value>| fields["value"].as_text().unwrap().to_owned();
        notes
            .iter()
            .map(|(id, item)| (id.clone(), text(&item.fields)))
            .collect()
    }

    fn until(&self, what: &str, time: Duration, is_so: impl Fn(&Device) -> bool) {
        let begun = Instant::now();
        let mut seen = 0;
        while !is_so(self) {
            let status = self.app.status();
            assert!(begun.elapsed() < time, "{what} did not happen: {status:?}");
            // News wake it up. The rest is for what is not in the app.
            seen = self.app.wait_for_news(seen, Duration::from_millis(100));
        }
    }

    fn until_state(&self, state: State) -> Status {
        let what = format!("{state:?}");
        self.until(&what, Duration::from_secs(20), |d| {
            d.app.status().state == state
        });
        self.app.status()
    }

    /// Until it has everything and waits for news.
    fn until_idle(&self) {
        self.until("waiting", Duration::from_secs(20), |d| {
            let status = d.app.status();
            status.state == State::Current
                && status.pending == 0
                && d.wire.open.load(Ordering::Relaxed) > 0
        });
    }

    fn step(&self, connecting: &Connecting, is_it: impl Fn(&Step) -> bool) -> Step {
        let begun = Instant::now();
        let mut seen = 0;
        loop {
            let step = connecting.step();
            if is_it(&step) {
                return step;
            }
            assert!(begun.elapsed() < Duration::from_secs(20), "{step:?}");
            seen = self.app.wait_for_news(seen, Duration::from_millis(100));
        }
    }
}

fn is_shown(step: &Step) -> bool {
    matches!(step, Step::Code { code: Some(_), .. })
}

fn is_question(step: &Step) -> bool {
    matches!(step, Step::Confirm { .. })
}

fn is_done(step: &Step) -> bool {
    matches!(step, Step::Done { .. })
}

/// Connects two devices with digits. Gives the questions they asked.
fn pair(shows: &Device, types: &Device, merge: bool) -> [Step; 2] {
    let (showing, typing) = (shows.app.connect(), types.app.connect());
    showing.start(false);
    let Step::Code {
        code: Some(code), ..
    } = shows.step(&showing, is_shown)
    else {
        unreachable!()
    };
    typing.enter(code.digits.as_ref().unwrap());
    let questions = [
        shows.step(&showing, is_question),
        types.step(&typing, is_question),
    ];
    let value = |step: &Step| match step {
        Step::Confirm { value, .. } => value.clone(),
        _ => unreachable!(),
    };
    assert_eq!(value(&questions[0]), value(&questions[1]));
    showing.confirm(merge);
    typing.confirm(merge);
    shows.step(&showing, is_done);
    types.step(&typing, is_done);
    questions
}

fn open_server() -> Server {
    let port = free_port();
    Server::with(
        port,
        format!("http://127.0.0.1:{port}"),
        "create = \"open\"",
    )
}

fn setup_link(server: &Server) -> String {
    let link = server.command(&["link"]).unwrap();
    link.lines().next().unwrap().to_owned()
}

fn with_vault(server: &Server, name: &str) -> Device {
    let device = Device::new(server, name);
    let connecting = device.app.connect();
    connecting.enter(&setup_link(server));
    device.step(
        &connecting,
        |s| matches!(s, Step::Code { is_created, .. } if *is_created),
    );
    device
}

const SOON: Duration = Duration::from_secs(5);

/// One program manages the devices of several apps. Nobody tells it which app that is.
#[test]
fn a_manager_joins_whatever_app_lets_it_in() {
    let server = Server::new();
    let tv = with_vault(&server, "tv");
    tv.put("a", "1");
    let manager = |name: &str| {
        Device::with(&server, name, |options| {
            options.app = "*".to_owned();
            options.relay = None;
        })
    };
    let mut phone = manager("phone");
    assert_eq!((phone.app.app(), phone.app.service()), ("*".into(), None));

    let (showing, typing) = (tv.app.connect(), phone.app.connect());
    showing.start(false);
    let Step::Code {
        code: Some(code), ..
    } = tv.step(&showing, is_shown)
    else {
        unreachable!()
    };
    typing.enter(&code.link);
    // The television's user is told that it will manage devices, although nobody chose that there.
    for (device, connecting) in [(&tv, &showing), (&phone, &typing)] {
        let question = device.step(connecting, is_question);
        assert!(matches!(question, Step::Confirm { as_admin: true, .. }));
    }
    showing.confirm(true);
    typing.confirm(true);
    tv.step(&showing, is_done);
    phone.step(&typing, is_done);

    phone.restart();
    assert_eq!(phone.app.app(), tv.app.app());
    assert_eq!(phone.app.service(), Some(server.origin.clone()));
    assert_eq!(phone.notes(), tv.notes());
    assert!(phone.app.status().is_admin);
    let key = phone.app.devices().iter().find(|d| !d.is_this).unwrap().key;
    phone.app.remove_device(key).unwrap();
    tv.app.sync().unwrap();
    assert_eq!(tv.app.status().state, State::Removed);

    // An access code says it as well.
    let sheet = phone.app.new_recovery_sheet().unwrap();
    let other = manager("other");
    let connecting = other.app.connect();
    connecting.enter(&sheet.link);
    other.step(&connecting, is_done);
    assert_eq!(other.app.app(), phone.app.app());

    // It has nothing to make a vault for.
    let lost = manager("lost");
    let connecting = lost.app.connect();
    connecting.enter(&setup_link(&server));
    lost.step(&connecting, |s| matches!(s, Step::Failed { .. }));
}

/// The first exit criterion for televisions: both have favourites, nobody types more than digits,
/// and everything is there after they were switched off.
#[test]
fn two_televisions_connect_with_digits_and_keep_everything() {
    let server = open_server();
    let mut one = Device::new(&server, "TV 1");
    let mut two = Device::new(&server, "TV 2");
    one.put("a", "from one");
    two.put("b", "from two");
    assert_eq!(one.app.status().state, State::Local);
    let questions = pair(&one, &two, true);
    // The one where someone types manages the other.
    assert!(matches!(
        questions[0],
        Step::Confirm {
            gives: false,
            count: 1,
            ..
        }
    ));
    assert!(matches!(
        questions[1],
        Step::Confirm {
            gives: true,
            makes: true,
            ..
        }
    ));
    let both = |d: &Device| d.notes().len() == 2;
    one.until("the note of the other", SOON, both);
    two.until("the note of the other", SOON, both);
    assert_eq!(one.notes(), two.notes());
    for device in [&mut one, &mut two] {
        let devices = device.app.devices();
        device.wire.cut(true);
        device.restart();
        assert_eq!(device.notes().len(), 2);
        assert_eq!(device.app.devices(), devices);
        assert_eq!(devices.len(), 2);
        device.until_state(State::Unavailable);
        assert!(device.app.status().synced_ms.is_some());
        device.wire.cut(false);
    }
    one.put("c", "after that");
    two.until("the new note", Duration::from_secs(10), |d| {
        d.notes().len() == 3
    });
    assert!(two.app.status().is_admin && !one.app.status().is_admin);
}

#[test]
fn an_edit_never_waits_for_a_request() {
    let server = Server::new();
    let device = with_vault(&server, "a");
    device.until_idle();
    let begun = Instant::now();
    device.put("1", "while it waits for news");
    assert!(begun.elapsed() < Duration::from_secs(1));
    assert_eq!(device.notes()["1"], "while it waits for news");
    // It does not take until the service has answered the wait.
    device.until("sending", SOON, |d| d.app.status().pending == 0);

    // The same while something is being sent, and while there is no network.
    *device.wire.delay.lock().unwrap() = Duration::from_secs(2);
    let before = device.wire.seen("POST").len();
    device.put("2", "slow");
    device.until("a request", SOON, |d| d.wire.seen("POST").len() > before);
    let begun = Instant::now();
    device.put("3", "during that");
    device.wire.cut(true);
    device.put("4", "without a network");
    assert!(begun.elapsed() < Duration::from_secs(1));
    assert_eq!(device.notes().len(), 4);
    device.until_state(State::Unavailable);
    let begun = Instant::now();
    device.put("5", "during a pause");
    assert!(begun.elapsed() < Duration::from_secs(1));
    *device.wire.delay.lock().unwrap() = Duration::ZERO;
    device.wire.cut(false);
    device.app.set_online(true);
    device.until("sending", Duration::from_secs(20), |d| {
        d.app.status().pending == 0
    });
}

/// What the service has, as another device sees it.
fn as_seen_by_another(server: &Server, device: &Device, name: &str) -> Vec<String> {
    let other = Device::new(server, name);
    pair(&other, device, true);
    other.notes().into_values().collect()
}

#[test]
fn an_app_that_is_not_live_asks_only_when_there_is_a_reason() {
    let server = Server::new();
    let mut a = with_vault(&server, "a");
    let b = Device::new(&server, "b");
    pair(&a, &b, false);
    a.options.is_live = false;
    a.restart();
    a.until_state(State::Current);
    let pause = || std::thread::sleep(Duration::from_millis(400));
    pause();
    let before = a.wire.seen("").len();
    b.put("1", "one");
    b.until("sending", SOON, |d| d.app.status().pending == 0);
    a.app.set_visible(false);
    pause();
    assert_eq!(a.wire.seen("").len(), before);
    assert!(a.notes().is_empty());
    a.app.set_visible(true);
    a.until("coming back", SOON, |d| d.notes().len() == 1);
    b.put("2", "two");
    b.until("sending", SOON, |d| d.app.status().pending == 0);
    a.put("3", "three");
    a.until("its own change", SOON, |d| d.notes().len() == 3);
    b.until("the change", SOON, |d| d.notes().len() == 3);
    pause();
    let sent = a.wire.seen("").len() - before;
    assert!(sent <= 4, "{sent} requests");
}

#[test]
fn only_a_wait_is_cut_off() {
    let server = Server::new();
    let device = with_vault(&server, "a");
    device.until_idle();
    *device.wire.delay.lock().unwrap() = Duration::from_millis(300);
    for n in 0..5 {
        let before = device.wire.seen("POST").len();
        device.put(&n.to_string(), "x");
        device.until("a request", SOON, |d| d.wire.seen("POST").len() > before);
        // None of these ends it.
        device.app.set_visible(true);
        device.app.set_online(true);
        device.put("other", &n.to_string());
    }
    device.until("sending", SOON, |d| d.app.status().pending == 0);
    *device.wire.delay.lock().unwrap() = Duration::ZERO;
    // An interrupted request would have been sent once more, the same to the byte.
    let mut sent = device.wire.seen("POST");
    let all = sent.len();
    sent.sort();
    sent.dedup();
    assert_eq!(sent.len(), all);
    assert_eq!(as_seen_by_another(&server, &device, "b").len(), 6);
}

#[test]
fn an_edit_is_stored_when_its_call_returns() {
    let server = Server::new();
    let device = with_vault(&server, "a");
    device.until_idle();
    device.wire.cut(true);
    device.put("1", "first");
    device
        .app
        .batch(|b| {
            b.put("notes", "2", field(Value::text("second")));
            b.delete("notes", "1");
        })
        .unwrap();
    let refused = device.app.batch(|b| {
        b.put("notes", "3", field(Value::text("third")));
        b.delete("notes", "unknown");
    });
    assert!(matches!(refused, Err(Error::Edit(_))));
    // What a computer that loses its power now would have.
    for suffix in ["", "-wal"] {
        let name = |start: &str| server.path(&format!("{start}{suffix}"));
        if name("a").exists() {
            std::fs::copy(name("a"), name("copy")).unwrap();
        }
    }
    let mut options = device.options.clone();
    options.path = server.path("copy");
    let copy = App::open(options, || {}).unwrap();
    assert_eq!(*copy.content(), *device.app.content());
    assert_eq!(device.notes().into_keys().collect::<Vec<_>>(), ["2"]);
}

#[test]
fn an_edit_reaches_another_device_at_once() {
    let server = Server::new();
    let one = with_vault(&server, "one");
    let two = Device::new(&server, "two");
    let questions = pair(&one, &two, true);
    assert!(matches!(
        questions[0],
        Step::Confirm {
            gives: true,
            makes: false,
            ..
        }
    ));
    for n in 0..5 {
        let (from, to) = if n % 2 == 0 {
            (&one, &two)
        } else {
            (&two, &one)
        };
        from.until_idle();
        to.until_idle();
        let id = n.to_string();
        from.put(&id, "x");
        to.until("the edit", SOON, |d| d.notes().contains_key(&id));
    }
}

#[test]
fn a_vault_can_replace_what_was_here() {
    let server = Server::new();
    let one = with_vault(&server, "one");
    one.put("a", "from one");
    let mut two = Device::new(&server, "two");
    two.put("b", "from two");
    pair(&one, &two, false);
    let only = |d: &Device| d.notes().into_values().collect::<Vec<_>>() == ["from one"];
    two.until("the content of the vault", SOON, only);
    two.restart();
    assert!(only(&two));
    one.until_idle();
    assert!(only(&one));
}

/// The records of the notes with these IDs that were different at a restore point.
fn different(device: &Device, point: i64, ids: &[&str]) -> BTreeSet<RecordKey> {
    let all = device.app.differences(point).unwrap().into_iter();
    all.map(|d| d.key)
        .filter(|key| ids.contains(&key.id.as_str()))
        .collect()
}

#[test]
fn what_was_replaced_can_be_restored_everywhere() {
    let server = Server::new();
    let one = with_vault(&server, "one");
    one.put("a", "from one");
    let mut two = Device::new(&server, "two");
    two.put("b", "from two");
    two.put("c", "not wanted");
    pair(&one, &two, false);
    let is = |d: &Device, all: &[(&str, &str)]| {
        let all = all.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned()));
        d.notes() == all.collect()
    };
    two.until("one's content", SOON, |d| is(d, &[("a", "from one")]));
    two.restart();

    let points = two.app.points().unwrap();
    let before = points.iter().find(|p| p.why == Why::Connect).unwrap();
    assert_eq!(different(&two, before.id, &["a", "b", "c"]).len(), 3);
    let keys = different(&two, before.id, &["b"]);
    assert_eq!(two.app.restore(before.id, &keys).unwrap(), 1);
    let both = [("a", "from one"), ("b", "from two")];
    assert!(is(&two, &both));
    one.until("the restored record", SOON, |d| is(d, &both));

    // And back again.
    let undo = two.app.points().unwrap()[0];
    assert_eq!(undo.why, Why::Restore);
    let keys = different(&two, undo.id, &["b"]);
    two.app.restore(undo.id, &keys).unwrap();
    one.until("one's content", SOON, |d| is(d, &[("a", "from one")]));
}

#[test]
fn a_file_carries_everything_to_a_device_that_was_never_connected() {
    let server = Server::new();
    let one = with_vault(&server, "one");
    one.put("a", "from one");
    one.put("b", "from one");
    one.wire.cut(true);
    one.put("c", "written offline");
    let file = server.path("copy.age");
    let passphrase = one.app.export(&file).unwrap();
    assert!(matches!(one.app.export(&file), Err(Error::Local(_))));
    read_archive(&file, "wrong").unwrap_err();

    let archive = read_archive(&file, &passphrase).unwrap();
    let two = Device::new(&server, "two");
    two.put("a", "from two");
    let preview = two.app.preview_import(&archive).unwrap();
    assert_eq!((preview.added.len(), preview.different.len()), (2, 1));
    assert_eq!(two.notes().len(), 1);
    assert_eq!(two.app.import(&archive, false).unwrap(), preview);
    assert_eq!(two.notes()["a"], "from two");
    assert_eq!(two.notes()["c"], "written offline");
    two.app.import(&archive, true).unwrap();
    assert_eq!(two.notes(), one.notes());

    // It can be taken back, and a device without a vault can export too.
    let point = two.app.points().unwrap()[0];
    assert_eq!(point.why, Why::Import);
    let again = server.path("again.age");
    let passphrase = two.app.export(&again).unwrap();
    let archive = read_archive(&again, &passphrase).unwrap();
    assert_eq!(one.app.import(&archive, true).unwrap().same, 3);

    // What was imported reaches the other devices like any edit.
    one.app.delete("notes", "b").unwrap();
    assert_eq!(
        one.app.import(&archive, true).unwrap().deleted_here.len(),
        1
    );
    one.wire.cut(false);
    one.app.sync().unwrap();
    let three = Device::new(&server, "three");
    pair(&one, &three, true);
    three.until("the imported record", SOON, |d| d.notes() == one.notes());
    assert_eq!(three.notes().len(), 3);

    let mut options = Options::new(server.path("other.db"), "another");
    options.transport = Some(Wire::new());
    let other = App::open(options, || {}).unwrap();
    assert!(matches!(
        other.import(&archive, true),
        Err(Error::Invalid(_))
    ));
}

/// What others did is in the restore points too, and what they do at the same time stays.
#[test]
fn a_restore_takes_back_what_another_device_did() {
    let server = Server::new();
    let one = with_vault(&server, "one");
    let all = |batch: &mut Batch| {
        for id in ["changed", "deleted", "later"] {
            batch.put("notes", id, field(Value::text("good")));
        }
    };
    one.app.batch(all).unwrap();
    let two = Device::new(&server, "two");
    pair(&one, &two, true);
    two.until("the content", SOON, |d| d.notes().len() == 3);
    one.until_idle();
    two.until_idle();
    two.put("changed", "bad");
    two.app.delete("notes", "deleted").unwrap();
    two.put("new", "bad");
    one.until("the damage", SOON, |d| {
        let notes = d.notes();
        notes.len() == 3 && notes["changed"] == "bad" && notes.contains_key("new")
    });
    two.until_idle();

    // Without a connection, both go on.
    one.wire.cut(true);
    two.wire.cut(true);
    let point = one.app.points().unwrap().last().unwrap().id;
    let keys = different(&one, point, &["changed", "deleted", "new"]);
    assert_eq!(one.app.restore(point, &keys).unwrap(), 3);
    let fields = BTreeMap::from([("stars".to_owned(), Value::Int(5))]);
    two.app.put("notes", "changed", fields).unwrap();
    two.put("later", "from two");
    one.wire.cut(false);
    two.wire.cut(false);
    for device in [&one, &two] {
        device.app.set_online(false);
        device.app.set_online(true);
        device.until("the same everywhere", Duration::from_secs(20), |d| {
            let expected = [
                ("changed", "good"),
                ("deleted", "good"),
                ("later", "from two"),
            ];
            let expected = expected.map(|(k, v)| (k.to_owned(), v.to_owned()));
            let stars = d.app.get("notes", "changed").unwrap();
            d.notes() == expected.into() && stars.fields.get("stars") == Some(&Value::Int(5))
        });
    }
}

#[test]
fn an_edit_that_lost_is_kept_and_can_be_brought_back() {
    let server = Server::new();
    let one = with_vault(&server, "one");
    one.put("changed", "first");
    one.put("deleted", "second");
    let mut two = Device::new(&server, "two");
    pair(&one, &two, true);
    two.until("both", SOON, |d| d.notes().len() == 2);
    two.until_idle();
    two.wire.cut(true);
    two.put("changed", "written offline");
    two.put("deleted", "of no use");
    two.put("new", "kept");
    // Each device knows the service's clock only as exactly as its answers were fast.
    std::thread::sleep(Duration::from_secs(1));
    one.put("changed", "written later");
    one.app.delete("notes", "deleted").unwrap();
    one.until_idle();
    assert_eq!(two.notes()["changed"], "written offline");
    two.wire.cut(false);
    two.app.sync().unwrap();
    assert_eq!(two.notes()["changed"], "written later");
    assert!(!two.notes().contains_key("deleted"));
    two.restart();

    let recent = two.app.recent(99).unwrap();
    let lost: Vec<_> = recent.iter().filter(|r| r.is_replaced).collect();
    assert_eq!(lost.len(), 1, "{recent:?}");
    let value = |value: &str| Some(field(Value::text(value)));
    let what = lost[0].changes.iter();
    let what: Vec<_> = what
        .map(|c| (c.key.id.as_str(), c.before.clone(), c.after.clone()))
        .collect();
    let expected = [
        ("changed", value("written offline"), value("written later")),
        ("deleted", value("of no use"), None),
    ];
    assert_eq!(what, expected);
    assert!(one.app.recent(99).unwrap().iter().all(|r| !r.is_replaced));

    two.app.undo(Some(lost[0].id)).unwrap();
    one.until("it is back everywhere", SOON, |d| {
        d.notes() == two.notes() && d.notes().len() == 3
    });
    assert_eq!(one.notes()["changed"], "written offline");
    // Without a step, it is the newest edit.
    two.app.undo(None).unwrap();
    assert_eq!(two.notes()["changed"], "written later");
}

#[test]
fn what_is_here_survives_a_vault_that_is_refused() {
    let server = Server::new();
    let mut device = Device::new(&server, "a");
    device.put("1", "mine");
    let link = setup_link(&server);
    let connecting = device.app.connect();
    // Someone else uses it first.
    let other = Device::new(&server, "b");
    let others = other.app.connect();
    others.enter(&link);
    other.step(&others, is_shown);
    connecting.enter(&link);
    device.step(&connecting, |s| {
        matches!(
            s,
            Step::Code {
                trouble: Some(Trouble::SetupRefused),
                ..
            }
        )
    });
    assert_eq!(device.app.status().state, State::Local);
    device.restart();
    assert_eq!(device.notes()["1"], "mine");
    // An answer that gets lost costs nothing.
    *device.wire.lose.lock().unwrap() = Some(("POST", ""));
    let connecting = device.app.connect();
    connecting.enter(&setup_link(&server));
    device.until("a vault", Duration::from_secs(20), |d| {
        d.app.status().state == State::Current && d.app.status().pending == 0
    });
    assert_eq!(as_seen_by_another(&server, &device, "c"), ["mine"]);
}

#[test]
fn the_first_device_needs_only_the_address_where_anyone_can_make_a_vault() {
    let server = open_server();
    let one = Device::new(&server, "one");
    one.put("1", "mine");
    let connecting = one.app.connect();
    // An answer that gets lost makes no second vault.
    *one.wire.lose.lock().unwrap() = Some(("POST", ""));
    connecting.create();
    one.step(&connecting, |s| {
        is_done(s) || matches!(s, Step::Failed { .. })
    });
    connecting.create();
    one.step(&connecting, is_done);
    one.until_idle();
    let status = server.command(&["status"]).unwrap();
    let vaults = |l: &str| l.split_whitespace().eq(["vaults", "1"]);
    assert!(status.lines().any(vaults), "{status}");
    assert!(one.app.status().is_admin);
    assert_eq!(as_seen_by_another(&server, &one, "two"), ["mine"]);
    // On the command line, too.
    let made = Session::create(
        &dial(),
        &server.path("three.db"),
        &server.origin,
        None,
        "test",
        "3",
    );
    made.unwrap();
}

fn asks(trouble: Trouble) -> impl Fn(&Step) -> bool {
    move |s| matches!(s, Step::Code { trouble: Some(t), code: None, .. } if *t == trouble)
}

#[test]
fn elsewhere_the_first_device_needs_a_link_or_the_password() {
    let server = Server::new();
    let one = Device::new(&server, "one");
    one.put("1", "mine");
    let connecting = one.app.connect();
    connecting.create();
    one.step(&connecting, asks(Trouble::NeedsLink));
    // There is no password that could be right.
    connecting.enter("correct horse");
    one.step(&connecting, asks(Trouble::WrongPassword));
    assert_eq!(one.app.status().state, State::Local);
    connecting.enter(&setup_link(&server));
    one.step(&connecting, is_done);
    one.until_idle();
    assert_eq!(as_seen_by_another(&server, &one, "two"), ["mine"]);

    let port = free_port();
    let origin = format!("http://127.0.0.1:{port}");
    // Being open does not make the password useless.
    let top = "create = \"open\"\npassword = \"correct horse\"";
    let server = Server::with(port, origin.clone(), top);
    let status = server.command(&["status"]).unwrap();
    assert!(status.contains("with the password or a link"), "{status}");
    let one = Device::new(&server, "one");
    one.put("1", "mine");
    let connecting = one.app.connect();
    connecting.create();
    one.step(&connecting, asks(Trouble::NeedsLink));
    for wrong in ["Correct horse", "short", "corr\u{e9}ct horse"] {
        connecting.enter(wrong);
        one.step(&connecting, asks(Trouble::WrongPassword));
    }
    assert_eq!(one.app.status().state, State::Local);
    connecting.enter(" correct horse\n");
    one.step(&connecting, is_done);
    one.until_idle();
    assert_eq!(as_seen_by_another(&server, &one, "two"), ["mine"]);

    // An app that knows it does not ask, and it works more than once.
    let three = Device::with(&server, "three", |o| {
        o.password = Some("correct horse".to_owned())
    });
    let connecting = three.app.connect();
    connecting.create();
    three.step(&connecting, is_done);

    // Guessing ends soon. Three of the ten attempts were used above.
    for n in 0.. {
        let path = server.path(&format!("guess {n}"));
        let made = Session::create(&dial(), &path, &origin, Some("wrong password"), "test", "g");
        match made.unwrap_err() {
            Error::Refused(f) if f.code == Code::NotAllowed => {}
            Error::Refused(f) if f.code == Code::RateLimited => {
                assert_eq!(n, 7);
                break;
            }
            other => panic!("{other}"),
        }
    }
    let late = Session::create(
        &dial(),
        &server.path("x"),
        &origin,
        Some("correct horse"),
        "test",
        "x",
    );
    assert!(matches!(late, Err(Error::Refused(f)) if f.code == Code::RateLimited));
    // Whoever has a link is not held up by that.
    let link = setup_link(&server);
    Session::create(&dial(), &server.path("y"), &link, None, "test", "y").unwrap();
}

#[test]
fn troubles_have_names() {
    let server = Server::new();
    let device = Device::new(&server, "a");
    let connecting = device.app.connect();
    let because = |reason| move |step: &Step| matches!(step, Step::Code { trouble: Some(Trouble::Because(r)), .. } if *r == reason);
    connecting.enter("something else");
    device.step(&connecting, because(Reason::NotACode));
    connecting.enter("1234 5678 9012");
    device.step(&connecting, |s| {
        matches!(
            s,
            Step::Code {
                trouble: Some(_),
                code: Some(_),
                ..
            }
        )
    });
    connecting.enter("ABCD EFGH IJKL MNOP QRST UVWX YZ23 4567");
    device.step(&connecting, |s| {
        matches!(
            s,
            Step::Code {
                trouble: Some(_),
                ..
            }
        )
    });

    // Neither has a vault, and this service does not let everyone make one.
    let other = Device::new(&server, "b");
    let others = other.app.connect();
    others.start(false);
    let Step::Code {
        code: Some(code), ..
    } = other.step(&others, is_shown)
    else {
        unreachable!()
    };
    connecting.enter(&code.link);
    let no_vault = |s: &Step| {
        matches!(
            s,
            Step::Failed {
                trouble: Trouble::NoVault,
                ..
            }
        )
    };
    device.step(&connecting, no_vault);
    other.step(&others, no_vault);

    device.wire.cut(true);
    let begun = Instant::now();
    connecting.start(false);
    drop(connecting);
    device.app.close();
    assert!(begun.elapsed() < Duration::from_secs(1));
    assert!(device.app.put("notes", "1", BTreeMap::new()).is_err());
}

#[test]
fn someone_can_say_no() {
    let server = Server::new();
    let one = with_vault(&server, "one");
    let two = Device::new(&server, "two");
    let (showing, typing) = (one.app.connect(), two.app.connect());
    showing.start(true);
    let Step::Code {
        code: Some(code), ..
    } = one.step(&showing, is_shown)
    else {
        unreachable!()
    };
    typing.enter(&code.link);
    one.step(&showing, is_question);
    let question = two.step(&typing, is_question);
    assert!(matches!(question, Step::Confirm { as_admin: true, .. }));
    showing.confirm(true);
    // Also by closing the window.
    drop(typing);
    one.step(&showing, |s| {
        matches!(
            s,
            Step::Code {
                trouble: Some(Trouble::Because(Reason::Declined)),
                ..
            }
        )
    });
    assert_eq!(one.app.devices().len(), 1);
    assert_eq!(two.app.status().state, State::Local);
}

#[test]
fn a_removed_device_keeps_its_content_and_can_come_back() {
    let server = Server::new();
    let one = with_vault(&server, "one");
    one.put("1", "hello");
    let two = Device::new(&server, "two");
    pair(&one, &two, true);
    two.until("the content", SOON, |d| d.notes().len() == 1);
    let find = |devices: Vec<kybisis_client::DeviceInfo>| {
        devices.into_iter().find(|d| !d.is_this).unwrap().key
    };
    one.app.remove_device(find(one.app.devices())).unwrap();
    two.until_state(State::Removed);
    assert!(two.app.devices().is_empty());
    two.put("2", "alone");
    one.put("3", "without it");
    pair(&one, &two, true);
    let all = |d: &Device| d.notes().len() == 3;
    two.until("everything", SOON, all);
    one.until("everything", SOON, all);

    two.app.disconnect().unwrap();
    assert_eq!(two.app.status().state, State::Local);
    two.put("4", "mine");
    assert_eq!(two.notes().len(), 4);
    assert_eq!(one.app.sync().unwrap().state, State::Current);
    assert!(all(&one));
}

#[test]
fn a_recovery_sheet_connects_an_app() {
    let server = Server::new();
    let one = with_vault(&server, "one");
    one.put("1", "hello");
    one.app.sync().unwrap();
    assert!(one.app.recovery_sheet().unwrap().is_none());
    let sheet = one.app.new_recovery_sheet().unwrap();
    assert!(one.app.has_recovery_sheet());
    assert_eq!(shown(&one), Some(sheet.link.clone()));
    one.app.close();
    let two = Device::new(&server, "two");
    two.put("2", "more");
    let connecting = two.app.connect();
    connecting.enter(&sheet.link);
    let done = two.step(&connecting, is_done);
    assert!(matches!(
        done,
        Step::Done {
            count: 2,
            state: State::Current
        }
    ));
    assert!(two.app.status().is_admin);
    assert_eq!(two.app.devices().len(), 2);
    // Whoever came with it can show it too.
    assert_eq!(shown(&two), Some(sheet.link.clone()));
    let newer = two.app.new_recovery_sheet().unwrap();
    assert_ne!(newer.link, sheet.link);
    assert_eq!(shown(&two), Some(newer.link));
    two.app.disconnect().unwrap();
    assert_eq!(shown(&two), None);
    two.app.close();
    let db = rusqlite::Connection::open(&two.options.path).unwrap();
    let count = "SELECT count(*) FROM meta WHERE key = 'sheet'";
    let stored: u32 = db.query_row(count, [], |row| row.get(0)).unwrap();
    assert_eq!(stored, 0);
}

fn shown(device: &Device) -> Option<String> {
    device.app.recovery_sheet().unwrap().map(|sheet| sheet.link)
}

/// Nobody types on the television: it shows a link, and the command line's side uses it.
#[test]
fn a_television_shows_a_link_for_a_computer() {
    let server = Server::new();
    let mut computer = server.create("computer");
    computer
        .put("notes", "1", field(Value::text("hello")))
        .unwrap();
    computer.sync().unwrap();
    let mut tv = Device::new(&server, "TV");
    let connecting = tv.app.connect();
    connecting.start(false);
    let Step::Code {
        code: Some(code), ..
    } = tv.step(&connecting, is_shown)
    else {
        unreachable!()
    };
    let met = read(&dial(), &code.link, computer.introduce(false)).unwrap();
    let Step::Confirm { value, gives, .. } = tv.step(&connecting, is_question) else {
        unreachable!()
    };
    assert_eq!(met.value(), value);
    assert!(!gives);
    connecting.confirm(false);
    assert!(met.give(&mut computer).unwrap());
    tv.step(&connecting, is_done);
    assert_eq!(tv.notes().len(), 1);
    assert!(!tv.app.status().is_admin);
    tv.restart();
    tv.put("2", "from the TV");
    tv.until_idle();
    computer.sync().unwrap();
    assert_eq!(text(&computer, "2").unwrap(), "from the TV");
}

/// An administrator decides whether a service that was restored from a backup has the right copy.
#[test]
fn an_administrator_accepts_a_restored_service() {
    restored(false);
}

#[test]
fn whoever_has_the_sheet_accepts_a_restored_service() {
    restored(true);
}

fn restored(by_sheet: bool) {
    let mut server = open_server();
    let one = Device::new(&server, "TV 1");
    let two = Device::new(&server, "two");
    one.put("1", "before the backup");
    pair(&one, &two, true);
    two.until("the note", SOON, |d| d.notes().len() == 1);
    let sheet = two.app.new_recovery_sheet().unwrap();
    let backups = server.path("elsewhere");
    let made = server
        .command(&["backup", backups.to_str().unwrap()])
        .unwrap();
    one.put("2", "after the backup");
    two.until("the later note", SOON, |d| d.notes().len() == 2);
    two.until_idle();
    server.kill();
    server.command(&["restore", "--from", made.trim()]).unwrap();
    if by_sheet {
        // As if the machine had stopped between the last two steps of the restore. A start without a
        // database must not begin an empty service.
        let data = server.path("data");
        let ready = data.join("cell-0.ready-20270101T000000Z");
        std::fs::rename(data.join("cell-0.db"), ready).unwrap();
    }
    server.start();

    one.until_state(State::Restored);
    two.until_state(State::Restored);
    // Nothing is lost here, and the app can still be used.
    one.put("3", "meanwhile");
    assert_eq!(one.notes().len(), 3);
    assert!(matches!(one.app.confirm_restored(), Err(Error::Refused(_))));
    // A sheet asks the same question, because its device never saw the vault.
    let three = Device::new(&server, "three");
    let connecting = three.app.connect();
    connecting.enter(&sheet.link);
    three.step(&connecting, |s| matches!(s, Step::Restored));
    assert!(!three.app.status().is_connected);

    if by_sheet {
        connecting.accept_restored();
        three.step(&connecting, is_done);
    } else {
        two.app.confirm_restored().unwrap();
    }
    for device in [&one, &two] {
        device.until("all notes", SOON, |d| d.notes().len() == 3);
        device.until_idle();
    }
}

/// Whoever waits for something hears that it did not happen.
#[test]
fn closing_ends_what_others_wait_for() {
    let server = Server::new();
    let device = with_vault(&server, "a");
    device.until_idle();
    // Every answer is late, so that the app is closed during the request.
    *device.wire.delay.lock().unwrap() = Duration::from_secs(3);
    let (app, waits) = (device.app.clone(), device.app.clone());
    let sent = device.wire.seen("").len();
    let syncing = std::thread::spawn(move || app.sync());
    let seen = device.app.version();
    let waiting = std::thread::spawn(move || {
        let mut seen = seen;
        while !matches!(waits.sync(), Err(Error::Interrupted)) {
            seen = waits.wait_for_news(seen, Duration::from_secs(60));
        }
    });
    device.until("a request", SOON, |d| d.wire.seen("").len() > sent);
    let begun = Instant::now();
    device.app.close();
    assert!(matches!(syncing.join().unwrap(), Err(Error::Interrupted)));
    waiting.join().unwrap();
    assert!(begun.elapsed() < Duration::from_secs(1));
}

/// Closing does not wait for the service, and the file is free at once.
#[test]
fn an_app_can_be_closed_at_any_time() {
    let server = Server::new();
    let mut device = with_vault(&server, "a");
    device.until_idle();
    for _ in 0..3 {
        let begun = Instant::now();
        device.restart();
        assert!(begun.elapsed() < Duration::from_secs(1));
        device.until_idle();
    }
    device.app.close();
    let mut session = kybisis_client::Session::open(&server.path("a")).unwrap();
    session.put("notes", "1", field(Value::text("x"))).unwrap();
    assert_eq!(text(&session, "1").unwrap(), "x");
}

#[test]
fn an_app_moves_to_another_service_and_goes_on_by_itself() {
    let (server, other) = (Server::new(), Server::new());
    let mut a = with_vault(&server, "a");
    let b = Device::new(&server, "b");
    pair(&a, &b, true);
    a.put("1", "before");
    b.until("1", SOON, |d| d.notes().contains_key("1"));
    a.until_idle();
    assert_eq!(a.app.cancel_move().unwrap(), Moved::Not);
    // The vault takes no writes any more, and then this device is switched off.
    a.wire.cut_then.store(true, Ordering::Relaxed);
    *a.wire.lose.lock().unwrap() = Some(("POST", "/arrival/activate"));
    assert!(a.app.move_to(&setup_link(&other)).is_err());
    a.app.close();
    b.put("2", "while it moves");
    b.until_state(State::Moving);
    assert_eq!(b.app.status().pending, 1);
    a.wire.cut(false);
    a.restart();
    for device in [&a, &b] {
        device.until("the move", Duration::from_secs(40), |d| {
            d.notes().len() == 2 && d.app.status().state == State::Current
        });
        device.until_idle();
        assert!(device.wire.seen("POST").len() > 1);
        let seen = device.wire.seen("GET");
        assert!(seen.last().unwrap().0.contains(&other.origin));
    }
}

/// Deletions belong to the vault they were made in. Another one can have the same ID by chance.
#[test]
fn what_was_deleted_in_one_vault_stays_in_another() {
    let server = Server::new();
    let one = with_vault(&server, "one");
    for id in ["deleted", "again", "local"] {
        one.app
            .put(
                "notes",
                id,
                BTreeMap::from([
                    ("value".to_owned(), Value::text("theirs")),
                    ("more".to_owned(), Value::text("kept")),
                ]),
            )
            .unwrap();
    }
    one.app.sync().unwrap();

    // It had a vault of its own, which another device still uses.
    let other = with_vault(&server, "other");
    let stays = Device::new(&server, "stays");
    pair(&other, &stays, true);
    for id in ["deleted", "again", "new"] {
        other.put(id, "first");
    }
    other.app.delete("notes", "deleted").unwrap();
    other.app.delete("notes", "again").unwrap();
    other.app.sync().unwrap();
    other.put("again", "ours");
    other.app.sync().unwrap();
    other.app.delete("notes", "new").unwrap();
    other.put("new", "ours");
    other.app.disconnect().unwrap();
    pair(&one, &other, true);

    // It never had a vault.
    let local = Device::new(&server, "local");
    local.put("local", "ours");
    local.app.delete("notes", "local").unwrap();
    pair(&one, &local, true);

    let all = [
        ("again", "ours"),
        ("deleted", "theirs"),
        ("local", "theirs"),
        ("new", "ours"),
    ];
    let all: BTreeMap<_, _> = all.map(|(a, b)| (a.to_owned(), b.to_owned())).into();
    for device in [&one, &other, &local] {
        device.until("the same", SOON, |d| d.notes() == all);
        // Fields that only one of them had.
        let again = device.app.get("notes", "again").unwrap();
        assert_eq!(again.fields["more"], Value::text("kept"));
    }
    assert_eq!(one.app.devices().len(), 3);
    stays.app.sync().unwrap();
    assert_eq!(stays.notes().len(), 2);
}

/// What was deleted while a device was not connected counts when it comes back to the same vault.
#[test]
fn a_device_that_comes_back_brings_its_deletions() {
    let server = Server::new();
    let one = with_vault(&server, "one");
    one.put("1", "hello");
    one.put("2", "hello");
    let two = Device::new(&server, "two");
    pair(&one, &two, true);
    two.until("the content", SOON, |d| d.notes().len() == 2);
    two.app.disconnect().unwrap();
    two.app.delete("notes", "1").unwrap();
    pair(&one, &two, true);
    for device in [&one, &two] {
        device.until("the deletion", SOON, |d| d.notes().len() == 1);
    }
}
