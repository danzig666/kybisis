// That a test which cannot begin leaves nothing running.

import assert from "node:assert/strict";
import { mkdtempSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";

import { browsers } from "./browsers.ts";

const own = mkdtempSync(join(tmpdir(), "kybisis-start-"));
after(() => rmSync(own, { recursive: true, force: true, maxRetries: 5 }));

const chrome = browsers.find((b) => b.name === "chrome");
test("a Chrome that cannot load the extension is closed again", { skip: !chrome, timeout: 30_000 }, async () => {
  // Where `tmpdir` looks, on every system.
  process.env.TMPDIR = process.env.TEMP = process.env.TMP = own;
  await assert.rejects(chrome!.start(join(own, "none")), /loadUnpacked/);
  // On Windows it could not be deleted while Chrome was using it.
  assert.deepEqual(readdirSync(own).filter((name) => name.startsWith("kybisis-chrome-")), []);
});
