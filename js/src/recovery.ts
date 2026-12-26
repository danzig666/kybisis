// The recovery sheet: spec/PROTOCOL.md section 15. Not reviewed independently.

import { hkdf } from "@noble/hashes/hkdf.js";
import { sha256 } from "@noble/hashes/sha2.js";

import { concat, type Bytes } from "./bytes.ts";
import { decode, encode } from "./cbor.ts";
import { openFrom, publicKey, sealTo, type Psk } from "./hpke.ts";

const ALPHABET = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const ascii = (text: string) => new TextEncoder().encode(text);

export interface RecoveryCode {
  /** 16 bytes from `crypto.getRandomValues`. */
  secret: Bytes;
  cell: number;
}

/** What the vault's devices know about a code. */
export interface Sheet {
  lookup: Bytes;
  recipient: Bytes;
  psk: Bytes;
}

export interface Entry {
  app: string;
  vault: Bytes;
  generation: number;
  /** The administrator secret. */
  secret: Bytes;
}

function check({ secret, cell }: RecoveryCode): number {
  const number = Uint8Array.of(0, cell >> 16, (cell >> 8) & 255, cell & 255);
  const digest = sha256(concat(ascii("ky1/recovery-code\0"), secret, number));
  return (digest[0]! << 4) | (digest[1]! >> 4);
}

/** 32 characters, for the link. The sheet shows them in groups of four. */
export function codeText(code: RecoveryCode): string {
  if (code.secret.length !== 16 || code.cell >= 1 << 20) throw new Error("not a recovery code");
  const tail = code.cell * 4096 + check(code);
  const bytes = concat(
    code.secret,
    Uint8Array.of(tail >>> 24, (tail >>> 16) & 255, (tail >>> 8) & 255, tail & 255),
  );
  let text = "";
  for (let at = 0; at < 160; at += 5) {
    const pair = (bytes[at >> 3]! << 8) | (bytes[(at >> 3) + 1] ?? 0);
    text += ALPHABET[(pair >> (11 - (at & 7))) & 31];
  }
  return text;
}

/** Throws if the text has a typing error. */
export function readCode(text: string): RecoveryCode {
  const digits = text
    .toUpperCase()
    .replace(/[ -]/g, "")
    .replace(/O/g, "0")
    .replace(/[IL]/g, "1");
  const values = Array.from(digits, (c) => ALPHABET.indexOf(c));
  if (values.length !== 32 || values.includes(-1)) throw new Error("this is not a recovery code");
  const bytes = new Uint8Array(20);
  values.forEach((value, n) => {
    for (let bit = 0; bit < 5; bit++) {
      const at = n * 5 + bit;
      if ((value >> (4 - bit)) & 1) bytes[at >> 3]! |= 128 >> (at & 7);
    }
  });
  const code = {
    secret: bytes.slice(0, 16),
    cell: (bytes[16]! << 12) | (bytes[17]! << 4) | (bytes[18]! >> 4),
  };
  if ((((bytes[18]! & 15) << 8) | bytes[19]!) !== check(code)) {
    throw new Error("the recovery code has a typing error");
  }
  return code;
}

const derive = (code: RecoveryCode, info: string, length: number) =>
  hkdf(sha256, code.secret, undefined, ascii(info), length);

export const sheetOf = (code: RecoveryCode): Sheet => ({
  lookup: derive(code, "ky1/recovery-lookup", 16),
  recipient: publicKey(derive(code, "ky1/recovery-key", 32)),
  psk: derive(code, "ky1/recovery-psk", 32),
});

const info = (sheet: Sheet) => encode(["ky1", "recovery", sheet.lookup]);
const pskOf = (sheet: Sheet): Psk => ({ key: sheet.psk, id: ascii("ky1/recovery") });

/** What the service keeps under `sheet.lookup`. `random` is 32 fresh bytes. */
export function sealEntry(sheet: Sheet, entry: Entry, random: Bytes): Bytes {
  const plaintext = encode([1, entry.app, entry.vault, entry.generation, entry.secret]);
  return sealTo(sheet.recipient, info(sheet), plaintext, random, undefined, pskOf(sheet));
}

/** Throws unless a device that knows the sheet sealed `note` for this code. */
export function openEntry(code: RecoveryCode, note: Bytes): Entry {
  const sheet = sheetOf(code);
  const key = derive(code, "ky1/recovery-key", 32);
  const value = decode(openFrom(key, info(sheet), note, undefined, pskOf(sheet)));
  if (!Array.isArray(value) || value.length !== 5 || value[0] !== 1) {
    throw new Error("unknown kind of recovery note");
  }
  const [, app, vault, generation, secret] = value;
  if (
    typeof app !== "string" ||
    !(vault instanceof Uint8Array && vault.length === 16) ||
    typeof generation !== "number" ||
    !(secret instanceof Uint8Array && secret.length === 32)
  ) {
    throw new Error("the recovery note is malformed");
  }
  return { app, vault, generation, secret };
}
