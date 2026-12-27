// Who sent a request: the signature, its time and its nonce. spec/PROTOCOL.md section 12.

import { ed25519 } from "@noble/curves/ed25519.js";

import { toHex, type Bytes } from "../../js/src/bytes.ts";
import { base64, fromBase64, fromText, toText } from "../../js/src/http.ts";
import { Refused } from "./requests.ts";

/** Longest time between creation and expiry. */
const MAX_LIFETIME_S = 300;
/** How far ahead a client's clock may be before it is told to correct it. */
export const AHEAD_S = 30;
/** Requests one vault can have in the replay window. */
const PER_VAULT = 8192;

export type Role = "member" | "admin";

export interface Signed {
  created: number;
  expires: number;
  nonce: Bytes;
  role: Role;
}

export interface Signature {
  method: string;
  /** Origin, path and query. */
  uri: string;
  /** The `Content-Digest` header, exactly for POST and PUT. */
  digest: string | undefined;
  /** The `Signature-Input` header. */
  input: string | null;
  /** The `Signature` header. */
  signature: string | null;
}

/** Checks the signature only, and accepts nothing but the one form this profile has. */
export function verify(key: Bytes, { method, uri, digest, input, signature }: Signature): Signed {
  const refused = new Refused("bad_signature");
  const covered = digest === undefined ? "" : ' "content-digest"';
  const form = /^ky=\([^()]*\);created=([0-9]{1,15});expires=([0-9]{1,15});nonce="([\w-]{22})";keyid="(member|admin)";/;
  const found = form.exec(input ?? "");
  const nonce = found && fromText(found[3]!, 16);
  if (!found || !nonce) throw refused;
  const signed = { created: Number(found[1]), expires: Number(found[2]), nonce, role: found[4] as Role };
  const params =
    `("@method" "@target-uri"${covered});created=${signed.created};expires=${signed.expires}` +
    `;nonce="${toText(nonce)}";keyid="${signed.role}";alg="ed25519";tag="ky1"`;
  const text = /^ky=:([A-Za-z0-9+/]{86}==):$/.exec(signature ?? "")?.[1];
  if (input !== `ky=${params}` || !text) throw refused;
  const bytes = fromBase64(text);
  if (base64(bytes) !== text) throw refused;
  const lines = [`"@method": ${method}`, `"@target-uri": ${uri}`];
  if (digest !== undefined) lines.push(`"content-digest": ${digest}`);
  lines.push(`"@signature-params": ${params}`);
  let isValid = false;
  try {
    isValid = ed25519.verify(bytes, new TextEncoder().encode(lines.join("\n")), key, { zip215: false });
  } catch {
    // The key or the signature is no point on the curve.
  }
  if (!isValid) throw refused;
  return signed;
}

/** `sinceS`: what was created before is refused, because its nonce may have been used and forgotten. */
export function checkTime({ created, expires }: Signed, nowMs: number, sinceS: number) {
  const now = Math.floor(nowMs / 1000);
  const lifetime = expires - created;
  if (lifetime < 1 || lifetime > MAX_LIFETIME_S) throw new Refused("bad_signature");
  if (created > now + AHEAD_S || expires <= now || created < sinceS) throw new Refused("clock_skew");
}

/** Nonces used within the window. Only requests with a valid signature get in. */
export class Replays {
  private readonly vaults = new Map<string, Map<string, number>>();

  check(vault: string, { nonce, expires }: Signed, nowMs: number) {
    const now = Math.floor(nowMs / 1000);
    let used = this.vaults.get(vault);
    if (!used) {
      // A good moment to forget the vaults that went quiet.
      for (const [name, nonces] of this.vaults) if (forget(nonces, now) === 0) this.vaults.delete(name);
      this.vaults.set(vault, (used = new Map()));
    }
    const name = toHex(nonce);
    if (used.has(name)) throw new Refused("replayed");
    if (used.size >= PER_VAULT && forget(used, now) >= PER_VAULT) throw new Refused("busy");
    used.set(name, expires);
  }
}

function forget(nonces: Map<string, number>, now: number): number {
  for (const [nonce, expires] of nonces) if (expires <= now) nonces.delete(nonce);
  return nonces.size;
}
