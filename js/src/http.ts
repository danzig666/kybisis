// Signed requests, spec/PROTOCOL.md section 12.

import { ed25519 } from "@noble/curves/ed25519.js";
import { sha256 } from "@noble/hashes/sha2.js";

import type { Bytes } from "./bytes.ts";

const ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/** Standard base64 with padding. `btoa` is missing in some of the engines this runs in. */
export function base64(bytes: Bytes): string {
  let out = "";
  for (let i = 0; i < bytes.length; i += 3) {
    const left = bytes.length - i;
    const n = (bytes[i]! << 16) | ((bytes[i + 1] ?? 0) << 8) | (bytes[i + 2] ?? 0);
    out += ALPHABET[n >> 18]! + ALPHABET[(n >> 12) & 63]!;
    out += left > 1 ? ALPHABET[(n >> 6) & 63]! : "=";
    out += left > 2 ? ALPHABET[n & 63]! : "=";
  }
  return out;
}

/** The form of identifiers in addresses and headers. */
export function toText(bytes: Bytes): string {
  return base64(bytes).replace(/\+/g, "-").replace(/\//g, "_").replace(/=/g, "");
}

export interface Unsigned {
  method: string;
  /** Public origin of the service, then path and query exactly as sent. */
  uri: string;
  /** Required for POST and PUT, also when empty. Not allowed otherwise. */
  body?: Bytes;
  /** Seconds since 1970, in the service's time. */
  created: number;
  expires: number;
  /** 16 fresh random bytes. */
  nonce: Bytes;
  role: "member" | "admin";
}

export function signRequest(seed: Bytes, request: Unsigned): Record<string, string> {
  const { method, uri, body, created, expires, nonce, role } = request;
  if ((method === "POST" || method === "PUT") !== (body !== undefined)) {
    throw new Error("only POST and PUT have a body");
  }
  const lines = [`"@method": ${method}`, `"@target-uri": ${uri}`];
  const headers: Record<string, string> = {};
  let covered = '"@method" "@target-uri"';
  if (body !== undefined) {
    const digest = `sha-256=:${base64(sha256(body))}:`;
    headers["content-digest"] = digest;
    lines.push(`"content-digest": ${digest}`);
    covered += ' "content-digest"';
  }
  const params =
    `(${covered});created=${created};expires=${expires};nonce="${toText(nonce)}"` +
    `;keyid="${role}";alg="ed25519";tag="ky1"`;
  lines.push(`"@signature-params": ${params}`);
  const signature = ed25519.sign(new TextEncoder().encode(lines.join("\n")), seed);
  headers["signature-input"] = `ky=${params}`;
  headers["signature"] = `ky=:${base64(signature)}:`;
  return headers;
}

/** Reads what `base64` wrote. */
export function fromBase64(text: string): Bytes {
  const length = (text.length / 4) * 3 - (text.slice(-2) === "==" ? 2 : text.slice(-1) === "=" ? 1 : 0);
  const out = new Uint8Array(length);
  for (let i = 0, at = 0; i < text.length; i += 4) {
    const n =
      (ALPHABET.indexOf(text[i]!) << 18) |
      (ALPHABET.indexOf(text[i + 1]!) << 12) |
      (Math.max(ALPHABET.indexOf(text[i + 2]!), 0) << 6) |
      Math.max(ALPHABET.indexOf(text[i + 3]!), 0);
    out[at++] = n >> 16;
    out[at++] = n >> 8;
    out[at++] = n;
  }
  return out;
}

/** Undefined unless `text` is base64url of exactly `length` bytes, in its only valid spelling. */
export function fromText(text: string, length: number): Bytes | undefined {
  const out = new Uint8Array(length);
  let [bits, held, at] = [0, 0, 0];
  for (const c of text.replace(/-/g, "+").replace(/_/g, "/")) {
    const six = ALPHABET.indexOf(c);
    if (six < 0) return undefined;
    held = ((held << 6) | six) & 0xffff;
    bits += 6;
    if (bits >= 8) {
      bits -= 8;
      if (at < length) out[at] = (held >> bits) & 255;
      at++;
    }
  }
  return at === length && toText(out) === text ? out : undefined;
}
