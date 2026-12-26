// What an administrator signs, and what a device reads when its vault is replaced:
// spec/PROTOCOL.md section 8.

import type { Sheet } from "./recovery.ts";
import { ed25519 } from "@noble/curves/ed25519.js";
import { sha256 } from "@noble/hashes/sha2.js";

import { compareBytes, concat, toHex, type Bytes } from "./bytes.ts";
import { decode, encode, type Value } from "./cbor.ts";
import { aad, open, seal } from "./envelope.ts";
import { openFrom, publicKey, sealTo } from "./hpke.ts";

export const MAX_ROSTER = 64 * 1024;

export type Purpose = "transition" | "successor" | "roster";

const message = (purpose: Purpose, body: Bytes) =>
  concat(new TextEncoder().encode(`ky1/${purpose}\0`), body);

export function sign(adminSeed: Bytes, purpose: Purpose, body: Bytes): Bytes {
  return ed25519.sign(message(purpose, body), adminSeed);
}

export function verify(adminPub: Bytes, purpose: Purpose, body: Bytes, signature: Bytes): boolean {
  try {
    // Without the option, unusual keys and signatures pass that the service refuses.
    return ed25519.verify(signature, message(purpose, body), adminPub, { zip215: false });
  } catch {
    return false;
  }
}

function bytes(value: Value | undefined, length?: number): Bytes {
  if (!(value instanceof Uint8Array) || (length !== undefined && value.length !== length)) {
    throw new Error("bytes of another length were expected");
  }
  return value;
}

function uint(value: Value | undefined): number {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) {
    throw new Error("a count was expected");
  }
  return value;
}

function list(value: Value | undefined, length?: number): Value[] {
  if (!Array.isArray(value) || (length !== undefined && value.length !== length)) {
    throw new Error("a list of another length was expected");
  }
  return value;
}

export interface Transition {
  source: Bytes;
  successor: Bytes;
  generation: number;
  opId: Bytes;
  adminPub: Bytes;
  memberPub: Bytes;
  /** Sorted by the first part, the device's public delivery key. */
  grants: [Bytes, Bytes][];
  /** Where the successor is, if that is another service. It counts generations from zero. */
  origin?: string;
}

/** Whether a transition leads on from this vault. */
export const follows = (t: Transition, vault: Bytes, generation: number): boolean =>
  compareBytes(t.source, vault) === 0 && t.generation === (t.origin === undefined ? generation + 1 : 0);

export function encodeTransition(t: Transition): Bytes {
  const grants = [...t.grants].sort((a, b) => compareBytes(a[0], b[0]));
  const where = t.origin === undefined ? [] : [t.origin];
  const kind = where.length ? "move" : "replace";
  return encode([
    1, kind, t.source, t.successor, t.generation, t.opId, t.adminPub, t.memberPub, grants, ...where,
  ]);
}

/**
 * Checks and reads the note about a closed vault. `adminPub` is the key this device has kept for
 * that vault, never one that came with the note.
 */
export function openTransition(adminPub: Bytes, body: Bytes, signature: Bytes): Transition {
  if (!verify(adminPub, "transition", body, signature)) {
    throw new Error("the administrator did not sign this");
  }
  const parts = list(decode(body));
  const [version, kind] = parts;
  const origin = parts[9];
  const isMove = kind === "move" && parts.length === 10 && typeof origin === "string";
  if (version !== 1 || !(isMove || (kind === "replace" && parts.length === 9))) {
    throw new Error("unknown kind of transition");
  }
  const grants = list(parts[8]).map((grant): [Bytes, Bytes] => {
    const [key, sealed] = list(grant, 2);
    return [bytes(key, 32), bytes(sealed)];
  });
  for (let i = 1; i < grants.length; i++) {
    if (compareBytes(grants[i - 1]![0], grants[i]![0]) >= 0) throw new Error("grants are out of order");
  }
  return {
    source: bytes(parts[2], 16),
    successor: bytes(parts[3], 16),
    generation: uint(parts[4]),
    opId: bytes(parts[5], 16),
    adminPub: bytes(parts[6], 32),
    memberPub: bytes(parts[7], 32),
    grants,
    ...(isMove ? { origin } : {}),
  };
}

/** The administrator or member secret of a vault. */
export interface Access {
  secret: Bytes;
  isAdmin: boolean;
}

type Move = Pick<Transition, "source" | "successor" | "generation">;

const grantInfo = (move: Move, recipient: Bytes) =>
  encode(["ky1", "grant", move.source, move.successor, move.generation, recipient]);

export function sealGrant(access: Access, move: Move, recipient: Bytes, random: Bytes): Bytes {
  const plaintext = concat(Uint8Array.of(access.isAdmin ? 1 : 0), access.secret);
  return sealTo(recipient, grantInfo(move, recipient), plaintext, random);
}

/** This device's access to the successor, or `undefined` if the device was removed. */
export function openGrant(deliverySecret: Bytes, transition: Transition): Access | undefined {
  const own = publicKey(deliverySecret);
  const grant = transition.grants.find(([key]) => compareBytes(key, own) === 0);
  if (!grant) return undefined;
  const plaintext = openFrom(deliverySecret, grantInfo(transition, own), grant[1]);
  if (plaintext.length !== 33 || plaintext[0]! > 1) throw new Error("the grant is malformed");
  return { isAdmin: plaintext[0] === 1, secret: plaintext.slice(1) };
}

/** Shows that whoever prepares a successor has its administrator key. */
export function successorProof(
  successorAdminSeed: Bytes,
  source: Bytes,
  successor: Bytes,
  create: Bytes,
): Bytes {
  return sign(successorAdminSeed, "successor", concat(source, successor, sha256(create)));
}

export interface Device {
  /** Public delivery key. It identifies the device. */
  key: Bytes;
  name: string;
  isAdmin: boolean;
}

export interface Roster {
  devices: Device[];
  /** The recovery sheet in force. */
  sheet: Sheet | null;
}

/** `signature || envelope` */
export function sealRoster(
  { devices, sheet }: Roster,
  place: { vault: Bytes; generation: number; revision: number },
  dataKey: Bytes,
  adminSeed: Bytes,
  nonce: Bytes,
): Bytes {
  const context = aad(place.vault, place.generation, { roster: place.revision });
  const payload = encode([
    1,
    devices.map((d) => [d.key, d.name, d.isAdmin]),
    sheet && [sheet.lookup, sheet.recipient, sheet.psk],
  ]);
  const envelope = seal(dataKey, context, nonce, payload, MAX_ROSTER - 64);
  return concat(sign(adminSeed, "roster", concat(context, envelope)), envelope);
}

export function openRoster(
  sealed: Bytes,
  place: { vault: Bytes; generation: number; revision: number },
  dataKey: Bytes,
  adminPub: Bytes,
): Roster {
  const context = aad(place.vault, place.generation, { roster: place.revision });
  const signature = sealed.slice(0, 64);
  const envelope = sealed.slice(64);
  if (!verify(adminPub, "roster", concat(context, envelope), signature)) {
    throw new Error("the administrator did not sign this device list");
  }
  const [version, entries, third] = list(decode(open(dataKey, context, envelope)), 3);
  if (version !== 1) throw new Error("unknown kind of device list");
  const seen = new Set<string>();
  const devices = list(entries).map((entry) => {
    const [key, name, isAdmin] = list(entry, 3);
    const id = toHex(bytes(key, 32));
    if (typeof name !== "string" || typeof isAdmin !== "boolean" || seen.has(id)) {
      throw new Error("the device list is malformed");
    }
    seen.add(id);
    return { key: bytes(key, 32), name, isAdmin };
  });
  if (third === null) return { devices, sheet: null };
  const [lookup, recipient, psk] = list(third, 3);
  const sheet = { lookup: bytes(lookup, 16), recipient: bytes(recipient, 32), psk: bytes(psk, 32) };
  return { devices, sheet };
}
