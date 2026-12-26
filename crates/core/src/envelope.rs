//! Encrypted envelopes (plan, section 7; `spec/PROTOCOL.md` section 5).
//!
//! ```text
//! envelope  = version_u8 || nonce_24 || ciphertext || tag_16
//! plaintext = codec_u8 || payload_length_u32be || payload || zero_padding
//! ```

use std::fmt;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};

use crate::cbor::{self, Value};
use crate::ids::{OpId, SnapshotId, VaultId};
use crate::keys::DataKey;
use crate::pages::PageKind;

pub const VERSION: u8 = 1;
/// Version, nonce and tag.
pub const OVERHEAD: usize = 1 + 24 + 16;
const FRAME: usize = 1 + 4;

/// Payload compression. Deflate is part of the format but not implemented yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Plain,
}

/// What an envelope is. Authenticated, so one cannot be presented as another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Batch(OpId),
    Manifest(SnapshotId),
    Page(SnapshotId, PageKind, u32),
    Roster { revision: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Context {
    pub vault: VaultId,
    pub generation: u64,
    pub kind: Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvelopeError {
    UnknownVersion,
    /// Wrong key, wrong context or altered bytes. Which one is not knowable.
    Rejected,
    /// The authenticated plaintext breaks the framing rules.
    Malformed,
    UnknownCodec,
    /// The payload does not fit the budget.
    TooLarge,
}

impl fmt::Display for EnvelopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            EnvelopeError::UnknownVersion => "unknown envelope version",
            EnvelopeError::Rejected => "the envelope does not authenticate in this context",
            EnvelopeError::Malformed => "the envelope content is malformed",
            EnvelopeError::UnknownCodec => "unknown payload codec",
            EnvelopeError::TooLarge => "the payload does not fit the size budget",
        })
    }
}

impl std::error::Error for EnvelopeError {}

impl Context {
    /// `["ky1", kind, vault, generation, ...]` in deterministic CBOR.
    pub fn aad(&self) -> Vec<u8> {
        let int = |n: u64| Value::uint(n).unwrap_or(Value::Null);
        let (name, mut rest) = match self.kind {
            Kind::Batch(op) => ("batch", vec![Value::bytes(op.0)]),
            Kind::Manifest(snapshot) => ("manifest", vec![Value::bytes(snapshot.0)]),
            Kind::Page(snapshot, kind, number) => (
                "page",
                vec![
                    Value::bytes(snapshot.0),
                    Value::Int(i64::from(kind.code())),
                    Value::Int(i64::from(number)),
                ],
            ),
            Kind::Roster { revision } => ("roster", vec![int(revision)]),
        };
        let mut items = vec![
            Value::text("ky1"),
            Value::text(name),
            Value::bytes(self.vault.0),
            int(self.generation),
        ];
        items.append(&mut rest);
        cbor::encode(&Value::Array(items)).expect("every part is encodable")
    }
}

/// Plaintext size after padding: multiples of 256 bytes through 4 KiB, then eight steps per
/// doubling, which adds at most one eighth. Never more than `max`.
pub fn padded_len(framed: usize, max: usize) -> Option<usize> {
    if framed > max {
        return None;
    }
    let step = if framed <= 4096 {
        256
    } else {
        1 << ((framed - 1).ilog2() - 3)
    };
    Some(framed.max(1).next_multiple_of(step).min(max))
}

/// Encrypts `payload` into at most `max_envelope` bytes.
///
/// `nonce` must be fresh from the host's cryptographic random generator for every call. A retry
/// sends the envelope again; it does not seal again.
pub fn seal(
    key: &DataKey,
    context: &Context,
    nonce: [u8; 24],
    payload: &[u8],
    max_envelope: usize,
) -> Result<Vec<u8>, EnvelopeError> {
    let length = u32::try_from(payload.len()).map_err(|_| EnvelopeError::TooLarge)?;
    let max = max_envelope
        .checked_sub(OVERHEAD)
        .ok_or(EnvelopeError::TooLarge)?;
    let padded = padded_len(FRAME + payload.len(), max).ok_or(EnvelopeError::TooLarge)?;

    let mut plaintext = Vec::with_capacity(padded);
    plaintext.push(0);
    plaintext.extend_from_slice(&length.to_be_bytes());
    plaintext.extend_from_slice(payload);
    plaintext.resize(padded, 0);

    let sealed = XChaCha20Poly1305::new(key.expose().into())
        .encrypt(
            &XNonce::from(nonce),
            Payload {
                msg: &plaintext,
                aad: &context.aad(),
            },
        )
        .map_err(|_| EnvelopeError::TooLarge)?;
    let mut envelope = Vec::with_capacity(OVERHEAD + padded);
    envelope.push(VERSION);
    envelope.extend_from_slice(&nonce);
    envelope.extend_from_slice(&sealed);
    Ok(envelope)
}

/// Opens an envelope and returns its codec and payload.
pub fn open(
    key: &DataKey,
    context: &Context,
    envelope: &[u8],
) -> Result<(Codec, Vec<u8>), EnvelopeError> {
    let (version, rest) = envelope.split_first().ok_or(EnvelopeError::Malformed)?;
    if *version != VERSION {
        return Err(EnvelopeError::UnknownVersion);
    }
    let (nonce, sealed) = rest
        .split_first_chunk::<24>()
        .ok_or(EnvelopeError::Malformed)?;
    let plaintext = XChaCha20Poly1305::new(key.expose().into())
        .decrypt(
            &XNonce::from(*nonce),
            Payload {
                msg: sealed,
                aad: &context.aad(),
            },
        )
        .map_err(|_| EnvelopeError::Rejected)?;
    let (frame, body) = plaintext
        .split_first_chunk::<FRAME>()
        .ok_or(EnvelopeError::Malformed)?;
    let codec = match frame[0] {
        0 => Codec::Plain,
        _ => return Err(EnvelopeError::UnknownCodec),
    };
    let length = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]) as usize;
    if length > body.len() || body[length..].iter().any(|b| *b != 0) {
        return Err(EnvelopeError::Malformed);
    }
    Ok((codec, body[..length].to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];

    fn context(kind: Kind) -> Context {
        Context {
            vault: VaultId([1; 16]),
            generation: 3,
            kind,
        }
    }

    #[test]
    fn padding_boundaries() {
        let max = 1 << 18;
        let cases = [
            (5, 256),
            (256, 256),
            (257, 512),
            (4096, 4096),
            (4097, 4608),
            (4608, 4608),
            (8192, 8192),
            (8193, 9216),
            (262_144, 262_144),
        ];
        for (framed, padded) in cases {
            assert_eq!(padded_len(framed, max), Some(padded), "{framed}");
        }
        assert_eq!(padded_len(max + 1, max), None);
        assert_eq!(padded_len(261_000, 261_500), Some(261_500));
        for framed in 4097..100_000 {
            let padded = padded_len(framed, usize::MAX).unwrap();
            assert!(padded >= framed && (padded - framed) * 8 <= framed);
        }
    }

    #[test]
    fn opens_only_in_its_own_context() {
        let key = DataKey::new(KEY);
        let snapshot = SnapshotId([4; 16]);
        let right = context(Kind::Page(snapshot, PageKind::Data, 0));
        let sealed = seal(&key, &right, [9; 24], b"payload", 1 << 18).unwrap();
        assert_eq!(sealed.len(), OVERHEAD + 256);
        assert_eq!(
            open(&key, &right, &sealed),
            Ok((Codec::Plain, b"payload".to_vec()))
        );
        let mut other_vault = right;
        other_vault.vault = VaultId([2; 16]);
        let mut other_generation = right;
        other_generation.generation = 4;
        for wrong in [
            context(Kind::Page(snapshot, PageKind::Data, 1)),
            context(Kind::Page(snapshot, PageKind::Index, 0)),
            context(Kind::Page(SnapshotId([5; 16]), PageKind::Data, 0)),
            context(Kind::Manifest(snapshot)),
            context(Kind::Batch(OpId([4; 16]))),
            other_vault,
            other_generation,
        ] {
            assert_eq!(open(&key, &wrong, &sealed), Err(EnvelopeError::Rejected));
        }
        let other_key = DataKey::new([8; 32]);
        assert_eq!(
            open(&other_key, &right, &sealed),
            Err(EnvelopeError::Rejected)
        );
    }

    #[test]
    fn altered_or_short_envelopes_are_refused() {
        let key = DataKey::new(KEY);
        let ctx = context(Kind::Roster { revision: 1 });
        let sealed = seal(&key, &ctx, [9; 24], b"roster", 1 << 18).unwrap();
        for at in 0..sealed.len() {
            let mut bad = sealed.clone();
            bad[at] ^= 1;
            assert!(open(&key, &ctx, &bad).is_err());
            assert!(open(&key, &ctx, &sealed[..at]).is_err());
        }
    }

    #[test]
    fn a_payload_over_budget_is_refused_before_sealing() {
        let key = DataKey::new(KEY);
        let ctx = context(Kind::Roster { revision: 1 });
        let budget = OVERHEAD + FRAME + 100;
        assert!(seal(&key, &ctx, [0; 24], &[0; 100], budget).is_ok());
        assert_eq!(
            seal(&key, &ctx, [0; 24], &[0; 101], budget),
            Err(EnvelopeError::TooLarge)
        );
    }
}
