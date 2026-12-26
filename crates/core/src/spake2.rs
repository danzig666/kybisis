//! SPAKE2 from RFC 9382 with the suite P256-SHA256-HKDF-HMAC, for connecting by digits.
//!
//! **Not reviewed independently.** The group comes from `p256`. What is here is the RFC's own
//! arithmetic on top of it, checked against all examples of the RFC's appendix B.
//!
//! Two sides that know the same short secret get the same key. Someone in between can test one
//! guess for each exchange, and nothing afterwards.

use std::fmt;

use hkdf::Hkdf;
use hkdf::hmac::{Hmac, KeyInit, Mac};
use p256::elliptic_curve::PrimeField;
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::{ProjectivePoint, PublicKey, Scalar};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// An uncompressed point.
pub const POINT: usize = 65;
pub const MAC: usize = 32;
pub type Point = [u8; POINT];

/// Nobody knows their discrete logarithms (RFC 9382, section 6).
const M: [u8; 33] = *b"\x02\x88\x6e\x2f\x97\xac\xe4\x6e\x55\xba\x9d\xd7\x24\x25\x79\xf2\x99\x3b\x64\xe1\x6e\xf3\xdc\xab\x95\xaf\xd4\x97\x33\x3d\x8f\xa1\x2f";
const N: [u8; 33] = *b"\x03\xd8\xbb\xd6\xc6\x39\xc6\x29\x37\xb0\x4d\x99\x7f\x38\xc3\x77\x07\x19\xc6\x29\xd7\x01\x4d\x49\xa2\x4b\x4f\x98\xba\xa1\x29\x2b\x49";

/// The side called A goes first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    A,
    B,
}

impl Role {
    /// What hides the point of A, and that of B.
    fn masks(self) -> (ProjectivePoint, ProjectivePoint) {
        let point = |bytes| {
            PublicKey::from_sec1_bytes(bytes)
                .expect("a constant of the RFC")
                .to_projective()
        };
        match self {
            Role::A => (point(&M), point(&N)),
            Role::B => (point(&N), point(&M)),
        }
    }
}

/// `bytes` as a big-endian number, modulo the order of the group. They are 16 more than the order
/// has, so the result is as good as uniform.
pub fn scalar(bytes: &[u8; 48]) -> Scalar {
    let shift = Scalar::from_u128(1 << 127).double();
    let mut sum = Scalar::ZERO;
    for part in bytes.as_chunks::<16>().0 {
        let part = u128::from_be_bytes(*part);
        sum = sum * shift + Scalar::from_u128(part);
    }
    sum
}

fn encode(point: ProjectivePoint) -> Point {
    let encoded = point.to_affine().to_sec1_point(false);
    // The unit element is one byte. It has no place in this exchange, so it matches nothing.
    encoded.as_bytes().try_into().unwrap_or([0; POINT])
}

/// The keys both sides get, if both knew the same secret.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct Keys {
    /// The shared secret.
    pub key: [u8; 16],
    /// Shows the other side that this one knew the secret.
    pub proof: [u8; MAC],
    their_key: [u8; 16],
    transcript: Vec<u8>,
}

impl Keys {
    /// Whether the other side's proof is right. Takes the same time wherever it is wrong.
    pub fn accepts(&self, proof: &[u8]) -> bool {
        mac(&self.their_key, &self.transcript)
            .verify_slice(proof)
            .is_ok()
    }
}

fn mac(key: &[u8; 16], transcript: &[u8]) -> Hmac<Sha256> {
    Hmac::new_from_slice(key)
        .expect("any length works")
        .chain_update(transcript)
}

impl fmt::Debug for Keys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Keys(..)")
    }
}

/// One side after it has made its point.
pub struct Exchange {
    role: Role,
    w: Scalar,
    secret: Scalar,
    own: Point,
}

impl fmt::Debug for Exchange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Exchange(..)")
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        self.w.zeroize();
        self.secret.zeroize();
    }
}

impl Exchange {
    /// `w` comes from what both sides know. `secret` must be fresh and random.
    pub fn new(role: Role, w: Scalar, secret: Scalar) -> Exchange {
        let own = encode(ProjectivePoint::GENERATOR * secret + role.masks().0 * w);
        Exchange {
            role,
            w,
            secret,
            own,
        }
    }

    /// Goes to the other side.
    pub fn point(&self) -> &Point {
        &self.own
    }

    /// Takes the other side's point. Nothing if that is not a point of the group in its one form.
    /// `names` are those of A and B.
    pub fn finish(self, theirs: &[u8], names: [&[u8]; 2]) -> Option<Keys> {
        if theirs.len() != POINT || theirs[0] != 4 {
            return None;
        }
        let point = PublicKey::from_sec1_bytes(theirs).ok()?.to_projective();
        let shared = (point - self.role.masks().1 * self.w) * self.secret;
        if shared == ProjectivePoint::IDENTITY {
            return None;
        }
        let shared = Zeroizing::new(encode(shared));
        let (a, b) = match self.role {
            Role::A => (&self.own[..], theirs),
            Role::B => (theirs, &self.own[..]),
        };
        let w = Zeroizing::new(<[u8; 32]>::from(self.w.to_repr()));
        let mut transcript = Vec::with_capacity(6 * 8 + 3 * POINT + 32 + 64);
        for part in [names[0], names[1], a, b, &shared[..], &w[..]] {
            transcript.extend((part.len() as u64).to_le_bytes());
            transcript.extend(part);
        }
        let mut hash: [u8; 32] = Sha256::digest(&transcript).into();
        let mut confirm = Zeroizing::new([0; 32]);
        Hkdf::<Sha256>::new(None, &hash[16..])
            .expand(b"ConfirmationKeys", &mut confirm[..])
            .expect("a short output");
        let half = |bytes: &[u8]| -> [u8; 16] { bytes.try_into().expect("16 bytes") };
        let (a, b) = (half(&confirm[..16]), half(&confirm[16..]));
        let (own_key, their_key) = match self.role {
            Role::A => (a, b),
            Role::B => (b, a),
        };
        let key = half(&hash[..16]);
        hash.zeroize();
        Some(Keys {
            key,
            proof: mac(&own_key, &transcript).finalize().into_bytes().into(),
            their_key,
            transcript,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len() / 2)
            .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
            .collect()
    }

    fn number(text: &str) -> Scalar {
        let bytes: [u8; 32] = hex(text).try_into().unwrap();
        Scalar::from_repr(bytes.into()).unwrap()
    }

    #[test]
    fn the_examples_in_the_rfc() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../spec/fixtures/spake2.json"
        );
        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let examples = file["examples"].as_array().unwrap();
        assert_eq!(examples.len(), 4);
        for example in examples {
            let text = |name: &str| example[name].as_str().unwrap();
            let names = [text("a").as_bytes(), text("b").as_bytes()];
            let a = Exchange::new(Role::A, number(text("w")), number(text("x")));
            let b = Exchange::new(Role::B, number(text("w")), number(text("y")));
            assert_eq!(a.point()[..], hex(text("pa")));
            assert_eq!(b.point()[..], hex(text("pb")));
            let (pa, pb) = (*a.point(), *b.point());
            let a = a.finish(&pb, names).unwrap();
            let b = b.finish(&pa, names).unwrap();
            // The transcript contains K.
            assert_eq!(a.transcript, hex(text("tt")));
            assert_eq!(b.transcript, a.transcript);
            assert_eq!(a.key[..], hex(text("ke")));
            assert_eq!(b.key, a.key);
            assert_eq!(b.their_key[..], hex(text("kca")));
            assert_eq!(a.their_key[..], hex(text("kcb")));
            assert_eq!(a.proof[..], hex(text("confirm_a")));
            assert_eq!(b.proof[..], hex(text("confirm_b")));
            assert!(a.accepts(&b.proof) && b.accepts(&a.proof));
            assert!(!a.accepts(&a.proof) && !a.accepts(&b.proof[..31]) && !a.accepts(b""));
        }
    }

    #[test]
    fn different_secrets_do_not_meet() {
        let side = |role, w: u64, secret: u64| Exchange::new(role, w.into(), secret.into());
        let (a, b) = (side(Role::A, 5, 77), side(Role::B, 6, 88));
        let (pa, pb) = (*a.point(), *b.point());
        let names: [&[u8]; 2] = [b"a", b"b"];
        let (a, b) = (a.finish(&pb, names).unwrap(), b.finish(&pa, names).unwrap());
        assert_ne!(a.key, b.key);
        assert!(!a.accepts(&b.proof) && !b.accepts(&a.proof));
    }

    #[test]
    fn what_is_not_a_point_is_refused() {
        let w = Scalar::from(5_u64);
        let side = || Exchange::new(Role::A, w, Scalar::from(77_u64));
        let good = *Exchange::new(Role::B, w, Scalar::from(88_u64)).point();
        let names: [&[u8]; 2] = [b"", b""];
        assert!(side().finish(&good, names).is_some());
        let mut off_the_curve = good;
        off_the_curve[64] ^= 1;
        let mut hybrid = good;
        hybrid[0] = 6 | (good[64] & 1);
        let compressed = [&[2 | (good[64] & 1)][..], &good[1..33]].concat();
        // Only the mask, so that the shared point would be the unit element for this secret.
        let mask = encode(Role::B.masks().0 * w);
        let bad: [&[u8]; 8] = [
            &off_the_curve,
            &hybrid,
            &compressed,
            &mask,
            &[0],
            &[0; POINT],
            &good[..64],
            &[],
        ];
        for (n, bad) in bad.iter().enumerate() {
            assert!(side().finish(bad, names).is_none(), "number {n}");
        }
    }

    #[test]
    fn a_long_number_is_reduced() {
        let order = hex("ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551");
        let long = |bytes: &[u8]| {
            let mut long = [0; 48];
            long[48 - bytes.len()..].copy_from_slice(bytes);
            scalar(&long)
        };
        assert_eq!(long(&order), Scalar::ZERO);
        assert_eq!(long(&[1, 0]), Scalar::from(256_u64));
        // 2^384 - 1, put together from two parts.
        assert_eq!(
            scalar(&[0xff; 48]),
            long(&[0xff; 32]) * long(&[&[1][..], &[0; 16]].concat()) + long(&[0xff; 16])
        );
    }
}
