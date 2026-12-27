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
| HPKE | `hpke` 0.15 | Own code from the parts above |
| SPAKE2 | Own code over `p256` 0.14 | Own code over `@noble/curves` |
| Clearing secrets from memory | `zeroize` 1 | Not possible in JavaScript |
| Exported files, only in apps that offer them | `age` 0.13 | `age-encryption` 0.3 |
| QR codes, drawing and reading | None | `qr` 0.7 |
| Tests and tools only | `serde_json`, `getrandom` | `typescript`, `esbuild`, `playwright-core` |
| Installing the service at Cloudflare, and running it without | | `wrangler` 4, `miniflare` 5 |

CBOR is written here because the protocol compares encoded bytes, and so has to reject every form
but one. General libraries accept more. Both codecs are small and checked against the same fixtures.

The core needs no random generator, clock, network or async runtime. A build without the `content`
feature has no content encryption at all. The server uses that build, and CI checks its dependencies.

HPKE seals a new vault's secret for each remaining device. Both sides reproduce the example in RFC
9180, appendix A.2.1. The Rust crate shares every primitive with the core and takes its randomness from
the host. The JavaScript libraries that were looked at rely on WebCrypto, which is missing on pages
without HTTPS and in old engines. The two modes that are needed are about 80 lines over
`@noble`. Connecting devices uses mode PSK, checked against appendix A.2.2.

SPAKE2 connects devices by digits. RFC 9382 has examples only for P-256, so that suite is used instead of the
one over edwards25519. Both implementations are about 100 lines over a library for the curve, and
reproduce every value of all four examples. These were the alternatives:

| Candidate | What its documentation says |
|---|---|
| `spake2` (RustCrypto) 0.4 and 0.5 prerelease | Never audited. Compatible with the author's Python version, not with the RFC's message form. |
| `pakery-spake2` 0.6 | Checked against the RFC's P-256 examples, by one author and not audited. There is no JavaScript version, so own code would be needed there anyway. |

`p256` computes in constant time. JavaScript's big numbers cannot promise that.

### Server and native client

| Purpose | Choice | Why |
|---|---|---|
| Database | `rusqlite` 0.44 with bundled SQLite 3.55 | One known version everywhere, new enough to have the fix for the WAL reset bug |
| HTTP | `hyper` 1, `hyper-util` | HTTP/1.1 and HTTP/2 without a framework. There are only a dozen routes. |
| TLS | `rustls` with `aws-lc-rs` | Has post-quantum key exchange. The `ring` variant is deprecated upstream. |
| Certificates | `instant-acme`, `rcgen`, and about 200 lines here | TLS-ALPN-01 needs only port 443 |
| Client HTTP | `ureq` 3 with `rustls-platform-verifier` | Blocking and small. Trusts what the operating system trusts. An app that brings its own network stack can omit it, and `aws-lc-rs` with it. |
| Requests and answers between the client and a network stack | `http` 1 | The common types of Rust's HTTP libraries |
| Calling the C compiler, in tests only | `cc` 1 | Finds the compiler on every system |
| Command line, configuration | `clap`, `toml`, `serde` | |
| QR code in the terminal | `qrcodegen` 1.8 | Small, without dependencies |
| Calling Rust from Kotlin | `uniffi` 0.33, JNA 5.19 | It writes the Kotlin code, and could write Swift. Mozilla uses it in Firefox for Android. JNA is what its Kotlin code calls the library with. |
| Reading QR codes from a camera, on Android | `rqrr` 0.11 | Small, in Rust, and needs no service of Google |
| Background work, screens and camera on Android | WorkManager, Compose, CameraX | What Android recommends. Only the screen and the camera are in the module `panel`, so an app with its own can leave them out. |
| Exported files | `age` 0.13 | An established format with several implementations, so a file can be opened without Kybisis |

`aws-lc-rs` compiles C. Windows builds use its prebuilt assembly, so they need no assembler. The Linux
programs are static and built with `cargo-zigbuild`.

`age` calls its versions before 1.0 beta releases, for testing only. Its format is stable, and the author of the
format maintains implementations in Go and JavaScript. The crate brings about 70 others, among them
elliptic curves and translations that an export does not use. It is therefore behind the client's feature
`archive`, and the core and the server do not have it.

## Open

### Raw DEFLATE

Codec 1 is reserved and not implemented. The decoder has to enforce the size limit while decoding.
