//! Statements signed by a vault's administrator (plan, section 9; `spec/PROTOCOL.md` section 9).
//!
//! Members share the data key, so encryption alone cannot show who decided something. Everything
//! that changes who belongs to a vault therefore carries a signature by the administrator key,
//! which every device keeps from the moment it joins.
//!
//! The service checks these signatures too. It cannot read the sealed grants inside.

use std::collections::BTreeMap;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

use crate::cbor::{self, Error, Value};
use crate::ids::{OpId, SnapshotId, VaultId};
use crate::moving::Destination;
use crate::sync::Cursor;
use crate::wire::{Create, Reader, map};

/// Largest transition a service accepts, enough for several hundred devices.
pub const MAX_NOTE: usize = 128 * 1024;
/// Largest device list a service accepts.
pub const MAX_ROSTER: usize = 64 * 1024;
/// Largest recovery note a service accepts.
pub const MAX_ESCROW: usize = 1024;

/// What a signature is for. Part of the signed bytes, so none can stand in for another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    Transition,
    Successor,
    Roster,
}

impl Purpose {
    fn label(self) -> &'static [u8] {
        match self {
            Purpose::Transition => b"ky1/transition\0",
            Purpose::Successor => b"ky1/successor\0",
            Purpose::Roster => b"ky1/roster\0",
        }
    }
}

pub fn sign(key: &SigningKey, purpose: Purpose, body: &[u8]) -> [u8; 64] {
    key.sign(&[purpose.label(), body].concat()).to_bytes()
}

pub fn verify(key: &[u8; 32], purpose: Purpose, body: &[u8], signature: &[u8; 64]) -> bool {
    let message = [purpose.label(), body].concat();
    VerifyingKey::from_bytes(key).is_ok_and(|key| {
        key.verify_strict(&message, &Signature::from_bytes(signature))
            .is_ok()
    })
}

/// "The vault `source` is over, and `successor` takes its place." Signed by the administrator of
/// `source`.
///
/// If `origin` is there, the successor is at another service, which counts generations from zero.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transition {
    pub source: VaultId,
    pub successor: VaultId,
    /// The successor's. One more than the source's.
    pub generation: u64,
    pub op_id: OpId,
    /// The successor's keys.
    pub admin_pub: [u8; 32],
    pub member_pub: [u8; 32],
    /// Access to the successor for every remaining device, by delivery key. A device that finds
    /// nothing here was removed.
    pub grants: BTreeMap<[u8; 32], Vec<u8>>,
    /// Address of the other service, such as `https://sync.example.org`.
    pub origin: Option<String>,
}

impl Transition {
    /// Whether it leads on from this vault.
    pub fn follows(&self, vault: VaultId, generation: u64) -> bool {
        let expected = match self.origin {
            Some(_) => 0,
            None => generation + 1,
        };
        self.source == vault && self.generation == expected
    }

    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let grants = self
            .grants
            .iter()
            .map(|(key, sealed)| {
                Value::Array(vec![Value::bytes(*key), Value::bytes(sealed.clone())])
            })
            .collect();
        let kind = match self.origin {
            Some(_) => "move",
            None => "replace",
        };
        let mut parts = vec![
            Value::Int(1),
            Value::text(kind),
            Value::bytes(self.source.0),
            Value::bytes(self.successor.0),
            Value::uint(self.generation)?,
            Value::bytes(self.op_id.0),
            Value::bytes(self.admin_pub),
            Value::bytes(self.member_pub),
            Value::Array(grants),
        ];
        parts.extend(self.origin.as_ref().map(Value::text));
        cbor::encode(&Value::Array(parts))
    }

    pub fn decode(bytes: &[u8]) -> Result<Transition, Error> {
        let value = cbor::decode(bytes)?;
        let [
            Value::Int(1),
            Value::Text(kind),
            source,
            successor,
            generation,
            op_id,
            admin_pub,
            member_pub,
            list,
            rest @ ..,
        ] = value.as_array()?
        else {
            return Err(Error::Shape("a transition of version 1 has nine parts"));
        };
        let origin = match (kind.as_str(), rest) {
            ("replace", []) => None,
            ("move", [Value::Text(origin)]) => Some(origin.clone()),
            _ => return Err(Error::Shape("unknown kind of transition")),
        };
        let mut grants = BTreeMap::new();
        for grant in list.as_array()? {
            let [key, Value::Bytes(sealed)] = grant.as_array()? else {
                return Err(Error::Shape("a grant has two parts"));
            };
            let key = key.as_fixed()?;
            // One spelling: sorted, and nobody twice.
            if grants
                .last_key_value()
                .is_some_and(|(last, _)| *last >= key)
            {
                return Err(Error::Shape("grants are out of order"));
            }
            grants.insert(key, sealed.clone());
        }
        Ok(Transition {
            source: VaultId(source.as_fixed()?),
            successor: VaultId(successor.as_fixed()?),
            generation: generation.as_uint()?,
            op_id: OpId(op_id.as_fixed()?),
            admin_pub: admin_pub.as_fixed()?,
            member_pub: member_pub.as_fixed()?,
            grants,
            origin,
        })
    }
}

/// A transition as it is stored and passed on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub body: Vec<u8>,
    pub signature: [u8; 64],
}

impl Note {
    pub fn new(key: &SigningKey, transition: &Transition) -> Result<Note, Error> {
        let body = transition.encode()?;
        Ok(Note {
            signature: sign(key, Purpose::Transition, &body),
            body,
        })
    }

    /// The content, if `admin_pub` signed it. Use the key of the vault being left, from a source
    /// other than the note.
    pub fn verified(&self, admin_pub: &[u8; 32]) -> Option<Transition> {
        verify(admin_pub, Purpose::Transition, &self.body, &self.signature)
            .then(|| Transition::decode(&self.body).ok())?
    }

    pub fn to_value(&self) -> Value {
        Value::Array(vec![
            Value::bytes(self.body.clone()),
            Value::bytes(self.signature),
        ])
    }

    pub fn from_value(value: &Value) -> Result<Note, Error> {
        let [Value::Bytes(body), signature] = value.as_array()? else {
            return Err(Error::Shape("a note has two parts"));
        };
        Ok(Note {
            body: body.clone(),
            signature: signature.as_fixed()?,
        })
    }
}

/// The body of `POST /v1/transitions`, and the form in which notes are kept in files.
pub fn encode_notes(notes: &[Note]) -> Result<Vec<u8>, Error> {
    cbor::encode(&Value::Array(notes.iter().map(Note::to_value).collect()))
}

pub fn decode_notes(bytes: &[u8]) -> Result<Vec<Note>, Error> {
    cbor::decode(bytes)?
        .as_array()?
        .iter()
        .map(Note::from_value)
        .collect()
}

/// `POST /v1/vaults/{V}/successors`: prepares the vault that may replace `V`.
///
/// The request is signed by the administrator of `V`. The proof is signed with the successor's
/// administrator key, so nobody can claim a key that is not theirs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Successor {
    pub vault: VaultId,
    pub create: Create,
    pub proof: [u8; 64],
}

impl Successor {
    fn statement(source: VaultId, vault: VaultId, create: &[u8]) -> Vec<u8> {
        [&source.0[..], &vault.0, &Sha256::digest(create)].concat()
    }

    pub fn new(
        source: VaultId,
        vault: VaultId,
        create: Create,
        key: &SigningKey,
    ) -> Result<Successor, Error> {
        let statement = Successor::statement(source, vault, &create.encode()?);
        Ok(Successor {
            vault,
            create,
            proof: sign(key, Purpose::Successor, &statement),
        })
    }

    pub fn is_proven(&self, source: VaultId) -> bool {
        self.create.encode().is_ok_and(|create| {
            let statement = Successor::statement(source, self.vault, &create);
            verify(
                &self.create.admin_pub,
                Purpose::Successor,
                &statement,
                &self.proof,
            )
        })
    }

    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        map(vec![
            ("vault", Value::bytes(self.vault.0)),
            ("create", Value::bytes(self.create.encode()?)),
            ("proof", Value::bytes(self.proof)),
        ])
    }

    pub fn decode(bytes: &[u8]) -> Result<Successor, Error> {
        let mut r = Reader::new(bytes)?;
        let successor = Successor {
            vault: VaultId(r.fixed("vault")?),
            create: Create::decode(&r.bytes("create")?)?,
            proof: r.fixed("proof")?,
        };
        r.end()?;
        Ok(successor)
    }
}

/// Access that only the user's recovery sheet opens, kept by the service. See `recovery`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Escrow {
    /// Names it to someone who has the sheet and nothing else.
    pub lookup: [u8; 16],
    pub note: Vec<u8>,
}

impl Escrow {
    fn to_value(&self) -> Value {
        Value::Array(vec![
            Value::bytes(self.lookup),
            Value::bytes(self.note.clone()),
        ])
    }

    fn from_value(value: &Value) -> Result<Escrow, Error> {
        let [lookup, Value::Bytes(note)] = value.as_array()? else {
            return Err(Error::Shape("a recovery note has two parts"));
        };
        Ok(Escrow {
            lookup: lookup.as_fixed()?,
            note: note.clone(),
        })
    }
}

/// `POST /v1/vaults/{V}/replace`: closes `V` and opens its prepared successor, in one step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replace {
    /// The exact position the successor's content was built from. Absent if the service has lost
    /// `V` and knows it only from a transition.
    pub head: Option<Cursor>,
    /// Revision of the device list the decision was based on.
    pub roster_rev: u64,
    /// The successor's device list, at the next revision.
    pub roster: Vec<u8>,
    /// The successor's snapshot with that content.
    pub snapshot: SnapshotId,
    pub note: Note,
    /// Access to the successor for the recovery sheet. Absent if there is none.
    pub recovery: Option<Escrow>,
}

impl Replace {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut entries = vec![
            ("roster_rev", Value::uint(self.roster_rev)?),
            ("roster", Value::bytes(self.roster.clone())),
            ("snapshot", Value::bytes(self.snapshot.0)),
            ("note", self.note.to_value()),
        ];
        entries.extend(self.head.map(|c| ("head", Value::bytes(c.0))));
        entries.extend(self.recovery.as_ref().map(|e| ("recovery", e.to_value())));
        map(entries)
    }

    pub fn decode(bytes: &[u8]) -> Result<Replace, Error> {
        let mut r = Reader::new(bytes)?;
        let replace = Replace {
            head: r
                .optional("head")
                .map(|v| v.as_fixed().map(Cursor))
                .transpose()?,
            roster_rev: r.uint("roster_rev")?,
            roster: r.bytes("roster")?,
            snapshot: SnapshotId(r.fixed("snapshot")?),
            note: Note::from_value(&r.take("note")?)?,
            recovery: r
                .optional("recovery")
                .map(|v| Escrow::from_value(&v))
                .transpose()?,
        };
        r.end()?;
        Ok(replace)
    }
}

/// The body of `PUT /v1/vaults/{V}/roster` and the answer to `GET`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredRoster {
    /// When writing, one more than the revision it replaces.
    pub revision: u64,
    /// Signature and envelope, see [`crate::roster`].
    pub roster: Vec<u8>,
    /// When writing, access for the recovery sheet the list names. Absent if it names none, and the
    /// service then deletes what it has. Never in an answer.
    pub recovery: Option<Escrow>,
}

impl StoredRoster {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut entries = vec![
            ("revision", Value::uint(self.revision)?),
            ("roster", Value::bytes(self.roster.clone())),
        ];
        entries.extend(self.recovery.as_ref().map(|e| ("recovery", e.to_value())));
        map(entries)
    }

    pub fn decode(bytes: &[u8]) -> Result<StoredRoster, Error> {
        let mut r = Reader::new(bytes)?;
        let stored = StoredRoster {
            revision: r.uint("revision")?,
            roster: r.bytes("roster")?,
            recovery: r
                .optional("recovery")
                .map(|v| Escrow::from_value(&v))
                .transpose()?,
        };
        r.end()?;
        Ok(stored)
    }
}

/// Everything that another administrator needs to finish a move: the body of
/// `POST /v1/vaults/{V}/move`, without `position` the answer to `GET`.
///
/// The attempt is named by the snapshot it is about, which is also the note's `op_id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Departure {
    /// The exact position the snapshot was built from, and the revision of the device list.
    pub position: Option<(Cursor, u64)>,
    /// Not shown to other devices before the new vault takes writes.
    pub note: Note,
    /// The device list for the new vault.
    pub roster: Vec<u8>,
}

impl Departure {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut entries = vec![
            ("note", self.note.to_value()),
            ("roster", Value::bytes(self.roster.clone())),
        ];
        if let Some((head, roster_rev)) = &self.position {
            entries.push(("head", Value::bytes(head.0)));
            entries.push(("roster_rev", Value::uint(*roster_rev)?));
        }
        map(entries)
    }

    pub fn decode(bytes: &[u8]) -> Result<Departure, Error> {
        let mut r = Reader::new(bytes)?;
        let position = match r.optional("head") {
            Some(head) => Some((Cursor(head.as_fixed()?), r.uint("roster_rev")?)),
            None => None,
        };
        let departure = Departure {
            position,
            note: Note::from_value(&r.take("note")?)?,
            roster: r.bytes("roster")?,
        };
        r.end()?;
        Ok(departure)
    }
}

/// `POST /v1/vaults/{V}/arrival/activate`: from now on the new vault takes writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Activate {
    pub snapshot: SnapshotId,
    /// The first device list.
    pub roster: Vec<u8>,
}

impl Activate {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        map(vec![
            ("snapshot", Value::bytes(self.snapshot.0)),
            ("roster", Value::bytes(self.roster.clone())),
        ])
    }

    pub fn decode(bytes: &[u8]) -> Result<Activate, Error> {
        let mut r = Reader::new(bytes)?;
        let activate = Activate {
            snapshot: SnapshotId(r.fixed("snapshot")?),
            roster: r.bytes("roster")?,
        };
        r.end()?;
        Ok(activate)
    }
}

/// The answer to `GET /v1/vaults/{V}/arrival`.
pub fn encode_arrival(state: Destination) -> Result<Vec<u8>, Error> {
    let (name, snapshot) = match state {
        Destination::Waiting(snapshot) => ("waiting", Some(snapshot)),
        Destination::Active(snapshot) => ("active", Some(snapshot)),
        Destination::Absent => ("withdrawn", None),
    };
    let mut entries = vec![("state", Value::text(name))];
    entries.extend(snapshot.map(|s| ("snapshot", Value::bytes(s.0))));
    map(entries)
}

pub fn decode_arrival(bytes: &[u8]) -> Result<Destination, Error> {
    let mut r = Reader::new(bytes)?;
    let snapshot = r.optional("snapshot").map(|s| s.as_fixed().map(SnapshotId));
    match (r.take("state")?, snapshot.transpose()?) {
        (Value::Text(s), Some(snapshot)) if s == "waiting" => Ok(Destination::Waiting(snapshot)),
        (Value::Text(s), Some(snapshot)) if s == "active" => Ok(Destination::Active(snapshot)),
        (Value::Text(s), None) if s == "withdrawn" => Ok(Destination::Absent),
        _ => Err(Error::Shape("unknown state of a new vault")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transition() -> Transition {
        Transition {
            source: VaultId([1; 16]),
            successor: VaultId([2; 16]),
            generation: 1,
            op_id: OpId([3; 16]),
            admin_pub: [4; 32],
            member_pub: [5; 32],
            grants: BTreeMap::from([([6; 32], vec![7; 80]), ([8; 32], vec![9; 80])]),
            origin: None,
        }
    }

    #[test]
    fn a_move_says_where_to() {
        let vault = VaultId([1; 16]);
        assert!(transition().follows(vault, 0));
        assert!(!transition().follows(vault, 1));
        assert!(!transition().follows(VaultId([2; 16]), 0));
        let away = Transition {
            origin: Some("https://sync.example.org".to_owned()),
            generation: 0,
            ..transition()
        };
        assert!(away.follows(vault, 7));
        assert_eq!(
            Transition::decode(&away.encode().unwrap()),
            Ok(away.clone())
        );
        // Neither kind passes for the other.
        let mut value = cbor::decode(&away.encode().unwrap()).unwrap();
        let Value::Array(parts) = &mut value else {
            panic!()
        };
        parts[1] = Value::text("replace");
        assert!(Transition::decode(&cbor::encode(&value).unwrap()).is_err());
        let Value::Array(parts) = &mut value else {
            panic!()
        };
        parts[1] = Value::text("move");
        parts.pop();
        assert!(Transition::decode(&cbor::encode(&value).unwrap()).is_err());
    }

    #[test]
    fn only_the_administrator_can_write_a_note() {
        let admin = SigningKey::from_bytes(&[1; 32]);
        let member = SigningKey::from_bytes(&[2; 32]);
        let admin_pub = admin.verifying_key().to_bytes();
        let note = Note::new(&admin, &transition()).unwrap();
        assert_eq!(note.verified(&admin_pub), Some(transition()));
        let forged = Note::new(&member, &transition()).unwrap();
        assert_eq!(forged.verified(&admin_pub), None);
        for n in 0..note.body.len() {
            let mut altered = note.clone();
            altered.body[n] ^= 1;
            assert_eq!(altered.verified(&admin_pub), None);
        }
        // A signature made for something else.
        let other = Note {
            signature: sign(&admin, Purpose::Roster, &note.body),
            ..note.clone()
        };
        assert_eq!(other.verified(&admin_pub), None);
        let bytes = encode_notes(&[note.clone(), forged.clone()]).unwrap();
        assert_eq!(decode_notes(&bytes), Ok(vec![note, forged]));
    }

    #[test]
    fn a_grant_list_has_one_spelling() {
        let list = |keys: &[u8]| {
            let mut value = cbor::decode(&transition().encode().unwrap()).unwrap();
            let Value::Array(items) = &mut value else {
                panic!()
            };
            let grant = |k: &u8| Value::Array(vec![Value::bytes([*k; 32]), Value::bytes([0; 4])]);
            items[8] = Value::Array(keys.iter().map(grant).collect());
            Transition::decode(&cbor::encode(&value).unwrap())
        };
        assert!(list(&[1, 2, 3]).is_ok());
        assert!(list(&[2, 1]).is_err());
        assert!(list(&[1, 1]).is_err());
    }

    #[test]
    fn a_successor_proves_its_key() {
        let key = SigningKey::from_bytes(&[3; 32]);
        let create = Create {
            admin_pub: key.verifying_key().to_bytes(),
            member_pub: [4; 32],
            cursor: Cursor([0; 16]),
            snapshot: SnapshotId([5; 16]),
            manifest: vec![6; 40],
            roster: Vec::new(),
            authorization: None,
        };
        let (source, vault) = (VaultId([1; 16]), VaultId([2; 16]));
        let successor = Successor::new(source, vault, create, &key).unwrap();
        assert!(successor.is_proven(source));
        assert!(!successor.is_proven(vault), "made for another source");
        let decoded = Successor::decode(&successor.encode().unwrap());
        assert_eq!(decoded, Ok(successor.clone()));
        let mut other = successor;
        other.create.member_pub = [9; 32];
        assert!(!other.is_proven(source));
        let replace = Replace {
            head: Some(Cursor([1; 16])),
            roster_rev: 4,
            roster: vec![1; 90],
            snapshot: SnapshotId([2; 16]),
            note: Note::new(&key, &transition()).unwrap(),
            recovery: Some(Escrow {
                lookup: [3; 16],
                note: vec![4; 90],
            }),
        };
        assert_eq!(Replace::decode(&replace.encode().unwrap()), Ok(replace));
    }
}
