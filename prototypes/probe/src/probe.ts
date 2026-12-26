import "./old-engines.ts";

import { xchacha20poly1305 } from "@noble/ciphers/chacha.js";
import { ed25519, x25519 } from "@noble/curves/ed25519.js";
import { sha256 } from "@noble/hashes/sha2.js";

import cbor from "../../../spec/fixtures/cbor.json" with { type: "json" };
import connect from "../../../spec/fixtures/connect.json" with { type: "json" };
import recovery from "../../../spec/fixtures/recovery.json" with { type: "json" };
import spake2 from "../../../spec/fixtures/spake2.json" with { type: "json" };
import replica from "../../../spec/fixtures/replica.json" with { type: "json" };
import sync from "../../../spec/fixtures/sync.json" with { type: "json" };
import control from "../../../spec/fixtures/control.json" with { type: "json" };
import crypto_ from "../../../spec/fixtures/crypto.json" with { type: "json" };
import http from "../../../spec/fixtures/http.json" with { type: "json" };
import merge from "../../../spec/fixtures/merge.json" with { type: "json" };
import { runFixtures } from "../../../js/src/fixtures.ts";
import { indexedDbStore, userscriptStore, type Store } from "./store.ts";

declare const GM: any;

type Row = [name: string, result: string, ok?: boolean];

const now = () => performance.now();

/** Median of several runs in milliseconds, spending at most about a second. */
function time(run: () => void): string {
  const samples: number[] = [];
  const end = now() + 1000;
  run();
  while (samples.length < 15 && (samples.length < 3 || now() < end)) {
    const start = now();
    run();
    samples.push(now() - start);
  }
  samples.sort((a, b) => a - b);
  return `${samples[samples.length >> 1]!.toFixed(2)} ms`;
}

function engine(): Row[] {
  const rows: Row[] = [["engine", navigator.userAgent]];
  const userscript = typeof GM !== "undefined";
  rows.push(["host", userscript ? "userscript manager" : "page"]);
  rows.push(["secure context", String(isSecureContext), isSecureContext]);
  rows.push(["BigInt", typeof BigInt, typeof BigInt === "function"]);
  const random = typeof crypto !== "undefined" && typeof crypto.getRandomValues === "function";
  rows.push(["secure random", String(random), random]);
  return rows;
}

function cryptography(): Row[] {
  const { passed, failed } = runFixtures({ cbor, merge, crypto: crypto_, http, control, connect, recovery, spake2, replica, sync });
  const rows: Row[] = [["fixtures", `${passed} passed, ${failed.length} failed`, failed.length === 0]];
  for (const line of failed.slice(0, 5)) rows.push(["", line, false]);

  const seed = crypto.getRandomValues(new Uint8Array(32));
  const pub = ed25519.getPublicKey(seed);
  const message = new Uint8Array(300);
  const signature = ed25519.sign(message, seed);
  rows.push(["Ed25519 sign", time(() => ed25519.sign(message, seed))]);
  rows.push(["Ed25519 verify", time(() => ed25519.verify(signature, message, pub))]);
  const other = x25519.getPublicKey(crypto.getRandomValues(new Uint8Array(32)));
  rows.push(["X25519", time(() => x25519.getSharedSecret(seed, other))]);
  const page = new Uint8Array(256 * 1024);
  const nonce = crypto.getRandomValues(new Uint8Array(24));
  const sealed = xchacha20poly1305(seed, nonce).encrypt(page);
  rows.push(["encrypt 256 KiB", time(() => xchacha20poly1305(seed, nonce).encrypt(page))]);
  rows.push(["decrypt 256 KiB", time(() => xchacha20poly1305(seed, nonce).decrypt(sealed))]);
  rows.push(["SHA-256 256 KiB", time(() => sha256(page))]);
  return rows;
}

async function storage(store: Store): Promise<Row[]> {
  const rows: Row[] = [];
  const runs = Number((await store.get("runs")) || 0) + 1;
  await store.set({ runs: String(runs) });
  // Reload, restart or cut the power, and look at this number again.
  rows.push([`${store.name} runs`, String(runs)]);
  const value = "x".repeat(4096);
  const start = now();
  for (let i = 0; i < 20; i++) await store.set({ [`k${i}`]: value + i, last: String(i) });
  rows.push([`${store.name} commit`, `${((now() - start) / 20).toFixed(2)} ms for two values`]);
  const back = (await store.get("k19")) === `${value}19` && (await store.get("last")) === "19";
  rows.push([`${store.name} reads back`, String(back), back]);
  rows.push([`${store.name} atomic`, store.atomic ? "yes" : "no, needs a write-ahead key"]);
  return rows;
}

function show(rows: Row[]) {
  // A closed shadow root keeps the page's styles and scripts out of a userscript's interface.
  const host = document.createElement("div");
  const root = host.attachShadow({ mode: "closed" });
  const table = document.createElement("table");
  table.setAttribute(
    "style",
    "position:relative;z-index:99999;font:16px/1.5 monospace;background:#111;color:#eee",
  );
  for (const [name, result, ok] of rows) {
    const row = table.insertRow();
    row.insertCell().textContent = ok === false ? "✗" : ok ? "✓" : "";
    row.insertCell().textContent = name;
    row.insertCell().textContent = result;
  }
  root.appendChild(table);
  document.body.appendChild(host);
}

async function main() {
  const rows = engine();
  const attempt = async (name: string, run: () => Row[] | Promise<Row[]>) => {
    try {
      rows.push(...(await run()));
    } catch (error) {
      rows.push([name, String(error), false]);
    }
  };
  await attempt("cryptography", cryptography);
  await attempt("storage", async () =>
    storage(typeof GM !== "undefined" ? userscriptStore() : await indexedDbStore()),
  );
  show(rows);
  (globalThis as any).kybisisProbe = rows;
}

void main();
