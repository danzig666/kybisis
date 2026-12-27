//! The real program and real clients over real connections.

mod common;

use std::time::{Duration, Instant};

use common::{Proxy, Server, dial, field, fill, free_port, text};
use kybisis_client::{Error, Outcome, Session};
use kybisis_core::cbor::Value;
use kybisis_core::keys::AdminSecret;
use kybisis_core::sign::{Params, Role, Target, content_digest, sign_request};
use kybisis_core::wire::{Code, Failure, to_text};

const MIB: usize = 1 << 20;

#[test]
fn two_devices_change_the_same_vault() {
    let server = Server::new();
    let mut a = server.create("a.db");
    a.put("notes", "1", field(Value::text("from a"))).unwrap();
    assert_eq!(a.sync().unwrap(), Outcome::Current);
    let mut b = server.join("b.db", &mut a);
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
fn an_edit_that_is_refused_leaves_nothing_behind() {
    let server = Server::new();
    let mut a = server.create("a.db");
    let nested = |levels| (0..levels).fold(Value::Null, |v, _| Value::Array(vec![v]));
    a.put("notes", "deepest", field(nested(16))).unwrap();
    a.put("notes", "too deep", field(nested(17))).unwrap_err();
    assert_eq!(a.sync().unwrap(), Outcome::Current);
    let mut b = server.join("b.db", &mut a);
    b.sync().unwrap();
    assert!(b.get("notes", "deepest").is_some());

    // The disk is full, as far as the second edit can tell.
    drop(a);
    let db = rusqlite::Connection::open(server.path("a.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER full BEFORE INSERT ON outbox
         WHEN NEW.op_id NOT IN (SELECT op_id FROM outbox) AND (SELECT count(*) FROM outbox) > 0
         BEGIN SELECT RAISE(ABORT, 'no space'); END",
    )
    .unwrap();
    db.close().unwrap();
    let mut a = Session::open(&server.path("a.db")).unwrap();
    a.put("notes", "1", field(Value::text("saved"))).unwrap();
    a.put("notes", "2", field(Value::text("not saved")))
        .unwrap_err();
    assert_eq!((text(&a, "2"), a.waiting()), (None, 1));
    a.sync().unwrap();
    a.put("notes", "3", field(Value::text("saved"))).unwrap();
    a.sync().unwrap();
    b.sync().unwrap();
    assert_eq!(text(&b, "1").unwrap(), "saved");
    assert_eq!(text(&b, "2"), None);
    assert_eq!(text(&b, "3").unwrap(), "saved");
}

/// Whatever could not be stored is read again, also by a program that goes on without a new start.
#[test]
fn an_answer_that_cannot_be_stored_is_not_lost() {
    let faults = [
        ("INSERT ON records", "true"),
        ("DELETE ON outbox", "true"),
        (
            "INSERT ON meta",
            "NEW.key = 'state' AND NOT EXISTS (SELECT 1 FROM outbox)",
        ),
    ];
    let server = Server::new();
    for (n, (event, when)) in faults.into_iter().enumerate() {
        for restarts in [false, true] {
            let file = |who: &str| server.path(&format!("{who}{n}{restarts}.db"));
            let mut a = server.create(file("a").file_name().unwrap().to_str().unwrap());
            a.put("notes", "0", field(Value::text("before"))).unwrap();
            a.sync().unwrap();
            let mut b = server.join(file("b").file_name().unwrap().to_str().unwrap(), &mut a);
            b.sync().unwrap();
            b.put("notes", "2", field(Value::text("from b"))).unwrap();
            b.sync().unwrap();
            drop(a);
            // There is no space for the answer to the second edit, and there is again after the third.
            let db = rusqlite::Connection::open(file("a")).unwrap();
            db.execute_batch(&format!(
                "CREATE TRIGGER full BEFORE {event}
                 WHEN {when} AND (SELECT count(*) FROM steps) = 2
                 BEGIN SELECT RAISE(ABORT, 'no space'); END"
            ))
            .unwrap();
            db.close().unwrap();
            let mut a = Session::open(&file("a")).unwrap();
            a.put("notes", "1", field(Value::text("from a"))).unwrap();
            for _ in 0..2 {
                assert!(a.sync().unwrap_err().to_string().contains("no space"));
                assert_eq!((text(&a, "1").unwrap(), a.waiting()), ("from a".into(), 1));
            }
            if restarts {
                drop(a);
                a = Session::open(&file("a")).unwrap();
            }
            a.put("notes", "3", field(Value::text("later"))).unwrap();
            assert_eq!(a.sync().unwrap(), Outcome::Current);
            for _ in 0..2 {
                let all = ["0", "1", "2", "3"].map(|id| text(&a, id).unwrap_or_default());
                let expected = ["before", "from a", "from b", "later"];
                assert_eq!(all, expected, "{event}, new start: {restarts}");
                assert_eq!(a.waiting(), 0);
                drop(a);
                a = Session::open(&file("a")).unwrap();
            }
            b.sync().unwrap();
            assert_eq!(text(&b, "1").unwrap(), "from a");
        }
    }
}

/// Each restore keeps what it replaces, however quickly they follow each other. And a service whose
/// database was moved away by a restore does not begin an empty one.
#[test]
fn no_restore_loses_what_was_there_before() {
    let mut server = Server::new();
    server.create("a.db");
    let backups = server.path("elsewhere");
    let made = server
        .command(&["backup", backups.to_str().unwrap()])
        .unwrap();
    server.create("b.db");
    server.kill();
    let restores = 3;
    for _ in 0..restores {
        server.command(&["restore", "--from", made.trim()]).unwrap();
    }
    let data = server.path("data");
    let mut old: Vec<_> = std::fs::read_dir(&data)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().contains("before-"))
        .collect();
    old.sort();
    let vaults = |path: &std::path::Path| -> u64 {
        let db = rusqlite::Connection::open(path).unwrap();
        db.query_row("SELECT count(*) FROM vaults", [], |r| r.get(0))
            .unwrap()
    };
    let counts: Vec<_> = old.iter().map(|path| vaults(path)).collect();
    assert_eq!(counts, [2, 1, 1]);
    assert_eq!(old.len(), restores);

    let database = data.join("cell-0.db");
    std::fs::remove_file(&database).unwrap();
    let problem = server.command(&["serve"]).unwrap_err();
    assert!(problem.contains("a restore was not finished"), "{problem}");
    assert!(!database.exists());
    // As the message says.
    std::fs::rename(&old[0], &database).unwrap();
    server.start();
    assert_eq!(vaults(&database), 2);
}

#[test]
fn q10_a_device_without_space_for_a_new_copy_keeps_what_it_has() {
    let mut server = Server::new();
    let mut a = server.create("a.db");
    server.quota(&a, "8");
    a.put("notes", "1", field(Value::text("before"))).unwrap();
    a.sync().unwrap();
    let mut b = server.join("b.db", &mut a);
    b.sync().unwrap();
    b.put("notes", "2", field(Value::text("written offline")))
        .unwrap();
    drop(b);

    // What `b` missed is only in a new copy, and its disk has space for two pages of it.
    let count = fill(&mut a, 0, 2 * MIB);
    // The server keeps all changes since then for `b`, until the time for its first copy is over.
    server.kill();
    let db = rusqlite::Connection::open(server.path("data").join("cell-0.db")).unwrap();
    db.execute_batch("UPDATE images SET expires_at = 0")
        .unwrap();
    db.close().unwrap();
    server.start();
    a.put("notes", "1", field(Value::text("after"))).unwrap();
    a.sync().unwrap();
    assert!(a.compact().unwrap());
    let change = |sql: &str| {
        let db = rusqlite::Connection::open(server.path("b.db")).unwrap();
        db.execute_batch(sql).unwrap();
        db.close().unwrap();
    };
    change(
        "CREATE TRIGGER full BEFORE UPDATE ON pages
         WHEN (SELECT count(*) FROM pages WHERE digest IS NOT NULL) >= 2
         BEGIN SELECT RAISE(ABORT, 'no space'); END",
    );
    for _ in 0..2 {
        let mut b = Session::open(&server.path("b.db")).unwrap();
        let error = b.sync().unwrap_err();
        assert!(matches!(error, Error::Local(_)), "{error}");
        assert_eq!(text(&b, "1").unwrap(), "before");
        assert_eq!(text(&b, "2").unwrap(), "written offline");
        assert_eq!((b.list("blobs").len(), b.waiting()), (0, 1));
    }

    change("DROP TRIGGER full");
    let mut b = Session::open(&server.path("b.db")).unwrap();
    assert_eq!(b.sync().unwrap(), Outcome::Current);
    assert_eq!(text(&b, "1").unwrap(), "after");
    assert_eq!((b.list("blobs").len(), b.waiting()), (count, 0));
    a.sync().unwrap();
    assert_eq!(text(&a, "2").unwrap(), "written offline");
}

#[test]
fn a01_two_apps_of_one_device_do_not_depend_on_each_other() {
    let server = Server::new();
    let create = |file: &str, app: &str| {
        let link = server.command(&["link"]).unwrap();
        let link = link.lines().next().unwrap();
        Session::create(&dial(), &server.path(file), link, None, app, "television").unwrap()
    };
    let mut films = create("films.db", "org.example.films");
    let mut music = create("music.db", "org.example.music");
    films
        .put("notes", "1", field(Value::text("a film")))
        .unwrap();
    music
        .put("notes", "1", field(Value::text("a song")))
        .unwrap();
    films.sync().unwrap();
    music.sync().unwrap();
    assert_ne!(films.vault(), music.vault());
    server.quota(&films, "4");
    assert_eq!(films.usage().unwrap().limit_bytes, 4 * MIB as u64);
    assert_eq!(music.usage().unwrap().limit_bytes, MIB as u64);

    // The system deletes the files of an app that is removed.
    drop(films);
    for file in ["films.db", "films.db-wal", "films.db-shm"] {
        let _ = std::fs::remove_file(server.path(file));
    }
    music
        .put("notes", "2", field(Value::text("another song")))
        .unwrap();
    assert_eq!(music.sync().unwrap(), Outcome::Current);
    drop(music);
    let mut music = Session::open(&server.path("music.db")).unwrap();
    assert_eq!(music.sync().unwrap(), Outcome::Current);
    assert_eq!(text(&music, "1").unwrap(), "a song");
    assert_eq!(text(&music, "2").unwrap(), "another song");
}

#[test]
fn a_vault_grows_past_its_allowance_while_devices_are_connected() {
    let server = Server::new();
    let mut a = server.create("a.db");
    let mut b = server.join("b.db", &mut a);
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
    let mut c = server.join("c.db", &mut a);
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

#[test]
fn deletions_go_ahead_of_what_does_not_fit() {
    let server = Server::new();
    let mut a = server.create("a.db");
    let mut b = server.join("b.db", &mut a);
    fill(&mut a, 0, 3 * MIB / 2);
    assert_eq!(a.sync().unwrap(), Outcome::Full);
    b.sync().unwrap();
    let there = b.list("blobs").len();
    let missing = a.list("blobs").len() - there;
    assert!(missing > 0);

    // The same device deletes something. That waits behind what does not fit.
    let present: Vec<_> = b.list("blobs").into_iter().map(|(id, _)| id).collect();
    for id in &present[..missing + 3] {
        a.delete("blobs", id).unwrap();
    }
    assert_eq!(a.sync().unwrap(), Outcome::Current);
    assert_eq!(a.waiting(), 0);
    assert_eq!(b.sync().unwrap(), Outcome::Current);
    assert_eq!(b.list("blobs"), a.list("blobs"));
    assert_eq!(b.list("blobs").len(), there - 3);
    assert_eq!(a.vault(), b.vault());
    assert!(a.usage().unwrap().used_bytes <= MIB as u64);
}

#[test]
fn an_administrator_makes_room_where_not_even_a_deletion_fits() {
    let server = Server::new();
    let mut a = server.create("a.db");
    server.quota(&a, "4");
    let count = fill(&mut a, 0, 3 * MIB);
    assert_eq!(a.sync().unwrap(), Outcome::Current);
    let mut b = server.join("b.db", &mut a);
    b.sync().unwrap();
    server.quota(&a, "1");
    let ids: Vec<_> = a.list("blobs").into_iter().map(|(id, _)| id).collect();
    a.compact().unwrap();
    let (vault, before) = (a.vault(), a.usage().unwrap().used_bytes);

    // A member cannot do anything about it. Nothing gets lost.
    b.put("notes", "b", field(Value::text("from b"))).unwrap();
    b.delete("blobs", &ids[0]).unwrap();
    for _ in 0..2 {
        assert_eq!(b.sync().unwrap(), Outcome::Full);
        assert_eq!((b.waiting(), b.vault()), (2, vault));
    }

    // Nor does an administrator who only adds something.
    a.put("notes", "a", field(Value::text("from a"))).unwrap();
    assert_eq!(a.sync().unwrap(), Outcome::Full);
    assert_eq!(a.vault(), vault);
    // This is less, but still more than the allowance.
    a.delete("blobs", &ids[1]).unwrap();
    assert_eq!(a.sync().unwrap(), Outcome::Full);
    assert_ne!(a.vault(), vault);
    assert_eq!(a.waiting(), 1);
    let usage = a.usage().unwrap();
    assert!(usage.over_quota && usage.used_bytes < before);
    let second = a.vault();
    assert_eq!(a.sync().unwrap(), Outcome::Full);
    assert_eq!(a.vault(), second, "once is enough");

    for id in &ids[2..count - 3] {
        a.delete("blobs", id).unwrap();
    }
    assert_eq!(a.sync().unwrap(), Outcome::Current);
    assert_eq!(b.sync().unwrap(), Outcome::Current);
    a.sync().unwrap();
    assert_eq!((a.waiting(), b.waiting()), (0, 0));
    assert_eq!(a.vault(), b.vault());
    assert_eq!(a.list("blobs"), b.list("blobs"));
    assert_eq!(a.list("blobs").len(), 3);
    assert_eq!(text(&a, "b").unwrap(), "from b");
    assert_eq!(text(&b, "a").unwrap(), "from a");
    assert!(!a.usage().unwrap().over_quota);
    assert_eq!(a.devices().unwrap().len(), 2);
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

    let path = server.path("b.db");
    drop(server.join("b.db", &mut a));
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

/// Q05: far more than anybody needs. It takes a minute, so it runs only when asked:
/// `cargo test --release -p kybisis-server --test end_to_end -- --ignored --nocapture large`.
/// `KYBISIS_MIB` sets the size.
#[test]
#[ignore = "takes a minute"]
fn a_large_vault_arrives_whole() {
    let mib: usize = std::env::var("KYBISIS_MIB").map_or(64, |n| n.parse().unwrap());
    let port = free_port();
    let proxy = Proxy::new(port);
    let server = Server::with(port, proxy.origin.clone(), "");
    let config = std::fs::read_to_string(server.path("kybisis.toml")).unwrap();
    let config = config.replace("[storage]\n", "[storage]\nstaging_pool_mib = 4096\n");
    std::fs::write(server.path("kybisis.toml"), config).unwrap();
    server.command(&["reload"]).unwrap();
    let mut a = server.create("a.db");
    server.quota(&a, "4096");
    let begun = Instant::now();
    let mut count = 0;
    // The log takes 1,024 changes, so a device compacts now and then.
    for part in 0..mib.div_ceil(16) {
        count += fill(&mut a, part * 1_000_000, 16 * MIB);
        assert_eq!(a.sync().unwrap(), Outcome::Current);
    }
    a.compact().unwrap();
    println!(
        "{count} records, {mib} MiB written in {:.0?}",
        begun.elapsed()
    );

    let path = server.path("b.db");
    drop(server.join("b.db", &mut a));
    let begun = Instant::now();
    // The connection breaks once in each quarter.
    let mut failures = 0;
    loop {
        proxy.allow((mib * MIB / 4) as i64);
        let mut b = Session::open(&path).unwrap();
        match b.sync() {
            Ok(outcome) => {
                assert_eq!(outcome, Outcome::Current);
                println!("read in {:.0?}, {failures} interruptions", begun.elapsed());
                assert_eq!(b.list("blobs").len(), count);
                assert_eq!(b.list("blobs"), a.list("blobs"));
                break;
            }
            Err(Error::Offline(_)) => failures += 1,
            Err(other) => panic!("{other}"),
        }
        assert!(failures < 10, "it makes no progress");
    }
    assert!(failures >= 3, "only {failures} interruptions");
    if let Some(peak) = server.peak_memory() {
        println!("the server used at most {} MiB", peak / MIB);
        assert!(peak < 512 * MIB, "{peak} bytes");
    }
}

#[test]
fn an_answer_that_gets_lost_does_not_repeat_the_edit() {
    let port = free_port();
    let proxy = Proxy::new(port);
    let server = Server::with(port, proxy.origin.clone(), "");
    let mut a = server.create("a.db");
    a.sync().unwrap();
    let mut b = server.join("b.db", &mut a);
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
        Session::create(&dial(), &path, link, None, "test", "a"),
        Err(Error::Offline(_))
    ));
    proxy.allow(i64::MAX);
    let mut a = Session::open(&path).unwrap();
    a.put("notes", "1", field(Value::text("hello"))).unwrap();
    assert_eq!(a.sync().unwrap(), Outcome::Current);
    // The link is used up, and a refused creation leaves nothing behind.
    let other = server.path("other.db");
    let refused = Session::create(&dial(), &other, link, None, "test", "other");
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
            // Each round stops it at a later point of the next edit.
            let one_edit: Duration = wait.recv().unwrap();
            std::thread::sleep(one_edit * round / 8);
            child.kill().unwrap();
            child.wait().unwrap();
        });
        let mut n = confirmed;
        let third = n + 3;
        loop {
            let begun = Instant::now();
            a.put("notes", &format!("{n}"), field(Value::text(format!("{n}"))))
                .unwrap();
            n += 1;
            match a.sync() {
                Ok(_) => {
                    confirmed = n;
                    if n == third {
                        enough.send(begun.elapsed()).unwrap();
                    }
                }
                Err(Error::Offline(_)) => break,
                Err(other) => panic!("{other}"),
            }
        }
        killer.join().unwrap();
        server.start();
        // A new device sees only what the server has.
        let mut fresh = server.join(&format!("fresh-{round}.db"), &mut a);
        fresh.sync().unwrap();
        for id in 0..confirmed {
            assert_eq!(text(&fresh, &format!("{id}")), Some(format!("{id}")));
        }
        a.sync().unwrap();
        confirmed = n;
    }
}

#[test]
fn a_restored_server_waits_for_the_administrator() {
    let mut server = Server::new();
    let mut a = server.create("a.db");
    let mut b = server.join("b.db", &mut a);
    a.put("notes", "1", field(Value::text("before"))).unwrap();
    a.sync().unwrap();
    b.sync().unwrap();
    // Its position is in the backup, so the restored service still recognizes it.
    let mut idle = server.join("idle.db", &mut a);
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
    let grant = a.admit("other", [9; 32], true).unwrap();
    let uri = format!("{}/v1/vaults/{}", server.origin, to_text(&a.vault().0));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // Another vault's administrator.
    let stranger = AdminSecret::new([7; 32]).member_secret().signing_key();
    let own = common::member_key(&grant);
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
