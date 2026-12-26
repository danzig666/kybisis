//! Messages that one device alone can open: HPKE (RFC 9180) in base mode with
//! DHKEM(X25519, HKDF-SHA256), HKDF-SHA256 and ChaCha20-Poly1305.
//!
//! Base mode does not say who sealed a message. What is delivered this way is always inside a
//! statement signed by the administrator, or inside a channel both sides have confirmed.

use std::convert::Infallible;
use std::fmt;

use hpke::aead::ChaCha20Poly1305;
use hpke::kdf::HkdfSha256;
use hpke::kem::X25519HkdfSha256;
use hpke::rand_core::{TryCryptoRng, TryRng};
use hpke::{Deserializable, Kem, OpModeR, OpModeS, Serializable};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::cbor::{self, Error, Value};
use crate::ids::VaultId;

pub(crate) type Private = <X25519HkdfSha256 as Kem>::PrivateKey;
pub(crate) type Public = <X25519HkdfSha256 as Kem>::PublicKey;
pub(crate) type Encapped = <X25519HkdfSha256 as Kem>::EncappedKey;

pub(crate) const ENC: usize = 32;

/// The sealed message does not open with this key in this context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rejected;

/// The key pair of one installation. The public half also identifies the device to its vault.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct DeliveryKey([u8; 32]);

impl DeliveryKey {
    /// Takes 32 bytes from the host's cryptographic random generator.
    pub fn new(random: [u8; 32]) -> DeliveryKey {
        DeliveryKey(random)
    }

    pub fn expose(&self) -> &[u8; 32] {
        &self.0
    }

    pub(crate) fn private(&self) -> Private {
        // Any 32 bytes are an X25519 private key.
        Private::from_bytes(&self.0).expect("the right length")
    }

    pub fn public(&self) -> [u8; 32] {
        X25519HkdfSha256::sk_to_pk(&self.private())
            .to_bytes()
            .into()
    }
}

impl fmt::Debug for DeliveryKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DeliveryKey(..)")
    }
}

/// Hands out the randomness the host supplied, once.
pub(crate) struct Supplied(Option<[u8; 32]>);

impl Supplied {
    pub(crate) fn new(random: [u8; 32]) -> Supplied {
        Supplied(Some(random))
    }
}

impl TryRng for Supplied {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        unreachable!("the key generation fills an array")
    }

    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        unreachable!("the key generation fills an array")
    }

    fn try_fill_bytes(&mut self, out: &mut [u8]) -> Result<(), Infallible> {
        out.copy_from_slice(&self.0.take().expect("one ephemeral key per message"));
        Ok(())
    }
}

impl TryCryptoRng for Supplied {}

/// `enc || ciphertext`. `random` must be fresh from the host's cryptographic random generator for
/// every message.
pub fn seal_to(
    recipient: &[u8; 32],
    info: &[u8],
    plaintext: &[u8],
    random: [u8; 32],
) -> Result<Vec<u8>, Rejected> {
    seal(recipient, info, plaintext, &[], random)
}

fn seal(
    recipient: &[u8; 32],
    info: &[u8],
    plaintext: &[u8],
    aad: &[u8],
    random: [u8; 32],
) -> Result<Vec<u8>, Rejected> {
    let recipient = Public::from_bytes(recipient).map_err(|_| Rejected)?;
    // Fails for the few public keys that would make the shared secret predictable.
    let (enc, ciphertext) =
        hpke::single_shot_seal_with_rng::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>(
            &OpModeS::Base,
            &recipient,
            info,
            plaintext,
            aad,
            &mut Supplied::new(random),
        )
        .map_err(|_| Rejected)?;
    Ok([enc.to_bytes().as_slice(), &ciphertext].concat())
}

pub fn open_from(
    key: &DeliveryKey,
    info: &[u8],
    sealed: &[u8],
) -> Result<Zeroizing<Vec<u8>>, Rejected> {
    open(key, info, sealed, &[])
}

fn open(
    key: &DeliveryKey,
    info: &[u8],
    sealed: &[u8],
    aad: &[u8],
) -> Result<Zeroizing<Vec<u8>>, Rejected> {
    let (enc, ciphertext) = sealed.split_at_checked(ENC).ok_or(Rejected)?;
    let enc = Encapped::from_bytes(enc).map_err(|_| Rejected)?;
    hpke::single_shot_open::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>(
        &OpModeR::Base,
        &key.private(),
        &enc,
        info,
        ciphertext,
        aad,
    )
    .map(Zeroizing::new)
    .map_err(|_| Rejected)
}

/// What a remaining device receives with a transition.
#[derive(Clone, Zeroize, ZeroizeOnDrop, PartialEq, Eq)]
pub struct Access {
    /// The administrator secret or the member secret, by role.
    pub secret: [u8; 32],
    pub is_admin: bool,
}

impl fmt::Debug for Access {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Access(..)")
    }
}

/// `["ky1", "grant", source, successor, generation, recipient]`
fn grant_info(
    source: VaultId,
    successor: VaultId,
    generation: u64,
    to: &[u8; 32],
) -> Result<Vec<u8>, Error> {
    cbor::encode(&Value::Array(vec![
        Value::text("ky1"),
        Value::text("grant"),
        Value::bytes(source.0),
        Value::bytes(successor.0),
        Value::uint(generation)?,
        Value::bytes(*to),
    ]))
}

impl Access {
    pub fn seal(
        &self,
        source: VaultId,
        successor: VaultId,
        generation: u64,
        to: &[u8; 32],
        random: [u8; 32],
    ) -> Result<Vec<u8>, Rejected> {
        let info = grant_info(source, successor, generation, to).map_err(|_| Rejected)?;
        let mut plaintext = Zeroizing::new(vec![u8::from(self.is_admin)]);
        plaintext.extend(self.secret);
        seal_to(to, &info, &plaintext, random)
    }

    pub fn open(
        key: &DeliveryKey,
        source: VaultId,
        successor: VaultId,
        generation: u64,
        sealed: &[u8],
    ) -> Result<Access, Rejected> {
        let info =
            grant_info(source, successor, generation, &key.public()).map_err(|_| Rejected)?;
        let plaintext = open_from(key, &info, sealed)?;
        match plaintext.split_first() {
            Some((role @ (0 | 1), secret)) => Ok(Access {
                secret: secret.try_into().map_err(|_| Rejected)?,
                is_admin: *role == 1,
            }),
            _ => Err(Rejected),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        let digits: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        digits
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    fn array(text: &str) -> [u8; 32] {
        hex(text).try_into().unwrap()
    }

    /// RFC 9180, appendix A.2.1, sequence number 0.
    #[test]
    fn the_example_in_the_rfc() {
        let key = DeliveryKey::new(array(
            "8057991eef8f1f1af18f4a9491d16a1ce333f695d4db8e38da75975c4478e0fb",
        ));
        let public = array("4310ee97d88cc1f088a5576c77ab0cf5c3ac797f3d95139c6c84b5429c59662a");
        assert_eq!(key.public(), public);
        let info = hex("4f6465206f6e2061204772656369616e2055726e");
        let plaintext = hex("4265617574792069732074727574682c20747275746820626561757479");
        let aad = hex("436f756e742d30");
        let random = array("909a9b35d3dc4713a5e72a4da274b55d3d3821a37e5d099e74a647db583a904b");
        let sealed = seal(&public, &info, &plaintext, &aad, random).unwrap();
        let expected = hex(
            "1afa08d3dec047a643885163f1180476fa7ddb54c6a8029ea33f95796bf2ac4a
             1c5250d8034ec2b784ba2cfd69dbdb8af406cfe3ff938e131f0def8c8b60b4db
             21993c62ce81883d2dd1b51a28",
        );
        assert_eq!(sealed, expected);
        assert_eq!(*open(&key, &info, &sealed, &aad).unwrap(), plaintext);
    }

    #[test]
    fn a_grant_opens_for_one_device_in_one_place() {
        let (key, other) = (DeliveryKey::new([1; 32]), DeliveryKey::new([2; 32]));
        let (a, b) = (VaultId([3; 16]), VaultId([4; 16]));
        let access = Access {
            secret: [5; 32],
            is_admin: true,
        };
        let sealed = access.seal(a, b, 1, &key.public(), [6; 32]).unwrap();
        assert_eq!(Access::open(&key, a, b, 1, &sealed), Ok(access));
        assert_eq!(Access::open(&other, a, b, 1, &sealed), Err(Rejected));
        assert_eq!(Access::open(&key, b, a, 1, &sealed), Err(Rejected));
        assert_eq!(Access::open(&key, a, b, 2, &sealed), Err(Rejected));
        for n in 0..sealed.len() {
            let mut altered = sealed.clone();
            altered[n] ^= 1;
            assert_eq!(Access::open(&key, a, b, 1, &altered), Err(Rejected));
            assert_eq!(Access::open(&key, a, b, 1, &sealed[..n]), Err(Rejected));
        }
    }

    #[test]
    fn keys_without_a_secret_are_refused() {
        for weak in [0, 1] {
            let mut public = [0; 32];
            public[0] = weak;
            assert_eq!(seal_to(&public, b"", b"x", [7; 32]), Err(Rejected));
        }
    }
}
