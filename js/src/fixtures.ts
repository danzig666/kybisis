// Runs the shared fixtures. Used by the tests and by the probe that runs inside browsers, web
// views, TVs and userscript managers.

import { ed25519 } from "@noble/curves/ed25519.js";
import { sha256 } from "@noble/hashes/sha2.js";

import { fromHex, toHex, type Bytes } from "./bytes.ts";
import { decode, encode, type Value } from "./cbor.ts";
import * as env from "./envelope.ts";
import { signRequest } from "./http.ts";
import { fromValue, merge, toValue, type RecordState } from "./record.ts";

export interface Fixtures {
  cbor: any;
  merge: any;
  crypto: any;
  http: any;
}

type Typed = [string, any?];

function untyped([type, content]: Typed): Value {
  switch (type) {
    case "null":
      return null;
    case "bool":
    case "text":
      return content;
    case "int":
      return Number(content);
    case "float":
      return new DataView(fromHex(content).buffer as ArrayBuffer).getFloat64(0);
    case "bytes":
      return fromHex(content);
    case "array":
      return content.map(untyped);
    case "map":
      return new Map(content.map(([k, v]: [string, Typed]) => [k, untyped(v)]));
    default:
      throw new Error(`unknown type ${type}`);
  }
}

/** Returns how many checks passed, and a line for each that did not. */
export function runFixtures(fixtures: Fixtures): { passed: number; failed: string[] } {
  let passed = 0;
  const failed: string[] = [];
  const equal = (name: string, got: unknown, want: unknown) => {
    if (got === want) passed++;
    else failed.push(`${name}: got ${got}, want ${want}`);
  };
  const attempt = (name: string, run: () => void) => {
    try {
      run();
    } catch (error) {
      failed.push(`${name}: ${error}`);
    }
  };

  for (const { value, hex } of fixtures.cbor.valid) {
    attempt(`cbor ${hex}`, () => {
      equal(`encode ${hex}`, toHex(encode(untyped(value))), hex);
      equal(`decode ${hex}`, toHex(encode(decode(fromHex(hex)))), hex);
    });
  }
  for (const { why, hex } of fixtures.cbor.invalid) {
    let refused = false;
    try {
      decode(fromHex(hex));
    } catch {
      refused = true;
    }
    equal(`refuses ${why}`, refused, true);
  }

  for (const { name, inputs, result } of fixtures.merge) {
    attempt(name, () => {
      const states: RecordState[] = inputs.map((h: string) => fromValue(decode(fromHex(h))));
      const nothing: RecordState = { vector: new Map(), fields: undefined };
      const run = (list: RecordState[]) => toHex(encode(toValue(list.reduce(merge, nothing))));
      equal(name, run(states), result);
      equal(`${name}, reversed`, run([...states].reverse()), result);
      equal(`${name}, repeated`, run([...states, ...states]), result);
    });
  }

  const { keys, vault, envelopes, padding, pages_root: pages } = fixtures.crypto;
  const adminSecret = fromHex(keys.admin_secret);
  const memberSecret = env.deriveMember(adminSecret);
  const member = env.deriveKeys(memberSecret);
  const admin = env.deriveAdmin(adminSecret);
  equal("member secret", toHex(memberSecret), keys.member_secret);
  equal("member key", toHex(member.memberPub), keys.member_pub);
  equal("admin key", toHex(admin.adminPub), keys.admin_pub);
  equal("data key", toHex(member.dataKey), keys.data_key);

  const snapshot = new Uint8Array(16).fill(0x5a);
  const kinds: Record<string, env.Kind> = {
    batch: { batch: new Uint8Array(16).fill(0x0f) },
    manifest: { manifest: snapshot },
    "data page": { page: snapshot, kind: "data", number: 3 },
    "index page": { page: snapshot, kind: "index", number: 0 },
    roster: { roster: 300 },
  };
  for (const e of envelopes) {
    attempt(e.name, () => {
      const context = env.aad(fromHex(vault.id), 7, kinds[e.name]!);
      equal(`${e.name} context`, toHex(context), e.aad);
      const payload: Bytes = new Uint8Array(e.payload_length).map((_, i) => i % 251);
      const sealed = env.seal(member.dataKey, context, fromHex(e.nonce), payload, 1 << 18);
      equal(`${e.name} length`, sealed.length, e.envelope_length);
      equal(`${e.name} envelope`, toHex(sha256(sealed)), e.envelope_sha256);
      if (e.envelope) equal(`${e.name} bytes`, toHex(sealed), e.envelope);
      equal(`${e.name} opens`, toHex(env.open(member.dataKey, context, sealed)), toHex(payload));
      sealed[30]! ^= 1;
      let refused = false;
      try {
        env.open(member.dataKey, context, sealed);
      } catch {
        refused = true;
      }
      equal(`${e.name} altered`, refused, true);
    });
  }
  for (const [framed, padded] of padding.framed_to_padded) {
    equal(`padding ${framed}`, env.paddedLength(framed, padding.budget), padded);
  }
  equal("pages root", toHex(env.pagesRoot(pages.data.map(fromHex), pages.index.map(fromHex))), pages.root);
  equal("empty pages root", toHex(env.pagesRoot([], [])), pages.root_of_nothing);

  const message = new Uint8Array(100).fill(7);
  const signature = ed25519.sign(message, member.memberSeed);
  equal("signature", ed25519.verify(signature, message, member.memberPub), true);
  message[0] = 8;
  equal("altered signature", ed25519.verify(signature, message, member.memberPub), false);

  for (const r of fixtures.http.requests) {
    attempt(`${r.method} ${r.uri}`, () => {
      const headers = signRequest(r.role === "admin" ? admin.adminSeed : member.memberSeed, {
        method: r.method,
        uri: r.uri,
        ...(r.body === null ? {} : { body: fromHex(r.body) }),
        created: r.created,
        expires: r.expires,
        nonce: fromHex(r.nonce),
        role: r.role,
      });
      equal(`${r.method} digest`, headers["content-digest"] ?? null, r["content-digest"]);
      equal(`${r.method} input`, headers["signature-input"], r["signature-input"]);
      equal(`${r.method} signature`, headers["signature"], r["signature"]);
    });
  }
  for (const { name, value, hex } of fixtures.http.messages) {
    attempt(name, () => equal(name, toHex(encode(untyped(value))), hex));
  }
  return { passed, failed };
}
