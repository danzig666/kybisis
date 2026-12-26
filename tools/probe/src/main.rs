//! Headless feasibility probe for native clients.
//!
//! ```text
//! kybisis-probe measure DIR                 time the cryptography, and durable writes in DIR
//! kybisis-probe seal KEYFILE < text > env   encrypt a change
//! kybisis-probe open KEYFILE < env          decrypt and print it
//! ```
//!
//! The key file holds 32 bytes and is meant to be made for one test and thrown away.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ed25519_dalek::{Signer, Verifier};
use kybisis_core::cbor::Value;
use kybisis_core::envelope::{Context, Kind, open, seal};
use kybisis_core::hlc::TimeSource;
use kybisis_core::ids::{OpId, ReplicaId, SnapshotId, VaultId};
use kybisis_core::keys::{AdminSecret, DataKey};
use kybisis_core::pages::{PageKind, page_digest};
use kybisis_core::replica::{Change, RecordKey, Replica};

type Outcome = Result<(), Box<dyn std::error::Error>>;

const MAX_ENVELOPE: usize = 256 * 1024;
const VAULT: VaultId = VaultId([1; 16]);

fn random<const N: usize>() -> Result<[u8; N], getrandom::Error> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes)?;
    Ok(bytes)
}

fn context() -> Context {
    Context {
        vault: VAULT,
        generation: 0,
        kind: Kind::Batch(OpId([2; 16])),
    }
}

fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn median(mut run: impl FnMut() -> Outcome) -> Result<Duration, Box<dyn std::error::Error>> {
    run()?;
    let mut samples = Vec::new();
    for _ in 0..25 {
        let start = Instant::now();
        run()?;
        samples.push(start.elapsed());
    }
    samples.sort();
    Ok(samples[samples.len() / 2])
}

fn measure(dir: &Path) -> Outcome {
    let admin = AdminSecret::new(random()?);
    let member = admin.member_secret();
    let key = member.data_key();
    let signer = member.signing_key();
    let message = [7; 300];
    let signature = signer.sign(&message);
    let page = Context {
        vault: VAULT,
        generation: 0,
        kind: Kind::Page(SnapshotId([3; 16]), PageKind::Data, 0),
    };
    let payload = vec![7; MAX_ENVELOPE - 100];
    let sealed = seal(&key, &page, random()?, &payload, MAX_ENVELOPE)?;

    println!(
        "target           {} {}",
        std::env::consts::ARCH,
        std::env::consts::OS
    );
    println!("wall clock       {} ms since 1970", wall_ms());
    let report = |name: &str, time: Duration| println!("{name:<17}{time:.2?}");
    report(
        "derive keys",
        median(|| {
            std::hint::black_box(admin.member_secret().data_key());
            Ok(())
        })?,
    );
    report(
        "sign",
        median(|| {
            std::hint::black_box(signer.sign(&message));
            Ok(())
        })?,
    );
    report(
        "verify",
        median(|| Ok(signer.verifying_key().verify(&message, &signature)?))?,
    );
    report(
        "encrypt 256 KiB",
        median(|| {
            seal(&key, &page, random()?, &payload, MAX_ENVELOPE)?;
            Ok(())
        })?,
    );
    report(
        "decrypt 256 KiB",
        median(|| {
            open(&key, &page, &sealed)?;
            Ok(())
        })?,
    );
    report(
        "SHA-256 256 KiB",
        median(|| {
            std::hint::black_box(page_digest(&sealed));
            Ok(())
        })?,
    );

    // The write pattern of a small durable commit: new file, flush, rename.
    let (temporary, last) = (dir.join("probe.tmp"), dir.join("probe.dat"));
    let commit = |bytes: &[u8]| -> Outcome {
        let mut file = File::create(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        Ok(std::fs::rename(&temporary, &last)?)
    };
    report("commit 4 KiB", median(|| commit(&sealed[..4096]))?);
    report("commit 256 KiB", median(|| commit(&sealed))?);
    let intact = std::fs::read(&last)? == sealed;
    std::fs::remove_file(&last)?;
    println!("reads back       {intact}");
    Ok(())
}

fn key(path: &str) -> Result<DataKey, Box<dyn std::error::Error>> {
    let bytes: [u8; 32] = std::fs::read(path)?
        .try_into()
        .map_err(|_| "the key file must hold 32 bytes")?;
    Ok(DataKey::new(bytes))
}

fn seal_change(key_file: &str) -> Outcome {
    let mut title = String::new();
    std::io::stdin().read_to_string(&mut title)?;
    let mut replica = Replica::new(ReplicaId(random()?));
    let time = TimeSource {
        wall_ms: wall_ms(),
        offset_ms: Some(0),
    };
    let fields = BTreeMap::from([("title".to_owned(), Value::text(title.trim()))]);
    replica
        .put(
            RecordKey::new("favourites", "probe"),
            fields,
            OpId(random()?),
            time,
        )
        .map_err(|e| format!("{e:?}"))?;
    let bytes = replica.outbox()[0].change.encode()?;
    let envelope = seal(&key(key_file)?, &context(), random()?, &bytes, MAX_ENVELOPE)?;
    Ok(std::io::stdout().write_all(&envelope)?)
}

fn open_change(key_file: &str) -> Outcome {
    let mut envelope = Vec::new();
    std::io::stdin().read_to_end(&mut envelope)?;
    let (_, bytes) = open(&key(key_file)?, &context(), &envelope)?;
    let change = Change::decode(&bytes)?;
    // Received the way a client does, clock check included.
    let time = TimeSource {
        wall_ms: wall_ms(),
        offset_ms: None,
    };
    let mut replica = Replica::new(ReplicaId(random()?));
    let key = change.key.clone();
    replica.receive(&[change], time.horizon().unwrap_or(0));
    println!(
        "{:?}",
        replica.get(&key).ok_or("held back: check the clocks")?
    );
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["measure", dir] => measure(Path::new(dir)),
        ["seal", key] => seal_change(key),
        ["open", key] => open_change(key),
        _ => Err("usage: kybisis-probe measure DIR | seal KEYFILE | open KEYFILE".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
