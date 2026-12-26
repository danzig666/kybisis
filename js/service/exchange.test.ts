import assert from "node:assert/strict";
import { after, before, test } from "node:test";

import { toHex } from "../src/bytes.ts";
import { toText } from "../src/http.ts";
import { newRecovery, readSheet, recover } from "../src/members.ts";
import { SyncError } from "../src/service.ts";
import { Session } from "../src/session.ts";
import { webHost } from "../src/web.ts";
import { Flaky, Server, fields, insist, names, notes, put, storage, text } from "./server.ts";

let server: Server;
before(async () => void (server = await Server.start()));
after(() => server.stop());

const offline = (error: unknown) => error instanceof SyncError && error.problem === "offline";

test("both implementations read, write and compact one vault", async () => {
  const a = await server.create("web");
  await put(a, "1", "from TypeScript");
  assert.equal(await a.sync(), "current");
  const sheet = await newRecovery(a);
  await server.rust("b", "recover", sheet.link, "--name", "rust");
  assert.match(await server.rust("b", "get", "notes", "1"), /from TypeScript/);
  await server.rust("b", "put", "notes", "2", "text=from Rust");
  await server.rust("b", "sync");
  assert.equal(await a.sync(), "current");
  assert.equal(text(a, "2"), "from Rust");
  assert.deepEqual(names(a), ["rust", "web"]);

  // Each reads a snapshot that the other made.
  assert.equal(await a.exclusive(() => a.compact()), true);
  await server.rust("c", "recover", sheet.link, "--name", "second rust");
  assert.match(await server.rust("c", "list", "notes"), /from TypeScript[^]*from Rust/);
  await server.rust("c", "put", "notes", "3", "text=before the snapshot");
  await server.rust("c", "sync");
  await server.rust("c", "compact");
  const d = await server.add(a, "second web");
  assert.equal(await d.sync(), "current");
  assert.equal(text(d, "3"), "before the snapshot");
  await a.sync();
  assert.equal(notes(d), notes(a));
});

test("edits from before connecting get into the vault", async () => {
  const open = storage();
  let a = await Session.open(webHost, open(), "test");
  assert.equal(a.isConnected, false);
  for (let n = 0; n < 50; n++) await put(a, "often", `version ${n}`);
  await put(a, "1", "before");
  await assert.rejects(a.sync(), (e: SyncError) => e.problem === "not connected");
  a = await Session.open(webHost, open(), "test");
  assert.equal(text(a, "often"), "version 49");
  assert.equal(a.device.client.replica.state.outbox.length, 2);
  await a.create(await server.link(), "a");
  await assert.rejects(a.create(await server.link(), "a"), /connected already/);
  assert.equal(await a.sync(), "current");

  // One device brings what it has, and the other takes what is there.
  const b = await Session.open(webHost, storage()(), "test");
  await put(b, "2", "from b");
  const other = await server.add(a, "c");
  await other.sync();
  assert.equal(text(other, "1"), "before");
  await other.leave();
  assert.equal(text(other, "1"), "before");
  assert.equal(other.isConnected, false);
  await put(other, "3", "after leaving");

  const sheet = await newRecovery(a);
  await recover(b, readSheet(sheet.link), "b");
  await recover(other, readSheet(sheet.code, server.origin), "c again", { merge: false });
  await b.sync();
  await other.sync();
  await a.sync();
  assert.equal(text(other, "3"), undefined);
  assert.equal(text(a, "2"), "from b");
  assert.equal(notes(a), notes(b));
  assert.equal(notes(a), notes(other));
});

test("a link that is no good leaves everything as it was", async () => {
  const link = await server.link();
  await server.create("someone").then((s) => s.close());
  const a = await Session.open(webHost, storage()(), "test");
  await put(a, "1", "mine");
  const used = await Session.open(webHost, storage()(), "test");
  await used.create(link, "used");
  await assert.rejects(a.create(link, "a"), (e: SyncError) => e.code === "not_allowed");
  assert.equal(a.isConnected, false);
  assert.equal(text(a, "1"), "mine");
  await a.create(await server.link(), "a");
  assert.equal(await a.sync(), "current");
});

test("a lost answer does not lose a new vault", async () => {
  const [host, open] = [new Flaky(), storage()];
  host.lose = (_, method) => (method === "POST" ? "after" : undefined);
  const a = await Session.open(host, open(), "test");
  await put(a, "1", "first");
  await assert.rejects(a.create(await server.link(), "a"), offline);
  assert.equal(a.isConnected, true);
  const again = await Session.open(webHost, open(), "test");
  assert.equal(await again.sync(), "current");
  assert.equal((await again.usage()).overQuota, false);
  const b = await server.add(again, "b");
  await b.sync();
  assert.equal(text(b, "1"), "first");
});

test("a request that something on the way delivers twice counts once", async () => {
  const twice = {
    ...webHost,
    async request(request: Parameters<typeof webHost.request>[0]) {
      await webHost.request(request);
      return webHost.request(request);
    },
  };
  // Nothing but the second answer arrives, and it says that the request was used before.
  let calls = 0;
  const host = { ...webHost, request: (r: Parameters<typeof webHost.request>[0]) => (calls++ % 3 === 1 ? twice : webHost).request(r) };
  const a = await Session.open(host, storage()(), "test");
  await a.create(await server.link(), "a");
  for (let n = 0; n < 5; n++) {
    await put(a, String(n), "once");
    assert.equal(await a.sync(), "current");
  }
  assert.equal(a.device.client.replica.state.outbox.length, 0);
});

test("a batch is repeated byte for byte, also after a restart", async () => {
  const [host, open] = [new Flaky(), storage()];
  let a = await server.create("a", open(), host);
  await a.sync();
  await put(a, "1", "sent three times");
  host.lose = (_, method, path) => (method === "POST" && path.endsWith("/log") ? "after" : undefined);
  await assert.rejects(a.sync(), offline);
  await put(a, "2", "made since");
  await assert.rejects(a.sync(), offline);
  a = await Session.open(host, open(), "test");
  await assert.rejects(a.sync(), offline);
  const batches = host.log.filter((r) => r.path.endsWith("/log")).map((r) => toHex(r.body!));
  assert.equal(batches.length, 3);
  assert.equal(new Set(batches).size, 1);
  host.lose = () => undefined;
  assert.equal(await a.sync(), "current");
  assert.equal(a.device.client.replica.state.outbox.length, 0);
  const b = await server.add(a, "b");
  await b.sync();
  assert.equal(notes(b), notes(a));
});

test("a large vault arrives over a connection that keeps failing", async () => {
  const a = await server.create("a");
  for (let n = 0; n < 30; n++) await put(a, String(n), `${n} `.repeat(8000));
  await a.sync();
  await a.exclusive(() => a.compact());
  const [host, open] = [new Flaky(), storage()];
  const first = await server.add(a, "b", { host, store: open() });
  await first.close();
  // After a start it takes two requests to get anywhere: one renews the pin, the next gets a page.
  host.lose = (n) => (n % 5 < 3 ? undefined : n % 5 === 3 ? "before" : "after");
  let starts = 0;
  // Every attempt is a new start of the program.
  const b = await insist(async () => {
    starts++;
    const session = await Session.open(host, open(), "test");
    await session.sync();
    return session;
  });
  assert.ok(starts > 3, `only ${starts} starts`);
  assert.equal(notes(b), notes(a));
  const pages = host.log.filter((r) => /\/pages\//.test(r.path)).length;
  assert.ok(pages <= 3 * new Set(host.log.map((r) => r.path).filter((p) => /\/pages\//.test(p))).size, `${pages} pages read`);
});

test("a full vault keeps edits here until there is room", async () => {
  const a = await server.create("a");
  const b = await server.add(a, "b");
  for (let n = 0; n < 25; n++) {
    await a.edit((replica, time, id) => replica.put("notes", String(n), fields({ text: String(n).repeat(30_000).slice(0, 60_000) }), id(), time));
  }
  assert.equal(await a.sync(), "full");
  assert.ok(a.device.client.replica.hasUnsent());
  assert.equal(await b.sync(), "current");
  const waiting = a.wait(20);
  await new Promise((r) => setTimeout(r, 300));
  await server.command("quota", "set", `--vault=${toText(a.device.place.vault)}`, "--mib=4");
  assert.equal(await waiting, "current");
  await b.sync();
  assert.equal(notes(b), notes(a));
});

const big = (n: number) => String(n).padStart(6, "0").repeat(5_000);
const fill = (session: Session, count: number) =>
  session.edit((replica, time, id) => {
    for (let n = 0; n < count; n++) replica.put("notes", String(n), fields({ text: big(n) }), id(), time);
  });
const remove = (session: Session, ids: number[]) =>
  session.edit((replica, _, id) => {
    for (const n of ids) replica.delete("notes", String(n), id());
  });
const range = (from: number, to: number) => Array.from({ length: to - from }, (_, n) => from + n);

test("deletions go ahead of what does not fit", async () => {
  const a = await server.create("a");
  const b = await server.add(a, "b");
  await fill(a, 45);
  assert.equal(await a.sync(), "full");
  await b.sync();
  const there = [...range(0, 45)].filter((n) => text(b, String(n)) !== undefined);
  const missing = 45 - there.length;
  assert.ok(missing > 0 && missing < 30, `${missing} are missing`);
  await remove(a, there.slice(0, missing + 3));
  assert.equal(await a.sync(), "current");
  assert.equal(a.device.client.replica.state.outbox.length, 0);
  assert.equal(await b.sync(), "current");
  assert.equal(notes(b), notes(a));
  assert.equal(toText(a.device.place.vault), toText(b.device.place.vault));
});

test("an administrator makes room where not even a deletion fits", async () => {
  const a = await server.create("a");
  const quota = (mib: number) =>
    server.command("quota", "set", `--vault=${toText(a.device.place.vault)}`, `--mib=${mib}`);
  await quota(4);
  await fill(a, 90);
  assert.equal(await a.sync(), "current");
  const b = await server.add(a, "b");
  await b.sync();
  await quota(1);
  await a.exclusive(() => a.compact());
  const vault = toText(a.device.place.vault);
  const before = (await a.usage()).usedBytes;

  await remove(b, [0]);
  await put(b, "b", "from b");
  for (let n = 0; n < 2; n++) assert.equal(await b.sync(), "full");
  assert.equal(b.device.client.replica.state.outbox.length, 2);

  await put(a, "a", "from a");
  assert.equal(await a.sync(), "full");
  assert.equal(toText(a.device.place.vault), vault);
  await remove(a, [1]);
  assert.equal(await a.sync(), "full");
  const second = toText(a.device.place.vault);
  assert.notEqual(second, vault);
  assert.ok((await a.usage()).usedBytes < before);
  assert.equal(await a.sync(), "full");
  assert.equal(toText(a.device.place.vault), second, "once is enough");

  await remove(a, range(2, 85));
  assert.equal(await a.sync(), "current");
  assert.equal(await b.sync(), "current");
  await a.sync();
  assert.equal(notes(a), notes(b));
  assert.equal(text(b, "a"), "from a");
  assert.equal(text(a, "b"), "from b");
  for (const session of [a, b]) assert.equal(session.device.client.replica.state.outbox.length, 0);
  assert.equal(a.device.members.devices.length, 2);
});

test("an edit ends the wait for news, and news end it too", async () => {
  const a = await server.create("a");
  const b = await server.add(a, "b");
  await a.sync();
  await b.sync();
  const begun = Date.now();
  const waiting = a.wait(20);
  await new Promise((r) => setTimeout(r, 200));
  await put(b, "1", "news");
  await b.sync();
  assert.equal(await waiting, "current");
  assert.equal(text(a, "1"), "news");
  const second = a.wait(20);
  await new Promise((r) => setTimeout(r, 200));
  await put(a, "2", "an answer");
  assert.equal(await second, "current");
  assert.equal(a.device.client.replica.state.outbox.length, 0);
  assert.ok(Date.now() - begun < 5000);
});

test("a wait ends at any moment, also before its request is on the way", async () => {
  const a = await server.create("a");
  await a.sync();
  for (let steps = 0; steps < 40; steps++) {
    const start = performance.now();
    const waiting = a.wait(20);
    for (let n = 0; n < steps; n++) await Promise.resolve();
    if (steps % 2) await put(a, "1", `edit ${steps}`);
    else await a.sync();
    await waiting;
    const ms = performance.now() - start;
    assert.ok(ms < 3000, `${ms} ms after ${steps} steps`);
  }
});
