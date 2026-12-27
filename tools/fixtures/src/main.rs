//! `cargo run -p kybisis-fixtures` rewrites `spec/fixtures/`. With `--check` it changes nothing
//! and fails if the files differ from what the code produces.
//!
//! `-- --histories 1000 --seed 7` prints that many random histories instead, one on each line, and
//! `-- --exchanges 1000 --seed 7` random exchanges with the service, both for `js/test/histories.ts`.

mod exchanges;
mod histories;

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use kybisis_core::archive::{self, Header};
use kybisis_core::cbor::{self, Value};
use kybisis_core::connect::{
    DigitReader, Digits, Granted, Held, Holding, Introduction, Invitation, Plan, Reader, plan,
};
use kybisis_core::control::{
    Activate, Departure, Note, Replace, StoredRoster, Successor, Transition, encode_arrival,
    encode_notes,
};
use kybisis_core::delivery::{Access, DeliveryKey};
use kybisis_core::envelope::{Context, Kind, OVERHEAD, padded_len, seal};
use kybisis_core::hlc::{Stamp, TimeSource};
use kybisis_core::ids::{OpId, ReplicaId, SnapshotId, VaultId};
use kybisis_core::keys::AdminSecret;
use kybisis_core::moving::Destination;
use kybisis_core::pages::{PageKind, page_digest, pages_root};
use kybisis_core::quota::MIB;
use kybisis_core::record::{DeletionVector, FieldOp, FieldWrite, RecordState};
use kybisis_core::recovery::{Entry, RecoveryCode};
use kybisis_core::replica::{RecordKey, Replica, View};
use kybisis_core::roster::{Device, Roster};
use kybisis_core::sign::{Params, Role, Target, content_digest, sign_request};
use kybisis_core::sync::Cursor;
use kybisis_core::wire::{
    Append, Code, Commit, Create, Exchange, Failure, Info, Join, Manifest, Open, Page, Place,
    SealedEntry, Snapshot, Upload, Usage, to_text,
};
use kybisis_sim::rng::Rng;
use serde_json::{Value as Json, json};

fn hex(bytes: impl AsRef<[u8]>) -> String {
    bytes.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// JSON cannot say "integer" or "bytes", so every value is a pair of a type and its content.
/// Floats are the hexadecimal bits of their binary64 form.
fn typed(value: &Value) -> Json {
    match value {
        Value::Null => json!(["null"]),
        Value::Bool(b) => json!(["bool", b]),
        Value::Int(n) => json!(["int", n.to_string()]),
        Value::Float(n) => json!(["float", format!("{:016x}", n.to_bits())]),
        Value::Bytes(b) => json!(["bytes", hex(b)]),
        Value::Text(s) => json!(["text", s]),
        Value::Array(a) => json!(["array", a.iter().map(typed).collect::<Vec<_>>()]),
        Value::Map(m) => json!([
            "map",
            m.iter()
                .map(|(k, v)| json!([k, typed(v)]))
                .collect::<Vec<_>>()
        ]),
    }
}

fn cbor_fixtures() -> Json {
    let number = |n: f64| Value::number(n).expect("a supported number");
    let max = cbor::MAX_SAFE_INT;
    let map = |entries: &[(&str, Value)]| {
        Value::Map(
            entries
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
        )
    };
    let mut values = vec![
        Value::Null,
        Value::Bool(false),
        Value::Bool(true),
        Value::bytes([]),
        Value::bytes([0xff; 24]),
        Value::text(""),
        Value::text("Árvíztűrő tükörfúrógép 🎬"),
        // Composed and decomposed forms stay different.
        Value::text("\u{e9}"),
        Value::text("e\u{301}"),
        Value::text("x".repeat(256)),
        Value::Array(vec![]),
        Value::Array(vec![Value::Int(1), Value::Array(vec![Value::Null])]),
        map(&[]),
        map(&[
            ("b", Value::Int(1)),
            ("aa", Value::Int(2)),
            ("a", Value::Int(3)),
            ("", Value::Int(4)),
            ("é", Value::Int(5)),
            ("zz", Value::Int(6)),
            // UTF-16 code units order these two the other way round.
            ("\u{ff5e}", Value::Int(7)),
            ("\u{1f3ac}", Value::Int(8)),
        ]),
    ];
    for n in [
        0,
        23,
        24,
        255,
        256,
        65_535,
        65_536,
        4_294_967_295,
        4_294_967_296,
        max,
    ] {
        values.push(Value::Int(n));
        values.push(Value::Int(-n));
    }
    for n in [
        1.5,
        -1.5,
        1_000_000.5,
        1.1,
        0.1,
        5.960_464_477_539_063e-8, // smallest binary16
        0.000_060_975_551_605_224_61,
        1.401_298_464_324_817e-45, // smallest binary32
        5e-324,
        3.4e-39,
        2_251_799_813_685_247.5,
        2047.5,
        2048.5,
        8_388_607.5,
    ] {
        values.push(number(n));
    }
    let valid: Vec<Json> = values
        .iter()
        .map(|v| json!({ "value": typed(v), "hex": hex(cbor::encode(v).expect("encodable")) }))
        .collect();

    let invalid = [
        ("integer longer than needed", "1817"),
        ("length longer than needed", "580161"),
        ("integer above 2^53-1", "1b0020000000000000"),
        ("integer below -(2^53-1)", "3b001fffffffffffff"),
        ("integral number as a float", "f93c00"),
        ("negative zero", "f98000"),
        ("float longer than needed", "fa3fc00000"),
        ("infinity", "f97c00"),
        ("not a number", "f97e00"),
        (
            "integral float outside the safe range",
            "fb7e37e43c8800759c",
        ),
        ("duplicate key", "a2616101616102"),
        ("keys out of order", "a2616201616101"),
        ("longer key first", "a262616101616202"),
        ("integer key", "a10101"),
        ("indefinite array", "9fff"),
        ("indefinite text", "7f6161ff"),
        ("tag", "c100"),
        ("undefined", "f7"),
        ("unassigned simple value", "e0"),
        ("two-byte simple value", "f820"),
        ("invalid UTF-8", "61ff"),
        ("encoded surrogate", "63eda080"),
        ("trailing byte", "0000"),
        ("truncated text", "6261"),
        ("array longer than the input", "9bffffffff00000000"),
        ("empty input", ""),
        (
            "nested too deeply",
            "81818181818181818181818181818181818181818181818181818181818181818180",
        ),
    ];
    let invalid: Vec<Json> = invalid
        .into_iter()
        .map(|(why, bytes)| json!({ "why": why, "hex": bytes }))
        .collect();
    json!({ "valid": valid, "invalid": invalid })
}

const TV: ReplicaId = ReplicaId([0x11; 16]);
const PHONE: ReplicaId = ReplicaId([0x22; 16]);
const LAPTOP: ReplicaId = ReplicaId([0x33; 16]);

fn vector(counters: &[(ReplicaId, u64)]) -> DeletionVector {
    let mut v = DeletionVector::default();
    for (replica, counter) in counters {
        v.set(*replica, *counter);
    }
    v
}

fn write(ms: u64, counter: u32, replica: ReplicaId, op: FieldOp) -> FieldWrite {
    FieldWrite {
        stamp: Stamp {
            ms,
            counter,
            replica,
        },
        op,
    }
}

fn state(v: &[(ReplicaId, u64)], fields: &[(&str, FieldWrite)]) -> RecordState {
    let fields = fields
        .iter()
        .map(|(k, w)| ((*k).to_owned(), w.clone()))
        .collect();
    RecordState::live(vector(v), fields)
}

fn merge_fixtures() -> Json {
    const T: u64 = 1_798_000_000_000;
    let text = |s: &str| FieldOp::Set(Value::text(s));
    let gone = |v: &[(ReplicaId, u64)]| RecordState::deleted(vector(v));
    let mut cases: Vec<(String, Vec<RecordState>)> = vec![
        (
            "a deletion wins over an offline edit from a fast clock".into(),
            vec![
                state(&[], &[("title", write(T, 0, PHONE, text("Film")))]),
                state(&[], &[("title", write(T * 2, 0, TV, text("Edited")))]),
                gone(&[(PHONE, 1)]),
            ],
        ),
        (
            "an add that saw the deletion brings the record back".into(),
            vec![
                state(&[], &[("title", write(T, 0, PHONE, text("Film")))]),
                gone(&[(PHONE, 1)]),
                state(
                    &[(PHONE, 1)],
                    &[("title", write(T + 1, 0, LAPTOP, text("Film")))],
                ),
            ],
        ),
        (
            "a delayed patch from before the deletion is ignored".into(),
            vec![
                state(
                    &[(PHONE, 1)],
                    &[("year", write(T, 0, LAPTOP, text("1994")))],
                ),
                state(&[], &[("title", write(T + 9, 0, TV, text("Old")))]),
            ],
        ),
        (
            "a patch may arrive before the recreation it belongs to".into(),
            vec![
                gone(&[(PHONE, 1)]),
                state(
                    &[(PHONE, 1)],
                    &[("title", write(T + 2, 0, TV, text("New")))],
                ),
                state(
                    &[(PHONE, 1)],
                    &[
                        ("title", write(T + 1, 0, LAPTOP, text("Film"))),
                        ("year", write(T + 1, 0, LAPTOP, text("1994"))),
                    ],
                ),
            ],
        ),
        (
            "a second deletion the recreation did not see wins".into(),
            vec![
                gone(&[(PHONE, 1)]),
                gone(&[(TV, 1)]),
                state(&[(PHONE, 1)], &[("title", write(T, 0, LAPTOP, text("F")))]),
            ],
        ),
        (
            "two recreations merge".into(),
            vec![
                state(&[(PHONE, 1)], &[("title", write(T, 0, TV, text("A")))]),
                state(&[(PHONE, 1)], &[("year", write(T, 0, LAPTOP, text("B")))]),
            ],
        ),
        (
            "equal stamps fall back to the encoded operation".into(),
            vec![
                state(&[], &[("v", write(T, 0, TV, FieldOp::Set(Value::Int(24))))]),
                state(&[], &[("v", write(T, 0, TV, text("a")))]),
                state(&[], &[("v", write(T, 0, TV, FieldOp::Clear))]),
            ],
        ),
        (
            "a record needs no fields".into(),
            vec![gone(&[(TV, 1)]), state(&[(TV, 1)], &[])],
        ),
    ];
    let mut rng = Rng::new(2026);
    for n in 0..200 {
        let inputs = (0..2 + rng.below(3))
            .map(|_| random_state(&mut rng))
            .collect();
        cases.push((format!("random {n}"), inputs));
    }
    let bytes = |s: &RecordState| hex(cbor::encode(&s.to_value().expect("small")).expect("small"));
    Json::Array(
        cases
            .iter()
            .map(|(name, inputs)| {
                let mut result = RecordState::deleted(DeletionVector::default());
                inputs.iter().for_each(|s| result.merge(s));
                json!({
                    "name": name,
                    "inputs": inputs.iter().map(bytes).collect::<Vec<_>>(),
                    "result": bytes(&result),
                })
            })
            .collect(),
    )
}

fn random_state(rng: &mut Rng) -> RecordState {
    let replicas = [TV, PHONE, LAPTOP];
    let v: Vec<_> = replicas.iter().map(|r| (*r, rng.below(2))).collect();
    if rng.below(4) == 0 {
        return RecordState::deleted(vector(&v));
    }
    let mut fields = BTreeMap::new();
    for name in ["a", "bb", "c"] {
        let op = match rng.below(6) {
            0 => continue,
            1 => FieldOp::Clear,
            2 => FieldOp::Set(Value::Null),
            3 => FieldOp::Set(Value::number(rng.below(9) as f64 / 4.0).expect("finite")),
            4 => FieldOp::Set(Value::text("é".repeat(rng.below(20) as usize))),
            _ => FieldOp::Set(Value::Int(rng.below(1000) as i64 - 500)),
        };
        let author = replicas[rng.below(3) as usize];
        fields.insert(
            name.to_owned(),
            write(1000 + rng.below(3), rng.below(2) as u32, author, op),
        );
    }
    RecordState::live(vector(&v), fields)
}

fn crypto_fixtures() -> Json {
    let admin = AdminSecret::new(std::array::from_fn(|i| i as u8));
    let member = admin.member_secret();
    let key = member.data_key();
    let vault = VaultId::new(5, [0xab; 12]).expect("a valid cell");
    let snapshot = SnapshotId([0x5a; 16]);
    let context = |kind| Context {
        vault,
        generation: 7,
        kind,
    };
    let max = 1 << 18;
    let sealed: Vec<Json> = [
        ("batch", Kind::Batch(OpId([0x0f; 16])), 10),
        ("manifest", Kind::Manifest(snapshot), 251),
        ("data page", Kind::Page(snapshot, PageKind::Data, 3), 252),
        ("index page", Kind::Page(snapshot, PageKind::Index, 0), 5000),
        ("roster", Kind::Roster { revision: 300 }, 0),
    ]
    .into_iter()
    .enumerate()
    .map(|(n, (name, kind, length))| {
        let payload: Vec<u8> = (0..length).map(|i| (i % 251) as u8).collect();
        let nonce = [n as u8 + 1; 24];
        let envelope = seal(&key, &context(kind), nonce, &payload, max).expect("fits");
        json!({
            "name": name,
            "aad": hex(context(kind).aad()),
            "nonce": hex(nonce),
            "payload_length": length,
            "envelope_length": envelope.len(),
            // The payload is bytes 0, 1, ... 250, 0, ... and long envelopes are given as a digest.
            "envelope_sha256": hex(page_digest(&envelope)),
            "envelope": if envelope.len() <= 1024 { Json::from(hex(&envelope)) } else { Json::Null },
        })
    })
    .collect();
    let padding: Vec<Json> = [
        5, 256, 257, 4096, 4097, 4608, 4609, 8192, 8193, 131_072, 131_073, 250_000, 262_103,
    ]
    .into_iter()
    .map(|n| json!([n, padded_len(n, max - OVERHEAD)]))
    .collect();
    let data: Vec<[u8; 32]> = (0..3u8).map(|n| page_digest(&[n])).collect();
    let index = [page_digest(b"index")];
    json!({
        "keys": {
            "admin_secret": hex(std::array::from_fn::<u8, 32, _>(|i| i as u8)),
            "member_secret": hex(member.expose()),
            "admin_pub": hex(admin.signing_key().verifying_key().as_bytes()),
            "member_pub": hex(member.signing_key().verifying_key().as_bytes()),
            "data_key": hex(key.expose()),
        },
        "vault": { "cell": 5, "id": hex(vault.0) },
        "envelopes": sealed,
        "padding": {
            "budget": max - OVERHEAD,
            "framed_to_padded": padding,
        },
        "pages_root": {
            "data": data.iter().map(hex).collect::<Vec<_>>(),
            "index": index.iter().map(hex).collect::<Vec<_>>(),
            "root": hex(pages_root(&data, &index)),
            "root_of_nothing": hex(pages_root(&[], &[])),
        },
    })
}

/// Signed requests and one example of every message.
fn http_fixtures() -> Json {
    let admin = AdminSecret::new(std::array::from_fn(|i| i as u8));
    let vault = VaultId::new(5, [0xab; 12]).expect("a valid cell");
    let base = format!("https://sync.example.org/v1/vaults/{}", to_text(&vault.0));
    let cursor = |seq: u64| {
        let mut bytes = [0xc0; 16];
        bytes[..8].copy_from_slice(&seq.to_be_bytes());
        Cursor(bytes)
    };
    let requests: Vec<Json> = [
        (
            "GET",
            format!("{base}?after={}&wait=25", to_text(&cursor(9).0)),
            None,
            Role::Member,
        ),
        (
            "POST",
            format!("{base}/log"),
            Some(&b"any bytes"[..]),
            Role::Member,
        ),
        (
            "POST",
            format!("{base}/confirm"),
            Some(&b""[..]),
            Role::Admin,
        ),
        (
            "PUT",
            format!("{base}/uploads/{}/pages/data/0", to_text(&[0x5a; 16])),
            Some(&[0xff; 300][..]),
            Role::Member,
        ),
        (
            "DELETE",
            format!("{base}/uploads/{}", to_text(&[0x5a; 16])),
            None,
            Role::Member,
        ),
    ]
    .into_iter()
    .enumerate()
    .map(|(n, (method, uri, body, role))| {
        let digest = body.map(content_digest);
        let params = Params {
            created: 1_800_000_000 + n as u64,
            expires: 1_800_000_060,
            nonce: [0xf0 + n as u8; 16],
            role,
        };
        let key = match role {
            Role::Member => admin.member_secret().signing_key(),
            Role::Admin => admin.signing_key(),
        };
        let target = Target {
            method,
            uri: &uri,
            digest: digest.as_deref(),
        };
        let (input, signature) = sign_request(&key, &target, &params);
        json!({
            "method": method,
            "uri": uri,
            "body": body.map(hex),
            "created": params.created,
            "expires": params.expires,
            "nonce": hex(params.nonce),
            "role": role.name(),
            "content-digest": digest,
            "signature-input": input,
            "signature": signature,
        })
    })
    .collect();

    let snapshot = SnapshotId([0x5a; 16]);
    let root = pages_root(&[page_digest(b"page")], &[]);
    let policy_revision = "3:1".to_owned();
    let messages: Vec<Json> = [
        (
            "manifest payload",
            Manifest {
                app: "org.example.notes".to_owned(),
                through: cursor(9),
                data_pages: 1,
                index_pages: 0,
                pages_root: root,
            }
            .encode(),
        ),
        (
            "create",
            Create {
                admin_pub: [1; 32],
                member_pub: [2; 32],
                cursor: cursor(0),
                snapshot,
                manifest: vec![3; 40],
                roster: vec![5; 100],
                authorization: Some([4; 16]),
            }
            .encode(),
        ),
        (
            "append",
            Append {
                after: cursor(9),
                op_id: OpId([0x0f; 16]),
                batch: vec![5; 40],
            }
            .encode(),
        ),
        (
            "log page",
            Page {
                entries: vec![SealedEntry {
                    cursor: cursor(10),
                    op_id: OpId([0x0f; 16]),
                    batch: vec![5; 40],
                }],
                through: cursor(10),
                head: cursor(10),
                snapshot,
                read_only: false,
                receipt: Some(OpId([0x0f; 16])),
                tail_count: 10,
                tail_bytes: 400,
                snapshot_bytes: MIB,
                roster_rev: 1,
                moving: false,
            }
            .encode(),
        ),
        (
            "log page of a vault that moves",
            Page {
                entries: Vec::new(),
                through: cursor(10),
                head: cursor(10),
                snapshot,
                read_only: true,
                receipt: None,
                tail_count: 10,
                tail_bytes: 400,
                snapshot_bytes: MIB,
                roster_rev: 1,
                moving: true,
            }
            .encode(),
        ),
        (
            "snapshot",
            Snapshot {
                through: cursor(9),
                data_pages: 1,
                index_pages: 0,
                bytes: MIB,
                manifest: vec![3; 40],
                pinned_until: Some(1_800_000_000_000),
            }
            .encode(),
        ),
        (
            "upload",
            Upload {
                snapshot,
                previous: SnapshotId([0x5b; 16]),
                through: cursor(9),
                bytes: MIB,
            }
            .encode(),
        ),
        (
            "commit",
            Commit {
                data_pages: 1,
                index_pages: 0,
                pages_root: root,
                manifest: vec![3; 40],
            }
            .encode(),
        ),
        (
            "usage",
            Usage {
                limit_bytes: 4 * MIB,
                used_bytes: MIB,
                remaining_bytes: 3 * MIB,
                over_quota: false,
                inherited: false,
                policy_revision,
            }
            .encode(),
        ),
        (
            "info",
            Info {
                versions: vec![1],
                service: [6; 16],
                cell: 5,
                create: "key".to_owned(),
                default_vault_bytes: MIB,
                max_batch_bytes: 262_144,
                max_page_bytes: 262_144,
                max_wait_s: 25,
            }
            .encode(),
        ),
        (
            "failure: full_required",
            Ok(Failure {
                snapshot: Some(snapshot),
                ..Code::FullRequired.into()
            }
            .encode()),
        ),
        (
            "failure: vault_quota",
            Ok(Failure {
                space: Some((MIB + 1, MIB)),
                ..Code::VaultQuota.into()
            }
            .encode()),
        ),
    ]
    .into_iter()
    .map(|(name, bytes): (_, Result<Vec<u8>, cbor::Error>)| {
        let bytes = bytes.expect("encodable");
        let value = cbor::decode(&bytes).expect("own encoding");
        json!({ "name": name, "value": typed(&value), "hex": hex(bytes) })
    })
    .collect();
    let errors: Vec<Json> = Code::ALL
        .iter()
        .map(|c| json!([c.name(), c.status()]))
        .collect();
    json!({ "requests": requests, "messages": messages, "errors": errors })
}

/// A replacement of a vault from both sides: what the administrator signs, and what a remaining
/// device reads.
fn control_fixtures() -> Json {
    let old = AdminSecret::new(std::array::from_fn(|i| i as u8));
    let new = AdminSecret::new([0x44; 32]);
    let source = VaultId::new(5, [0xab; 12]).expect("a valid cell");
    let successor = VaultId::new(5, [0xcd; 12]).expect("a valid cell");
    let generation = 1;
    let devices = [("Laptop", [0x31; 32], true), ("Tévé 📺", [0x32; 32], false)];
    let mut grants = BTreeMap::new();
    let mut described = Vec::new();
    let code = RecoveryCode::new([0x21; 16], 5).expect("a valid cell");
    let recovery_random = [0x22; 32];
    let entry = Entry {
        app: "org.example.notes".to_owned(),
        vault: successor,
        generation,
        secret: *new.expose(),
    };
    let escrow = code
        .sheet()
        .seal(&entry, recovery_random)
        .expect("a usable key");
    let mut roster = Roster {
        revision: 8,
        devices: Vec::new(),
        sheet: Some(code.sheet()),
    };
    for (n, (name, secret, is_admin)) in devices.into_iter().enumerate() {
        let key = DeliveryKey::new(secret);
        let access = Access {
            secret: if is_admin {
                *new.expose()
            } else {
                *new.member_secret().expose()
            },
            is_admin,
        };
        let random = [0x60 + n as u8; 32];
        let sealed = access
            .seal(source, successor, generation, &key.public(), random)
            .expect("a usable key");
        described.push(json!({
            "name": name,
            "delivery_secret": hex(secret),
            "delivery_pub": hex(key.public()),
            "is_admin": is_admin,
            "random": hex(random),
            "secret": hex(access.secret),
            "grant": hex(&sealed),
        }));
        grants.insert(key.public(), sealed);
        roster.devices.push(Device {
            key: key.public(),
            name: name.to_owned(),
            is_admin,
        });
    }
    let public = |key: kybisis_core::sign::SigningKey| key.verifying_key().to_bytes();
    let transition = Transition {
        source,
        successor,
        generation,
        op_id: OpId([0x0f; 16]),
        admin_pub: public(new.signing_key()),
        member_pub: public(new.member_secret().signing_key()),
        grants,
        origin: None,
    };
    let note = Note::new(&old.signing_key(), &transition).expect("encodable");
    let moved = Transition {
        generation: 0,
        op_id: OpId([0x5a; 16]),
        origin: Some("https://sync.example.net".to_owned()),
        ..transition.clone()
    };
    let moved = Note::new(&old.signing_key(), &moved).expect("encodable");
    let departure = |position| Departure {
        position,
        note: moved.clone(),
        roster: vec![4; 40],
    };
    let snapshot = SnapshotId([0x5a; 16]);
    let hex_of = |bytes: Result<Vec<u8>, kybisis_core::cbor::Error>| hex(bytes.expect("encodable"));
    let create = Create {
        admin_pub: transition.admin_pub,
        member_pub: transition.member_pub,
        cursor: Cursor([0xc0; 16]),
        snapshot: SnapshotId([0x5a; 16]),
        manifest: vec![3; 40],
        roster: Vec::new(),
        authorization: None,
    };
    let proven = Successor::new(source, successor, create, &new.signing_key()).expect("encodable");
    let nonce = [0x77; 24];
    let data_key = new.member_secret().data_key();
    let sealed_roster = roster
        .seal(successor, generation, &data_key, &new.signing_key(), nonce)
        .expect("a small list");
    let replace = Replace {
        head: Some(Cursor([0xc1; 16])),
        roster_rev: 7,
        roster: sealed_roster.clone(),
        snapshot: SnapshotId([0x5a; 16]),
        note: note.clone(),
        recovery: Some(escrow.clone()),
    };
    json!({
        "source": hex(source.0),
        "successor": hex(successor.0),
        "generation": generation,
        "op_id": hex([0x0f; 16]),
        "source_admin_secret": hex(old.expose()),
        "successor_admin_secret": hex(new.expose()),
        "devices": described,
        "transition": hex(&note.body),
        "transition_signature": hex(note.signature),
        "notes": hex(encode_notes(std::slice::from_ref(&note)).expect("encodable")),
        "successor_request": hex(proven.encode().expect("encodable")),
        "roster": {
            "revision": roster.revision,
            "nonce": hex(nonce),
            "recovery_code": *code.expose(),
            "recovery_random": hex(recovery_random),
            "sealed": hex(&sealed_roster),
            "stored": hex(StoredRoster {
                revision: roster.revision,
                roster: sealed_roster,
                recovery: Some(escrow),
            }.encode().expect("encodable")),
        },
        "replace_request": hex(replace.encode().expect("encodable")),
        // The grants are the ones above, so only the form of the statement is meant to be right.
        "move": {
            "origin": "https://sync.example.net",
            "transition": hex(&moved.body),
            "transition_signature": hex(moved.signature),
            "request": hex_of(departure(Some((Cursor([0xc1; 16]), 7))).encode()),
            "answer": hex_of(departure(None).encode()),
            "activate_request": hex_of(Activate { snapshot, roster: vec![4; 40] }.encode()),
            "arrival": {
                "waiting": hex_of(encode_arrival(Destination::Waiting(snapshot))),
                "active": hex_of(encode_arrival(Destination::Active(snapshot))),
                "withdrawn": hex_of(encode_arrival(Destination::Absent)),
            },
        },
        "closed_failure": hex(Failure {
            note: Some(Box::new((note.body, note.signature))),
            ..Code::Closed.into()
        }.encode()),
    })
}

/// A recovery code, how people type it, and what it opens.
fn recovery_fixtures() -> Json {
    let secret: [u8; 16] = std::array::from_fn(|n| n as u8 * 17);
    let code = RecoveryCode::new(secret, 0xabcde).expect("a valid cell");
    let text = code.expose();
    let entry = Entry {
        app: "org.example.notes".to_owned(),
        vault: VaultId::new(0xabcde, [0xab; 12]).expect("a valid cell"),
        generation: 3,
        secret: [0x23; 32],
    };
    let random = [0x24; 32];
    let sheet = code.sheet();
    let sealed = sheet.seal(&entry, random).expect("a usable key");
    let other = if text.ends_with('7') { "8" } else { "7" };
    json!({
        "secret": hex(secret),
        "cell": code.cell(),
        "code": *text,
        "typed": [
            *code.grouped(),
            code.grouped().replace('-', " ").to_lowercase(),
            text.replace('0', "O").replace('1', "l"),
            text.replace('0', "o").replace('1', "I"),
        ],
        "mistyped": [
            "",
            text[1..],
            format!("{}0", *text),
            format!("U{}", &text[1..]),
            format!("{}{other}", &text[..31]),
        ],
        "lookup": hex(sheet.lookup),
        "recipient": hex(sheet.recipient),
        "psk": hex(sheet.psk),
        "entry": {
            "app": entry.app,
            "vault": hex(entry.vault.0),
            "generation": entry.generation,
            "secret": hex(entry.secret),
        },
        "random": hex(random),
        "note": hex(sealed.note),
    })
}

/// One exchange in which a TV lets a laptop in, with every message.
/// The same two devices, when the user types.
fn digit_fixtures(laptop: &Introduction, tv: &Introduction) -> Json {
    let digits = Digits::new("0007", 1_200_042_u64.to_be_bytes()).expect("a good locator");
    let reader_random: [u8; 48] = std::array::from_fn(|n| 0xff - n as u8);
    let display_random: [u8; 48] = std::array::from_fn(|n| 0x80 + n as u8);
    let (reader_nonce, display_nonce) = ([0x14; 32], [0x13; 32]);
    let invitation = Invitation::new([0x11; 32], [0x12; 32]).with_digits(digits.clone());
    let (reader, point_a) = DigitReader::new(&digits, &reader_random);
    let (display, point_b) = invitation
        .exchange(&point_a, &display_random)
        .expect("a good point");
    let (reader, proof_a) = reader.prove(&point_b).expect("a good point");
    let (display, proof_b) = display.check(&proof_a).expect("the same digits");
    let reader = reader.check(&proof_b).expect("the same digits");
    let (reader, hello) = reader
        .introduce(laptop.clone(), reader_nonce)
        .expect("a short message");
    let (display, reply) = display
        .answer(&hello, tv.clone(), display_nonce)
        .expect("a good message");
    let (reader, open) = reader.meet(&reply).expect("a good message");
    let display = display.meet(&open).expect("a good message");
    assert_eq!(reader.value(), display.value());
    let token = [0x1a; 16];
    let place = Place::Locator(digits.locator().to_owned());
    json!({
        "shown": *digits.grouped(),
        "locator": digits.locator(),
        "reader_random": hex(reader_random),
        "display_random": hex(display_random),
        "from_reader": [hex(point_a), hex(proof_a), hex(hello), hex(open)],
        "from_display": [hex(point_b), hex(proof_b), hex(reply)],
        "value": display.value(),
        "join_request": hex(Join { join: place, token }.encode().expect("encodable")),
        "open_answer": hex(
            Exchange {
                session: [0x1b; 16],
                expires_s: 600,
                locator: Some(digits.locator().to_owned()),
            }
            .encode()
            .expect("encodable")
        ),
    })
}

fn connect_fixtures() -> Json {
    let (secret, key) = ([0x11; 32], [0x12; 32]);
    let (display_nonce, reader_nonce, random) = ([0x13; 32], [0x14; 32], [0x15; 32]);
    let vault = VaultId::new(5, [0xab; 12]).expect("a valid cell");
    let introduction = |name: &str, delivery_pub, holds| Introduction {
        app: "org.example.notes".to_owned(),
        name: name.to_owned(),
        delivery_pub,
        holds,
    };
    let held = Held {
        vault,
        generation: 7,
        gives: Some(false),
    };
    let tv = introduction("Tévé 📺", [0x16; 32], Holding::Vault(held));
    let laptop = introduction("Laptop", [0x17; 32], Holding::Could(2));
    let invitation = Invitation::new(secret, key);
    let code = invitation.code().clone();
    let (reader, hello) =
        Reader::new(&code, laptop.clone(), reader_nonce, random).expect("a good key");
    let (display, reply) = invitation
        .answer(&hello, tv.clone(), display_nonce)
        .expect("a good message");
    let (mut reader, open) = reader.meet(&reply).expect("a good message");
    let mut display = display.meet(&open).expect("a good message");
    let granted = Granted {
        origin: "https://sync.example.org".to_owned(),
        vault,
        generation: 7,
        admin_pub: [0x18; 32],
        access: Access {
            secret: [0x19; 32],
            is_admin: false,
        },
    };
    let display_yes = display.confirm().expect("a short message");
    let reader_yes = reader.confirm().expect("a short message");
    display.receive(&reader_yes).expect("a good message");
    reader.receive(&display_yes).expect("a good message");
    let grant = display.grant(&granted).expect("both agreed");
    reader.receive(&grant).expect("a good message");
    let done = reader.done().expect("a short message");
    let device = |d: &Introduction| json!({ "app": d.app, "name": d.name, "delivery_pub": hex(d.delivery_pub) });
    json!({
        "secret": hex(secret),
        "display_secret_key": hex(key),
        "display_nonce": hex(display_nonce),
        "reader_nonce": hex(reader_nonce),
        "reader_random": hex(random),
        "code": to_text(code.expose()),
        "join": hex(code.join()),
        "display": device(&tv),
        "reader": device(&laptop),
        "vault": hex(vault.0),
        "generation": 7,
        "gives": false,
        "value": display.value(),
        "granted": {
            "origin": granted.origin,
            "admin_pub": hex(granted.admin_pub),
            "secret": hex(granted.access.secret),
        },
        "from_reader": [hex(hello), hex(open), hex(reader_yes), hex(done)],
        "from_display": [hex(reply), hex(display_yes), hex(grant)],
        "open_request": hex(
            Open { join: code.join(), token: [0x1a; 16], digits: true }.encode().expect("encodable")
        ),
        "join_request": hex(
            Join { join: Place::Code(code.join()), token: [0x1a; 16] }.encode().expect("encodable")
        ),
        "join_answer": hex(
            Exchange { session: [0x1b; 16], expires_s: 600, locator: None }
                .encode()
                .expect("encodable")
        ),
        "digits": digit_fixtures(&laptop, &tv),
        "plans": plan_fixtures(&introduction),
    })
}

/// What two devices do for each other, for everything that each can bring along.
fn plan_fixtures(device: &impl Fn(&str, [u8; 32], Holding) -> Introduction) -> Json {
    let vault = |n, gives| {
        Holding::Vault(Held {
            vault: VaultId([n; 16]),
            generation: 0,
            gives,
        })
    };
    let holdings = [
        ("nothing", Holding::Nothing),
        ("could 1", Holding::Could(1)),
        ("could 2", Holding::Could(2)),
        ("member of a", vault(1, None)),
        ("administrator of a, gives member", vault(1, Some(false))),
        (
            "administrator of a, gives administrator",
            vault(1, Some(true)),
        ),
        ("administrator of b, gives member", vault(2, Some(false))),
    ];
    let mut plans = Vec::new();
    for (display, held) in &holdings {
        for (reader, holds) in &holdings {
            let sides = (device("d", [1; 32], *held), device("r", [2; 32], *holds));
            let name = |plan| match plan {
                Plan::Give(true) => "give administrator",
                Plan::Give(false) => "give member",
                Plan::Found => "found",
                Plan::Take(true) => "take administrator",
                Plan::Take(false) => "take member",
                Plan::DifferentApps => "different apps",
                Plan::NoVault => "no vault",
                Plan::TwoVaults => "two vaults",
                Plan::SameVault => "same vault",
                Plan::NoAdministrator => "no administrator",
            };
            plans.push(json!([
                display,
                reader,
                name(plan(&sides.0, &sides.1, false)),
                name(plan(&sides.1, &sides.0, true)),
            ]));
        }
    }
    Json::Array(plans)
}

/// The content of an exported file. `export.age` has the same, encrypted with the passphrase. It is
/// not written here, because it is different each time.
fn export_fixtures() -> Json {
    let header = Header {
        app: "org.example.notes".to_owned(),
        vault: VaultId::new(5, [0xab; 12]).expect("a valid cell"),
        generation: 2,
        created_ms: 1_800_000_000_000,
    };
    let time = TimeSource {
        wall_ms: 1_790_000_000_000,
        offset_ms: Some(0),
    };
    let mut replica = Replica::new(ReplicaId([0x31; 16]));
    for (id, text) in [("kept", "hello"), ("deleted", "bye")] {
        let fields = BTreeMap::from([
            ("text".to_owned(), Value::text(text)),
            ("done".to_owned(), Value::Bool(true)),
        ]);
        replica
            .put(RecordKey::new("notes", id), fields, OpId([1; 16]), time)
            .expect("a small record");
    }
    replica
        .clear_field(RecordKey::new("notes", "kept"), "done", OpId([2; 16]), time)
        .expect("a live record");
    replica
        .delete(RecordKey::new("notes", "deleted"), OpId([3; 16]))
        .expect("a live record");
    let view = View {
        records: replica.view(),
        held: Vec::new(),
    };
    let mut content = Vec::new();
    for frame in archive::frames(&header, &view).expect("encodable") {
        content.extend((frame.len() as u32).to_be_bytes());
        content.extend(frame);
    }
    json!({
        "header": {
            "app": header.app,
            "vault": hex(header.vault.0),
            "generation": header.generation,
            "created_ms": header.created_ms,
        },
        "content": hex(content),
        "passphrase": archive::passphrase(std::array::from_fn(|n| n as u8 * 9)),
    })
}

/// Few and short. CI compares many more, without storing them.
fn replica_fixtures() -> Json {
    (0..12)
        .map(|seed| histories::history(seed, 60, false).0)
        .chain([histories::corrected_clock()])
        .collect()
}

fn sync_fixtures() -> Json {
    (1..=6)
        .map(|seed| exchanges::exchange(seed, 60, false, seed % 3 == 0).0)
        .collect()
}

type Random = fn(u64) -> (Json, BTreeSet<String>);

fn print(make: Random, count: u64, seed: u64) -> std::io::Result<()> {
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let mut seen = BTreeSet::new();
    for seed in seed..seed + count {
        let (history, kinds) = make(seed);
        seen.extend(kinds);
        writeln!(out, "{history}")?;
    }
    eprintln!("{count} with {}", Vec::from_iter(seen).join(", "));
    out.flush()
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().collect();
    let number = |name| {
        let at = args.iter().position(|a| a == name)?;
        args.get(at + 1)?.parse().ok()
    };
    let random: [(&str, Random); 2] = [
        ("--histories", |seed| {
            histories::history(seed, 200, seed % 4 == 0)
        }),
        ("--exchanges", |seed| {
            exchanges::exchange(seed, 300, seed % 8 == 0, seed % 3 == 0)
        }),
    ];
    for (name, make) in random {
        if let Some(count) = number(name) {
            return match print(make, count, number("--seed").unwrap_or(1)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::FAILURE,
            };
        }
    }
    let check = std::env::args().any(|a| a == "--check");
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/fixtures");
    let mut stale = false;
    for (name, content) in [
        ("cbor.json", cbor_fixtures()),
        ("merge.json", merge_fixtures()),
        ("crypto.json", crypto_fixtures()),
        ("http.json", http_fixtures()),
        ("control.json", control_fixtures()),
        ("connect.json", connect_fixtures()),
        ("recovery.json", recovery_fixtures()),
        ("export.json", export_fixtures()),
        ("replica.json", replica_fixtures()),
        ("sync.json", sync_fixtures()),
    ] {
        let path = dir.join(name);
        let text = serde_json::to_string_pretty(&content).expect("valid JSON") + "\n";
        if check {
            if std::fs::read_to_string(&path).ok().as_deref() != Some(&text) {
                eprintln!("{name} does not match the code");
                stale = true;
            }
        } else if let Err(error) = std::fs::write(&path, text) {
            eprintln!("{}: {error}", path.display());
            stale = true;
        }
    }
    if stale {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
