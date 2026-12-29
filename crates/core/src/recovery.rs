//! Getting back into a vault without any of its devices (plan, section 9; `spec/PROTOCOL.md`
//! section 15).
//!
//! The user keeps a [`RecoveryCode`] on paper. The devices know only its [`Sheet`], which can seal
//! access to the vault for the code and cannot open it. The service keeps what was sealed.

use std::fmt;

use hkdf::Hkdf;
use hpke::aead::ChaCha20Poly1305;
use hpke::kdf::HkdfSha256;
use hpke::kem::X25519HkdfSha256;
use hpke::{Deserializable, OpModeR, OpModeS, PskBundle, Serializable};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::cbor::{self, Error, Value};
use crate::control::Escrow;
use crate::delivery::{DeliveryKey, ENC, Encapped, Public, Rejected, Supplied};
use crate::ids::VaultId;

/// Without the letters that look like digits, and without U.
pub(crate) const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CELL_BITS: u32 = 20;
const CHECK_BITS: u32 = 12;
const PSK_ID: &[u8] = b"ky1/recovery";

/// The text is not a recovery code, or has a typing error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mistyped;

impl fmt::Display for Mistyped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("this is not a recovery code; compare it with the sheet once more")
    }
}

impl std::error::Error for Mistyped {}

/// The secret on the recovery sheet. Only the administrator's device that made it, or was connected with it, keeps it.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct RecoveryCode {
    secret: [u8; 16],
    /// Where the service keeps the vault.
    cell: u32,
}

impl fmt::Debug for RecoveryCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RecoveryCode(..)")
    }
}

impl RecoveryCode {
    /// `secret` comes from the host's cryptographic random generator. Returns `None` for a cell
    /// that no vault can be in.
    pub fn new(secret: [u8; 16], cell: u32) -> Option<RecoveryCode> {
        (cell < 1 << CELL_BITS).then_some(RecoveryCode { secret, cell })
    }

    pub fn cell(&self) -> u32 {
        self.cell
    }

    fn check(&self) -> u32 {
        let digest = Sha256::new()
            .chain_update(b"ky1/recovery-code\0")
            .chain_update(self.secret)
            .chain_update(self.cell.to_be_bytes())
            .finalize();
        u32::from(u16::from_be_bytes([digest[0], digest[1]])) >> (16 - CHECK_BITS)
    }

    /// 32 characters: 128 bits of the secret, 20 of the cell and 12 to notice typing errors.
    pub fn expose(&self) -> Zeroizing<String> {
        let tail = self.cell << CHECK_BITS | self.check();
        let mut bytes = Zeroizing::new([0; 20]);
        bytes[..16].copy_from_slice(&self.secret);
        bytes[16..].copy_from_slice(&tail.to_be_bytes());
        let mut text = Zeroizing::new(String::with_capacity(32));
        for five in bytes.chunks(5) {
            let bits = five.iter().fold(0, |bits, b| bits << 8 | u64::from(*b));
            for n in (0..8).rev() {
                text.push(ALPHABET[(bits >> (5 * n)) as usize & 31].into());
            }
        }
        text
    }

    /// The same in eight groups of four, for the sheet.
    pub fn grouped(&self) -> Zeroizing<String> {
        let text = self.expose();
        let mut grouped = Zeroizing::new(String::with_capacity(39));
        for (n, c) in text.chars().enumerate() {
            if n > 0 && n % 4 == 0 {
                grouped.push('-');
            }
            grouped.push(c);
        }
        grouped
    }

    /// Accepts what people make of it: small letters, spaces, hyphens, O for 0, I and L for 1.
    pub fn parse(text: &str) -> Result<RecoveryCode, Mistyped> {
        let mut bytes = Zeroizing::new([0u8; 20]);
        let mut count = 0;
        for c in text.chars() {
            let c = match c.to_ascii_uppercase() {
                ' ' | '-' => continue,
                'O' => '0',
                'I' | 'L' => '1',
                c => c,
            };
            let value = ALPHABET.iter().position(|a| char::from(*a) == c);
            let value = value.ok_or(Mistyped)?;
            for n in (0..5).rev() {
                let byte = bytes.get_mut(count / 8).ok_or(Mistyped)?;
                *byte = *byte << 1 | (value >> n) as u8 & 1;
                count += 1;
            }
        }
        if count != 160 {
            return Err(Mistyped);
        }
        let (secret, tail) = bytes.split_at(16);
        let tail = u32::from_be_bytes(tail.try_into().expect("four are left"));
        let code = RecoveryCode {
            secret: secret.try_into().expect("16 were split off"),
            cell: tail >> CHECK_BITS,
        };
        if tail & ((1 << CHECK_BITS) - 1) == code.check() {
            Ok(code)
        } else {
            Err(Mistyped)
        }
    }

    fn derive<const N: usize>(&self, info: &str) -> [u8; N] {
        let mut out = [0; N];
        Hkdf::<Sha256>::new(None, &self.secret)
            .expand(info.as_bytes(), &mut out)
            .expect("a short output");
        out
    }

    fn key(&self) -> DeliveryKey {
        DeliveryKey::new(self.derive("ky1/recovery-key"))
    }

    /// What the vault's devices may know.
    pub fn sheet(&self) -> Sheet {
        Sheet {
            lookup: self.derive("ky1/recovery-lookup"),
            recipient: self.key().public(),
            psk: self.derive("ky1/recovery-psk"),
        }
    }

    /// Opens what the service keeps under [`Sheet::lookup`].
    pub fn open(&self, note: &[u8]) -> Result<Entry, Rejected> {
        let sheet = self.sheet();
        let (enc, ciphertext) = note.split_at_checked(ENC).ok_or(Rejected)?;
        let enc = Encapped::from_bytes(enc).map_err(|_| Rejected)?;
        let plaintext = hpke::single_shot_open::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>(
            &OpModeR::Psk(sheet.bundle()?),
            &self.key().private(),
            &enc,
            &sheet.info().map_err(|_| Rejected)?,
            ciphertext,
            &[],
        )
        .map(Zeroizing::new)
        .map_err(|_| Rejected)?;
        Entry::decode(&plaintext).map_err(|_| Rejected)
    }
}

/// The public side of a recovery code, kept in the signed device list.
///
/// `psk` is not public. The service does not know it, so it cannot make up a note that leads
/// somewhere else.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct Sheet {
    pub lookup: [u8; 16],
    pub recipient: [u8; 32],
    pub psk: [u8; 32],
}

impl fmt::Debug for Sheet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Sheet(..)")
    }
}

impl Sheet {
    fn info(&self) -> Result<Vec<u8>, Error> {
        cbor::encode(&Value::Array(vec![
            Value::text("ky1"),
            Value::text("recovery"),
            Value::bytes(self.lookup),
        ]))
    }

    fn bundle(&self) -> Result<PskBundle<'_>, Rejected> {
        PskBundle::new(&self.psk, PSK_ID).map_err(|_| Rejected)
    }

    /// `random` must be fresh from the host's cryptographic random generator.
    pub fn seal(&self, entry: &Entry, random: [u8; 32]) -> Result<Escrow, Rejected> {
        let recipient = Public::from_bytes(&self.recipient).map_err(|_| Rejected)?;
        let plaintext = Zeroizing::new(entry.encode().map_err(|_| Rejected)?);
        let (enc, ciphertext) =
            hpke::single_shot_seal_with_rng::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>(
                &OpModeS::Psk(self.bundle()?),
                &recipient,
                &self.info().map_err(|_| Rejected)?,
                &plaintext,
                &[],
                &mut Supplied::new(random),
            )
            .map_err(|_| Rejected)?;
        Ok(Escrow {
            lookup: self.lookup,
            note: [enc.to_bytes().as_slice(), &ciphertext].concat(),
        })
    }

    pub(crate) fn to_value(&self) -> Value {
        Value::Array(vec![
            Value::bytes(self.lookup),
            Value::bytes(self.recipient),
            Value::bytes(self.psk),
        ])
    }

    pub(crate) fn from_value(value: &Value) -> Result<Sheet, Error> {
        let [lookup, recipient, psk] = value.as_array()? else {
            return Err(Error::Shape("a recovery sheet has three parts"));
        };
        Ok(Sheet {
            lookup: lookup.as_fixed()?,
            recipient: recipient.as_fixed()?,
            psk: psk.as_fixed()?,
        })
    }
}

/// The way into one generation of a vault, as an administrator.
#[derive(Clone, PartialEq, Eq)]
pub struct Entry {
    pub app: String,
    pub vault: VaultId,
    pub generation: u64,
    /// The administrator secret.
    pub secret: [u8; 32],
}

impl fmt::Debug for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Entry({:?}, {})", self.vault, self.generation)
    }
}

impl Entry {
    fn encode(&self) -> Result<Vec<u8>, Error> {
        cbor::encode(&Value::Array(vec![
            Value::Int(1),
            Value::text(&self.app),
            Value::bytes(self.vault.0),
            Value::uint(self.generation)?,
            Value::bytes(self.secret),
        ]))
    }

    fn decode(bytes: &[u8]) -> Result<Entry, Error> {
        let value = cbor::decode(bytes)?;
        let [Value::Int(1), app, vault, generation, secret] = value.as_array()? else {
            return Err(Error::Shape("a recovery note of version 1 has five parts"));
        };
        Ok(Entry {
            app: app.as_text()?.to_owned(),
            vault: VaultId(vault.as_fixed()?),
            generation: generation.as_uint()?,
            secret: secret.as_fixed()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code() -> RecoveryCode {
        RecoveryCode::new(std::array::from_fn(|n| n as u8 * 17), 0xabcde).unwrap()
    }

    fn entry() -> Entry {
        Entry {
            app: "org.example.notes".to_owned(),
            vault: VaultId([1; 16]),
            generation: 3,
            secret: [2; 32],
        }
    }

    #[test]
    fn it_can_be_typed_the_way_people_type() {
        let text = code().expose();
        assert_eq!(text.len(), 32);
        assert_eq!(code().grouped().len(), 39);
        for typed in [
            text.to_string(),
            code().grouped().to_string(),
            code().grouped().replace('-', " ").to_lowercase(),
            text.replace('0', "O").replace('1', "l"),
            text.replace('0', "o").replace('1', "I"),
        ] {
            assert_eq!(RecoveryCode::parse(&typed), Ok(code()), "{typed}");
        }
        for wrong in [
            "",
            "-",
            &text[1..],
            &format!("{}0", *text),
            &format!("U{}", &text[1..]),
        ] {
            assert_eq!(RecoveryCode::parse(wrong), Err(Mistyped), "{wrong}");
        }
        assert!(RecoveryCode::new([0; 16], 1 << 20).is_none());
        let last = RecoveryCode::new([255; 16], (1 << 20) - 1).unwrap();
        assert_eq!(RecoveryCode::parse(&last.expose()), Ok(last));
    }

    #[test]
    fn typing_errors_are_noticed() {
        let text = code().expose();
        let (mut tried, mut missed) = (0, 0);
        for at in 0..32 {
            for c in ALPHABET {
                let mut typed = text.as_bytes().to_vec();
                if typed[at] == *c {
                    continue;
                }
                typed[at] = *c;
                tried += 1;
                missed += u32::from(RecoveryCode::parse(str::from_utf8(&typed).unwrap()).is_ok());
            }
            if at > 0 && text.as_bytes()[at] != text.as_bytes()[at - 1] {
                let mut typed = text.as_bytes().to_vec();
                typed.swap(at, at - 1);
                tried += 1;
                missed += u32::from(RecoveryCode::parse(str::from_utf8(&typed).unwrap()).is_ok());
            }
        }
        // One in 4096 gets through by chance.
        assert!(tried > 1000 && missed <= 3, "{missed} of {tried}");
    }

    #[test]
    fn only_the_code_opens_what_a_device_sealed() {
        let sealed = code().sheet().seal(&entry(), [7; 32]).unwrap();
        assert_eq!(sealed.lookup, code().sheet().lookup);
        assert_eq!(code().open(&sealed.note), Ok(entry()));
        let other = RecoveryCode::new([9; 16], 0xabcde).unwrap();
        assert_eq!(other.open(&sealed.note), Err(Rejected));
        for n in 0..sealed.note.len() {
            let mut altered = sealed.note.clone();
            altered[n] ^= 1;
            assert_eq!(code().open(&altered), Err(Rejected));
            assert_eq!(code().open(&sealed.note[..n]), Err(Rejected));
        }
    }

    #[test]
    fn the_service_cannot_make_one_up() {
        // Even if it learned the public key: it does not know the shared key.
        let mut guess = code().sheet();
        guess.psk = [0; 32];
        let forged = guess.seal(&entry(), [7; 32]).unwrap();
        assert_eq!(code().open(&forged.note), Err(Rejected));
        let sheet = code().sheet();
        let info = sheet.info().unwrap();
        let plaintext = entry().encode().unwrap();
        let base = crate::delivery::seal_to(&sheet.recipient, &info, &plaintext, [7; 32]).unwrap();
        assert_eq!(code().open(&base), Err(Rejected));
    }
}
