//! Section 4 through the public editing API, plus the clock and outbox rules.

use std::collections::BTreeMap;

use kybisis_core::cbor::Value;
use kybisis_core::hlc::{EARLIEST_PLAUSIBLE_MS, MAX_HLC_DRIFT_MS, TimeSource};
use kybisis_core::ids::{OpId, ReplicaId};
use kybisis_core::record::FieldOp;
use kybisis_core::replica::{Change, EditError, Phase, RecordKey, Replica, View};

const T: u64 = EARLIEST_PLAUSIBLE_MS + 86_400_000;
const FAR: u64 = u64::MAX;

fn at(ms: u64) -> TimeSource {
    TimeSource {
        wall_ms: ms,
        offset_ms: Some(0),
    }
}

fn film() -> RecordKey {
    RecordKey::new("favourites", "tt0111161")
}

fn title(value: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([("title".to_owned(), Value::text(value))])
}

struct Device {
    replica: Replica,
    next: u8,
}

impl Device {
    fn new(n: u8) -> Device {
        Device {
            replica: Replica::new(ReplicaId([n; 16])),
            next: 0,
        }
    }

    fn op(&mut self) -> OpId {
        self.next += 1;
        let mut id = self.replica.id().0;
        id[15] = self.next;
        OpId(id)
    }

    fn put(&mut self, value: &str, ms: u64) {
        let op = self.op();
        self.replica.put(film(), title(value), op, at(ms)).unwrap();
    }

    fn patch(&mut self, value: &str, ms: u64) -> Result<(), EditError> {
        let op = self.op();
        self.replica.patch(film(), title(value), op, at(ms))
    }

    fn delete(&mut self) {
        let op = self.op();
        self.replica.delete(film(), op).unwrap();
    }

    fn sent(&self) -> Vec<Change> {
        self.replica
            .outbox()
            .iter()
            .map(|p| p.change.clone())
            .collect()
    }

    fn shown(&self) -> Option<String> {
        let state = self.replica.get(&film())?;
        match &state.fields()?.get("title")?.op {
            FieldOp::Set(Value::Text(t)) => Some(t.clone()),
            _ => None,
        }
    }
}

/// Everybody reads everything everybody sent.
fn exchange(devices: &mut [&mut Device]) {
    let all: Vec<Change> = devices.iter().flat_map(|d| d.sent()).collect();
    for device in devices {
        device.replica.receive(&all, FAR);
        assert!(device.replica.outbox().is_empty());
    }
}

fn pair_with_film() -> (Device, Device) {
    let (mut tv, mut phone) = (Device::new(1), Device::new(2));
    phone.put("Shawshank", T);
    exchange(&mut [&mut tv, &mut phone]);
    (tv, phone)
}

#[test]
fn deletion_beats_an_offline_edit_even_from_a_fast_clock() {
    let (mut tv, mut phone) = pair_with_film();
    tv.patch("From the TV", T + 10 * 365 * 86_400_000).unwrap();
    phone.delete();
    exchange(&mut [&mut tv, &mut phone]);
    assert_eq!((tv.shown(), phone.shown()), (None, None));
    assert_eq!(tv.replica.view(), phone.replica.view());
}

#[test]
fn an_explicit_add_after_reading_the_deletion_brings_it_back_fresh() {
    let (mut tv, mut phone) = pair_with_film();
    let old_patch = {
        let mut stale = Device::new(3);
        stale.replica.receive(&confirmed(&tv), FAR);
        stale.patch("Delayed", T + 999).unwrap();
        stale.sent()
    };
    phone.delete();
    exchange(&mut [&mut tv, &mut phone]);
    let op = tv.op();
    let year = BTreeMap::from([("year".to_owned(), Value::Int(1994))]);
    tv.replica.put(film(), year, op, at(T + 5)).unwrap();
    exchange(&mut [&mut tv, &mut phone]);
    tv.replica.receive(&old_patch, FAR);
    let state = tv.replica.get(&film()).unwrap();
    assert!(state.is_live());
    assert_eq!(
        state.fields().unwrap().len(),
        1,
        "no field from before the deletion"
    );
}

fn confirmed(device: &Device) -> Vec<Change> {
    device.replica.confirmed().changes().collect()
}

#[test]
fn an_unseen_second_deletion_wins_until_someone_adds_after_seeing_both() {
    let (mut tv, mut phone) = pair_with_film();
    tv.delete();
    phone.delete();
    tv.put("Again", T + 10);
    exchange(&mut [&mut tv, &mut phone]);
    assert_eq!(phone.shown(), None);
    phone.put("Really again", T + 20);
    exchange(&mut [&mut tv, &mut phone]);
    assert_eq!(tv.shown().as_deref(), Some("Really again"));
}

#[test]
fn two_recreations_after_the_same_deletion_merge() {
    let (mut tv, mut phone) = pair_with_film();
    phone.delete();
    exchange(&mut [&mut tv, &mut phone]);
    tv.put("TV", T + 10);
    let op = phone.op();
    let year = BTreeMap::from([("year".to_owned(), Value::Int(1994))]);
    phone.replica.put(film(), year, op, at(T + 11)).unwrap();
    exchange(&mut [&mut tv, &mut phone]);
    assert_eq!(tv.replica.view(), phone.replica.view());
    assert_eq!(tv.replica.get(&film()).unwrap().fields().unwrap().len(), 2);
}

#[test]
fn edits_are_checked_against_what_the_application_sees() {
    let mut tv = Device::new(1);
    assert_eq!(tv.patch("x", T), Err(EditError::NotLive));
    let op = tv.op();
    assert_eq!(tv.replica.delete(film(), op), Err(EditError::NotLive));
    let op = tv.op();
    assert_eq!(
        tv.replica.recreate(film(), title("x"), op, at(T)),
        Err(EditError::NotDeleted)
    );
    tv.put("x", T);
    tv.delete();
    assert_eq!(tv.patch("y", T), Err(EditError::NotLive));
    let op = tv.op();
    tv.replica
        .recreate(film(), title("undo"), op, at(T))
        .unwrap();
    assert_eq!(tv.shown().as_deref(), Some("undo"));
    let op = tv.op();
    let bad = BTreeMap::from([("n".to_owned(), Value::Float(f64::NAN))]);
    let before = tv.replica.clone();
    assert!(matches!(
        tv.replica.patch(film(), bad, op, at(T)),
        Err(EditError::Unencodable(_))
    ));
    assert_eq!(tv.replica, before);
}

#[test]
fn put_keeps_fields_it_does_not_name() {
    let (mut tv, _) = pair_with_film();
    let op = tv.op();
    let newer = BTreeMap::from([("added_in_v2".to_owned(), Value::Bool(true))]);
    tv.replica.put(film(), newer, op, at(T + 1)).unwrap();
    assert_eq!(tv.shown().as_deref(), Some("Shawshank"));
}

/// P02: a TV that starts in 1970 or 2099.
#[test]
fn drafts_made_with_a_wrong_clock_are_stamped_once_it_is_corrected() {
    for wrong in [5_000, T + 73 * 365 * 86_400_000] {
        let mut tv = Device::new(1);
        let unverified = |ms| TimeSource {
            wall_ms: ms,
            offset_ms: None,
        };
        for value in ["first", "second"] {
            let op = tv.op();
            tv.replica
                .put(film(), title(value), op, unverified(wrong))
                .unwrap();
        }
        assert_eq!(tv.shown().as_deref(), Some("second"), "saved and visible");
        assert!(
            !tv.replica.settle_drafts(unverified(wrong)),
            "must not send"
        );

        // The clock is fixed, one more edit is made, then the drafts are sent.
        tv.put("third", T);
        assert!(tv.replica.settle_drafts(at(T + 5)));
        assert_eq!(tv.shown().as_deref(), Some("third"));
        let batch = tv.replica.take_batch(10, usize::MAX, false);
        // What was replaced before anyone saw it is not sent.
        let titles: Vec<_> = batch
            .iter()
            .map(|p| p.change.state.fields().unwrap().get("title"))
            .collect();
        assert!(titles.len() == 3 && titles[0].is_none() && titles[1].is_none());
        let stamp = titles[2].unwrap().stamp;
        assert!((T..=T + 5).contains(&stamp.ms), "{stamp:?}");

        // Sent stamps are final, whatever the clock does next.
        tv.replica.settle_drafts(at(T + 1_000_000));
        assert!(tv.replica.outbox().iter().zip(&batch).all(|(a, b)| a == b));
        // The bad clock left nothing behind.
        tv.put("fourth", T + 6);
        let last = tv.replica.outbox().last().unwrap().change.clone();
        assert_eq!(last.state.fields().unwrap()["title"].stamp.ms, T + 6);
    }
}

#[test]
fn drafts_of_one_record_become_one() {
    let mut tv = Device::new(1);
    let unusable = TimeSource {
        wall_ms: 5_000,
        offset_ms: None,
    };
    let op = tv.op();
    tv.replica.put(film(), title("1970"), op, unusable).unwrap();
    for n in 0..100 {
        tv.put(&n.to_string(), T + n);
        tv.replica.join_drafts();
    }
    assert_eq!(tv.replica.outbox().len(), 2, "the clock was fixed between");
    assert_eq!(tv.shown().as_deref(), Some("99"));

    // Once sent, an entry is final. Later edits are joined among themselves.
    assert!(tv.replica.settle_drafts(at(T + 100)));
    let sent = tv.replica.take_batch(10, usize::MAX, false);
    tv.delete();
    tv.put("again", T + 200);
    tv.put("and again", T + 201);
    tv.replica.join_drafts();
    assert_eq!(tv.replica.outbox()[..2], sent);
    assert_eq!(tv.replica.outbox().len(), 3);
    assert_eq!(tv.shown().as_deref(), Some("and again"));
    let vector = &tv.replica.outbox()[2].change.state.vector;
    assert_eq!(*vector, tv.replica.get(&film()).unwrap().vector);
}

/// An edit that a deletion replaced moves no other edit, joined or not.
#[test]
fn an_edit_that_was_deleted_again_changes_nothing_about_what_wins() {
    for joins in [false, true] {
        let (mut tv, mut phone) = (Device::new(1), Device::new(2));
        let gone = RecordKey::new("films", "gone");
        let early = TimeSource {
            wall_ms: 5_000,
            offset_ms: None,
        };
        let (put, delete) = (tv.op(), tv.op());
        tv.replica
            .put(gone.clone(), title("gone"), put, early)
            .unwrap();
        tv.replica.delete(gone, delete).unwrap();
        if joins {
            tv.replica.join_drafts();
        }
        tv.put("older", T);
        phone.put("newer", T + 10_000);
        for device in [&mut tv, &mut phone] {
            assert!(device.replica.settle_drafts(at(T + 20_000)));
        }
        let stamp = |device: &Device| {
            let last = device.replica.outbox().last().unwrap();
            last.change.state.fields().unwrap()["title"].stamp
        };
        assert!(stamp(&tv) < stamp(&phone), "joined: {joins}");
    }
}

/// Only what was written with the wrong clock gets a new stamp, joined or not.
#[test]
fn a_clock_that_jumps_ahead_does_not_make_an_earlier_edit_newer() {
    for joins in [false, true] {
        let (mut tv, mut phone) = (Device::new(1), Device::new(2));
        tv.put("earlier", T);
        phone.put("later", T + 10_000);
        let op = tv.op();
        let color = BTreeMap::from([("color".to_owned(), Value::text("red"))]);
        tv.replica
            .put(film(), color, op, at(T + 86_400_000))
            .unwrap();
        if joins {
            tv.replica.join_drafts();
        }
        assert_eq!(tv.replica.outbox().len(), if joins { 1 } else { 2 });
        assert!(tv.replica.settle_drafts(at(T + 20_000)));
        tv.replica.receive(&phone.sent(), FAR);
        assert_eq!(tv.shown().as_deref(), Some("later"));
        let state = tv.replica.get(&film()).unwrap();
        assert_eq!(state.fields().unwrap()["color"].stamp.ms, T + 20_000);
    }
}

#[test]
fn an_offline_edit_is_not_made_newer_by_reading_first() {
    let (mut tv, mut phone) = pair_with_film();
    tv.patch("older", T + 10).unwrap();
    phone.patch("newer", T + 20).unwrap();
    tv.replica.receive(&phone.sent(), FAR);
    assert!(tv.replica.settle_drafts(at(T + 30)));
    assert_eq!(tv.shown().as_deref(), Some("newer"));
}

/// M02: a stamp beyond the bound waits. It is neither rewritten nor allowed to move the clock.
#[test]
fn a_future_stamp_is_held_until_its_time() {
    let (mut tv, _) = pair_with_film();
    let mut rogue = Device::new(9);
    rogue.replica.receive(&confirmed(&tv), FAR);
    let future = T + MAX_HLC_DRIFT_MS + 60_000;
    rogue.patch("From the future", future).unwrap();

    let horizon = at(T).horizon().unwrap();
    tv.replica.receive(&rogue.sent(), horizon);
    assert_eq!(tv.shown().as_deref(), Some("Shawshank"));
    assert_eq!(tv.replica.confirmed().held, rogue.sent());

    // Local edits still get ordinary stamps.
    tv.patch("Local", T + 1).unwrap();
    let mine = tv.replica.outbox()[0].change.clone();
    assert_eq!(mine.state.fields().unwrap()["title"].stamp.ms, T + 1);

    // A device joining from this device's snapshot sees the same thing now and later.
    let mut joined = Device::new(3);
    let view: View = tv.replica.confirmed().clone();
    joined
        .replica
        .replace_confirmed(view, horizon, || OpId([0; 16]));
    assert_eq!(joined.shown().as_deref(), Some("Shawshank"));
    joined.replica.advance_time(at(future).horizon().unwrap());
    tv.replica.receive(&[mine], at(future).horizon().unwrap());
    assert_eq!(joined.shown().as_deref(), Some("From the future"));
    assert_eq!(tv.shown().as_deref(), Some("From the future"));
}

#[test]
fn a_deletion_applies_at_once_and_defeats_what_was_held() {
    let (mut tv, mut phone) = pair_with_film();
    let mut rogue = Device::new(9);
    rogue.replica.receive(&confirmed(&tv), FAR);
    rogue.patch("Later", T + 86_400_000).unwrap();
    let horizon = at(T).horizon().unwrap();
    tv.replica.receive(&rogue.sent(), horizon);
    phone.delete();
    tv.replica.receive(&phone.sent(), horizon);
    assert_eq!(tv.shown(), None);
    tv.replica.advance_time(horizon + 1);
    assert!(tv.replica.confirmed().held.is_empty());
    tv.replica.advance_time(FAR);
    assert_eq!(tv.shown(), None);
}

#[test]
fn a_receipt_alone_does_not_hide_the_edit() {
    let mut tv = Device::new(1);
    tv.put("Mine", T);
    let sent = tv.replica.take_batch(10, usize::MAX, false);
    tv.replica.accepted(sent[0].op_id);
    assert!(!tv.replica.has_unsent());
    assert_eq!(tv.shown().as_deref(), Some("Mine"));
    tv.replica.receive(&[sent[0].change.clone()], FAR);
    assert!(tv.replica.outbox().is_empty());
    assert_eq!(tv.shown().as_deref(), Some("Mine"));
}

/// The core of S01: the service lost changes this device saw.
#[test]
fn state_missing_from_a_restored_service_is_sent_again() {
    let (mut tv, mut phone) = pair_with_film();
    let backup = phone.replica.confirmed().clone();
    phone.patch("After the backup", T + 5).unwrap();
    exchange(&mut [&mut tv, &mut phone]);
    phone.patch("Acknowledged only", T + 6).unwrap();
    let op = phone.replica.take_batch(1, usize::MAX, false)[0].op_id;
    phone.replica.accepted(op);

    let mut n = 100;
    let mut ids = || {
        n += 1;
        OpId([n; 16])
    };
    for device in [&mut tv, &mut phone] {
        device
            .replica
            .replace_confirmed(backup.clone(), FAR, &mut ids);
        assert!(device.replica.has_unsent());
        assert!(
            device
                .replica
                .outbox()
                .iter()
                .all(|p| p.phase == Phase::Sent)
        );
    }
    assert_eq!(tv.shown().as_deref(), Some("After the backup"));
    assert_eq!(phone.shown().as_deref(), Some("Acknowledged only"));
    exchange(&mut [&mut tv, &mut phone]);
    assert_eq!(tv.shown().as_deref(), Some("Acknowledged only"));
}

/// M03: a restored copy continues as a new author.
#[test]
fn a_cloned_device_deletes_independently() {
    let (mut tv, mut phone) = pair_with_film();
    let mut copy = Device {
        replica: tv.replica.clone(),
        next: 50,
    };
    let fresh = ReplicaId([7; 16]);
    copy.replica.adopt_fresh_identity(fresh);
    tv.delete();
    exchange(&mut [&mut tv, &mut phone]);
    phone.put("Back", T + 9);
    exchange(&mut [&mut tv, &mut phone]);
    copy.delete();
    assert_eq!(copy.sent()[0].state.vector.get(fresh), 1);
    exchange(&mut [&mut tv, &mut phone, &mut copy]);
    // The copy never saw the recreation, so its own deletion stands. With the old identity the
    // two deletions would look like one and the film would silently stay.
    assert_eq!(tv.shown(), None);
}
