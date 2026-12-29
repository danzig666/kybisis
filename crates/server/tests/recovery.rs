//! Recovery sheets (plan, section 17: R03), against the real program.

mod common;

use common::{Server, dial, field, text};
use kybisis_client::{Error, Http, Lost, Outcome, Session, read_sheet};
use kybisis_core::cbor::Value;
use kybisis_core::recovery::RecoveryCode;
use kybisis_core::wire::Code;

fn write(session: &mut Session, id: &str, value: &str) {
    session.put("notes", id, field(Value::text(value))).unwrap();
    session.sync().unwrap();
}

fn names(session: &mut Session) -> Vec<String> {
    let devices = session.devices().unwrap();
    devices.iter().map(|d| d.name.clone()).collect()
}

fn recover(server: &Server, name: &str, code: &RecoveryCode) -> Result<Session, Lost> {
    Session::recover(
        &dial(),
        &server.path(name),
        &server.origin,
        code,
        name,
        false,
    )
}

/// The service has nothing for this sheet.
fn is_unknown(server: &Server, code: &RecoveryCode) -> bool {
    let kept = Http::new(&server.origin).unwrap().recovery(code);
    matches!(kept, Err(Error::Refused(f)) if f.code == Code::NotFound)
        && recover(server, "nobody", code).is_err()
        && !server.path("nobody").exists()
        && !server.path("nobody.recovering").exists()
}

#[test]
fn a_sheet_is_enough_when_every_device_is_lost() {
    let server = Server::new();
    let mut a = server.create("a");
    write(&mut a, "1", "hello");
    let sheet = a.new_recovery().unwrap();
    assert!(sheet.earlier_lingers.is_none());
    write(&mut a, "2", "later");
    let gone = a.device();
    drop(a);

    let (origin, code) = read_sheet(&sheet.link, None).unwrap();
    assert_eq!((origin.as_str(), &code), (&*server.origin, &sheet.code));
    let typed = sheet.code.grouped().to_lowercase();
    assert_eq!(read_sheet(&typed, Some(&origin)).unwrap().1, code);
    assert!(read_sheet(&typed, None).is_err());

    let mut new = recover(&server, "new", &code).unwrap();
    assert_eq!(new.sync().unwrap(), Outcome::Current);
    assert_eq!(new.app(), "test");
    assert_eq!(text(&new, "1").unwrap(), "hello");
    assert_eq!(text(&new, "2").unwrap(), "later");
    assert!(!server.path("new.recovering").exists());
    assert_eq!(names(&mut new), ["a", "new"]);
    // It is an administrator, and the lost device can be shut out.
    new.remove(&gone).unwrap();
    assert_eq!(names(&mut new), ["new"]);
    let mut lost = Session::open(&server.path("a")).unwrap();
    assert_eq!(lost.sync().unwrap(), Outcome::Removed);
}

#[test]
fn r03_a_sheet_follows_the_vault_and_a_new_one_ends_it() {
    let server = Server::new();
    let mut a = server.create("a");
    write(&mut a, "1", "hello");
    let first = a.new_recovery().unwrap().code;
    let saved = Http::new(&server.origin).unwrap().recovery(&first).unwrap();
    for name in ["b", "c"] {
        let b = server.join(name, &mut a);
        a.remove(&b.device()).unwrap();
    }
    // Two replacements later the same sheet works, and its use does not wear it out.
    let mut d = recover(&server, "d", &first).unwrap();
    let mut e = recover(&server, "e", &first).unwrap();
    assert_eq!(text(&d, "1"), text(&e, "1"));
    assert_eq!(d.vault(), a.vault());

    // Another administrator makes a new one. The vault gets new keys, and everyone follows.
    let before = d.vault();
    let entry = first
        .open(&Http::new(&server.origin).unwrap().recovery(&first).unwrap())
        .unwrap();
    assert_eq!(entry.vault, before);
    let second = d.new_recovery().unwrap();
    assert!(second.earlier_lingers.is_none());
    assert_ne!(d.vault(), before);
    assert!(is_unknown(&server, &first));
    for device in [&mut a, &mut e] {
        assert_eq!(device.sync().unwrap(), Outcome::Current);
        assert_eq!(device.vault(), d.vault());
    }
    // What the old sheet opened, had someone kept it, belongs to vaults that are closed.
    assert_ne!(first.open(&saved).unwrap().vault, before);
    assert_ne!(entry.vault, d.vault());
    let f = recover(&server, "f", &second.code).unwrap();
    assert_eq!(f.vault(), d.vault());

    assert!(a.remove_recovery().unwrap());
    assert!(!a.has_recovery());
    assert!(is_unknown(&server, &second.code));
    assert!(!a.remove_recovery().unwrap());
    assert_eq!(names(&mut a), ["a", "d", "e", "f"]);
}

#[test]
fn only_administrators_make_sheets() {
    let server = Server::new();
    let mut a = server.create("a");
    let mut b = server.join("b", &mut a);
    b.sync().unwrap();
    assert!(b.new_recovery().is_err());
    assert!(b.remove_recovery().is_err());
    assert!(!b.has_recovery());
    a.new_recovery().unwrap();
    b.sync().unwrap();
    assert!(b.has_recovery());
}

#[test]
fn a_restored_service_needs_the_users_word() {
    let mut server = Server::new();
    let mut a = server.create("a");
    write(&mut a, "1", "hello");
    let code = a.new_recovery().unwrap().code;
    let backups = server.path("elsewhere");
    let made = server
        .command(&["backup", backups.to_str().unwrap()])
        .unwrap();
    write(&mut a, "2", "after the backup");
    drop(a);
    server.kill();
    std::fs::remove_dir_all(server.path("data")).unwrap();
    server.command(&["restore", "--from", made.trim()]).unwrap();
    server.start();
    let refused = recover(&server, "new", &code);
    assert!(matches!(refused, Err(Lost::Restored)));
    assert!(!server.path("new").exists());
    let path = server.path("new");
    let mut new = Session::recover(&dial(), &path, &server.origin, &code, "new", true).unwrap();
    assert_eq!(new.sync().unwrap(), Outcome::Current);
    assert_eq!(text(&new, "1").unwrap(), "hello");
    assert!(text(&new, "2").is_none(), "it was only on the lost device");
    write(&mut new, "3", "it works again");
}

#[test]
fn an_administrator_brings_the_sheet_back_after_a_restore() {
    let mut server = Server::new();
    let mut a = server.create("a");
    write(&mut a, "1", "hello");
    let first = a.new_recovery().unwrap().code;
    let backups = server.path("elsewhere");
    let made = server
        .command(&["backup", backups.to_str().unwrap()])
        .unwrap();
    // A new sheet and a removal after the backup, and then even the notes are lost.
    let second = a.new_recovery().unwrap().code;
    let b = server.join("b", &mut a);
    a.remove(&b.device()).unwrap();
    server.kill();
    std::fs::remove_dir_all(server.path("data")).unwrap();
    server.command(&["restore", "--from", made.trim()]).unwrap();
    server.start();
    // Until an administrator is back, the service can only have the old one.
    assert!(is_unknown(&server, &second));
    a.sync().unwrap();
    assert_eq!(a.confirm().unwrap(), Outcome::Current);
    assert!(is_unknown(&server, &first));
    let mut c = recover(&server, "c", &second).unwrap();
    c.sync().unwrap();
    assert_eq!(c.vault(), a.vault());
    assert_eq!(text(&c, "1").unwrap(), "hello");
}

#[test]
fn recovery_leaves_other_files_alone() {
    let mut server = Server::new();
    let mut a = server.create("a");
    write(&mut a, "1", "hello");
    let code = a.new_recovery().unwrap().code;
    let mut new = recover(&server, "new", &code).unwrap();
    new.sync().unwrap();
    assert_eq!(text(&new, "1").unwrap(), "hello");
    drop(new);
    // It does not touch a file that is in use.
    assert!(recover(&server, "new", &code).is_err());
    assert!(Session::open(&server.path("new")).is_ok());
    // What fails can be tried again.
    server.kill();
    assert!(recover(&server, "newer", &code).is_err());
    assert!(!server.path("newer").exists());
    server.start();
    assert!(recover(&server, "newer", &code).is_ok());
}

/// The code of the present sheet, as this device would show it.
fn shown(session: &Session) -> Option<RecoveryCode> {
    session.recovery().unwrap().map(|sheet| sheet.code)
}

#[test]
fn a_device_shows_the_code_it_knows_as_long_as_that_works() {
    let mut server = Server::new();
    let mut a = server.create("a");
    write(&mut a, "1", "hello");
    assert_eq!(shown(&a), None);
    let first = a.new_recovery().unwrap().code;
    assert_eq!(shown(&a), Some(first.clone()));

    // It is stored, survives new keys, and is not for members or for whoever did not make it.
    let mut member = server.join("member", &mut a);
    let gone = server.join("gone", &mut a);
    a.remove(&gone.device()).unwrap();
    drop(a);
    let mut a = Session::open(&server.path("a")).unwrap();
    a.sync().unwrap();
    assert_eq!(shown(&a), Some(first.clone()));
    member.sync().unwrap();
    assert!(member.has_recovery());
    assert_eq!(shown(&member), None);

    // Whoever came with it shows it too, until somebody replaces it.
    let mut b = recover(&server, "b", &first).unwrap();
    b.sync().unwrap();
    assert_eq!(shown(&b), Some(first.clone()));
    let second = b.new_recovery().unwrap().code;
    assert_eq!(shown(&b), Some(second.clone()));
    a.sync().unwrap();
    assert!(a.has_recovery());
    assert_eq!(shown(&a), None);
    let third = a.new_recovery().unwrap().code;
    assert_eq!(shown(&a), Some(third));

    // A replacement that fails leaves the present code to be shown.
    b.sync().unwrap();
    let fourth = b.new_recovery().unwrap().code;
    server.kill();
    assert!(b.new_recovery().is_err());
    assert_eq!(shown(&b), Some(fourth));
}
