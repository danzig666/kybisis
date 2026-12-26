import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { decode, encode } from "../src/cbor.ts";
import { toHex } from "../src/bytes.ts";
import { replayExchange, runFixtures } from "../src/fixtures.ts";
import { stored } from "./stored.ts";

const load = (name: string) =>
  JSON.parse(readFileSync(new URL(`../../spec/fixtures/${name}.json`, import.meta.url), "utf8"));

test("the shared fixtures agree with the Rust implementation", () => {
  const { passed, failed } = runFixtures({
    cbor: load("cbor"),
    merge: load("merge"),
    crypto: load("crypto"),
    http: load("http"),
    control: load("control"),
    connect: load("connect"),
    recovery: load("recovery"),
    spake2: load("spake2"),
    replica: load("replica"),
    sync: load("sync"),
  });
  assert.deepEqual(failed, []);
  assert.ok(passed > 740, `only ${passed} checks ran`);
});

test("what is stored after each step is the same device", () => {
  for (const exchange of load("sync")) assert.equal(replayExchange(exchange, stored(1)), undefined);
});

test("a wrong expectation is reported", () => {
  const crypto = load("crypto");
  crypto.keys.data_key = crypto.keys.data_key.replace(/^../, "00");
  const { failed } = runFixtures({ cbor: load("cbor"), merge: load("merge"), crypto, http: load("http"), control: load("control"), connect: load("connect"), recovery: load("recovery"), spake2: load("spake2"), replica: load("replica"), sync: load("sync") });
  assert.equal(failed.length, 1);
});

test("numbers outside the wire rules do not encode", () => {
  for (const n of [NaN, Infinity, 2 ** 53, -(2 ** 53), 1e300]) assert.throws(() => encode(n));
  assert.throws(() => encode("\ud800"));
  assert.equal(toHex(encode(-0)), "00");
});

test("accepted input of up to two bytes re-encodes to itself", () => {
  for (let n = 0; n < 0x10000; n++) {
    for (const bytes of n < 256 ? [Uint8Array.of(n), Uint8Array.of(0, n)] : [Uint8Array.of(n >> 8, n & 255)]) {
      let value;
      try {
        value = decode(bytes);
      } catch {
        continue;
      }
      assert.deepEqual(encode(value), bytes);
    }
  }
});
