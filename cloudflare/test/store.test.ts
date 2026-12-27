// What the service forgets, and when. Here in Node, because Cloudflare's program has no clock to turn.

import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { DatabaseSync, type SQLInputValue } from "node:sqlite";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { build } from "esbuild";

import { concat, type Bytes } from "../../js/src/bytes.ts";

const src = fileURLToPath(new URL("../src/", import.meta.url));
const { outputFiles } = await build({
  stdin: { contents: 'export * from "./store.ts"; export * from "./relay.ts";', resolveDir: src },
  bundle: true, write: false, format: "esm", platform: "node", loader: { ".sql": "text" },
});
/** Without types: `src` is checked against those of Cloudflare, and this against those of Node. */
const { Database, Store, Relay, spend } = (await import(
  `data:text/javascript;base64,${Buffer.from(outputFiles[0]!.contents).toString("base64")}`
)) as Record<string, any>;

const [MINUTE, HOUR, DAY] = [60_000, 3_600_000, 86_400_000];
const random = (n: number): Bytes => new Uint8Array(randomBytes(n));

function open() {
  const db = new DatabaseSync(":memory:");
  /** Like the one of a Durable Object. */
  const sql = {
    databaseSize: 0,
    exec(query: string, ...params: SQLInputValue[]) {
      const buffer = (v: unknown) => (v instanceof Uint8Array ? v.slice().buffer : v);
      // Node before 26 knows neither buffers nor parameters with numbers.
      const given = params.map((p) => ((p as unknown) instanceof ArrayBuffer ? new Uint8Array(p as unknown as ArrayBuffer) : p));
      const order: number[] = [];
      const plain = query.replace(/\?(\d+)/g, (_, n: string) => (order.push(Number(n) - 1), "?"));
      const values = order.length > 0 ? order.map((n) => given[n]!) : given;
      let rows: object[] = [];
      if (params.length === 0 && query.includes(";")) db.exec(query);
      else {
        const found = db.prepare(plain).all(...values) as object[];
        rows = found.map((row) => Object.fromEntries(Object.entries(row).map(([k, v]) => [k, buffer(v)])));
      }
      return { toArray: () => rows, [Symbol.iterator]: () => rows[Symbol.iterator]() };
    },
  };
  const database = new Database!(sql);
  const count = (table: string): number => database.one(`SELECT count(*) AS n FROM ${table}`)!.n;
  return { db: database, count, store: new Store(database, { defaultMib: 1, openVaults: 100 }, random) };
}

/** Sweeps until there is nothing left to do, as the alarm does. */
function clean(store: any, now: number) {
  let n = 0;
  while (store.sweep(now)) assert.ok(++n < 100, "it never ends");
}

function vault(store: any, now: number) {
  const id = concat(new Uint8Array(4), random(12));
  const first = concat(new Uint8Array(8), random(8));
  const snapshot = random(16);
  store.create(id, {
    adminPub: random(32), memberPub: random(32), cursor: first, snapshot, manifest: random(50), roster: random(50),
    authorization: undefined,
  }, now);
  return { id, first, snapshot };
}

test("nothing to do means no alarm", () => {
  const { store } = open();
  const now = Date.now();
  clean(store, now);
  vault(store, now);
  assert.equal(store.nextSweep(), undefined);
});

test("receipts, uploads, links, exchanges and budgets go when their time is over", () => {
  const { db, count, store } = open();
  const relay = new Relay(db);
  const now = Date.now();
  const { id, first, snapshot } = vault(store, now);
  const { receipt, head } = store.append(id, { opId: random(16), after: first, batch: random(100) }, random(8), now);
  assert.ok(receipt);
  const upload = random(16);
  store.beginUpload(id, { snapshot: upload, previous: snapshot, through: head, bytes: 100_000 }, now);
  for (let n = 0; n < 70; n++) store.putPage(id, upload, 0, n, random(100));
  store.authorize(random(16), now + 15 * MINUTE);
  const { session } = relay.open(random(16), random(16), true, random(16), now);
  relay.send(session, "display", 0, random(10));
  spend!(db, "calls", "192.0.2.1", now);

  const counts = () => ["budgets", "exchanges", "messages", "authorizations", "pages", "receipts"].map(count);
  const all = counts();
  assert.ok(all.every((n) => n > 0), all.join());
  assert.ok(store.nextSweep() > now);
  clean(store, now);
  assert.deepEqual(counts(), all);
  const pages = count("pages") - 70;
  clean(store, now + 10 * MINUTE);
  assert.deepEqual(counts(), [0, 0, 0, 1, 70 + pages, 1]);
  assert.equal(store.nextSweep(), now + 15 * MINUTE);
  clean(store, now + 15 * MINUTE);
  assert.deepEqual(counts(), [0, 0, 0, 0, 70 + pages, 1]);
  assert.equal(store.nextSweep(), now + HOUR);
  clean(store, now + HOUR);
  assert.deepEqual(counts(), [0, 0, 0, 0, pages, 1]);
  assert.equal(store.nextSweep(), now + 30 * DAY);
  clean(store, now + 30 * DAY);
  assert.deepEqual(counts(), [0, 0, 0, 0, pages, 0]);
  assert.equal(store.nextSweep(), undefined);
  assert.equal(store.read(id, first).entries.length, 1);
});
