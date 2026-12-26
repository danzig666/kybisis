import assert from "node:assert/strict";
import { after, before, test } from "node:test";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

import { exportContent, importContent, openExport, previewImport } from "../src/export.ts";
import { newDevice, read, show, type Met } from "../src/relay.ts";
import { Cancelled, SyncError, type Host } from "../src/service.ts";
import { Session } from "../src/session.ts";
import { webHost } from "../src/web.ts";
import { Flaky, Server, names, notes, put, storage, text } from "./server.ts";

let server: Server;
before(async () => void (server = await Server.start()));
after(() => server.stop());

const local = (host: Host = webHost) => Session.open(host, storage()(), "test");

/** Both sides agree, after their users compared the values. */
async function agree(a: Session, giving: Met, b: Session, delivery: Uint8Array, taking: Met): Promise<boolean> {
  assert.equal(giving.value, taking.value);
  assert.match(giving.value, /^[0-9]{3} [0-9]{3}$/);
  const [done] = await Promise.all([giving.give(a), taking.take(b, delivery, true)]);
  return done;
}

for (const typed of [false, true]) {
  for (const shows of ["the vault", "the new device"]) {
    test(`${shows} shows the code, and ${typed ? "its digits are typed" : "its link is read"}`, async () => {
      const [a, b] = [await server.create("a"), await local(new Flaky())];
      await put(a, "1", "from a");
      await put(b, "2", "from b");
      await a.sync();
      const { delivery, own } = newDevice(b, "b");
      const [first, second] = shows === "the vault" ? [a.introduce(false), own] : [own, a.introduce(false)];
      const shown = await show(webHost, server.origin, first);
      assert.match(shown.digits!, /^[0-9]{3}-[0-9]{3}-[0-9]{2,4}$/);
      const code = typed ? shown.digits!.replace(/-/g, " ") : shown.link;
      const [left, right] = await Promise.all([shown.wait(), read(webHost, code, server.origin, second)]);
      const [giving, taking] = shows === "the vault" ? [left, right] : [right, left];
      assert.deepEqual(giving.plan, { give: false });
      assert.deepEqual(taking.plan, { take: false });
      assert.equal(giving.other.name, "b");
      assert.equal(await agree(a, giving, b, delivery, taking), true);
      assert.equal(await b.sync(), "current");
      await a.sync();
      assert.equal(notes(a), notes(b));
      assert.deepEqual(names(b), ["a", "b"]);
    });
  }
}

/** Runs the Rust client and says yes to its question. */
function rustConnects(name: string, ...args: string[]) {
  const child = server.rustProcess(name, "connect", ...args);
  let output = "";
  let changed = () => {};
  child.stdout!.on("data", (part) => {
    output += part;
    changed();
  });
  child.stderr!.on("data", (part) => (output += part));
  const until = async (pattern: RegExp) => {
    for (;;) {
      const found = pattern.exec(output);
      if (found) return found[1]!;
      await new Promise<void>((resolve, reject) => {
        changed = resolve;
        child.once("exit", () => reject(new Error(output)));
      });
    }
  };
  const ended = new Promise<number | null>((resolve) => child.once("close", resolve));
  return { until, ended, yes: () => child.stdin!.end("y\n") };
}

test("the Rust client joins with a link, and shows digits to a new device", async () => {
  const a = await server.create("web");
  await put(a, "1", "hello");
  await a.sync();
  const shown = await show(webHost, server.origin, a.introduce(true));
  const rust = rustConnects("r", shown.link, "--app", "test", "--name", "rust");
  const met = await shown.wait();
  assert.equal(await rust.until(/the same number: ([0-9 ]+)/).then((v) => v.trim()), met.value);
  rust.yes();
  assert.equal(await met.give(a), true);
  assert.equal(await rust.ended, 0);

  const b = await local();
  const { delivery, own } = newDevice(b, "b");
  const other = rustConnects("r");
  const digits = await other.until(/connect ([0-9-]{8,12}) --relay/);
  const reading = await read(webHost, digits, server.origin, own);
  assert.equal(await other.until(/the same number: ([0-9 ]+)/).then((v) => v.trim()), reading.value);
  other.yes();
  await reading.take(b, delivery, true);
  assert.equal(await other.ended, 0);
  assert.equal(await b.sync(), "current");
  assert.equal(text(b, "1"), "hello");
  assert.deepEqual(names(b), ["b", "rust", "web"]);
});

const refusal = (pattern: RegExp) => (e: unknown) =>
  e instanceof SyncError && e.problem === "invalid" && pattern.test(e.message);

test("nothing is shared unless both agree", async () => {
  const [a, b] = [await server.create("a"), await local()];
  const { delivery, own } = newDevice(b, "b");
  const shown = await show(webHost, server.origin, a.introduce(false));
  const [giving, taking] = await Promise.all([shown.wait(), read(webHost, shown.link, undefined, own)]);
  await taking.decline();
  await assert.rejects(giving.give(a), refusal(/declined/));
  await assert.rejects(taking.take(b, delivery, true), refusal(/expired|stopped/));
  assert.equal(b.isConnected, false);
  assert.deepEqual(names(a), ["a"]);
  await assert.rejects(read(webHost, shown.link, undefined, own), SyncError);
});

test("wrong digits end the invitation", async () => {
  const [a, b] = [await server.create("a"), await local()];
  const { own } = newDevice(b, "b");
  const shown = await show(webHost, server.origin, a.introduce(false));
  const digits = shown.digits!.replace(/-/g, "");
  const wrong = digits.slice(0, -1) + String((Number(digits.slice(-1)) + 1) % 10);
  const waiting = assert.rejects(shown.wait(), refusal(/not the same/));
  await assert.rejects(read(webHost, wrong, server.origin, own), refusal(/not the same/));
  await waiting;
  await assert.rejects(read(webHost, digits, server.origin, own), refusal(/expired|used/));
  await assert.rejects(read(webHost, digits, undefined, own), refusal(/relay/));
  await assert.rejects(read(webHost, "12", server.origin, own), refusal(/not digits/));
  await assert.rejects(read(webHost, `${server.origin}/c#connect=abc`, undefined, own), refusal(/not a link/));
});

test("closing the screen ends the wait at once", async () => {
  const a = await server.create("a");
  const closed = new AbortController();
  const shown = await show(webHost, server.origin, a.introduce(false), closed.signal);
  const waiting = assert.rejects(shown.wait(), Cancelled);
  const begun = Date.now();
  setTimeout(() => closed.abort(), 100);
  await waiting;
  assert.ok(Date.now() - begun < 2000);
  const { own } = newDevice(await local(), "b");
  await assert.rejects(read(webHost, shown.link, undefined, own), refusal(/expired/));
});

test("a connection that keeps failing does not stop it", async (t) => {
  // The relay limits how many attempts one address may make, so this one is not shared.
  const own = await Server.start();
  t.after(() => own.stop());
  const host = new Flaky();
  const [a, b] = [await own.create("a"), await local()];
  host.lose = (n) => (n % 3 === 0 ? "before" : n % 4 === 0 ? "after" : undefined);
  const { delivery, own: self } = newDevice(b, "b");
  const shown = await show(host, own.origin, a.introduce(false));
  const [giving, taking] = await Promise.all([shown.wait(), read(host, shown.digits!, own.origin, self)]);
  assert.equal(await agree(a, giving, b, delivery, taking), true);
  assert.equal(await b.sync(), "current");
  assert.ok(host.lost > 5);
});

test("two new devices make one vault over a connection that keeps failing", async () => {
  const open = await Server.start('create = "open"');
  try {
    // At the same time, because most of this is waiting before the next attempt.
    await Promise.all([0, 1, 2, 3].map(async (phase) => {
      const host = new Flaky();
      host.lose = (n) => ((n + phase) % 3 === 0 ? "before" : (n + phase) % 4 === 0 ? "after" : undefined);
      const [a, b] = [await local(), await local(host)];
      const [taker, maker] = [newDevice(a, "a"), newDevice(b, "b")];
      const shown = await show(webHost, open.origin, taker.own);
      const [taking, making] = await Promise.all([shown.wait(), read(host, shown.link, undefined, maker.own)]);
      assert.deepEqual(making.plan, { give: false, makes: true });
      const [done] = await Promise.all([making.give(b, maker.delivery), taking.take(a, taker.delivery, true)]);
      assert.equal(done, true);
      assert.ok(host.lost > 5);
      assert.equal(await a.sync(), "current");
      assert.deepEqual([names(a).sort(), a.device.place.isAdmin, b.device.place.isAdmin], [["a", "b"], false, true]);
    }));
  } finally {
    await open.stop();
  }
});

test("a vault that the service refuses only at the second attempt leaves nothing behind", async (t) => {
  const own = await Server.start('create = "open"', "open_vaults = 1");
  t.after(() => own.stop());
  let attempts = 0;
  const host: Host = {
    ...webHost,
    async request(request) {
      if (request.method === "POST" && request.url.includes("/v1/vaults/") && attempts++ === 0) {
        // Someone else takes the last place meanwhile.
        const other = await local();
        await other.found(own.origin, "x", other.random(32));
        throw new Error("the connection failed");
      }
      return webHost.request(request);
    },
  };
  const [a, b] = [await local(), await local(host)];
  await put(b, "1", "mine");
  const [taker, maker] = [newDevice(a, "a"), newDevice(b, "b")];
  const shown = await show(webHost, own.origin, taker.own);
  const [taking, making] = await Promise.all([shown.wait(), read(host, shown.link, undefined, maker.own)]);
  const [made, taken] = await Promise.allSettled([
    making.give(b, maker.delivery),
    taking.take(a, taker.delivery, true),
  ]);
  assert.equal(attempts, 2);
  assert.equal((made as PromiseRejectedResult).reason.failure.code, "not_allowed");
  assert.equal((taken as PromiseRejectedResult).reason.reason, "declined");
  assert.ok(a.isFree && b.isFree);
  assert.equal(text(b, "1"), "mine");
});

test("an address that made many vaults is told at once, as often as it tries", async (t) => {
  const own = await Server.start('create = "open"');
  t.after(() => own.stop());
  for (let n = 0; n < 9; n++) {
    const session = await local();
    await session.found(own.origin, "x", session.random(32));
  }
  // The answer to the last one gets lost. Its keys must not, and asking again must work: this
  // device would otherwise take the refusal to mean that there is no vault.
  const host = new Flaky();
  let answers = 0;
  host.lose = (_, method, path) =>
    method === "POST" && path.startsWith("/v1/vaults/") && answers++ === 0 ? "after" : undefined;
  const last = await local(host);
  await assert.rejects(last.found(own.origin, "x", last.random(32)), { problem: "offline" });
  assert.equal(last.isFree, false);
  assert.equal(await last.sync(), "current");
  assert.equal(answers, 2);
  const [a, b] = [await local(), await local()];
  for (const attempt of [1, 2]) {
    const [taker, maker] = [newDevice(a, "a"), newDevice(b, "b")];
    const shown = await show(webHost, own.origin, taker.own);
    const [taking, making] = await Promise.all([shown.wait(), read(webHost, shown.link, undefined, maker.own)]);
    const start = performance.now();
    const [made] = await Promise.allSettled([
      making.give(b, maker.delivery),
      taking.take(a, taker.delivery, true),
    ]);
    assert.equal((made as PromiseRejectedResult).reason.failure.code, "rate_limited", `attempt ${attempt}`);
    assert.ok(performance.now() - start < 4000);
    assert.ok(a.isFree && b.isFree);
  }
});

test("each implementation imports what the other exports", async () => {
  const a = await server.create("a");
  await put(a, "1", "one");
  await put(a, "2", "two");
  await put(a, "gone", "deleted later");
  await a.edit((replica, _, id) => replica.delete("notes", "gone", id()));
  const { file, passphrase } = await exportContent(a);
  assert.match(passphrase, /^([0-9A-Z]{4}-){6}[0-9A-Z]{4}$/);
  const path = join(server.dir, "from-web.age");
  writeFileSync(path, file);

  await server.rust("x", "create", await server.link(), "--app", "test", "--name", "x");
  process.env.KYBISIS_PASSPHRASE = passphrase;
  const child = server.rustProcess("x", "import", path);
  let said = "";
  child.stdout!.on("data", (d) => (said += d));
  child.stderr!.on("data", (d) => (said += d));
  child.stdin!.end(`${passphrase}\ny\n`);
  assert.equal(await new Promise((r) => child.once("close", r)), 0, said);
  assert.match(await server.rust("x", "list", "notes"), /one[^]*two/);

  await server.rust("x", "put", "notes", "3", "text=three");
  const back = join(server.dir, "from-rust.age");
  const words = await server.rust("x", "export", back);
  const secret = /([0-9A-Z]{4}-){6}[0-9A-Z]{4}/.exec(words)![0];
  const b = await local();
  await put(b, "1", "mine");
  await put(b, "gone", "still here");
  await assert.rejects(openExport(new Uint8Array(readFileSync(back)), "wrong"), refusal(/does not open/));
  const archive = await openExport(new Uint8Array(readFileSync(back)), secret.toLowerCase().replace(/-/g, " "));
  const plan = previewImport(b.device.client.replica, "test", archive);
  assert.deepEqual([plan.added.length, plan.different.length, plan.same], [2, 1, 0]);
  await importContent(b, archive, false);
  assert.deepEqual([text(b, "1"), text(b, "2"), text(b, "3"), text(b, "gone")], ["mine", "two", "three", "still here"]);
  await importContent(b, archive, true);
  assert.equal(text(b, "1"), "one");
  const again = await importContent(b, archive, true);
  assert.deepEqual([again.added.length, again.different.length, again.same], [0, 0, 3]);
  assert.throws(() => previewImport(b.device.client.replica, "other", archive), /the export is from/);
});
