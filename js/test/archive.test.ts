import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { Decrypter } from "age-encryption";

import { readArchive, writeArchive } from "../src/archive.ts";
import { fromHex, toHex } from "../src/bytes.ts";
import { encode } from "../src/cbor.ts";

const fixture = (name: string) => new URL(`../../spec/fixtures/${name}`, import.meta.url);
const expected = JSON.parse(readFileSync(fixture("export.json"), "utf8"));

test("the content agrees with the Rust implementation", () => {
  const { header, pages, records } = readArchive(fromHex(expected.content));
  assert.equal(header.app, expected.header.app);
  assert.equal(toHex(header.vault), expected.header.vault);
  assert.equal(header.generation, expected.header.generation);
  assert.equal(header.createdMs, expected.header.created_ms);
  const live = (id: string) => records.get(toHex(encode(["notes", id])))?.state.fields;
  assert.deepEqual(live("kept")?.get("text")?.op, { set: "hello" });
  assert.equal(live("kept")?.get("done")?.op, "clear");
  assert.equal(records.size, 2);
  assert.equal(live("deleted"), undefined);
  assert.equal(toHex(writeArchive(header, pages)), expected.content);
});

test("an incomplete archive is refused", () => {
  const whole = fromHex(expected.content);
  for (let n = 0; n < whole.length; n++) assert.throws(() => readArchive(whole.slice(0, n)));
});

// Written with the age format's own JavaScript library. The Rust client reads the same file in
// crates/client/src/archive.rs.
test("the encrypted file opens", async () => {
  const decrypter = new Decrypter();
  decrypter.addPassphrase(expected.passphrase);
  const content = await decrypter.decrypt(new Uint8Array(readFileSync(fixture("export.age"))));
  assert.equal(toHex(content), expected.content);
});
