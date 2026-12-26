// Runs the built bundle without the library functions that arrived after Chromium 68. This does
// not replace a run on the real engine; it catches a missing polyfill before that.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";

const bundle = readFileSync(new URL("../dist/probe.js", import.meta.url), "utf8");

const NEWER = {
  "Array.prototype": ["at", "flat", "flatMap", "findLast", "findLastIndex", "toSorted", "toReversed", "with", "toSpliced"],
  "Object.getPrototypeOf(Uint8Array.prototype)": ["at", "findLast", "toSorted", "toReversed", "with"],
  "Uint8Array.prototype": ["toHex", "toBase64", "setFromHex", "setFromBase64"],
  Uint8Array: ["fromHex", "fromBase64"],
  Object: ["fromEntries", "hasOwn", "groupBy"],
  "String.prototype": ["at", "matchAll", "replaceAll", "trimStart", "trimEnd", "isWellFormed", "toWellFormed"],
  Promise: ["allSettled", "any", "withResolvers", "try"],
  // `self` is this test's global object; `globalThis` itself has to go last.
  self: ["queueMicrotask", "structuredClone", "WeakRef", "FinalizationRegistry", "AggregateError", "globalThis"],
};

async function run(remove) {
  const cells = [];
  const element = () => ({
    setAttribute() {},
    attachShadow: element,
    appendChild() {},
    insertRow: element,
    insertCell: () => cells[cells.push({}) - 1],
  });
  const values = new Map();
  const sandbox = {
    console, performance, TextEncoder, TextDecoder,
    crypto: { getRandomValues: (a) => crypto.getRandomValues(a) },
    navigator: { userAgent: "test" },
    isSecureContext: true,
    document: { createElement: element, body: element() },
    GM: {
      getValue: async (k) => values.get(k),
      setValue: async (k, v) => void values.set(k, v),
    },
  };
  sandbox.self = sandbox;
  const context = vm.createContext(sandbox);
  if (remove) {
    for (const [target, names] of Object.entries(NEWER)) {
      vm.runInContext(names.map((n) => `delete (${target}).${n};`).join(""), context);
    }
    assert.equal(vm.runInContext("typeof globalThis + typeof [].flatMap", context), "undefinedundefined");
  }
  vm.runInContext(bundle, context);
  for (let i = 0; i < 300 && !cells.length; i++) await new Promise((r) => setTimeout(r, 100));
  const text = cells.map((c) => c.textContent);
  return Array.from({ length: text.length / 3 }, (_, i) => text.slice(3 * i, 3 * i + 3));
}

for (const remove of [false, true]) {
  test(remove ? "without library functions newer than Chromium 68" : "in this engine", async () => {
    const rows = await run(remove);
    assert.ok(rows.length > 12, JSON.stringify(rows));
    assert.deepEqual(rows.filter(([mark]) => mark === "✗"), []);
  });
}
