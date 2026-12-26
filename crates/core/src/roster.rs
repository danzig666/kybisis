//! The list of a vault's devices (plan, section 9).
//!
//! It is encrypted like content, so the service cannot read it, and signed by the administrator,
//! so a member cannot change it: `signature_64 || envelope`.

use std::fmt;

use crate::cbor::{self, Error, Value};
use crate::control::{MAX_ROSTER, Purpose, sign, verify};
use crate::envelope::{Context, Kind, open, seal};
use crate::ids::VaultId;
use crate::keys::DataKey;
use crate::recovery::Sheet;
use crate::sign::SigningKey;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// Public delivery key. It identifies the device.
    pub key: [u8; 32],
    pub name: String,
    pub is_admin: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Roster {
    pub revision: u64,
    pub devices: Vec<Device>,
    /// The recovery sheet in force, if the user has one.
    pub sheet: Option<Sheet>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RosterError {
    /// Not signed by the administrator, or not made for this vault and revision.
    Rejected,
    /// The administrator signed something this version does not understand.
    Malformed,
    TooLarge,
}

impl fmt::Display for RosterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            RosterError::Rejected => "the device list is not signed by an administrator",
            RosterError::Malformed => "the device list is malformed",
            RosterError::TooLarge => "the device list is too large",
        })
    }
}

impl std::error::Error for RosterError {}

impl From<Error> for RosterError {
    fn from(_: Error) -> RosterError {
        RosterError::Malformed
    }
}

impl Roster {
    pub fn get(&self, key: &[u8; 32]) -> Option<&Device> {
        self.devices.iter().find(|d| d.key == *key)
    }

    fn context(vault: VaultId, generation: u64, revision: u64) -> Context {
        Context {
            vault,
            generation,
            kind: Kind::Roster { revision },
        }
    }

    pub fn seal(
        &self,
        vault: VaultId,
        generation: u64,
        data_key: &DataKey,
        admin: &SigningKey,
        nonce: [u8; 24],
    ) -> Result<Vec<u8>, RosterError> {
        let devices = self
            .devices
            .iter()
            .map(|d| {
                Value::Array(vec![
                    Value::bytes(d.key),
                    Value::text(&d.name),
                    Value::Bool(d.is_admin),
                ])
            })
            .collect();
        let payload = cbor::encode(&Value::Array(vec![
            Value::Int(1),
            Value::Array(devices),
            self.sheet.as_ref().map_or(Value::Null, Sheet::to_value),
        ]))?;
        let context = Roster::context(vault, generation, self.revision);
        let envelope = seal(data_key, &context, nonce, &payload, MAX_ROSTER - 64)
            .map_err(|_| RosterError::TooLarge)?;
        // The context is self-delimiting, so the two cannot run into each other.
        let signed = [context.aad().as_slice(), &envelope].concat();
        let signature = sign(admin, Purpose::Roster, &signed);
        Ok([&signature[..], &envelope].concat())
    }

    /// Checks and reads a list. `admin_pub` is the key this device keeps for the vault.
    pub fn open(
        vault: VaultId,
        generation: u64,
        revision: u64,
        data_key: &DataKey,
        admin_pub: &[u8; 32],
        bytes: &[u8],
    ) -> Result<Roster, RosterError> {
        let (signature, envelope) = bytes.split_first_chunk().ok_or(RosterError::Rejected)?;
        let context = Roster::context(vault, generation, revision);
        let signed = [context.aad().as_slice(), envelope].concat();
        if !verify(admin_pub, Purpose::Roster, &signed, signature) {
            return Err(RosterError::Rejected);
        }
        let (_, payload) = open(data_key, &context, envelope).map_err(|_| RosterError::Rejected)?;
        let value = cbor::decode(&payload)?;
        let [Value::Int(1), list, sheet] = value.as_array()? else {
            return Err(RosterError::Malformed);
        };
        let mut roster = Roster {
            revision,
            devices: Vec::new(),
            sheet: match sheet {
                Value::Null => None,
                sheet => Some(Sheet::from_value(sheet)?),
            },
        };
        for device in list.as_array()? {
            let [key, name, Value::Bool(is_admin)] = device.as_array()? else {
                return Err(RosterError::Malformed);
            };
            let key = key.as_fixed()?;
            if roster.get(&key).is_some() {
                return Err(RosterError::Malformed);
            }
            roster.devices.push(Device {
                key,
                name: name.as_text()?.to_owned(),
                is_admin: *is_admin,
            });
        }
        Ok(roster)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::AdminSecret;
    use crate::recovery::RecoveryCode;

    #[test]
    fn members_read_it_and_administrators_write_it() {
        let admin = AdminSecret::new([1; 32]);
        let member = admin.member_secret();
        let (vault, data_key) = (VaultId([2; 16]), member.data_key());
        let admin_pub = admin.signing_key().verifying_key().to_bytes();
        let roster = Roster {
            revision: 3,
            devices: vec![
                Device {
                    key: [4; 32],
                    name: "Living room".to_owned(),
                    is_admin: false,
                },
                Device {
                    key: [5; 32],
                    name: "Phone".to_owned(),
                    is_admin: true,
                },
            ],
            sheet: Some(RecoveryCode::new([7; 16], 0).unwrap().sheet()),
        };
        let write = |key: &SigningKey| roster.seal(vault, 1, &data_key, key, [6; 24]).unwrap();
        let read = |vault, generation, revision, bytes: &[u8]| {
            Roster::open(vault, generation, revision, &data_key, &admin_pub, bytes)
        };
        let sealed = write(&admin.signing_key());
        assert_eq!(read(vault, 1, 3, &sealed), Ok(roster.clone()));
        let forged = write(&member.signing_key());
        assert_eq!(read(vault, 1, 3, &forged), Err(RosterError::Rejected));
        // An old list cannot pass for a new one, nor one vault's for another's.
        let rejected = Err(RosterError::Rejected);
        assert_eq!(read(vault, 1, 4, &sealed), rejected);
        assert_eq!(read(vault, 2, 3, &sealed), rejected);
        assert_eq!(read(VaultId([9; 16]), 1, 3, &sealed), rejected);
        assert_eq!(read(vault, 1, 3, &sealed[..70]), rejected);
        assert_eq!(read(vault, 1, 3, b""), rejected);
    }
}
