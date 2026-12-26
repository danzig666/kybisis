# Dependencies

Versions are pinned by `Cargo.lock` and `package-lock.json`. None of the choices has had an
independent review yet.

## In use

| Purpose | Rust | TypeScript |
|---|---|---|
| Deterministic CBOR | Own code | Own code |
| SHA-256, HKDF | `sha2` 0.11, `hkdf` 0.13 | `@noble/hashes` 2.5 |
| XChaCha20-Poly1305 | `chacha20poly1305` 0.11 | `@noble/ciphers` 2.5 |
| Ed25519 | `ed25519-dalek` 3 | `@noble/curves` 2.5 |
| Clearing secrets from memory | `zeroize` 1 | Not possible in JavaScript |
| Tests and tools only | `serde_json`, `getrandom` | `typescript`, `esbuild` |

CBOR is written here because the protocol compares encoded bytes, and so has to reject every form
but one. General libraries accept more. Both codecs are small and checked against the same fixtures.

The core needs no random generator, clock, network or async runtime. A build without the `content`
feature has no decryption code at all, which is what the server will use.

## Open

### SPAKE2 for digit codes (0.3)

RFC 9382 has no test vectors for the edwards25519 suite that the plan selects, only for P-256.

| Candidate | What its documentation says |
|---|---|
| `spake2` (RustCrypto) 0.4 and 0.5 prerelease | Never audited. Compatible with the author's Python version, not with the RFC's message form. |
| `pakery-spake2` 0.6 | Checked against the RFC's P-256 vectors. Its ristretto255 suite is not from the RFC. |

A JavaScript implementation that can talk to either has not been selected. The options are in the
[plan review](plan-review.md#1-there-are-no-official-test-vectors-for-spake2-on-edwards25519).

### HPKE for sealed messages (0.3)

RFC 9180 has vectors for the suite the plan needs. No library has been evaluated yet.

### Raw DEFLATE (0.2)

Codec 1 is reserved and not implemented. The decoder has to enforce the size limit while decoding.

### Server (0.2)

SQLite binding, HTTP server, TLS and ACME are not chosen.
