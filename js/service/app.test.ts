// The interface that apps use, with the real server behind it.

import assert from "node:assert/strict";
import { after, before, test } from "node:test";

import type { Surroundings } from "../src/background.ts";
import { publicKey } from "../src/hpke.ts";
import { Kybisis, type Batch, type Options, type Status } from "../src/kybisis.ts";
import { admit } from "../src/members.ts";
import { EditError } from "../src/replica.ts";
import { MemoryStore } from "../src/store.ts";
import { webHost } from "../src/web.ts";
import { Flaky, Server, storage } from "./server.ts";

let server: Server;
before(async () => void (server = await Server.start()));
after(() => server.stop());

class Around implements Surroundings {
  visible = true;
  online = true;
  private readonly watchers = new Set<() => void>();
  isVisible = () => this.visible;
  isOnline = () => this.online;
  watch(changed: () => void) {
    this.watchers.add(changed);
    return () => void this.watchers.delete(changed);
  }
  set(change: { visible?: boolean; online?: boolean }) {
    Object.assign(this, change);
    for (const watcher of this.watchers) watcher();
  }
}

interface Film {
  title: string;
  year?: number;
  tags?: string[];
}

const opened: Kybisis[] = [];
async function open(options: Partial<Options> = {}): Promise<Kybisis> {
  const sync = await Kybisis.open({ app: "test", store: storage()(), surroundings: new Around(), isLive: true, ...options });
  opened.push(sync);
  return sync;
}
after(() => Promise.all(opened.map((s) => s.close())));

const films = (sync: Kybisis) => sync.collection<Film>("films");
const titles = (sync: Kybisis) => films(sync).list().map((f) => f.fields.title);

async function until(what: string, condition: () => boolean, ms = 5000): Promise<number> {
  const start = performance.now();
  while (!condition()) {
    if (performance.now() - start > ms) assert.fail(`not in time: ${what}`);
    await new Promise((r) => setTimeout(r, 5));
  }
  return performance.now() - start;
}

/** Two connected devices. */
async function pair(first: Partial<Options> = {}, second: Partial<Options> = {}): Promise<[Kybisis, Kybisis]> {
  const [a, b] = [await open(first), await open(second)];
  await a.session.create(await server.link(), "a");
  await a.connected();
  await join(a, b, "b");
  return [a, b];
}

async function join(a: Kybisis, b: Kybisis, name: string, merge = true) {
  const delivery = webHost.random(32);
  await b.session.join(delivery, await admit(a.session, name, publicKey(delivery), false), merge);
  await b.connected();
}

test("an app works before it is connected", async () => {
  const sync = await open();
  const favourites = films(sync);
  await favourites.put("b", { title: "Heat", year: 1995 });
  await favourites.put("a", { title: "Ran", tags: ["war", "Lear"] });
  await favourites.put("\u{1f3ac}", { title: "Film" });
  await favourites.put("\uffff", { title: "Last but one" });
  assert.deepEqual(favourites.get("a"), { id: "a", fields: { title: "Ran", tags: ["war", "Lear"] } });
  // In the order of the bytes, page by page.
  assert.deepEqual(titles(sync), ["Ran", "Heat", "Last but one", "Film"]);
  assert.deepEqual(favourites.list({ limit: 2 }).map((f) => f.id), ["a", "b"]);
  assert.deepEqual(favourites.list({ after: "b", limit: 1 }).map((f) => f.id), ["\uffff"]);
  assert.deepEqual(favourites.list({ after: "aa" }).map((f) => f.id), ["b", "\uffff", "\u{1f3ac}"]);
  assert.deepEqual(favourites.list({ after: "\u{1f3ad}" }), []);

  await favourites.patch("b", { year: 1996 });
  await favourites.clearField("a", "tags");
  assert.deepEqual(favourites.get("b")?.fields, { title: "Heat", year: 1996 });
  assert.deepEqual(favourites.get("a")?.fields, { title: "Ran" });
  await favourites.delete("a");
  assert.equal(favourites.get("a"), undefined);
  const problem = (expected: string) => (e: unknown) => e instanceof EditError && e.problem === expected;
  await assert.rejects(favourites.patch("a", { year: 1 }), problem("not live"));
  await assert.rejects(favourites.patch("never", { year: 1 }), problem("not live"));
  await assert.rejects(favourites.recreate("b", { title: "x" }), problem("not deleted"));
  await favourites.recreate("a", { title: "Ran again" });
  await assert.rejects(favourites.put("c", { title: new Date() as unknown as string }), problem("unencodable"));
  await assert.rejects(favourites.put("c", { title: undefined as unknown as string }), problem("unencodable"));
  await assert.rejects(favourites.put("c", { title: "x".repeat(70_000) }), problem("too large"));
  assert.equal(favourites.get("c"), undefined);

  const odd = JSON.parse('{"__proto__": {"x": 1}, "constructor": [null, 1.5, -3, true]}');
  await sync.collection("odd").put("1", odd);
  assert.deepEqual(Object.keys(sync.collection("odd").get("1")!.fields).sort(), ["__proto__", "constructor"]);
  assert.equal(({} as { x?: number }).x, undefined);

  const { status } = sync;
  assert.equal(status.state, "local");
  assert.ok(status.pending > 0);
  assert.deepEqual(await sync.storageUsage(), { connected: false });
  assert.deepEqual(sync.devices(), []);
});

test("a batch is stored whole or not at all", async () => {
  const sync = await open();
  await assert.rejects(
    sync.batch((b) => b.put("films", "1", { title: "one" }).delete("films", "none")),
    EditError,
  );
  assert.deepEqual(titles(sync), []);
  assert.equal(sync.recent().length, 0);
  let calls = 0;
  await sync.batch((b) => {
    calls++;
    b.put("films", "1", { title: "one" }).put("films", "2", { title: "two" }).patch("films", "1", { year: 1 });
  });
  assert.equal(calls, 1);
  assert.deepEqual(films(sync).get("1")?.fields, { title: "one", year: 1 });
  assert.equal(sync.recent().length, 1);
  await sync.undo();
  assert.deepEqual(titles(sync), []);
});

test("subscribers hear of changes to their collection only", async () => {
  const sync = await open();
  const [seen, others]: [string[][], number[]] = [[], []];
  const end = films(sync).subscribe((items) => seen.push(items.map((i) => i.fields.title)));
  sync.collection("others").subscribe((items) => others.push(items.length));
  await until("the first call", () => seen.length === 1);
  await films(sync).put("1", { title: "one" });
  const kept = films(sync).get("1");
  await films(sync).put("2", { title: "two" });
  await until("both", () => seen.at(-1)?.length === 2);
  assert.equal(films(sync).get("1"), kept);
  const calls = seen.length;
  // The same values again are no change that a list would show.
  await films(sync).put("2", { title: "two" });
  await new Promise((r) => setTimeout(r, 30));
  assert.equal(seen.length, calls);
  end();
  await films(sync).put("3", { title: "three" });
  await new Promise((r) => setTimeout(r, 30));
  assert.equal(seen.length, calls);
  assert.deepEqual(others, [0]);
});

test("every kind of edit can be taken back, and that too", async () => {
  const sync = await open();
  const favourites = films(sync);
  const now = () => JSON.stringify(favourites.list());
  const steps: (() => Promise<void>)[] = [
    () => favourites.put("1", { title: "one", year: 1 }),
    () => favourites.patch("1", { title: "uno" }),
    () => favourites.put("1", { title: "eins", tags: ["new"] }),
    () => favourites.clearField("1", "year"),
    () => favourites.delete("1"),
    () => favourites.recreate("1", { title: "again" }),
  ];
  for (const step of steps) {
    const earlier = now();
    await step();
    const later = now();
    await sync.undo();
    assert.equal(now(), earlier);
    await sync.undo();
    assert.equal(now(), later);
  }
  // An older step, after others.
  await favourites.put("2", { title: "two", year: 2 });
  const { id } = sync.recent(1)[0]!;
  await favourites.put("3", { title: "three" });
  await sync.undo(id);
  assert.deepEqual(titles(sync), ["again", "three"]);
  await assert.rejects(sync.undo("ff"), /nothing to undo/);
});

test("an earlier time can be restored, all of it or in part, on every device", async () => {
  const again = storage();
  const a = await open({ store: again() });
  await a.batch((b) => {
    for (const id of ["changed", "deleted", "other"]) b.put("films", id, { title: "good", year: 1 });
  });
  assert.deepEqual(a.points(), []);
  await a.session.create(await server.link(), "a");
  await a.connected();
  const b = await open();
  await join(a, b, "b");
  await until("the films", () => films(b).list().length === 3);
  await films(b).put("changed", { title: "bad" });
  await films(b).put("other", { title: "better" });
  await films(b).delete("deleted");
  await films(b).put("new", { title: "bad" });
  await until("the damage", () => titles(a).join() === "bad,bad,better");

  const point = a.points()[a.points().length - 1]!;
  assert.equal(point.why, "connect");
  const all = a.differences(point.id);
  assert.deepEqual(all.map((d) => d.id), ["changed", "deleted", "new", "other"]);
  assert.deepEqual(all[0], {
    collection: "films", id: "changed", then: { title: "good", year: 1 }, now: { title: "bad", year: 1 },
  });
  assert.deepEqual([all[1]!.now, all[2]!.then], [undefined, undefined]);
  assert.equal(await a.restore(point.id, all.filter((d) => d.id !== "other")), 3);
  for (const sync of [a, b]) await until("the restored films", () => titles(sync).join() === "good,good,better");
  await assert.rejects(a.restore(1), /no such restore point/);

  // Both ways to take it back.
  await a.undo();
  assert.deepEqual(titles(a), ["bad", "bad", "better"]);
  await a.undo();
  await a.close();
  const later = await open({ store: again() });
  assert.deepEqual(titles(later), ["good", "good", "better"]);
  const last = later.points().filter((p) => p.why === "restore")[0]!;
  assert.equal(await later.restore(last.id), 3);
  await until("what was there", () => titles(b).join() === "bad,bad,better");
  await later.forgetPoints();
  assert.deepEqual(later.points(), []);
});

test("what connecting replaced can be restored everywhere", async () => {
  const again = storage();
  const [a, b] = [await open(), await open({ store: again() })];
  await films(a).put("a", { title: "from a" });
  await a.session.create(await server.link(), "a");
  await a.connected();
  await films(b).put("b1", { title: "from b" });
  await films(b).put("b2", { title: "from b, too" });
  assert.ok(b.isRestorable);
  await join(a, b, "b", false);
  await until("the vault's films", () => titles(b).join() === "from a");
  await b.close();
  const later = await open({ store: again() });
  assert.deepEqual(titles(later), ["from a"]);
  const point = later.points().find((p) => p.why === "connect")!;
  const mine = later.differences(point.id).filter((d) => d.then);
  assert.deepEqual(mine.map((d) => d.id), ["b1", "b2"]);
  await later.restore(point.id, mine);
  for (const sync of [a, later]) {
    await until("all films", () => titles(sync).join() === "from a,from b,from b, too");
  }
  // Nothing to import is nothing to restore either.
  const { file, passphrase } = await later.export();
  const points = later.points();
  await (await later.previewImport(file, passphrase)).apply(true);
  assert.deepEqual(later.points(), points);
});

test("the history has a limit and survives a restart", async () => {
  const again = storage();
  const sync = await open({ store: again() });
  for (let n = 0; n < 130; n++) await films(sync).put(String(n), { title: `film ${n}` });
  const recent = sync.recent();
  assert.equal(recent.length, 100);
  await sync.close();
  const later = await open({ store: again() });
  assert.deepEqual(later.recent(), recent);
  // One that takes more than there is room for stays without its changes, and the others stay.
  await later.batch((b) => {
    for (let n = 0; n < 40; n++) b.put("films", `large ${n}`, { title: "x".repeat(6000) });
  });
  assert.deepEqual(later.recent().map((r) => r.changes.length), [0, ...Array.from({ length: 99 }, () => 1)]);
});

test("devices show each other's edits while they are open", async () => {
  const [a, b] = await pair();
  await films(a).put("1", { title: "one" });
  let slowest = 0;
  for (let n = 0; n < 12; n++) {
    const [from, to] = n % 2 ? [a, b] : [b, a];
    await films(from).put("live", { title: `edit ${n}` });
    slowest = Math.max(slowest, await until("the edit", () => films(to).get("live")?.fields.title === `edit ${n}`));
  }
  assert.ok(slowest < 2000, `${slowest} ms`);
  await until("nothing pending", () => a.status.pending === 0 && b.status.pending === 0);
  assert.equal(a.status.state, "current");
  assert.deepEqual([a.status.isAdmin, b.status.isAdmin], [true, false]);
  assert.ok(Math.abs(b.status.syncedMs! - Date.now()) < 60_000);
  assert.deepEqual(a.devices().map((d) => [d.name, d.isThis, d.isAdmin]), [["a", true, true], ["b", false, false]]);
  const usage = await b.storageUsage();
  assert.ok(usage.connected && usage.usedBytes > 0 && !usage.overQuota);

  await a.removeDevice(a.devices()[1]!.key);
  await until("it notices", () => b.status.state === "removed");
  await films(b).put("mine", { title: "still works" });
  assert.equal(films(b).get("mine")?.fields.title, "still works");
  assert.deepEqual(b.devices(), []);
  await b.disconnect();
  assert.equal(b.status.state, "local");
  assert.ok(films(b).list().length > 1);
});

test("an edit that lost is kept, and can be brought back", async () => {
  const away = new Around();
  const flaky = new Flaky();
  const [a, b] = await pair({}, { host: flaky, surroundings: away });
  await films(a).put("1", { title: "first", year: 1 });
  await films(a).put("2", { title: "second" });
  await until("both", () => titles(b).length === 2);
  flaky.lose = () => "before";
  await films(b).patch("1", { title: "written offline" });
  await films(b).patch("2", { title: "of no use" });
  await films(b).put("3", { title: "new" });
  // Each device knows the service's clock only as exactly as its answers were fast.
  await new Promise((r) => setTimeout(r, 1000));
  await films(a).put("1", { title: "written later", year: 5 });
  await films(a).delete("2");
  await until("a has sent it", () => a.status.pending === 0);
  assert.equal(films(b).get("1")?.fields.title, "written offline");
  flaky.lose = () => undefined;
  assert.equal((await b.sync()).state, "current");
  assert.deepEqual(films(b).list().map((f) => f.fields), [{ title: "written later", year: 5 }, { title: "new" }]);
  const lost = b.recent().filter((r) => r.why === "replaced").flatMap((r) => r.changes);
  assert.deepEqual(lost, [
    { collection: "films", id: "1", before: { title: "written offline" }, after: { title: "written later" } },
    { collection: "films", id: "2", before: { title: "of no use" }, after: undefined },
  ]);
  assert.ok(a.recent().every((r) => r.why === "edited"));
  const { id } = b.recent().find((r) => r.why === "replaced")!;
  await b.undo(id);
  await until("it is back everywhere", () => titles(a).join() === "written offline,of no use,new");
  assert.equal(films(a).get("1")?.fields.year, 5);
});

test("the status says what is wrong, and it resolves by itself", async () => {
  const own = await Server.start();
  try {
    const around = new Around();
    const sync = await open({ surroundings: around });
    const states: Status["state"][] = [];
    sync.onStatus((s) => states.push(s.state));
    await sync.session.create(await own.link(), "x");
    await sync.connected();
    const usage = await sync.storageUsage();
    await own.pause();
    await until("it notices", () => sync.status.state === "unavailable");
    await films(sync).put("1", { title: "offline" });
    assert.equal(sync.status.pending, 1);
    around.set({ online: false });
    await until("offline", () => sync.status.state === "offline");
    assert.deepEqual(await sync.storageUsage(), usage);
    await own.resume();
    around.set({ online: true });
    await until("it recovers", () => sync.status.state === "current" && sync.status.pending === 0, 20_000);
    assert.equal(states[0], "local");
    assert.ok(states.includes("syncing"));
  } finally {
    await own.stop();
  }
});

test("an app that is not live asks when it opens, comes back or changes something", async () => {
  const around = new Around();
  const host = new Flaky();
  const [a, b] = await pair({ host, surroundings: around, isLive: false });
  await until("it rests", () => a.status.state === "current" && a.status.pending === 0);
  await new Promise((r) => setTimeout(r, 300));
  const before = host.log.length;
  await films(b).put("1", { title: "one" });
  await new Promise((r) => setTimeout(r, 500));
  around.set({ visible: false });
  await new Promise((r) => setTimeout(r, 200));
  assert.equal(host.log.length, before);
  assert.deepEqual(titles(a), []);
  around.set({ visible: true });
  await until("it came back", () => titles(a).length === 1);
  await films(b).put("2", { title: "two" });
  await until("it is sent", () => b.status.pending === 0);
  await films(a).put("3", { title: "three" });
  await until("it changed something", () => titles(a).length === 3 && titles(b).length === 3);
  await new Promise((r) => setTimeout(r, 300));
  assert.ok(host.log.length - before <= 4, `${host.log.length - before} requests`);
});

test("nobody waits for news in a page that is hidden, but edits are sent", async () => {
  const around = new Around();
  const host = new Flaky();
  const [a, b] = await pair({ host, surroundings: around });
  await films(b).put("0", { title: "zero" });
  await until("it arrives", () => titles(a).length === 1);
  around.set({ visible: false });
  // A request that is open now may still bring this.
  await films(b).put("1", { title: "one" });
  await new Promise((r) => setTimeout(r, 300));
  const before = host.log.length;
  await films(b).put("2", { title: "two" });
  await new Promise((r) => setTimeout(r, 400));
  assert.equal(host.log.length, before);
  await films(a).put("3", { title: "three" });
  await until("it is sent", () => titles(b).length === 4);
  await new Promise((r) => setTimeout(r, 100));
  assert.ok(host.log.length - before <= 3, `${host.log.length - before} requests`);
  await films(b).put("4", { title: "four" });
  around.set({ visible: true });
  await until("someone looks again", () => titles(a).length === 5);
});

test("a file brings everything to another device", async () => {
  const [a, b] = [await open(), await open()];
  for (let n = 0; n < 50; n++) await films(a).put(String(n), { title: `film ${n}` });
  await films(b).put("1", { title: "mine" });
  const { file, passphrase } = await a.export();
  const preview = await b.previewImport(file, passphrase.toLowerCase());
  assert.deepEqual([preview.added, preview.different, preview.same], [49, 1, 0]);
  assert.equal(titles(b).length, 1);
  await preview.apply();
  assert.equal(titles(b).length, 50);
  assert.equal(films(b).get("1")?.fields.title, "mine");
  await preview.apply(true);
  assert.equal(films(b).get("1")?.fields.title, "film 1");
  await b.undo();
  assert.equal(films(b).get("1")?.fields.title, "mine");
});

test("a tab that was idle syncs once another tab has connected the device", async () => {
  // Every store of `storage()` belongs to the same device.
  const share = storage();
  const [one, two] = [await open({ store: share() }), await open({ store: share() })];
  assert.equal(two.status.state, "local");
  await films(one).put("1", { title: "Ran" });
  await one.session.create(await server.link(), "a");
  await one.connected();
  await until("the other tab is current", () => two.status.state === "current" && two.status.pending === 0, 8000);
  assert.equal(two.devices().length, 1);
  assert.deepEqual(titles(two), ["Ran"]);
});

test("a tab shows what another one wrote, whatever it is doing at that moment", async () => {
  const share = storage();
  const [one, two] = [await open({ store: share() }), await open({ store: share() })];
  let shown = "";
  films(two).subscribe((items) => (shown = items.map((f) => f.fields.title).join()));
  for (let steps = 0; steps < 60; steps++) {
    const edit = films(one).put("1", { title: `edit ${steps}` });
    for (let n = 0; n < steps; n++) await Promise.resolve();
    // Such steps change nothing: asking what to send, or an answer without news.
    const idle = Array.from({ length: 5 }, () => two.session.keeper.update(() => undefined));
    await Promise.all([edit, ...idle]);
    await until(`edit ${steps} is shown`, () => shown === `edit ${steps}`, 5000);
  }
});

test("what an app gets back is its own", async () => {
  const make = storage();
  const sync = await open({ store: make() });
  const files = sync.collection("files");
  const given = new Uint8Array([1, 2, 3]);
  const stored = files.put("1", { data: given, in: { list: [new Uint8Array([4, 5])] }, name: "a" });
  // Even before it is stored.
  given[0] = 9;
  await stored;
  await files.patch("1", { data: new Uint8Array([1, 2, 4]) });
  const spoil = (fields: unknown): void => {
    if (fields instanceof Uint8Array) fields.fill(77);
    else if (fields !== null && typeof fields === "object") Object.values(fields).forEach(spoil);
  };
  const point = sync.points()[0];
  spoil(files.get("1"));
  spoil(files.list());
  spoil(sync.recent());
  if (point) spoil(sync.differences(point.id));
  await new Promise<void>((done) => {
    const end = files.subscribe((items) => (spoil(items), end(), done()));
  });
  await files.patch("1", { name: "b" });
  const expected = { data: new Uint8Array([1, 2, 4]), in: { list: [new Uint8Array([4, 5])] }, name: "b" };
  assert.deepEqual(files.get("1")?.fields, expected);
  await sync.close();
  const again = await open({ store: make() });
  assert.deepEqual(again.collection("files").get("1")?.fields, expected);
  await again.undo();
  await again.undo(again.recent()[2]!.id);
  assert.deepEqual(again.collection("files").get("1")?.fields, { ...expected, name: "a", data: new Uint8Array([1, 2, 3]) });
});

test("a batch waits for a callback that takes its time", async () => {
  const sync = await open();
  const later = () => new Promise((r) => setTimeout(r, 10));
  await sync.batch(async (b) => {
    b.put("films", "1", { title: "one" });
    await later();
    b.put("films", "2", { title: "two" });
  });
  assert.deepEqual(titles(sync), ["one", "two"]);
  assert.equal(sync.recent().length, 1);
  await assert.rejects(
    sync.batch(async (b) => {
      b.put("films", "3", { title: "three" });
      await later();
      throw new Error("no answer");
    }),
    /no answer/,
  );
  assert.deepEqual(titles(sync), ["one", "two"]);
  // One that is over takes nothing more, instead of losing it.
  let kept: Batch | undefined;
  await sync.batch((b) => void (kept = b));
  assert.throws(() => kept!.put("films", "4", { title: "four" }), /over/);
});

test("large records can be exported, imported, deleted and brought back", async () => {
  const make = storage();
  let sync = await open({ store: make() });
  const long = (n: number) => String.fromCharCode(97 + (n % 26)).repeat(60_000);
  const whole = Object.fromEntries(Array.from({ length: 20 }, (_, n) => [`f${n}`, long(n)]));
  for (const [name, text] of Object.entries(whole)) await sync.collection("large").put("1", { [name]: text });
  await sync.collection("large").put("2", { small: true });
  await sync.close();
  sync = await open({ store: make() });
  const { file, passphrase } = await sync.export();
  const other = await open();
  const preview = await other.previewImport(file, passphrase);
  assert.equal(preview.added, 2);
  await preview.apply();
  assert.deepEqual(other.collection("large").get("1")?.fields, whole);

  const pair = { one: long(1).slice(0, 40_000), two: long(2).slice(0, 40_000) };
  for (const [name, text] of Object.entries(pair)) await other.collection("large").put("3", { [name]: text });
  await other.collection("large").delete("3");
  await other.undo();
  assert.deepEqual(other.collection("large").get("3")?.fields, pair);
  assert.equal(other.recent()[0]!.changes.length, 1, "it is one step");
});

test("Undo does not take back something older than a step it could not keep", async () => {
  const sync = await open();
  await films(sync).put("a", { title: "first" });
  await films(sync).put("a", { title: "second" });
  const { id } = sync.recent()[0]!;
  await sync.batch((b) => {
    for (let n = 0; n < 4; n++) b.put("films", `large ${n}`, { title: "x".repeat(50_000) });
  });
  const [step, ...earlier] = sync.recent();
  assert.deepEqual([step!.why, step!.changes], ["edited", []]);
  assert.equal(earlier.length, 2);
  await assert.rejects(sync.undo(), /too large/);
  assert.equal(films(sync).list().length, 5);
  await sync.undo(id);
  assert.equal(films(sync).get("a")?.fields.title, "first");
});

test("Undo takes back the newest edit there is, and nothing older", async () => {
  // The edit before is still being stored.
  const sync = await open();
  await films(sync).put("1", { title: "initial" });
  await Promise.all([films(sync).patch("1", { title: "changed" }), sync.undo()]);
  assert.deepEqual(titles(sync), ["initial"]);

  // It was made in another tab, and nobody has told this one.
  const shared = new MemoryStore();
  const tab = () => open({ store: Object.assign(new MemoryStore(shared), { watch: undefined }) });
  const a = await tab();
  await films(a).put("1", { title: "initial" });
  const b = await tab();
  await films(b).patch("1", { title: "changed" });
  await a.undo();
  for (const one of [a, await tab()]) assert.deepEqual(titles(one), ["initial"]);
});

test("a first step that is too large to undo promises no restore point", async () => {
  const sync = await open();
  const four = (from: number) =>
    sync.batch((b) => {
      for (let n = from; n < from + 4; n++) b.put("films", String(n), { title: "x".repeat(40_000) });
    });
  await four(0);
  assert.equal(sync.points().length, 0);
  await assert.rejects(sync.undo(), (e: Error) => /too large to keep$/.test(e.message));
  await four(4);
  assert.equal(sync.points().length, 1);
  await assert.rejects(sync.undo(), /A restore point has what was before/);
});

test("the largest field that is accepted can be deleted and come back", async () => {
  const sync = await open();
  let length = 65_536;
  for (;; length--) {
    try {
      await films(sync).put("1", { title: "x".repeat(length) });
      break;
    } catch (error) {
      assert.ok(error instanceof EditError && length > 65_400);
    }
  }
  await films(sync).delete("1");
  await sync.undo();
  assert.equal(titles(sync)[0]!.length, length);
});

test("nobody can change the bytes that others are shown", async () => {
  const sync = await open();
  const files = sync.collection<{ data: Uint8Array; in: { list: Uint8Array[] } }>("files");
  const expected = { data: new Uint8Array([1, 2]), in: { list: [new Uint8Array([3])] } };
  await files.put("1", expected);
  const seen: unknown[] = [];
  files.subscribe((all) => {
    for (const { fields } of all) {
      seen.push(structuredClone(fields));
      fields.data[0] = 9;
    }
  });
  const item = files.get("1")!;
  item.fields.data[0] = 9;
  files.list()[0]!.fields.in.list[0]!.fill(9);
  await files.put("2", expected);
  await until("the second one", () => seen.length >= 2);
  for (const fields of [...seen, files.get("1")!.fields, { ...item.fields }]) assert.deepEqual({ ...(fields as object) }, expected);
  assert.equal(files.get("1"), item);
  // An app may put its own in there before it stores the whole.
  const mine = item.fields as { data: Uint8Array; in: { list: Uint8Array[] } };
  mine.data = new Uint8Array([5]);
  await files.put("1", mine);
  assert.deepEqual(files.get("1")!.fields.data, new Uint8Array([5]));
});
