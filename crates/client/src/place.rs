//! Who this device is, and which vault it is connected to.

use std::fmt;

use http::Method;
use kybisis_core::cbor::{self, Value};
use kybisis_core::control::{Note, StoredRoster};
use kybisis_core::delivery::{Access, DeliveryKey};
use kybisis_core::envelope::{Context, Kind, open, seal};
use kybisis_core::ids::{SnapshotId, VaultId};
use kybisis_core::keys::{AdminSecret, DataKey, MemberSecret};
use kybisis_core::pages::{PageKind, page_digest, pages_root};
use kybisis_core::recovery::Entry;
use kybisis_core::replica::Change;
use kybisis_core::roster::Roster;
use kybisis_core::sign::Role;
use kybisis_core::sync::Cursor;
use kybisis_core::wire::{Commit, Create, Manifest, Upload, encode_changes, to_text};

use crate::http::{Error, Http, Keys, random};

/// Every service accepts envelopes of this size.
const MAX_ENVELOPE: usize = 256 * 1024;

/// One generation of the vault, with what it takes to use it.
pub struct Place {
    pub vault: VaultId,
    /// Counts replacements of the vault, which come with removing devices.
    pub generation: u64,
    pub keys: Keys,
    /// Decides whose word counts about membership. Kept from the moment of joining.
    pub admin_pub: [u8; 32],
    data_key: DataKey,
}

impl fmt::Debug for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Place({:?}, {})", self.vault, self.generation)
    }
}

impl Place {
    /// Fails if an administrator secret does not belong to `admin_pub`.
    pub fn new(
        vault: VaultId,
        generation: u64,
        admin_pub: [u8; 32],
        access: &Access,
    ) -> Result<Place, Error> {
        let keys = if access.is_admin {
            let admin = AdminSecret::new(access.secret);
            if admin.signing_key().verifying_key().to_bytes() != admin_pub {
                return Err(Error::Damaged("the access to the vault"));
            }
            Keys {
                member: admin.member_secret(),
                admin: Some(admin),
            }
        } else {
            Keys {
                member: MemberSecret::new(access.secret),
                admin: None,
            }
        };
        Ok(Place {
            vault,
            generation,
            admin_pub,
            data_key: keys.member.data_key(),
            keys,
        })
    }

    /// A new vault, with this device as its administrator.
    pub fn found(vault: VaultId, generation: u64, secret: [u8; 32]) -> Place {
        let access = Access {
            secret,
            is_admin: true,
        };
        let key = AdminSecret::new(secret).signing_key();
        Place::new(vault, generation, key.verifying_key().to_bytes(), &access)
            .expect("the key was just derived")
    }

    /// The same place, for another owner.
    pub fn again(&self) -> Place {
        let access = self.access(true).or_else(|| self.access(false));
        let access = access.expect("every device is a member");
        Place::new(self.vault, self.generation, self.admin_pub, &access)
            .expect("it was the same before")
    }

    pub fn member_pub(&self) -> [u8; 32] {
        self.keys.member.signing_key().verifying_key().to_bytes()
    }

    /// Access for a device with the given role. Only an administrator can make another one.
    pub fn access(&self, is_admin: bool) -> Option<Access> {
        let secret = match (&self.keys.admin, is_admin) {
            (Some(admin), true) => *admin.expose(),
            (None, true) => return None,
            (_, false) => *self.keys.member.expose(),
        };
        Some(Access { secret, is_admin })
    }

    pub fn call(
        &self,
        http: &mut Http,
        role: Role,
        method: &Method,
        rest: &str,
        body: &[u8],
    ) -> Result<Vec<u8>, Error> {
        http.call(&self.keys, role, method, self.vault, rest, body)
    }

    fn context(&self, kind: Kind) -> Context {
        Context {
            vault: self.vault,
            generation: self.generation,
            kind,
        }
    }

    pub fn seal(&self, kind: Kind, payload: &[u8]) -> Result<Vec<u8>, Error> {
        let context = self.context(kind);
        Ok(seal(
            &self.data_key,
            &context,
            random(),
            payload,
            MAX_ENVELOPE,
        )?)
    }

    pub fn open(&self, kind: Kind, envelope: &[u8]) -> Result<Vec<u8>, Error> {
        Ok(open(&self.data_key, &self.context(kind), envelope)?.1)
    }

    pub fn seal_roster(&self, roster: &Roster) -> Result<Vec<u8>, Error> {
        let admin = self.keys.admin.as_ref().ok_or_else(not_admin)?;
        let key = admin.signing_key();
        Ok(roster.seal(self.vault, self.generation, &self.data_key, &key, random())?)
    }

    /// Everything the service stores about the list. That includes access for the recovery sheet the
    /// list names, so the two can never disagree.
    pub fn store_roster(&self, app: &str, roster: &Roster) -> Result<StoredRoster, Error> {
        Ok(StoredRoster {
            revision: roster.revision,
            roster: self.seal_roster(roster)?,
            recovery: match &roster.sheet {
                None => None,
                Some(sheet) => {
                    let entry = Entry {
                        app: app.to_owned(),
                        vault: self.vault,
                        generation: self.generation,
                        secret: self.access(true).ok_or_else(not_admin)?.secret,
                    };
                    Some(sheet.seal(&entry, random())?)
                }
            },
        })
    }

    pub fn open_roster(&self, stored: &StoredRoster) -> Result<Roster, Error> {
        Ok(Roster::open(
            self.vault,
            self.generation,
            stored.revision,
            &self.data_key,
            &self.admin_pub,
            &stored.roster,
        )?)
    }

    fn manifest(
        &self,
        app: &str,
        snapshot: SnapshotId,
        through: Cursor,
        digests: &[[u8; 32]],
    ) -> Result<Vec<u8>, Error> {
        let manifest = Manifest {
            app: app.to_owned(),
            through,
            data_pages: digests.len() as u32,
            index_pages: 0,
            pages_root: pages_root(digests, &[]),
        };
        self.seal(Kind::Manifest(snapshot), &manifest.encode()?)
    }

    /// The request that creates this vault, empty, at `cursor`.
    pub fn creation(&self, identity: &Identity, cursor: Cursor) -> Result<Create, Error> {
        let snapshot = SnapshotId(random());
        Ok(Create {
            admin_pub: self.admin_pub,
            member_pub: self.member_pub(),
            cursor,
            snapshot,
            manifest: self.manifest(&identity.app, snapshot, cursor, &[])?,
            roster: Vec::new(),
            authorization: None,
        })
    }

    /// Uploads a snapshot and makes it the active one in place of `previous`. Returns its size.
    pub fn publish(
        &self,
        http: &mut Http,
        app: &str,
        (previous, snapshot): (SnapshotId, SnapshotId),
        through: Cursor,
        pages: &[Vec<Change>],
    ) -> Result<u64, Error> {
        let mut sealed = Vec::new();
        for (n, page) in pages.iter().filter(|p| !p.is_empty()).enumerate() {
            let kind = Kind::Page(snapshot, PageKind::Data, n as u32);
            sealed.push(self.seal(kind, &encode_changes(page)?)?);
        }
        let digests: Vec<_> = sealed.iter().map(|p| page_digest(p)).collect();
        let manifest = self.manifest(app, snapshot, through, &digests)?;
        let bytes = (sealed.iter().map(Vec::len).sum::<usize>() + manifest.len()) as u64;
        let upload = Upload {
            snapshot,
            previous,
            through,
            bytes,
        };
        let mut call = |method: &Method, rest: &str, body: &[u8]| {
            self.call(http, Role::Member, method, rest, body)
        };
        call(&Method::POST, "/uploads", &upload.encode()?)?;
        let id = to_text(&snapshot.0);
        for (n, page) in sealed.iter().enumerate() {
            let rest = format!("/uploads/{id}/pages/data/{n}");
            call(&Method::PUT, &rest, page)?;
        }
        let commit = Commit {
            data_pages: digests.len() as u32,
            index_pages: 0,
            pages_root: pages_root(&digests, &[]),
            manifest,
        };
        call(
            &Method::POST,
            &format!("/uploads/{id}/commit"),
            &commit.encode()?,
        )?;
        Ok(bytes)
    }
}

pub fn not_admin() -> Error {
    Error::Refused(kybisis_core::wire::Code::NotAllowed.into())
}

/// What stays the same when the vault is replaced.
#[derive(Clone, Debug)]
pub struct Identity {
    pub origin: String,
    pub app: String,
    /// Opens what is meant for this device alone.
    pub delivery: DeliveryKey,
    /// For an administrator, the transitions that led here, the oldest first. After a restore, it
    /// hands them to a service that has forgotten them.
    pub chain: Vec<Note>,
}

impl Identity {
    /// For the device that creates a vault.
    pub fn found(
        origin: &str,
        app: &str,
        delivery: DeliveryKey,
        vault: VaultId,
    ) -> (Identity, Place) {
        let identity = Identity {
            origin: origin.to_owned(),
            app: app.to_owned(),
            delivery,
            chain: Vec::new(),
        };
        (identity, Place::found(vault, 0, random()))
    }

    pub fn encode(&self, place: &Place) -> Result<Vec<u8>, Error> {
        let access = match place.access(true) {
            Some(admin) => admin,
            None => place.access(false).expect("every device is a member"),
        };
        Ok(cbor::encode(&Value::Array(vec![
            Value::text(&self.origin),
            Value::text(&self.app),
            Value::bytes(*self.delivery.expose()),
            Value::bytes(place.vault.0),
            Value::uint(place.generation)?,
            Value::bytes(place.admin_pub),
            Value::bytes(access.secret),
            Value::Bool(access.is_admin),
            Value::Array(self.chain.iter().map(Note::to_value).collect()),
        ]))?)
    }

    pub fn decode(bytes: &[u8]) -> Result<(Identity, Place), Error> {
        let value = cbor::decode(bytes)?;
        let [
            origin,
            app,
            delivery,
            vault,
            generation,
            admin_pub,
            secret,
            Value::Bool(is_admin),
            chain,
        ] = value.as_array()?
        else {
            return Err(Error::Invalid("this is not access to a vault".to_owned()));
        };
        let access = Access {
            secret: secret.as_fixed()?,
            is_admin: *is_admin,
        };
        let place = Place::new(
            VaultId(vault.as_fixed()?),
            generation.as_uint()?,
            admin_pub.as_fixed()?,
            &access,
        )?;
        let identity = Identity {
            origin: origin.as_text()?.to_owned(),
            app: app.as_text()?.to_owned(),
            delivery: DeliveryKey::new(delivery.as_fixed()?),
            chain: chain
                .as_array()?
                .iter()
                .map(Note::from_value)
                .collect::<Result<_, _>>()?,
        };
        Ok((identity, place))
    }
}
