// SPAKE2 from RFC 9382 with the suite P256-SHA256-HKDF-HMAC. Checked against all examples of the
// RFC's appendix B. Not reviewed independently.
//
// JavaScript cannot promise that big numbers take the same time for every value.

import { p256 } from "@noble/curves/nist.js";
import { hkdf } from "@noble/hashes/hkdf.js";
import { hmac } from "@noble/hashes/hmac.js";
import { sha256 } from "@noble/hashes/sha2.js";

import { concat, fromHex, toHex, type Bytes } from "./bytes.ts";

const Point = p256.Point;
const M = Point.fromHex("02886e2f97ace46e55ba9dd7242579f2993b64e16ef3dcab95afd497333d8fa12f");
const N = Point.fromHex("03d8bbd6c639c62937b04d997f38c3770719c629d7014d49a24b4f98baa1292b49");
const ORDER = Point.Fn.ORDER;

/** The length of a message. */
export const POINT = 65;

export interface Keys {
  key: Bytes;
  proof: Bytes;
  /** What the other side has to send. */
  expected: Bytes;
  transcript: Bytes;
}

const number = (bytes: Bytes) => BigInt("0x" + toHex(bytes));
/** 48 bytes as a number modulo the order of the group. */
export const scalar = (bytes: Bytes): bigint => number(bytes) % ORDER;

function part(bytes: Bytes): Bytes {
  const length = new Uint8Array(8);
  new DataView(length.buffer).setUint32(0, bytes.length, true);
  return concat(length, bytes);
}

/** `secret` must be fresh and random. The side called A goes first. */
export function exchange(role: "a" | "b", w: bigint, secret: bigint) {
  const [own, other] = role === "a" ? [M, N] : [N, M];
  const point = Point.BASE.multiply(secret).add(own.multiply(w)).toBytes(false);
  return {
    point,
    /** Throws if `theirs` is not a point of the group in its one form. */
    finish(theirs: Bytes, a: Bytes, b: Bytes): Keys {
      if (theirs.length !== POINT || theirs[0] !== 4) throw new Error("not a point");
      const received = Point.fromBytes(theirs);
      received.assertValidity();
      const shared = received.subtract(other.multiply(w)).multiply(secret);
      if (shared.is0()) throw new Error("not a point for this exchange");
      const points = role === "a" ? [point, theirs] : [theirs, point];
      const padded = fromHex(("0".repeat(64) + w.toString(16)).slice(-64));
      const transcript = concat(...[a, b, ...points, shared.toBytes(false), padded].map(part));
      const hash = sha256(transcript);
      const info = new TextEncoder().encode("ConfirmationKeys");
      const confirm = hkdf(sha256, hash.slice(16), undefined, info, 32);
      const proofs = [confirm.slice(0, 16), confirm.slice(16)].map((k) => hmac(sha256, k, transcript));
      const [proof, expected] = role === "a" ? proofs : proofs.reverse();
      return { key: hash.slice(0, 16), proof: proof!, expected: expected!, transcript };
    },
  };
}
