//! Moving a vault from one service to another, with two real programs (plan, section 17: X02, Q08).

mod common;

use std::sync::{Arc, Mutex};

use common::{Server, field, text};
use kybisis_client::{
    Dial, Error, Lost, Moved, Outcome, Reason, Session, Transport, default_transport, read_sheet,
};
use kybisis_core::cbor::Value;
use kybisis_core::delivery::DeliveryKey;
use kybisis_server::http::random;
use ureq::http::{Request, Response};

/// What happens to one request.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    /// It does not get there.
    Lost,
    /// The answer does not come back.
    Unanswered,
    /// The service ends right after it, and begins again.
    Killed,
}

/// The two services, and a network that fails once.
struct World {
    network: Arc<dyn Transport>,
    /// The old and the new one.
    servers: Mutex<[Server; 2]>,
    /// The request it happens to, counted down, and what happens.
    fault: Mutex<Option<(usize, Fault)>>,
    /// Loses every request that contains this.
    blocked: Mutex<Option<&'static str>>,
    /// Requests of the present case.
    seen: Mutex<Vec<String>>,
}

impl Transport for World {
    fn run(&self, request: Request<Vec<u8>>) -> Result<Response<Vec<u8>>, String> {
        let (method, uri) = (request.method().clone(), request.uri().to_string());
        self.seen.lock().unwrap().push(format!("{method} {uri}"));
        if (self.blocked.lock().unwrap()).is_some_and(|part| uri.contains(part)) {
            return Err("blocked".to_owned());
        }
        let fault = {
            let mut fault = self.fault.lock().unwrap();
            match &mut *fault {
                Some((0, _)) => fault.take().map(|(_, fault)| fault),
                Some((n, _)) => {
                    *n -= 1;
                    None
                }
                None => None,
            }
        };
        if fault == Some(Fault::Lost) {
            return Err("lost".to_owned());
        }
        let answer = self.network.run(request);
        if fault == Some(Fault::Killed) {
            let mut servers = self.servers.lock().unwrap();
            let server = servers.iter_mut().find(|s| uri.starts_with(&s.origin));
            let server = server.unwrap();
            server.kill();
            server.start();
        }
        match fault {
            Some(_) => Err("no answer".to_owned()),
            None => answer,
        }
    }
}

impl World {
    fn new() -> Arc<World> {
        Arc::new(World {
            network: default_transport().unwrap(),
            servers: Mutex::new([Server::new(), Server::new()]),
            fault: Mutex::default(),
            blocked: Mutex::default(),
            seen: Mutex::default(),
        })
    }

    fn link(&self, n: usize) -> String {
        let link = self.servers.lock().unwrap()[n].command(&["link"]).unwrap();
        link.lines().next().unwrap().to_owned()
    }

    fn origin(&self, n: usize) -> String {
        self.servers.lock().unwrap()[n].origin.clone()
    }
}

/// The devices of one vault, on a disk that outlives them.
struct Case {
    world: Arc<World>,
    dial: Dial,
    dir: tempfile::TempDir,
}

impl Case {
    fn new(world: &Arc<World>) -> Case {
        Case {
            world: world.clone(),
            dial: Dial::new(world.clone()),
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn create(&self, name: &str) -> Session {
        let link = self.world.link(0);
        Session::create(
            &self.dial,
            &self.dir.path().join(name),
            &link,
            None,
            "test",
            name,
        )
        .unwrap()
    }

    fn add(&self, name: &str, other: &mut Session, is_admin: bool) -> Session {
        let key = DeliveryKey::new(random());
        let granted = other.admit(name, key.public(), is_admin).unwrap();
        let path = self.dir.path().join(name);
        Session::join(&self.dial, &path, "test", key, &granted).unwrap()
    }

    /// As after the program ended, with what is on the disk.
    fn again(&self, name: &str, session: Session) -> Session {
        drop(session);
        Session::open_by(&self.dial, &self.dir.path().join(name)).unwrap()
    }
}

fn write(session: &mut Session, id: &str, value: &str) {
    session.put("notes", id, field(Value::text(value))).unwrap();
}

/// Everybody has everything, and can write.
fn assert_together(devices: &mut [Session], ids: &[&str]) {
    for (n, device) in devices.iter_mut().enumerate() {
        write(device, &format!("end {n}"), "after it");
        assert_eq!(device.sync().unwrap(), Outcome::Current);
    }
    let first = (devices[0].vault(), devices[0].origin().to_owned());
    for device in devices.iter_mut() {
        assert_eq!(device.sync().unwrap(), Outcome::Current);
        assert_eq!((device.vault(), device.origin().to_owned()), first);
        for id in ids {
            assert!(text(device, id).is_some(), "{id} is lost");
        }
        for n in 0..3 {
            assert_eq!(text(device, &format!("end {n}")).unwrap(), "after it");
        }
        assert_eq!(device.devices().unwrap().len(), 3);
    }
}

#[test]
fn a_vault_moves_and_its_devices_follow() {
    let world = World::new();
    let case = Case::new(&world);
    let mut a = case.create("a");
    let mut b = case.add("b", &mut a, false);
    let mut c = case.add("c", &mut a, true);
    let d = case.add("d", &mut a, false);
    common::fill(&mut a, 0, 400 * 1024);
    write(&mut a, "1", "before");
    a.sync().unwrap();
    b.sync().unwrap();
    c.sync().unwrap();
    // Generations count anew at the other service.
    a.remove(&d.device()).unwrap();
    let sheet = a.new_recovery().unwrap();
    write(&mut b, "2", "on a journey");

    assert!(b.move_to(&world.link(1)).is_err(), "only administrators");
    assert!(a.move_to(&world.link(0)).is_err(), "it is there already");
    assert!(a.move_to(&world.origin(1)).is_err(), "without a permission");
    assert_eq!(a.resume_move().unwrap(), Moved::Not);
    assert_eq!(a.cancel_move().unwrap(), Moved::Not);
    let old = a.vault();
    assert_eq!(a.move_to(&world.link(1)).unwrap(), Moved::There);
    assert_ne!(a.vault(), old);
    assert_eq!(a.origin(), world.origin(1));
    // The sheet leads to the old service, which says that it is useless and not something else.
    let (origin, code) = read_sheet(&sheet.link, None).unwrap();
    let found = Session::recover(
        &case.dial,
        &case.dir.path().join("x"),
        &origin,
        &code,
        "x",
        false,
    );
    assert!(
        matches!(
            &found,
            Err(Lost::Failed(Error::Connecting(Reason::OldSheet)))
        ),
        "{found:?}"
    );
    let mut devices = [a, b, c];
    assert_together(&mut devices, &["1", "2"]);
    assert!(!devices[0].is_mover());
    assert_eq!(devices[1].list("blobs").len(), 14);

    // Everything goes on at the new service, also moving on.
    let [mut a, b, mut c] = devices;
    let mut b = case.again("b", b);
    assert_eq!(b.origin(), world.origin(1));
    let e = case.add("e", &mut c, false);
    a.sync().unwrap();
    a.remove(&e.device()).unwrap();
    a.new_recovery().unwrap();
    assert_eq!(b.sync().unwrap(), Outcome::Current);
    assert_eq!(c.move_to(&world.link(0)).unwrap(), Moved::There);
    let mut devices = [a, b, c];
    assert_together(&mut devices, &["1", "2"]);
    assert_eq!(devices[0].origin(), world.origin(0));
}

/// What happens after something went wrong.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Then {
    Resume,
    GiveUp,
    /// Another administrator goes on, and only then the first one.
    Other,
}

/// Loses one request after another, or its answer, or the service, and goes on in every way.
fn interrupt_everywhere(fault: Fault) {
    let world = World::new();
    for then in [Then::Resume, Then::GiveUp, Then::Other] {
        let mut ends = [0, 0];
        for n in 0.. {
            let case = Case::new(&world);
            let mut a = case.create("a");
            let mut b = case.add("b", &mut a, false);
            let mut c = case.add("c", &mut a, true);
            write(&mut a, "1", "before");
            a.sync().unwrap();
            b.sync().unwrap();
            c.sync().unwrap();
            write(&mut b, "2", "on a journey");
            let link = world.link(1);
            let start = a.vault();

            world.seen.lock().unwrap().clear();
            *world.fault.lock().unwrap() = Some((n, fault));
            let result = a.move_to(&link);
            let is_over = world.fault.lock().unwrap().take().is_some();
            let seen = world.seen.lock().unwrap().clone();
            let at = format!("{fault:?} {then:?} {n}: {}", seen.last().unwrap());
            if is_over {
                // There are no more requests.
                assert_eq!(result.unwrap(), Moved::There, "{at}");
                assert!(n > 10, "{seen:#?}");
                break;
            }
            assert!(matches!(result, Err(Error::Offline(_))), "{at}: {result:?}");
            let mut a = case.again("a", a);
            // One that writes in between. It must not get lost, wherever it goes.
            write(&mut c, "3", "in between");
            let between = c.sync().unwrap();
            assert!(
                matches!(between, Outcome::Current | Outcome::Moving),
                "{at}: {between:?}"
            );
            let end = match then {
                Then::Resume => a.resume_move(),
                Then::GiveUp => a.cancel_move(),
                Then::Other => {
                    let end = c.resume_move().unwrap_or_else(|e| panic!("{at}: {e}"));
                    if between == Outcome::Moving {
                        assert_eq!(end, Moved::There, "{at}");
                    }
                    a.resume_move()
                }
            };
            let end = end.unwrap_or_else(|e| panic!("{at}: {e}"));
            assert!(!a.is_mover(), "{at}");
            let has_moved = a.vault() != start;
            ends[usize::from(has_moved)] += 1;
            if end == Moved::There {
                assert!(has_moved, "{at}");
            }
            if then == Then::GiveUp && !has_moved {
                // Not even a request that was on its way for long can bring it back.
                assert_eq!(a.resume_move().unwrap(), Moved::Not);
                assert_eq!(a.move_to(&world.link(1)).unwrap(), Moved::There, "{at}");
            } else if then != Then::GiveUp && !has_moved {
                // Before anything was decided, there is nothing to go on with.
                assert_eq!(a.move_to(&world.link(1)).unwrap(), Moved::There, "{at}");
            }
            assert_together(&mut [a, b, c], &["1", "2", "3"]);
        }
        println!("{fault:?} {then:?}: stayed and moved {ends:?}");
        assert!(ends[1] > 0 && (then != Then::GiveUp || ends[0] > 5));
    }
}

#[test]
fn x02_a_lost_request_does_not_matter() {
    interrupt_everywhere(Fault::Lost);
}

#[test]
fn x02_a_lost_answer_does_not_matter() {
    interrupt_everywhere(Fault::Unanswered);
}

#[test]
fn x02_a_service_can_end_at_any_moment() {
    interrupt_everywhere(Fault::Killed);
}

#[test]
fn two_administrators_move_and_others_write() {
    let world = World::new();
    let case = Case::new(&world);
    let mut a = case.create("a");
    let mut b = case.add("b", &mut a, false);
    let mut c = case.add("c", &mut a, true);
    b.sync().unwrap();
    c.sync().unwrap();
    let links = [world.link(1), world.link(1)];
    let writer = std::thread::spawn(move || {
        for n in 0..60 {
            write(&mut b, &format!("w{n}"), "while it moves");
            b.sync().unwrap();
        }
        b
    });
    let [first, second] = links;
    let other = std::thread::spawn(move || {
        let result = c.move_to(&second);
        (c, result)
    });
    let result = a.move_to(&first);
    let (c, second) = other.join().unwrap();
    let b = writer.join().unwrap();
    // On a slow computer, both can give up while the third one keeps writing. Nothing is lost then, and
    // the next attempt works.
    for result in [result, second] {
        assert!(
            matches!(result, Ok(_) | Err(Error::Offline(_))),
            "{result:?}"
        );
    }
    let ids: Vec<_> = (0..60).map(|n| format!("w{n}")).collect();
    let ids: Vec<_> = ids.iter().map(String::as_str).collect();
    let mut devices = [a, b, c];
    for n in [0, 2] {
        // Whoever was late finds that out.
        let is_known = (0..20).any(|_| devices[n].resume_move().is_ok());
        assert!(is_known);
    }
    assert_together(&mut devices, &ids);
    assert_eq!(devices[0].origin(), world.origin(1));
}

#[test]
fn q08_a_removal_and_a_move_do_not_meet_halfway() {
    let world = World::new();
    let case = Case::new(&world);
    let mut a = case.create("a");
    let mut b = case.add("b", &mut a, false);
    let mut c = case.add("c", &mut a, true);
    let mut d = case.add("d", &mut a, true);
    for session in [&mut b, &mut c, &mut d] {
        session.sync().unwrap();
    }
    // It was announced and filled, and the vault takes no writes any more.
    *world.blocked.lock().unwrap() = Some("/arrival/activate");
    assert!(a.move_to(&world.link(1)).is_err());
    *world.blocked.lock().unwrap() = None;
    assert_eq!(b.sync().unwrap(), Outcome::Moving);
    write(&mut b, "1", "waits");
    assert_eq!(b.sync().unwrap(), Outcome::Moving);
    assert_eq!(b.waiting(), 1);
    // Nobody else can change the vault now, and confirming a restore that never was does nothing.
    assert!(c.remove(&d.device()).is_err());
    assert!(c.admit("e", [9; 32], false).is_err());
    assert_eq!(c.confirm().unwrap(), Outcome::Moving);
    assert_eq!(c.cancel_move().unwrap(), Moved::Not);
    c.remove(&d.device()).unwrap();
    assert_eq!(b.sync().unwrap(), Outcome::Current);
    // The first one finds the vault replaced and its own plan withdrawn.
    assert_eq!(a.resume_move().unwrap(), Moved::Not);
    assert_eq!(a.move_to(&world.link(1)).unwrap(), Moved::There);
    assert_eq!(d.sync().unwrap(), Outcome::Removed);
    assert_together(&mut [a, b, c], &["1"]);
}

/// Of the old service.
fn backup(world: &World) -> String {
    let servers = world.servers.lock().unwrap();
    let backups = servers[0].path("elsewhere");
    let made = servers[0].command(&["backup", backups.to_str().unwrap()]);
    made.unwrap().trim().to_owned()
}

fn restore(world: &World, made: &str, keeps_notes: bool) {
    let mut servers = world.servers.lock().unwrap();
    servers[0].kill();
    if !keeps_notes {
        std::fs::remove_dir_all(servers[0].path("data")).unwrap();
    }
    servers[0].command(&["restore", "--from", made]).unwrap();
    servers[0].start();
}

/// What the old service had before the move, after everything else.
#[test]
fn a_restored_service_learns_that_the_vault_has_moved() {
    // Whether the first administrator finds out, or another one who knows nothing says that all is well.
    for (keeps_notes, other_confirms) in
        [(true, false), (false, false), (true, true), (false, true)]
    {
        let world = World::new();
        let case = Case::new(&world);
        let mut a = case.create("a");
        let mut b = case.add("b", &mut a, false);
        let mut c = case.add("c", &mut a, true);
        write(&mut a, "1", "before");
        a.sync().unwrap();
        b.sync().unwrap();
        c.sync().unwrap();
        let made = backup(&world);
        // It is active there, and the old service does not get to know.
        *world.blocked.lock().unwrap() = Some("/finish");
        assert!(a.move_to(&world.link(1)).is_err());
        *world.blocked.lock().unwrap() = None;
        restore(&world, &made, keeps_notes);
        assert_eq!(b.sync().unwrap(), Outcome::ReadOnly);
        if other_confirms {
            assert_eq!(c.confirm().unwrap(), Outcome::Current);
            write(&mut b, "2", "in what was thought to be right");
            assert_eq!(b.sync().unwrap(), Outcome::Current);
            // There is no way back. The new vault takes writes already.
            assert_eq!(a.cancel_move().unwrap(), Moved::There);
            assert!(!a.is_mover());
        } else {
            // Confirming would make two vaults that take writes.
            assert_eq!(a.confirm().unwrap(), Outcome::Current);
            write(&mut b, "2", "late");
        }
        assert_eq!(a.origin(), world.origin(1));
        assert_together(&mut [a, b, c], &["1", "2"]);
    }
}

/// Another administrator accepted the restored vault and removed a device, so there is another vault now.
#[test]
fn a_move_that_was_overtaken_after_a_restore_is_forgotten() {
    let world = World::new();
    let case = Case::new(&world);
    let mut a = case.create("a");
    let mut b = case.add("b", &mut a, false);
    let mut c = case.add("c", &mut a, true);
    let d = case.add("d", &mut a, false);
    b.sync().unwrap();
    c.sync().unwrap();
    let made = backup(&world);
    *world.blocked.lock().unwrap() = Some("/finish");
    assert!(a.move_to(&world.link(1)).is_err());
    *world.blocked.lock().unwrap() = None;
    restore(&world, &made, true);
    assert_eq!(c.confirm().unwrap(), Outcome::Current);
    c.remove(&d.device()).unwrap();
    assert_eq!(a.resume_move().unwrap(), Moved::Not);
    assert!(!a.is_mover());
    assert_together(&mut [a, b, c], &[]);
}
