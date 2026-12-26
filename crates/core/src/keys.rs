//! Key derivation for one vault generation (plan, section 7).

use ed25519_dalek::SigningKey;
use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::{Zeroize, ZeroizeOnDrop};

fn derive(secret: &[u8; 32], info: &str) -> [u8; 32] {
    let mut out = [0; 32];
    Hkdf::<Sha256>::new(None, secret)
        .expand(info.as_bytes(), &mut out)
        .expect("32 bytes is a valid HKDF-SHA-256 length");
    out
}

/// Held by administrators only. Everything else in a generation follows from it.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct AdminSecret([u8; 32]);

/// Held by every device. Gives access to content and ordinary sync, not to membership.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct MemberSecret([u8; 32]);

/// Encrypts application content and the roster.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct DataKey([u8; 32]);

impl AdminSecret {
    /// Takes 32 bytes from the host's cryptographic random generator.
    pub fn new(random: [u8; 32]) -> AdminSecret {
        AdminSecret(random)
    }

    pub fn expose(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn member_secret(&self) -> MemberSecret {
        MemberSecret(derive(&self.0, "ky1/member"))
    }

    pub fn signing_key(&self) -> SigningKey {
        SigningKey::from_bytes(&derive(&self.0, "ky1/admin-sign"))
    }
}

impl MemberSecret {
    pub fn new(bytes: [u8; 32]) -> MemberSecret {
        MemberSecret(bytes)
    }

    pub fn expose(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn signing_key(&self) -> SigningKey {
        SigningKey::from_bytes(&derive(&self.0, "ky1/member-sign"))
    }

    pub fn data_key(&self) -> DataKey {
        DataKey(derive(&self.0, "ky1/data"))
    }
}

impl DataKey {
    pub fn new(bytes: [u8; 32]) -> DataKey {
        DataKey(bytes)
    }

    pub fn expose(&self) -> &[u8; 32] {
        &self.0
    }
}

macro_rules! redacted {
    ($($name:ident)*) => {$(
        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(concat!(stringify!($name), "(..)"))
            }
        }
    )*};
}
redacted!(AdminSecret MemberSecret DataKey);
