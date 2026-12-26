// Keys, envelopes and page digests, spec/PROTOCOL.md sections 5 and 6.

import { xchacha20poly1305 } from "@noble/ciphers/chacha.js";
import { ed25519 } from "@noble/curves/ed25519.js";
import { hkdf } from "@noble/hashes/hkdf.js";
import { sha256 } from "@noble/hashes/sha2.js";

import { concat, type Bytes } from "./bytes.ts";
import { encode, type Value } from "./cbor.ts";

const VERSION = 1;
export const OVERHEAD = 1 + 24 + 16;
const FRAME = 1 + 4;

const derive = (secret: Bytes, info: string) =>
  hkdf(sha256, secret, undefined, new TextEncoder().encode(info), 32);

export function deriveMember(adminSecret: Bytes) {
  return derive(adminSecret, "ky1/member");
}

export function deriveKeys(memberSecret: Bytes) {
  const memberSeed = derive(memberSecret, "ky1/member-sign");
  return {
    memberSeed,
    memberPub: ed25519.getPublicKey(memberSeed),
    dataKey: derive(memberSecret, "ky1/data"),
  };
}

export function deriveAdmin(adminSecret: Bytes) {
  const adminSeed = derive(adminSecret, "ky1/admin-sign");
  return { adminSeed, adminPub: ed25519.getPublicKey(adminSeed) };
}

export const PAGE_KIND = { data: 0, index: 1 } as const;

export type Kind =
  | { batch: Bytes }
  | { manifest: Bytes }
  | { page: Bytes; kind: keyof typeof PAGE_KIND; number: number }
  | { roster: number };

export function aad(vault: Bytes, generation: number, kind: Kind): Bytes {
  let rest: [string, ...Value[]];
  if ("batch" in kind) rest = ["batch", kind.batch];
  else if ("manifest" in kind) rest = ["manifest", kind.manifest];
  else if ("page" in kind) rest = ["page", kind.page, PAGE_KIND[kind.kind], kind.number];
  else rest = ["roster", kind.roster];
  const [name, ...parts] = rest;
  return encode(["ky1", name, vault, generation, ...parts]);
}

export function paddedLength(framed: number, max: number): number {
  if (framed > max) throw new Error("the payload does not fit");
  let step = 256;
  if (framed > 4096) {
    // One eighth of the largest power of two below `framed`.
    let power = 4096;
    while (power * 2 < framed) power *= 2;
    step = power / 8;
  }
  return Math.min(Math.ceil(framed / step) * step, max);
}

/** `nonce` must come fresh from `crypto.getRandomValues` for every call. */
export function seal(
  key: Bytes,
  context: Bytes,
  nonce: Bytes,
  payload: Bytes,
  maxEnvelope: number,
): Bytes {
  const plaintext = new Uint8Array(paddedLength(FRAME + payload.length, maxEnvelope - OVERHEAD));
  new DataView(plaintext.buffer).setUint32(1, payload.length);
  plaintext.set(payload, FRAME);
  const sealed = xchacha20poly1305(key, nonce, context).encrypt(plaintext);
  return concat(Uint8Array.of(VERSION), nonce, sealed);
}

export function open(key: Bytes, context: Bytes, envelope: Bytes): Bytes {
  if (envelope[0] !== VERSION) throw new Error("unknown envelope version");
  if (envelope.length < OVERHEAD + FRAME) throw new Error("the envelope is too short");
  const nonce = envelope.subarray(1, 25);
  const plaintext = xchacha20poly1305(key, nonce, context).decrypt(envelope.subarray(25));
  if (plaintext[0] !== 0) throw new Error("unknown payload codec");
  const view = new DataView(plaintext.buffer, plaintext.byteOffset, plaintext.byteLength);
  const end = FRAME + view.getUint32(1);
  if (end > plaintext.length || plaintext.subarray(end).some((b) => b !== 0)) {
    throw new Error("the envelope content is malformed");
  }
  return plaintext.slice(FRAME, end);
}

export function pagesRoot(data: Bytes[], index: Bytes[]): Bytes {
  const hash = sha256.create();
  for (const [kind, digests] of [[0, data], [1, index]] as const) {
    digests.forEach((digest, number) => {
      const prefix = new Uint8Array(9);
      prefix[0] = kind;
      new DataView(prefix.buffer).setUint32(5, number);
      hash.update(prefix).update(digest);
    });
  }
  return hash.digest();
}
