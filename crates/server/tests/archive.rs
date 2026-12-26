//! Exporting to a file, and importing it where nothing of the original is left (plan, section 10).

mod common;

use std::collections::BTreeMap;
use std::path::Path;

use common::{Server, field, text};
use kybisis_client::{Error, Import, Outcome, Session, read_archive};
use kybisis_core::cbor::Value;
use kybisis_core::replica::RecordKey;

fn write(session: &mut Session, id: &str, value: &str) {
    session.put("notes", id, field(Value::text(value))).unwrap();
}

fn keys(ids: &[&str]) -> Vec<RecordKey> {
    ids.iter().map(|id| RecordKey::new("notes", *id)).collect()
}

fn files(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).unwrap();
    let mut names: Vec<_> = entries
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn a_file_restores_the_content_when_everything_else_is_gone() {
    let place = tempfile::tempdir().unwrap();
    let file = place.path().join("notes.age");
    let passphrase = {
        let server = Server::new();
        let mut a = server.create("a");
        for n in 0..40 {
            write(&mut a, &n.to_string(), &"content ".repeat(1000));
        }
        a.sync().unwrap();
        a.delete("notes", "3").unwrap();
        a.sync().unwrap();
        // Not sent yet, but this device has it.
        write(&mut a, "4", "only here");
        let passphrase = a.export(&file).unwrap();
        assert_eq!(files(place.path()), ["notes.age"]);
        // A second one never replaces the first.
        assert!(a.export(&file).is_err());
        assert_eq!(a.waiting(), 1);
        passphrase
        // The service and the device are deleted here.
    };
    let bytes = std::fs::read(&file).unwrap();
    assert!(bytes.starts_with(b"age-encryption.org/v1\n-> scrypt "));

    let server = Server::new();
    let mut b = server.create("b");
    let archive = read_archive(&file, &passphrase.to_lowercase().replace('-', " ")).unwrap();
    let preview = b.preview(&archive).unwrap();
    assert_eq!((preview.added.len(), preview.deleted_there), (39, 1));
    assert!(preview.added_bytes > 38 * 8000);
    assert_eq!(b.list("notes").len(), 0);
    assert_eq!(b.import(&archive, false).unwrap(), preview);
    assert_eq!(b.sync().unwrap(), Outcome::Current);
    let mut c = server.join("c", &mut b);
    c.sync().unwrap();
    assert_eq!(c.list("notes").len(), 39);
    assert_eq!(text(&c, "4").as_deref(), Some("only here"));
    assert_eq!(text(&c, "3"), None);

    // Doing it again changes nothing.
    let again = b.import(&archive, true).unwrap();
    assert_eq!((again.same, b.waiting()), (39, 0));
}

#[test]
fn an_import_leaves_what_is_here_unless_told_otherwise() {
    let place = tempfile::tempdir().unwrap();
    let file = place.path().join("export");
    let (first, second) = (Server::new(), Server::new());
    let mut a = first.create("a");
    for id in ["same", "differs", "gone here", "gone there", "new"] {
        write(&mut a, id, "from a");
    }
    a.sync().unwrap();
    a.delete("notes", "gone there").unwrap();
    let passphrase = a.export(&file).unwrap();
    let archive = read_archive(&file, &passphrase).unwrap();

    let mut b = second.create("b");
    for id in ["same", "gone here", "gone there"] {
        write(&mut b, id, "from a");
    }
    let mut own = field(Value::text("from b"));
    own.insert("extra".to_owned(), Value::Int(1));
    b.put("notes", "differs", own).unwrap();
    b.sync().unwrap();
    b.delete("notes", "gone here").unwrap();
    b.sync().unwrap();

    let expected = Import {
        added: keys(&["new"]),
        different: keys(&["differs"]),
        deleted_here: keys(&["gone here"]),
        same: 1,
        deleted_there: 1,
        ..Import::default()
    };
    let found = b.import(&archive, false).unwrap();
    assert_eq!(
        Import {
            added_bytes: 0,
            ..found
        },
        expected
    );
    b.sync().unwrap();
    assert_eq!(text(&b, "new").as_deref(), Some("from a"));
    assert_eq!(text(&b, "differs").as_deref(), Some("from b"));
    assert_eq!(text(&b, "gone here"), None);
    // The other history's deletion does not count here.
    assert_eq!(text(&b, "gone there").as_deref(), Some("from a"));

    b.import(&archive, true).unwrap();
    b.sync().unwrap();
    let mut c = second.join("c", &mut b);
    c.sync().unwrap();
    let differs = c.get("notes", "differs");
    assert_eq!(differs, Some(field(Value::text("from a"))));
    assert_eq!(text(&c, "gone here").as_deref(), Some("from a"));
    assert_eq!(text(&c, "gone there").as_deref(), Some("from a"));
}

#[test]
fn a_damaged_file_or_a_wrong_passphrase_gives_nothing() {
    let place = tempfile::tempdir().unwrap();
    let file = place.path().join("export");
    let server = Server::new();
    let mut a = server.create("a");
    for n in 0..30 {
        write(&mut a, &n.to_string(), &"content ".repeat(1000));
    }
    let passphrase = a.export(&file).unwrap();
    let whole = std::fs::read(&file).unwrap();
    let wrong = format!("{}0", &passphrase[..33]);
    let wrong = if wrong == passphrase {
        format!("{}1", &passphrase[..33])
    } else {
        wrong
    };
    assert!(matches!(
        read_archive(&file, &wrong),
        Err(Error::Invalid(_))
    ));
    let chunk = 64 * 1024 + 16;
    let body = whole.len() % chunk;
    let mut flipped = whole.clone();
    flipped[whole.len() / 2] ^= 1;
    for damaged in [
        &flipped[..],
        &whole[..whole.len() - 1],
        // Without the last piece of the stream, where the cut is not visible in the length.
        &whole[..whole.len() - chunk],
        &whole[..body],
        &whole[..100],
        b"",
    ] {
        std::fs::write(&file, damaged).unwrap();
        assert!(read_archive(&file, &passphrase).is_err());
    }
    std::fs::write(&file, &whole).unwrap();
    assert!(read_archive(&file, &passphrase).is_ok());
    // A file that cannot be written leaves nothing behind.
    assert!(a.export(&place.path().join("missing").join("x")).is_err());
    assert_eq!(files(place.path()), ["export"]);
}

#[test]
fn an_import_works_without_the_service_and_only_for_the_same_application() {
    let place = tempfile::tempdir().unwrap();
    let file = place.path().join("export");
    let mut server = Server::new();
    let mut a = server.create("a");
    write(&mut a, "1", "one");
    // Every value was removed, but the record is there.
    write(&mut a, "2", "two");
    a.clear("notes", "2", "value").unwrap();
    let passphrase = a.export(&file).unwrap();
    let mut archive = read_archive(&file, &passphrase).unwrap();
    let mut b = server.create("b");
    server.kill();
    assert_eq!(b.import(&archive, false).unwrap().added.len(), 2);
    assert_eq!(b.list("notes").len(), 2);
    assert_eq!(b.get("notes", "2"), Some(BTreeMap::new()));
    drop(b);
    let mut b = Session::open(&server.path("b")).unwrap();
    assert_eq!(text(&b, "1").as_deref(), Some("one"));
    server.start();
    b.sync().unwrap();
    assert_eq!(b.waiting(), 0);
    archive.header.app = "org.example.other".to_owned();
    assert!(b.preview(&archive).is_err());
    assert!(b.import(&archive, true).is_err());
}
