use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use kybisis_client::{
    Dial, Difference, Display, Error, Lost, Moved, NewDevice, Outcome, RecordKey, Session, Why,
};
use kybisis_core::cbor::Value;
use kybisis_core::connect::{Digits, PERSONAL, Plan};
use kybisis_core::wire::to_text;
use qrcodegen::{QrCode, QrCodeEcc};

/// A Kybisis device on the command line
#[derive(Debug, Parser)]
#[command(version)]
struct Cli {
    /// The local copy. It contains the keys of the vault.
    #[arg(long, global = true, default_value = "kybisis-device.db")]
    data: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Create a vault with a link from the operator of a service, or at its address
    Create {
        link: String,
        /// The password of the service, if it wants one
        #[arg(long)]
        password: Option<String>,
        /// Name of the application the data belongs to
        #[arg(long)]
        app: String,
        /// What the other devices call this one
        #[arg(long, default_value_t = default_name())]
        name: String,
    },
    /// Connect this device and another one: shows a code, or reads the other device's
    ///
    /// Either of them can be the one that has a vault already.
    Connect {
        /// The link or the digits from the other device. Without it, this device shows both.
        code: Option<String>,
        /// Where the two meet. Needed on a device without a vault, unless it has the link
        #[arg(long)]
        relay: Option<String>,
        /// Name of the application the data belongs to, on a device without a vault
        #[arg(long)]
        app: Option<String>,
        /// What the other devices call this one, on a device without a vault
        #[arg(long, default_value_t = default_name())]
        name: String,
        /// Let the other device manage the vault as well
        #[arg(long)]
        admin: bool,
    },
    /// List the vault's devices
    Devices,
    /// Disconnect another device, by its name or the ID that `devices` shows
    Remove {
        device: String,
    },
    /// Show the access code, which connects a device from anywhere, also when every other one is lost. Makes
    /// one if there is none
    #[command(visible_alias = "access-code")]
    Recovery {
        /// Replace the present code, because somebody else may know it. It stops working
        #[arg(long, conflicts_with = "remove")]
        new: bool,
        /// Only make the present code useless
        #[arg(long)]
        remove: bool,
    },
    /// Connect with an access code
    Recover {
        /// The link from its QR code, or the code in quotes
        sheet: String,
        /// The service's address, which was shown with the code. The link has it already.
        #[arg(long)]
        origin: Option<String>,
        /// What to call this device
        #[arg(long, default_value_t = default_name())]
        name: String,
        /// Accept what a service has that was restored from a backup
        #[arg(long)]
        accept_restored: bool,
    },
    /// Write everything to an encrypted file
    #[cfg(feature = "archive")]
    Export {
        file: PathBuf,
    },
    /// Add the records that are missing here from an exported file
    #[cfg(feature = "archive")]
    Import {
        file: PathBuf,
        /// Also take the file's version of records that differ or were deleted here
        #[arg(long)]
        overwrite: bool,
        /// Only say what would happen
        #[arg(long)]
        preview: bool,
    },
    /// Add or change a record: name=text, or name:=5, name:=true, name:=null
    Put {
        collection: String,
        id: String,
        #[arg(required = true)]
        fields: Vec<String>,
    },
    /// Remove one field of a record
    Clear {
        collection: String,
        id: String,
        field: String,
    },
    Delete {
        collection: String,
        id: String,
    },
    Get {
        collection: String,
        id: String,
    },
    List {
        collection: String,
    },
    /// List earlier times whose content can be restored, or what was different at one of them
    History {
        /// The number of a restore point
        point: Option<i64>,
    },
    /// Make records what they were at a restore point, on all devices
    Restore {
        /// The number that `history` shows
        point: i64,
        /// Only the records of this collection
        #[arg(long)]
        collection: Option<String>,
        /// Only this record of the collection. Can be repeated
        #[arg(long, requires = "collection")]
        id: Vec<String>,
    },
    /// Send and receive once
    Sync,
    /// Keep synchronizing and say when something arrives
    Watch,
    /// Replace the log of changes with a new snapshot
    Compact,
    /// Show how much of its allowance the vault uses
    Usage,
    /// Move the vault and all its devices to another service, or go on with that
    Move {
        /// A setup link from the operator of the other service, or its address if it is open to all
        link: Option<String>,
        /// Give it up. The vault stays where it is, unless it has arrived already
        #[arg(long, conflicts_with = "link")]
        cancel: bool,
    },
    /// After the service was restored: accept its copy of this vault
    Confirm,
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("kybisis-client: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), Error> {
    let data = &cli.data;
    match cli.command {
        Command::Create {
            link,
            password,
            app,
            name,
        } => {
            let (dial, password) = (Dial::system()?, password.as_deref());
            let session = Session::create(&dial, data, &link, password, &app, &name)?;
            println!("Created vault {}", to_text(&session.vault().0));
        }
        Command::Connect {
            code,
            relay,
            app,
            name,
            admin,
        } => connect(data, code, relay, app, &name, admin)?,
        Command::Devices => {
            let mut session = Session::open(data)?;
            let own = session.device();
            for device in session.devices()? {
                println!(
                    "{}  {:?}{}{}",
                    short(&device.key),
                    device.name,
                    if device.is_admin {
                        ", administrator"
                    } else {
                        ""
                    },
                    if device.key == own {
                        ", this device"
                    } else {
                        ""
                    },
                );
            }
        }
        Command::Remove { device } => {
            let mut session = Session::open(data)?;
            let found: Vec<_> = session
                .devices()?
                .iter()
                .filter(|d| d.name == device || short(&d.key) == device)
                .map(|d| (d.key, d.name.clone()))
                .collect();
            let [(key, name)] = &found[..] else {
                return Err(Error::Local(match found.len() {
                    0 => format!("there is no device {device:?}"),
                    n => format!("{n} devices are called {device:?}; use the ID"),
                }));
            };
            session.remove(key)?;
            println!("Removed {name:?}. It keeps what it already has, and receives nothing new.");
            if session.has_recovery() {
                println!(
                    "The access code still works. If whoever has {name:?} may have seen it, \
                     replace it with `recovery --new`."
                );
            }
        }
        Command::Recovery { remove: true, .. } => {
            let removed = Session::open(data)?.remove_recovery()?;
            println!(
                "{}",
                if removed {
                    "The access code no longer works. You can throw it away."
                } else {
                    "There is no access code."
                }
            );
        }
        Command::Recovery { new, .. } => {
            let mut session = Session::open(data)?;
            if !matches!(session.sync(), Ok(Outcome::Current | Outcome::Full)) {
                eprintln!("The service could not say whether this is still up to date.");
            }
            let sheet = match session.recovery()? {
                Some(sheet) if !new => sheet,
                None if !new && session.has_recovery() => {
                    return Err(Error::Local(
                        "there is an access code, but another device made it, so only that one can show \
                         it. `recovery --new` replaces it"
                            .to_owned(),
                    ));
                }
                _ => session.new_recovery()?,
            };
            println!("{}", qr(&sheet.link));
            println!("Kybisis access code for {:?}", session.app());
            println!("  Service  {}", session.origin());
            println!("  Code     {}", *sheet.code.grouped());
            println!();
            println!("Keep a copy outside your devices, in case you lose them all.");
            println!("Whoever has it can read and manage everything in this vault.");
            println!("It does not replace a backup of the service.");
            if let Some(error) = sheet.earlier_lingers {
                println!(
                    "The earlier code no longer opens anything at the service, but the vault's \
                     keys could not be changed: {error}. Run this again later."
                );
            }
        }
        #[cfg(feature = "archive")]
        Command::Export { file } => {
            let mut session = Session::open(data)?;
            // What cannot be reached now is left out, and the user hears about it.
            let outcome = session.sync();
            let passphrase = session.export(&file)?;
            println!("Wrote {}", file.display());
            println!("  Passphrase  {passphrase}");
            println!("Keep it somewhere else than the file. It is not shown again.");
            if let Err(error) = outcome {
                println!("Newer changes from other devices may be missing: {error}");
            }
        }
        #[cfg(feature = "archive")]
        Command::Import {
            file,
            overwrite,
            preview,
        } => import(data, &file, overwrite, preview)?,
        Command::Recover {
            sheet,
            origin,
            name,
            accept_restored,
        } => {
            let (origin, code) = kybisis_client::read_sheet(&sheet, origin.as_deref())?;
            let recovered = Session::recover(
                &Dial::system()?,
                data,
                &origin,
                &code,
                &name,
                accept_restored,
            );
            let mut session = recovered.map_err(|lost| match lost {
                Lost::Failed(error) => error,
                Lost::Restored => Error::Invalid(
                    "the service was restored from a backup, and what it has may be older than what \
                     you lost. If another device still works, use that one to `confirm`. Otherwise \
                     add --accept-restored"
                        .to_owned(),
                ),
            })?;
            report(session.sync()?, &session);
            println!("The vault's devices are listed by `devices`. Remove the ones you lost.");
        }
        Command::Put {
            collection,
            id,
            fields,
        } => {
            let fields = fields
                .iter()
                .map(|text| parse_field(text))
                .collect::<Result<BTreeMap<_, _>, _>>()?;
            Session::open(data)?.put(&collection, &id, fields)?;
        }
        Command::Clear {
            collection,
            id,
            field,
        } => Session::open(data)?.clear(&collection, &id, &field)?,
        Command::Delete { collection, id } => Session::open(data)?.delete(&collection, &id)?,
        Command::Get { collection, id } => match Session::open(data)?.get(&collection, &id) {
            Some(fields) => print_record(&id, &fields),
            None => return Err(Error::Local("there is no such record".to_owned())),
        },
        Command::List { collection } => {
            for (id, fields) in Session::open(data)?.list(&collection) {
                print_record(&id, &fields);
            }
        }
        Command::History { point: None } => {
            for point in Session::open(data)?.points()? {
                let why = match point.why {
                    Why::Change => "",
                    Why::Connect => ", before connecting",
                    Why::Import => ", before an import",
                    Why::Restore => ", before a restore",
                };
                println!("{}  {} UTC{why}", point.id, date(point.at_ms));
            }
        }
        Command::History { point: Some(point) } => {
            let all = Session::open(data)?.differences(point)?;
            for Difference { key, then, now } in &all {
                println!("{} {}", key.collection, key.id);
                print_side("then", then.as_ref(), now.as_ref());
                print_side("now", now.as_ref(), then.as_ref());
            }
            println!("{} records were different", all.len());
        }
        Command::Restore {
            point,
            collection,
            id,
        } => {
            let mut session = Session::open(data)?;
            let is_wanted = |key: &RecordKey| {
                collection.as_ref().is_none_or(|c| *c == key.collection)
                    && (id.is_empty() || id.contains(&key.id))
            };
            let all = session.differences(point)?.into_iter().map(|d| d.key);
            let restored = session.restore(point, &all.filter(is_wanted).collect())?;
            println!("Restored {restored} records");
        }
        Command::Sync => {
            let mut session = Session::open(data)?;
            report(session.sync()?, &session);
        }
        Command::Watch => watch(Session::open(data)?)?,
        Command::Compact => {
            let mut session = Session::open(data)?;
            session.sync()?;
            let done = session.compact()?;
            println!(
                "{}",
                if done {
                    "Compacted"
                } else {
                    "Nothing was changed"
                }
            );
        }
        Command::Usage => {
            let usage = Session::open(data)?.usage()?;
            println!("{} of {} bytes", usage.used_bytes, usage.limit_bytes);
        }
        Command::Move { link, cancel } => {
            let mut session = Session::open(data)?;
            let moved = match link {
                Some(link) => session.move_to(&link),
                None if cancel => session.cancel_move(),
                None => session.resume_move(),
            };
            if moved.is_err() {
                eprintln!(
                    "If a move has begun, go on with `move`, or give it up with `move --cancel`."
                );
            }
            match moved? {
                Moved::There => println!(
                    "The vault is at {} now. The other devices follow when they synchronize.\n\
                     An access code from before does not work any longer: `recovery` makes a new one.",
                    session.origin()
                ),
                Moved::Not => println!("The vault is at {}.", session.origin()),
            }
        }
        Command::Confirm => {
            let mut session = Session::open(data)?;
            report(session.confirm()?, &session);
        }
    }
    Ok(())
}

#[cfg(feature = "archive")]
fn import(data: &Path, file: &Path, overwrite: bool, preview: bool) -> Result<(), Error> {
    let mut session = Session::open(data)?;
    // Importing works without the service too. It then compares with what is on this device.
    if let Err(error) = session.sync() {
        println!("Newer changes from other devices may be missing here: {error}");
    }
    print!("Passphrase: ");
    std::io::stdout().flush().ok();
    let mut passphrase = String::new();
    std::io::stdin().read_line(&mut passphrase).ok();
    let archive = kybisis_client::read_archive(file, passphrase.trim())?;
    let found = if preview {
        session.preview(&archive)?
    } else {
        session.import(&archive, overwrite)?
    };
    let taken = if overwrite {
        "taken from the file"
    } else {
        "left as they are"
    };
    println!(
        "{} new records, about {} KiB",
        found.added.len(),
        found.added_bytes.div_ceil(1024)
    );
    println!("{} are the same", found.same);
    println!("{} differ, {taken}", found.different.len());
    println!("{} were deleted here, {taken}", found.deleted_here.len());
    println!(
        "{} are deleted in the file, which changes nothing here",
        found.deleted_there
    );
    if preview {
        println!("Nothing was imported.");
        return Ok(());
    }
    match session.sync() {
        Ok(outcome) => report(outcome, &session),
        Err(Error::Offline(_)) => {
            println!("Imported. It is sent when the service can be reached.");
        }
        Err(error) => return Err(error),
    }
    Ok(())
}

fn connect(
    data: &Path,
    code: Option<String>,
    relay: Option<String>,
    app: Option<String>,
    name: &str,
    admin: bool,
) -> Result<(), Error> {
    let invalid = |text: &str| Error::Invalid(text.to_owned());
    let mut session = if data.exists() {
        let mut session = Session::open(data)?;
        // Another device may have replaced the vault meanwhile.
        session.sync()?;
        Some(session)
    } else {
        None
    };
    let device = match &session {
        Some(_) => None,
        None => {
            let app = app.ok_or_else(|| invalid("name the application with --app"))?;
            Some(NewDevice::new(&app, name, PERSONAL))
        }
    };
    let own = match (&session, &device) {
        (Some(session), _) => session.introduce(admin),
        (None, Some(device)) => device.introduce(),
        (None, None) => unreachable!("one of them was made above"),
    };
    let dial = Dial::system()?;
    let named = relay.is_some();
    let relay = relay
        .or_else(|| session.as_ref().map(|s| s.origin().to_owned()))
        .ok_or_else(|| invalid("name a service where the devices can meet with --relay"));
    let typed = code.as_deref().and_then(Digits::parse);
    let met = match (code, typed) {
        (_, Some(digits)) => kybisis_client::read_digits(&dial, &relay?, &digits, own)?,
        (Some(_), None) if named => {
            return Err(invalid("a link has the service in it; leave out --relay"));
        }
        (Some(link), None) => kybisis_client::read(&dial, &link, own)?,
        (None, None) => {
            let display = Display::new(&dial, &relay?, own)?;
            println!(
                "{}\nOn the other device: scan this, or run",
                qr(&display.link())
            );
            println!("  kybisis-client connect \"{}\"", display.link());
            if let Some(digits) = display.digits() {
                println!("or type these digits there:");
                println!(
                    "  kybisis-client connect {digits} --relay {}",
                    display.relay()
                );
            }
            println!("Waiting for it, for ten minutes at most.");
            display.wait()?
        }
    };
    let other = &met.other().name;
    let role = |is_admin| {
        if is_admin {
            "manage"
        } else {
            "read and change"
        }
    };
    let question = match met.plan() {
        Plan::Give(is_admin) => format!("Let {other:?} {} this vault?", role(is_admin)),
        Plan::Found => format!("Make a vault for this device and {other:?}?"),
        Plan::Take(is_admin) => {
            format!(
                "Connect to the vault of {other:?}, to {} it?",
                role(is_admin)
            )
        }
        refused => {
            let _ = met.decline();
            return Err(invalid(match refused {
                Plan::DifferentApps => "the other device uses another application",
                Plan::NoVault => {
                    "neither device has a vault; create one with a link from the service first"
                }
                Plan::SameVault => "both devices use this vault already",
                Plan::TwoVaults => {
                    "each device has a vault; to combine them, export one and import the file into the other"
                }
                _ => "the device with the vault may not add devices; use one that manages it",
            }));
        }
    };
    println!(
        "The other device must show the same number: {}",
        met.value()
    );
    print!("{question} Only if the numbers are the same. [y/N] ");
    std::io::stdout().flush().ok();
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).ok();
    if !matches!(answer.trim(), "y" | "Y" | "yes") {
        met.decline()?;
        return Err(invalid("not connected"));
    }
    println!("Waiting for the other device to agree.");
    let given = |done| {
        println!(
            "{}",
            if done {
                "Connected."
            } else {
                "The other device did not answer. `devices` lists it, and you can `remove` it."
            }
        );
    };
    match (&mut session, device) {
        (Some(session), _) => given(met.give(session)?),
        (None, Some(device)) if met.plan() == Plan::Found => {
            let (mut session, done) = met.found(&dial, data, device)?;
            given(done);
            report(session.sync()?, &session);
        }
        (None, Some(device)) => {
            let mut session = met.take(&dial, data, device)?;
            report(session.sync()?, &session);
        }
        (None, None) => unreachable!("one of them was made above"),
    }
    Ok(())
}

/// Two rows of the code in each line, dark on light whatever the colours of the terminal are.
fn qr(text: &str) -> String {
    let Ok(code) = QrCode::encode_text(text, QrCodeEcc::Low) else {
        return String::new();
    };
    let border = 4;
    let end = code.size() + border;
    let mut out = String::new();
    for y in (-border..end).step_by(2) {
        out += "\x1b[30;107m";
        for x in -border..end {
            out.push(match (code.get_module(x, y), code.get_module(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        out += "\x1b[0m\n";
    }
    out
}

fn default_name() -> String {
    ["COMPUTERNAME", "HOSTNAME"]
        .iter()
        .find_map(|name| std::env::var(name).ok())
        .unwrap_or_else(|| "Command line".to_owned())
}

fn short(key: &[u8; 32]) -> String {
    key[..4].iter().map(|b| format!("{b:02x}")).collect()
}

fn watch(mut session: Session) -> Result<(), Error> {
    let mut last = None;
    let mut pause = 1;
    loop {
        match session.wait(25) {
            Ok(outcome) => {
                pause = 1;
                if last != Some(outcome) {
                    report(outcome, &session);
                    last = Some(outcome);
                }
                if matches!(outcome, Outcome::Removed | Outcome::Unknown) {
                    return Ok(());
                }
            }
            Err(error @ Error::Offline(_)) => {
                if last.take().is_some() {
                    println!("{error}");
                }
                std::thread::sleep(Duration::from_secs(pause));
                pause = (pause * 2).min(60);
            }
            Err(error) => return Err(error),
        }
    }
}

fn report(outcome: Outcome, session: &Session) {
    println!(
        "{}",
        match outcome {
            Outcome::Current => "Up to date",
            Outcome::Full => "The vault is full. Edits are kept on this device.",
            Outcome::ReadOnly => "The service was restored. An administrator has to run `confirm`.",
            Outcome::Moving =>
                "The vault is moving to another service. An administrator can finish that with `move`.",
            Outcome::Unknown => "The service does not know this vault. The local copy is kept.",
            Outcome::Removed => "This device was removed. The local copy is kept.",
        }
    );
    if session.waiting() > 0 {
        println!("{} edits wait to be sent", session.waiting());
    }
}

fn parse_field(text: &str) -> Result<(String, Value), Error> {
    let bad = || Error::Invalid(format!("{text} is not name=text or name:=value"));
    let (name, value) = text.split_once('=').ok_or_else(bad)?;
    let (name, value) = match name.strip_suffix(':') {
        None => (name, Value::text(value)),
        Some(name) => (
            name,
            match value {
                "null" => Value::Null,
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                number => Value::number(number.parse().map_err(|_| bad())?)?,
            },
        ),
    };
    if name.is_empty() {
        return Err(bad());
    }
    Ok((name.to_owned(), value))
}

fn print_record(id: &str, fields: &BTreeMap<String, Value>) {
    println!("{id}");
    for (name, value) in fields {
        println!("  {name}: {}", show(value));
    }
}

/// One of two versions of a record, without what is the same in the other.
fn print_side(
    name: &str,
    fields: Option<&BTreeMap<String, Value>>,
    other: Option<&BTreeMap<String, Value>>,
) {
    let Some(fields) = fields else {
        return println!("  {name}: no such record");
    };
    let is_new = |name: &str, value| other.and_then(|o| o.get(name)) != Some(value);
    let fields = fields.iter().filter(|(name, value)| is_new(name, value));
    let fields: Vec<_> = fields.map(|(n, v)| format!("{n}: {}", show(v))).collect();
    println!("  {name}: {{{}}}", fields.join(", "));
}

/// The date and time in the calendar that everybody uses, by Howard Hinnant's `civil_from_days`.
fn date(ms: u64) -> String {
    let minutes = ms / 60_000;
    let days = minutes / (24 * 60) + 719_468;
    let (era, day) = (days / 146_097, days % 146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let (month, next) = if month < 10 {
        (month + 3, 0)
    } else {
        (month - 9, 1)
    };
    let year = year + era * 400 + next;
    let (hour, minute) = (minutes / 60 % 24, minutes % 60);
    format!("{year}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

fn show(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Int(n) => n.to_string(),
        Value::Float(n) => n.to_string(),
        Value::Bytes(b) => format!("{} bytes", b.len()),
        // Quoted, so that content cannot pretend to be other output or control the terminal.
        Value::Text(t) => format!("{t:?}"),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(show).collect::<Vec<_>>().join(", ")
        ),
        Value::Map(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("{k:?}: {}", show(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        let day = 24 * 60 * 60_000;
        for (ms, text) in [
            (0, "1970-01-01 00:00"),
            (951_782_400_000, "2000-02-29 00:00"),
            (951_782_400_000 + day, "2000-03-01 00:00"),
            (1_798_761_599_999, "2026-12-31 23:59"),
            (1_798_761_600_000, "2027-01-01 00:00"),
            (4_107_542_400_000, "2100-03-01 00:00"),
        ] {
            assert_eq!(date(ms), text);
        }
    }
}
