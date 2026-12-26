//! What is inside an exported file (plan, section 10; `spec/PROTOCOL.md` section 16).
//!
//! The file is encrypted in the age format by whoever writes it. This is the content: frames, each
//! `u32be(length) || CBOR`. It has the records with their stamps and deletions, and no keys.

use std::collections::BTreeMap;

use crate::cbor::{self, Error, Value};
use crate::ids::VaultId;
use crate::record::RecordState;
use crate::recovery::ALPHABET;
use crate::replica::{Change, RecordKey, View};
use crate::sync::{PAGE, paginate};

/// Largest frame a reader accepts.
pub const MAX_FRAME: usize = 1 << 20;
const PASSPHRASE: usize = 28;

/// Where the content comes from. Informative, except for the application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub app: String,
    pub vault: VaultId,
    pub generation: u64,
    /// Milliseconds since 1970, by the clock of the device that wrote it.
    pub created_ms: u64,
}

/// The frames of an archive, without their lengths.
pub fn frames(header: &Header, view: &View) -> Result<Vec<Vec<u8>>, Error> {
    let first = cbor::encode(&Value::Array(vec![
        Value::text("kybisis-export"),
        Value::Int(1),
        Value::text(&header.app),
        Value::bytes(header.vault.0),
        Value::uint(header.generation)?,
        Value::uint(header.created_ms)?,
    ]))?;
    let mut frames = vec![first];
    for page in paginate(view, PAGE).iter().filter(|p| !p.is_empty()) {
        let changes = page
            .iter()
            .map(Change::to_value)
            .collect::<Result<_, _>>()?;
        frames.push(cbor::encode(&Value::Array(vec![
            Value::text("page"),
            Value::Array(changes),
        ]))?);
    }
    let pages = Value::uint(frames.len() as u64 - 1)?;
    frames.push(cbor::encode(&Value::Array(vec![
        Value::text("end"),
        pages,
    ]))?);
    Ok(frames)
}

/// An archive that was read to its end.
#[derive(Clone, Debug, PartialEq)]
pub struct Archive {
    pub header: Header,
    pub records: BTreeMap<RecordKey, RecordState>,
}

/// Takes the frames in order.
#[derive(Debug, Default)]
pub struct Reading {
    header: Option<Header>,
    view: View,
    pages: u64,
    ended: bool,
}

impl Reading {
    pub fn accept(&mut self, frame: &[u8]) -> Result<(), Error> {
        if self.ended {
            return Err(Error::Shape("the archive goes on after its end"));
        }
        let value = cbor::decode(frame)?;
        match (value.as_array()?, &self.header) {
            ([Value::Text(kind), version, rest @ ..], None) if kind == "kybisis-export" => {
                let (Value::Int(1), [app, vault, generation, created]) = (version, rest) else {
                    return Err(Error::Shape("the archive has another version"));
                };
                self.header = Some(Header {
                    app: app.as_text()?.to_owned(),
                    vault: VaultId(vault.as_fixed()?),
                    generation: generation.as_uint()?,
                    created_ms: created.as_uint()?,
                });
            }
            ([Value::Text(kind), changes], Some(_)) if kind == "page" => {
                for change in changes.as_array()? {
                    let change = Change::from_value(change)?;
                    self.view.merge(&change.key, &change.state);
                }
                self.pages += 1;
            }
            ([Value::Text(kind), pages], Some(_)) if kind == "end" => {
                if pages.as_uint()? != self.pages {
                    return Err(Error::Shape("the archive lacks pages"));
                }
                self.ended = true;
            }
            _ => return Err(Error::Shape("this is not an export")),
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Archive, Error> {
        match self.header {
            Some(header) if self.ended => Ok(Archive {
                header,
                records: self.view.records,
            }),
            _ => Err(Error::Shape("the archive is incomplete")),
        }
    }
}

/// A passphrase of 140 random bits, in groups that can be written down. `random` comes from the
/// host's cryptographic random generator.
pub fn passphrase(random: [u8; PASSPHRASE]) -> String {
    grouped(random.iter().map(|b| ALPHABET[usize::from(b & 31)].into()))
}

fn grouped(chars: impl Iterator<Item = char>) -> String {
    let mut text = String::new();
    for (n, c) in chars.enumerate() {
        if n > 0 && n % 4 == 0 {
            text.push('-');
        }
        text.push(c);
    }
    text
}

/// The passphrase someone meant when typing. What does not look like one of ours stays as it is.
pub fn typed_passphrase(text: &str) -> String {
    let plain = text.chars().filter(|c| !matches!(c, ' ' | '-'));
    let tidy: Vec<char> = plain
        .map(|c| match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        })
        .collect();
    let ours = |c: &char| c.is_ascii() && ALPHABET.contains(&(*c as u8));
    if tidy.len() == PASSPHRASE && tidy.iter().all(ours) {
        grouped(tidy.into_iter())
    } else {
        text.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hlc::TimeSource;
    use crate::ids::{OpId, ReplicaId};
    use crate::replica::Replica;

    fn sample() -> (Header, View) {
        let header = Header {
            app: "org.example.notes".to_owned(),
            vault: VaultId([1; 16]),
            generation: 2,
            created_ms: 1_800_000_000_000,
        };
        let mut replica = Replica::new(ReplicaId([1; 16]));
        let time = TimeSource {
            wall_ms: 1_700_000_000_000,
            offset_ms: Some(0),
        };
        for n in 0..300u16 {
            let key = RecordKey::new("notes", n.to_string());
            let fields = BTreeMap::from([("text".to_owned(), Value::text("x".repeat(3000)))]);
            replica.put(key, fields, OpId([1; 16]), time).unwrap();
        }
        let gone = RecordKey::new("notes", "7");
        replica.delete(gone, OpId([2; 16])).unwrap();
        let view = View {
            records: replica.view(),
            held: Vec::new(),
        };
        (header, view)
    }

    fn read(frames: &[Vec<u8>]) -> Result<Archive, Error> {
        let mut reading = Reading::default();
        for frame in frames {
            reading.accept(frame)?;
        }
        reading.finish()
    }

    #[test]
    fn everything_comes_back_or_nothing() {
        let (header, view) = sample();
        let written = frames(&header, &view).unwrap();
        assert!(written.len() > 5 && written.iter().all(|f| f.len() <= MAX_FRAME));
        let archive = read(&written).unwrap();
        assert_eq!(archive.header, header);
        assert_eq!(archive.records, view.records);
        let live = |id| archive.records[&RecordKey::new("notes", id)].values();
        assert!(live("7").is_none());
        assert_eq!(live("8").unwrap().len(), 1);
        for n in 0..written.len() {
            let mut less = written.clone();
            less.remove(n);
            assert!(read(&less).is_err(), "without frame {n}");
        }
        let mut more = written.clone();
        more.push(written[1].clone());
        assert!(read(&more).is_err());
        assert!(read(&frames(&header, &View::default()).unwrap()).is_ok());
    }

    #[test]
    fn a_passphrase_survives_being_typed() {
        let random = std::array::from_fn(|n| n as u8 * 9);
        let text = passphrase(random);
        assert_eq!(text.len(), 34);
        for typed in [
            text.clone(),
            text.to_lowercase(),
            text.replace('-', ""),
            text.replace('-', "  ").replace('0', "o").replace('1', "l"),
        ] {
            assert_eq!(typed_passphrase(&typed), text);
        }
        for own in [
            "my own Passphrase",
            "",
            "0123-4567",
            "é".repeat(28).as_str(),
        ] {
            assert_eq!(typed_passphrase(own), own);
        }
    }
}
