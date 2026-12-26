// HPKE from RFC 9180: one message in base mode or mode PSK, and exported keys in mode PSK, with
// DHKEM(X25519, HKDF-SHA256), HKDF-SHA256 and ChaCha20-Poly1305. The libraries for it use WebCrypto, which is missing on pages that are not
// served securely and in some of the engines this runs in.

import { chacha20poly1305 } from "@noble/ciphers/chacha.js";
import { x25519 } from "@noble/curves/ed25519.js";
import { expand, extract } from "@noble/hashes/hkdf.js";
import { sha256 } from "@noble/hashes/sha2.js";

import { concat, type Bytes } from "./bytes.ts";

const KEY = 32;
const NONCE = 12;
const EMPTY = new Uint8Array(0);

const ascii = (text: string) => new TextEncoder().encode(text);
const uint16 = (n: number) => Uint8Array.of(n >> 8, n & 255);

const KEM = concat(ascii("KEM"), uint16(0x0020));
const SUITE = concat(ascii("HPKE"), uint16(0x0020), uint16(0x0001), uint16(0x0003));

const labeledExtract = (suite: Bytes, salt: Bytes, label: string, input: Bytes) =>
  extract(sha256, concat(ascii("HPKE-v1"), suite, ascii(label), input), salt);

const labeledExpand = (suite: Bytes, key: Bytes, label: string, info: Bytes, length: number) =>
  expand(sha256, key, concat(uint16(length), ascii("HPKE-v1"), suite, ascii(label), info), length);

/** `random` in the RFC's `DeriveKeyPair`, so that the examples and fixtures can be repeated. */
function deriveSecret(random: Bytes): Bytes {
  const prk = labeledExtract(KEM, EMPTY, "dkp_prk", random);
  return labeledExpand(KEM, prk, "sk", EMPTY, 32);
}

export interface Psk {
  /** At least 32 bytes that nobody can guess. */
  key: Bytes;
  id: Bytes;
}

function schedule(dh: Bytes, enc: Bytes, recipient: Bytes, info: Bytes, psk?: Psk) {
  const prk = labeledExtract(KEM, EMPTY, "eae_prk", dh);
  const shared = labeledExpand(KEM, prk, "shared_secret", concat(enc, recipient), 32);
  const context = concat(
    Uint8Array.of(psk ? 1 : 0),
    labeledExtract(SUITE, EMPTY, "psk_id_hash", psk ? psk.id : EMPTY),
    labeledExtract(SUITE, EMPTY, "info_hash", info),
  );
  const secret = labeledExtract(SUITE, shared, "secret", psk ? psk.key : EMPTY);
  const exporter = labeledExpand(SUITE, secret, "exp", context, 32);
  return {
    key: labeledExpand(SUITE, secret, "key", context, KEY),
    nonce: labeledExpand(SUITE, secret, "base_nonce", context, NONCE),
    /** `Context.Export` in the RFC. */
    export: (use: Bytes, length: number) => labeledExpand(SUITE, exporter, "sec", use, length),
  };
}

export const publicKey = (secret: Bytes): Bytes => x25519.getPublicKey(secret);

/**
 * Returns `enc || ciphertext`. `random` is 32 bytes, fresh from `crypto.getRandomValues` for every
 * message. Throws for a public key that would make the shared secret predictable.
 */
export function sealTo(
  recipient: Bytes,
  info: Bytes,
  plaintext: Bytes,
  random: Bytes,
  aad: Bytes = EMPTY,
  psk?: Psk,
): Bytes {
  if (random.length !== 32) throw new Error("32 random bytes are needed");
  const ephemeral = deriveSecret(random);
  const enc = x25519.getPublicKey(ephemeral);
  const dh = x25519.getSharedSecret(ephemeral, recipient);
  const { key, nonce } = schedule(dh, enc, recipient, info, psk);
  return concat(enc, chacha20poly1305(key, nonce, aad).encrypt(plaintext));
}

/** Throws if the message was not sealed for this key with this `info`. */
export function openFrom(
  secret: Bytes,
  info: Bytes,
  sealed: Bytes,
  aad: Bytes = EMPTY,
  psk?: Psk,
): Bytes {
  if (sealed.length < 32 + 16) throw new Error("the sealed message is too short");
  const enc = sealed.slice(0, 32);
  const dh = x25519.getSharedSecret(secret, enc);
  const { key, nonce } = schedule(dh, enc, publicKey(secret), info, psk);
  return chacha20poly1305(key, nonce, aad).decrypt(sealed.slice(32));
}

export type Export = (use: Bytes, length: number) => Bytes;

/** The sender's side in mode PSK, to export keys. `random` is as for `sealTo`. */
export function startPsk(
  recipient: Bytes,
  info: Bytes,
  psk: Psk,
  random: Bytes,
): { enc: Bytes; export: Export } {
  if (random.length !== 32) throw new Error("32 random bytes are needed");
  const ephemeral = deriveSecret(random);
  const enc = x25519.getPublicKey(ephemeral);
  const dh = x25519.getSharedSecret(ephemeral, recipient);
  return { enc, export: schedule(dh, enc, recipient, info, psk).export };
}

/** The recipient's side in mode PSK. A wrong secret shows only in what is exported. */
export function acceptPsk(secret: Bytes, enc: Bytes, info: Bytes, psk: Psk): Export {
  return schedule(x25519.getSharedSecret(secret, enc), enc, publicKey(secret), info, psk).export;
}
