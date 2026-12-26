//! Removing devices, with real programs: the exit test of milestone 0.3 for membership
//! (plan, section 17: R01 to R03).

mod common;

use common::{Proxy, Server, field, free_port, text};
use kybisis_client::{Error, Grant, Outcome, Session};
use kybisis_core::cbor::Value;
use kybisis_core::control::{Note, Transition};
use kybisis_core::wire::to_text;

fn write(session: &mut Session, id: &str, value: &str) {
    session.put("notes", id, field(Value::text(value))).unwrap();
}

fn read(session: &Session, id: &str) -> Option<String> {
    text(session, id)
}

fn names(session: &mut Session) -> Vec<String> {
    let mut names: Vec<_> = session
        .devices()
        .unwrap()
        .iter()
        .map(|d| d.name.clone())
        .collect();
    names.sort();
    names
}

fn admin(server: &Server, name: &str, by: &mut Session) -> Session {
    Session::join(&server.path(name), by.grant(name, true).unwrap()).unwrap()
}

/// From now on nobody can create a vault here.
fn close_creation(server: &Server) {
    let path = server.path("kybisis.toml");
    let config = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("create = \"closed\"\n{config}")).unwrap();
    server.command(&["reload"]).unwrap();
}

#[test]
fn a_device_that_was_away_follows_and_a_removed_one_does_not() {
    let server = Server::new();
    let mut a = server.create("a");
    let mut b = server.join("b", &mut a);
    let mut away = server.join("away", &mut a);
    let mut c = server.join("c", &mut a);
    let mut d = server.join("d", &mut a);
    write(&mut a, "1", "everyone");
    a.sync().unwrap();
    for session in [&mut b, &mut away, &mut c, &mut d] {
        assert_eq!(session.sync().unwrap(), Outcome::Current);
    }
    server.quota(&a, "5");
    close_creation(&server);
    write(&mut away, "2", "written on a journey");
    write(&mut c, "3", "written too late");

    // One waits for news while the vault is replaced under it.
    let first = a.vault();
    let waiting = std::thread::spawn(move || {
        let outcome = b.wait(20).unwrap();
        (b, outcome)
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    a.remove(&c.device()).unwrap();
    let (mut b, outcome) = waiting.join().unwrap();
    assert_eq!(outcome, Outcome::Current);
    a.remove(&d.device()).unwrap();
    write(&mut a, "4", "without c and d");
    assert_eq!(a.sync().unwrap(), Outcome::Current);
    assert_ne!(a.vault(), first);
    assert_eq!(names(&mut a), ["a", "away", "b"]);
    assert_eq!(a.usage().unwrap().limit_bytes, 5 << 20, "its own allowance");

    // It finds its way through both replacements and brings its edit.
    assert_eq!(away.sync().unwrap(), Outcome::Current);
    assert_eq!(away.vault(), a.vault());
    a.sync().unwrap();
    b.sync().unwrap();
    for session in [&mut a, &mut b, &mut away] {
        assert_eq!(read(session, "1").unwrap(), "everyone");
        assert_eq!(read(session, "2").unwrap(), "written on a journey");
        assert_eq!(read(session, "3"), None);
        assert_eq!(read(session, "4").unwrap(), "without c and d");
        assert_eq!(names(session), ["a", "away", "b"]);
    }
    // They keep what they had, and know that they are out, also after a restart.
    for (mut session, name) in [(c, "c"), (d, "d")] {
        assert_eq!(session.sync().unwrap(), Outcome::Removed);
        drop(session);
        let mut session = Session::open(&server.path(name)).unwrap();
        assert_eq!(session.sync().unwrap(), Outcome::Removed);
        assert_eq!(read(&session, "1").unwrap(), "everyone");
        assert_eq!(read(&session, "4"), None);
    }
    // New devices still join, and members cannot manage.
    let mut e = server.join("e", &mut a);
    assert_eq!(e.sync().unwrap(), Outcome::Current);
    assert_eq!(read(&e, "4").unwrap(), "without c and d");
    assert!(b.remove(&e.device()).is_err());
    assert!(b.grant("f", false).is_err());
    assert!(a.remove(&a.device()).is_err());
}

#[test]
fn two_administrators_remove_at_the_same_time() {
    let server = Server::new();
    let mut a = server.create("a");
    let mut b = admin(&server, "b", &mut a);
    let mut c = server.join("c", &mut a);
    let mut d = server.join("d", &mut a);
    write(&mut c, "1", "from c");
    c.sync().unwrap();
    d.sync().unwrap();
    b.sync().unwrap();
    let (gone_c, gone_d) = (c.device(), d.device());
    let other = std::thread::spawn(move || {
        b.remove(&gone_d).unwrap();
        b
    });
    a.remove(&gone_c).unwrap();
    let mut b = other.join().unwrap();
    // One more exchange each, because the later removal may have come after the earlier returned.
    a.sync().unwrap();
    b.sync().unwrap();
    assert_eq!(a.vault(), b.vault());
    assert_eq!(names(&mut a), ["a", "b"]);
    assert_eq!(names(&mut b), ["a", "b"]);
    assert_eq!(read(&b, "1").unwrap(), "from c");
    assert_eq!(c.sync().unwrap(), Outcome::Removed);
    assert_eq!(d.sync().unwrap(), Outcome::Removed);

    // An administrator who was removed cannot remove anybody.
    let mut e = server.join("e", &mut a);
    e.sync().unwrap();
    b.sync().unwrap();
    a.remove(&b.device()).unwrap();
    assert!(b.remove(&e.device()).is_err());
    assert_eq!(e.sync().unwrap(), Outcome::Current);
    assert_eq!(names(&mut e), ["a", "e"]);
}

/// The one who loses may be in the middle of preparing its successor, which the other's removal
/// discards.
#[test]
fn administrators_who_keep_getting_in_each_others_way_both_succeed() {
    let server = Server::new();
    let mut a = server.create("a");
    let mut b = admin(&server, "b", &mut a);
    for n in 0..60 {
        write(&mut a, &n.to_string(), &"content ".repeat(800));
    }
    a.sync().unwrap();
    for round in 0..12 {
        let c = server.join(&format!("c{round}"), &mut a).device();
        let d = server.join(&format!("d{round}"), &mut a).device();
        b.sync().unwrap();
        std::thread::scope(|scope| {
            let first = scope.spawn(|| a.remove(&c));
            // The second starts a little later each time, to meet the first at every stage.
            std::thread::sleep(std::time::Duration::from_millis(4 * round));
            let second = scope.spawn(|| b.remove(&d));
            first.join().unwrap().unwrap();
            second.join().unwrap().unwrap();
        });
        assert_eq!(a.sync().unwrap(), Outcome::Current);
        assert_eq!(b.sync().unwrap(), Outcome::Current);
        assert_eq!(a.vault(), b.vault());
        assert_eq!(names(&mut a), ["a", "b"]);
    }
}

#[test]
fn a_removal_survives_lost_answers() {
    let port = free_port();
    let proxy = Proxy::new(port);
    let server = Server::with(port, proxy.origin.clone(), "");
    let mut a = server.create("a");
    let mut stays = server.join("stays", &mut a);
    for n in 0..20 {
        write(&mut a, &n.to_string(), "some content");
    }
    a.sync().unwrap();
    let mut failures = 0;
    for round in 0..4 {
        let name = format!("goes {round}");
        let mut goes = server.join(&name, &mut a);
        goes.sync().unwrap();
        let mut budget = 300 + 130 * round;
        loop {
            // The connection breaks a little later each time, and the program starts anew.
            drop(a);
            a = Session::open(&server.path("a")).unwrap();
            proxy.allow(budget);
            let result = a.remove(&goes.device());
            proxy.allow(i64::MAX);
            match result {
                Ok(()) => break,
                Err(Error::Offline(_)) => failures += 1,
                Err(other) => panic!("{other}"),
            }
            budget += 520;
            assert!(budget < 60_000, "it makes no progress");
        }
        assert_eq!(goes.sync().unwrap(), Outcome::Removed);
        assert_eq!(names(&mut a), ["a", "stays"]);
        assert_eq!(a.list("notes").len(), 20);
    }
    assert!(failures > 15, "only {failures} failures");
    assert_eq!(stays.sync().unwrap(), Outcome::Current);
    assert_eq!(stays.vault(), a.vault());
    assert_eq!(stays.list("notes"), a.list("notes"));
}

#[test]
fn a_second_removal_waits_for_the_first() {
    let port = free_port();
    let proxy = Proxy::new(port);
    let server = Server::with(port, proxy.origin.clone(), "");
    let mut a = server.create("a");
    let mut c = server.join("c", &mut a);
    let mut d = server.join("d", &mut a);
    for session in [&mut a, &mut c, &mut d] {
        session.sync().unwrap();
    }
    let count = |file: &str, table: &str, filter: &str| -> i64 {
        let db = rusqlite::Connection::open(server.path(file)).unwrap();
        let sql = format!("SELECT count(*) FROM {table} WHERE {filter}");
        db.query_row(&sql, [], |r| r.get(0)).unwrap()
    };
    // Stopped after the decision was stored and before the service carried it out.
    let mut budget = 200;
    loop {
        proxy.allow(budget);
        assert!(matches!(a.remove(&c.device()), Err(Error::Offline(_))));
        budget += 100;
        // Its file is locked while it is open.
        drop(a);
        let decided = count("a", "meta", "key = 'decision'") == 1;
        a = Session::open(&server.path("a")).unwrap();
        if decided {
            break;
        }
    }
    proxy.allow(i64::MAX);
    let transitions = || count("data/cell-0.db", "transitions", "true");
    assert_eq!(transitions(), 0);
    // If the first had arrived and been undone by a restore, `d` could have its successor's keys.
    // So `d` must not merely be left out of that one.
    a.remove(&d.device()).unwrap();
    assert_eq!(transitions(), 2);
    assert_eq!(names(&mut a), ["a"]);
    assert_eq!(c.sync().unwrap(), Outcome::Removed);
    assert_eq!(d.sync().unwrap(), Outcome::Removed);
}

#[test]
fn a_device_stopped_while_it_moves_continues_in_the_new_vault() {
    let mut server = Server::new();
    let mut a = server.create("a");
    let mut b = server.join("b", &mut a);
    let c = server.join("c", &mut a);
    b.sync().unwrap();
    // A batch is sealed for the old vault and does not get there.
    server.kill();
    write(&mut b, "1", "sealed before the move");
    assert!(matches!(b.sync(), Err(Error::Offline(_))));
    drop(b);
    std::fs::copy(server.path("b"), server.path("stopped")).unwrap();
    server.start();
    a.remove(&c.device()).unwrap();
    let mut b = Session::open(&server.path("b")).unwrap();
    b.sync().unwrap();
    drop(b);
    // The same device, stopped when it had stored where it belongs and nothing else.
    let open = |name| rusqlite::Connection::open(server.path(name)).unwrap();
    let identity: Vec<u8> = open("b")
        .query_row("SELECT value FROM meta WHERE key = 'identity'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let kept = open("stopped")
        .query_row("SELECT count(*) FROM meta WHERE key = 'batch'", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
    assert_eq!(kept, 1, "there is no batch to confuse it");
    open("stopped")
        .execute(
            "UPDATE meta SET value = ? WHERE key = 'identity'",
            [identity],
        )
        .unwrap();
    let mut stopped = Session::open(&server.path("stopped")).unwrap();
    write(&mut stopped, "2", "after it");
    assert_eq!(stopped.sync().unwrap(), Outcome::Current);
    assert_eq!(a.sync().unwrap(), Outcome::Current);
    assert_eq!(stopped.vault(), a.vault());
    assert_eq!(read(&a, "1").unwrap(), "sealed before the move");
    assert_eq!(read(&a, "2").unwrap(), "after it");
}

/// Restores a backup from before a removal. `notes` says whether what happened since is known.
fn restored(notes: bool) {
    let mut server = Server::new();
    let mut a = server.create("a");
    let mut b = server.join("b", &mut a);
    let mut away = server.join("away", &mut a);
    let mut c = server.join("c", &mut a);
    write(&mut a, "1", "before the backup");
    a.sync().unwrap();
    for session in [&mut b, &mut away, &mut c] {
        session.sync().unwrap();
    }
    let backups = server.path("elsewhere");
    let made = server.command(&["backup", backups.to_str().unwrap()]);
    let made = made.unwrap();
    a.remove(&c.device()).unwrap();
    let mut late = server.join("late", &mut a);
    write(&mut late, "2", "after the backup");
    late.sync().unwrap();
    b.sync().unwrap();
    a.sync().unwrap();
    server.kill();
    if !notes {
        std::fs::remove_dir_all(server.path("data")).unwrap();
    }
    let said = server.command(&["restore", "--from", made.trim()]).unwrap();
    assert_eq!(
        said.contains("1 vaults in the backup had been"),
        notes,
        "{said}"
    );
    server.start();

    if notes {
        assert_eq!(c.sync().unwrap(), Outcome::Removed);
    } else {
        // The service cannot know better yet, but it takes nothing from anybody.
        write(&mut c, "3", "from the past");
        assert_eq!(c.sync().unwrap(), Outcome::ReadOnly);
    }
    // The vault everyone moved to is gone.
    assert_eq!(b.sync().unwrap(), Outcome::Unknown);
    assert_eq!(late.sync().unwrap(), Outcome::Unknown);
    assert_eq!(a.sync().unwrap(), Outcome::Unknown);
    assert!(b.confirm().is_err());
    assert_eq!(a.confirm().unwrap(), Outcome::Current);
    for session in [&mut b, &mut late, &mut away, &mut a] {
        assert_eq!(session.sync().unwrap(), Outcome::Current);
        assert_eq!(read(session, "1").unwrap(), "before the backup");
        assert_eq!(read(session, "2").unwrap(), "after the backup");
        assert_eq!(read(session, "3"), None);
        assert_eq!(names(session), ["a", "away", "b", "late"]);
    }
    assert_eq!(c.sync().unwrap(), Outcome::Removed);
}

#[test]
fn a_restore_does_not_bring_a_removed_device_back() {
    restored(true);
}

#[test]
fn an_administrator_tells_a_restored_service_what_it_forgot() {
    restored(false);
}

#[test]
fn devices_added_after_the_backup_stay_in_the_list() {
    let mut server = Server::new();
    let mut a = server.create("a");
    let backups = server.path("elsewhere");
    let made = server.command(&["backup", backups.to_str().unwrap()]);
    let mut b = server.join("b", &mut a);
    let mut c = server.join("c", &mut a);
    a.sync().unwrap();
    server.kill();
    server
        .command(&["restore", "--from", made.unwrap().trim()])
        .unwrap();
    server.start();
    assert_eq!(a.confirm().unwrap(), Outcome::Current);
    assert_eq!(b.sync().unwrap(), Outcome::Current);
    assert_eq!(names(&mut b), ["a", "b", "c"]);
    a.remove(&b.device()).unwrap();
    assert_eq!(c.sync().unwrap(), Outcome::Current);
    assert_eq!(b.sync().unwrap(), Outcome::Removed);
}

#[test]
fn r02_a_note_the_administrator_did_not_sign_changes_nothing() {
    let mut server = Server::new();
    let mut a = server.create("a");
    let mut b = server.join("b", &mut a);
    let c = server.join("c", &mut a);
    write(&mut a, "1", "hello");
    a.sync().unwrap();
    b.sync().unwrap();
    // Everything a member has.
    let member = a.grant("d", false).unwrap().encode().unwrap();
    a.remove(&c.device()).unwrap();
    server.kill();
    let db = rusqlite::Connection::open(server.path("data").join("cell-0.db")).unwrap();
    let stored: Vec<u8> = db
        .query_row("SELECT note FROM transitions", [], |r| r.get(0))
        .unwrap();
    // A service that works together with a member points everyone to a vault of its own.
    let transition = Transition {
        successor: kybisis_core::ids::VaultId([0; 16]),
        ..Transition::decode(&stored).unwrap()
    };
    let forged = Note::new(&common::member_key(&member), &transition).unwrap();
    db.execute(
        "UPDATE transitions SET note = ?, signature = ?",
        rusqlite::params![forged.body, forged.signature],
    )
    .unwrap();
    drop(db);
    server.start();
    let before = b.vault();
    for _ in 0..2 {
        assert!(matches!(b.sync(), Err(Error::Damaged(_))));
    }
    assert_eq!(b.vault(), before);
    assert_eq!(read(&b, "1").unwrap(), "hello");
    // It believed nothing, so the truth still finds it.
    server.kill();
    let db = rusqlite::Connection::open(server.path("data").join("cell-0.db")).unwrap();
    db.execute("DELETE FROM transitions", []).unwrap();
    let file = std::fs::read_dir(server.path("data").join("backups").join("transitions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let kept = std::fs::read(file.path()).unwrap();
    let kept = kybisis_core::control::decode_notes(&kept).unwrap();
    let old = Transition::decode(&stored).unwrap();
    db.execute(
        "INSERT INTO transitions VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        rusqlite::params![
            old.source.0,
            old.successor.0,
            old.op_id.0,
            old.generation,
            old.admin_pub,
            old.member_pub,
            kept[0].body,
            kept[0].signature
        ],
    )
    .unwrap();
    drop(db);
    server.start();
    assert_eq!(b.sync().unwrap(), Outcome::Current);
    assert_eq!(b.vault(), a.vault());
    assert!(Grant::decode(&member).is_ok());
    assert_ne!(to_text(&b.vault().0), to_text(&before.0));
}
