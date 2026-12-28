// The steps of connecting, as a user interface goes through them.

import assert from "node:assert/strict";
import { after, beforeEach, test } from "node:test";

import { Connecting, type Step } from "../src/connecting.ts";
import { Kybisis, type Options } from "../src/kybisis.ts";
import { newRecovery } from "../src/members.ts";
import type { Host } from "../src/service.ts";
import { read } from "../src/relay.ts";
import { Session } from "../src/session.ts";
import { webHost } from "../src/web.ts";
import { passwordKey } from "../src/wire.ts";
import { Server, storage } from "./server.ts";

// The relay limits how many codes one address may use, so every test has its own.
const servers: Server[] = [];
let server: Server;
const opened: Kybisis[] = [];
const screens: Screen[] = [];
beforeEach(async () => void servers.push((server = await Server.start())));
after(async () => {
  for (const screen of screens) screen.flow.close();
  await Promise.all(opened.map((s) => s.close()));
  await Promise.all(servers.map((s) => s.stop()));
});

class Screen {
  readonly sync: Kybisis;
  readonly flow: Connecting;
  readonly steps: Step[] = [];

  constructor(sync: Kybisis) {
    this.sync = sync;
    this.flow = new Connecting(sync, (step) => this.steps.push(step));
    screens.push(this);
  }

  /** Waits for a step of this kind, or for the first of them that also fits `accept`. */
  async step<K extends Step["is"]>(is: K, accept: (step: Extract<Step, { is: K }>) => boolean = () => true) {
    const start = performance.now();
    for (;;) {
      const { step } = this.flow;
      if (step.is === is && accept(step as Extract<Step, { is: K }>)) return step as Extract<Step, { is: K }>;
      if (performance.now() - start > 5000) assert.fail(`no ${is}; the steps were ${JSON.stringify(this.steps.map((s) => s.is === "code" ? [s.is, s.trouble] : s))}`);
      await new Promise((r) => setTimeout(r, 5));
    }
  }

  code = async (accept?: (step: Extract<Step, { is: "code" }>) => boolean) => (await this.step("code", (s) => !!s.code && (!accept || accept(s)))).code!;
}

async function open(deviceName: string, options: Partial<Options> = {}): Promise<Screen> {
  const sync = await Kybisis.open({ app: "test", relay: server.origin, deviceName, store: storage()(), isLive: true, ...options });
  opened.push(sync);
  return new Screen(sync);
}

const put = (screen: Screen, ...ids: string[]) =>
  screen.sync.batch((b) => ids.forEach((id) => b.put("films", id, { title: id })));
const ids = (screen: Screen) => screen.sync.collection("films").list().map((f) => f.id).join();

/** The first device of a vault, with its code on the screen. */
async function first(name: string): Promise<Screen> {
  const screen = await open(name);
  screen.flow.start();
  void screen.flow.enter(await server.link());
  await screen.step("code", (s) => s.isCreated && !!s.code);
  return screen;
}

async function agree(a: Screen, b: Screen, merge = true) {
  const [x, y] = [await a.step("confirm"), await b.step("confirm")];
  assert.equal(x.value, y.value);
  await Promise.all([a.flow.confirm(merge), b.flow.confirm(merge)]);
  return [await a.step("done"), await b.step("done")];
}

test("a phone types the digits from a television, and both have everything", async () => {
  const phone = await first("Phone");
  await put(phone, "1", "2");
  const tv = await open("Television");
  await put(tv, "2", "3");
  tv.flow.start();
  const { digits, matrix } = await tv.code();
  assert.ok(matrix.length > 25 && matrix.every((row) => row.length === matrix.length));
  void phone.flow.enter(digits!);
  const confirm = await phone.step("confirm");
  assert.deepEqual([confirm.other, confirm.direction, confirm.asAdmin, confirm.count], ["Television", "give", false, 2]);
  assert.equal((await tv.step("confirm")).direction, "take");
  const done = await agree(phone, tv);
  assert.equal(done[1]!.count, 3);
  assert.equal(done[1]!.state, "current");
  assert.equal(ids(tv), "1,2,3");
  assert.deepEqual(phone.sync.devices().map((d) => [d.name, d.isAdmin]), [["Phone", true], ["Television", false]]);

  // It may not let others in.
  tv.flow.start();
  assert.equal((await tv.step("failed")).trouble, "not admin");
  const third = await open("Third");
  third.flow.start();
  // Two that are in one vault.
  phone.flow.start();
  const link = (await phone.code()).link;
  void tv.flow.enter(link);
  assert.equal((await tv.step("failed", (s) => s.trouble === "same vault")).is, "failed");
});

test("the new device can bring its content or leave it", async () => {
  const a = await first("a");
  await put(a, "1");
  const b = await open("b");
  await put(b, "mine");
  void b.flow.enter((await a.code()).link);
  await agree(a, b, false);
  assert.equal(ids(b), "1");
  // An administrator can let in others.
  a.flow.start(true);
  const c = await open("c");
  void c.flow.enter((await a.code()).link);
  assert.equal((await c.step("confirm")).asAdmin, true);
  await agree(a, c);
  assert.equal(c.sync.status.isAdmin, true);
});

test("what goes wrong is told, and the user can go on", async () => {
  const a = await first("a");
  const b = await open("b");
  b.flow.start();
  await b.code();
  void b.flow.enter("nonsense");
  await b.step("code", (s) => s.trouble === "not a code" && !!s.code);
  void b.flow.enter(`${server.origin}/c#setup=AAAAAAAAAAAAAAAAAAAAAA`);
  await b.step("code", (s) => s.trouble === "setup refused" && !!s.code);
  assert.equal(b.sync.status.state, "local");

  // Wrong digits: the code on the other screen changes too.
  const { digits } = await a.code();
  const wrong = digits!.slice(0, -1) + ((Number(digits!.slice(-1)) + 1) % 10);
  void b.flow.enter(wrong);
  await b.step("code", (s) => s.trouble === "wrong digits");
  const next = await a.code((s) => s.trouble === "wrong digits");
  assert.notEqual(next.digits, digits);

  // One of them does not want it.
  void b.flow.enter(next.link);
  await Promise.all([a.step("confirm"), b.step("confirm")]);
  const agreed = b.flow.confirm();
  await b.step("waiting");
  a.flow.decline();
  await agreed;
  await b.step("code", (s) => s.trouble === "declined" && !!s.code);
  assert.equal(b.sync.status.state, "local");
  assert.equal(a.sync.devices().length, 1);

  // A user who closes the screen is not waited for.
  void b.flow.enter((await a.code((s) => !s.trouble)).link);
  await Promise.all([a.step("confirm"), b.step("confirm")]);
  const waiting = a.flow.confirm();
  b.flow.close();
  await waiting;
  await a.step("code", (s) => s.trouble === "declined");

  // Neither of two is connected.
  const c = await open("c");
  b.flow.start();
  void c.flow.enter((await b.code()).link);
  await c.step("failed", (s) => s.trouble === "no vault");
  await b.step("failed", (s) => s.trouble === "no vault");

  const other = await open("other", { app: "another" });
  void other.flow.enter((await a.code()).link);
  await other.step("failed", (s) => s.trouble === "other app");
});

test("a program that manages any app is let in as an administrator", async () => {
  const a = await first("a");
  const { link } = await a.code();
  const own = { app: "*", name: "Manager", deliveryPub: webHost.random(32), holds: null };
  const met = await read(webHost, link, undefined, own);
  assert.deepEqual(met.plan, { take: true });
  assert.equal((await a.step("confirm", (s) => s.asAdmin && s.direction === "give")).other, "Manager");
  a.flow.decline();
  await a.code();
});

test("a code that expires is replaced by itself", async () => {
  let shift = 0;
  const { random } = webHost;
  // The relay would answer a waiting request only after 20 seconds.
  const request: Host["request"] = async (r) => {
    if (/wait=/.test(r.url)) await new Promise((resolve) => setTimeout(resolve, 50));
    return webHost.request({ ...r, url: r.url.replace(/wait=\d+/, "wait=0") });
  };
  const screen = await open("a", { host: { request, random, now: () => Date.now() + shift } });
  screen.flow.start();
  const { link, untilMs } = await screen.code();
  assert.ok(untilMs - Date.now() > 60_000);
  await new Promise((r) => setTimeout(r, 200));
  assert.equal((await screen.code()).link, link);
  shift = untilMs - Date.now() + 1;
  const next = await screen.step("code", (s) => s.isRenewed && s.code!.link !== link);
  assert.equal(next.trouble, undefined);
  assert.ok(screen.steps.every((s) => s.is !== "failed"));
});

test("a sheet connects a device after all others are gone", async () => {
  const a = await first("a");
  await put(a, "1", "2");
  await a.sync.sync();
  const sheet = await newRecovery(a.sync.session);
  const [b, c] = [await open("b"), await open("c")];
  await b.flow.enter(sheet.link);
  assert.equal((await b.step("done")).count, 2);
  await c.flow.enter(sheet.code.toLowerCase());
  assert.equal((await c.step("done")).count, 2);
  assert.ok(c.sync.status.isAdmin);
});

test("without a relay, links still work", async () => {
  const a = await first("a");
  const b = await open("b", { relay: undefined as unknown as string });
  b.flow.start();
  assert.equal((await b.step("code")).code, undefined);
  void b.flow.enter("123-456-789");
  await b.step("code", (s) => s.trouble === "no relay");
  void b.flow.enter((await a.code()).link);
  await agree(a, b);
});

test("two new devices make a vault, if the service lets them", async () => {
  servers.push((server = await Server.start('create = "open"', "open_vaults = 4")));
  const pair = async (shown: boolean, typed: boolean) => {
    const [a, b] = [await open("a", { isShared: shown }), await open("b", { isShared: typed })];
    await put(a, "1");
    await put(b, "2");
    a.flow.start();
    void b.flow.enter((await a.code()).digits!);
    return [a, b] as const;
  };
  for (const [shown, typed, makes] of [[true, true, 1], [false, true, 0], [true, false, 1]] as const) {
    const sides = await pair(shown, typed);
    const steps = [await sides[0].step("confirm"), await sides[1].step("confirm")];
    assert.deepEqual(steps.map((s) => s.direction), makes ? ["take", "give"] : ["give", "take"]);
    await agree(...sides);
    // The maker is done before the other one has sent what it brought. Without a page it does not
    // wait for news.
    for (const side of [sides[1 - makes]!, sides[makes]!]) {
      await side.sync.sync();
      assert.equal(ids(side), "1,2");
    }
    assert.deepEqual(sides.map((s) => s.sync.status.isAdmin), makes ? [false, true] : [true, false]);
  }
  const [a, b] = await pair(false, false);
  await a.step("confirm");
  assert.equal((await b.step("confirm")).makes, true);
  // Someone else takes the last place meanwhile.
  const other = await Session.open(webHost, storage()(), "test");
  await other.found(server.origin, "x", other.random(32));
  await Promise.all([a.flow.confirm(), b.flow.confirm()]);
  assert.equal((await b.step("failed")).trouble, "no vault");
  await a.step("code", (s) => s.trouble === "declined");
  for (const side of [a, b]) assert.equal(side.sync.status.state, "local");
  assert.deepEqual([ids(a), ids(b)], ["1", "2"]);
  // From now on the service says so before anyone compares anything.
  const [c, d] = await pair(false, false);
  for (const side of [c, d]) assert.equal((await side.step("failed")).trouble, "no vault");
});

test("the first device needs only the address where anyone can make a vault", async () => {
  const anyone = await Server.start('create = "open"');
  servers.push(anyone);
  const one = await open("One", { relay: anyone.origin });
  await put(one, "1", "2");
  await one.flow.create();
  const done = await one.step("done");
  assert.deepEqual([done.count, done.state, one.sync.status.isAdmin], [2, "current", true]);
  // Pressing it again makes no second vault.
  const { vault } = one.sync.session.device.place;
  await one.flow.create();
  await one.step("done");
  assert.deepEqual(one.sync.session.device.place.vault, vault);

  const two = await open("Two", { relay: anyone.origin });
  one.flow.start();
  void two.flow.enter((await one.code()).digits!);
  await agree(one, two);
  assert.equal(ids(two), "1,2");
});

test("elsewhere the first device is asked for a password or a link", async () => {
  for (const relay of [server.origin, undefined]) {
    const one = await open("One", { relay });
    await put(one, "1");
    await one.flow.create();
    await one.step("code", (s) => s.trouble === "needs link");
    assert.equal(one.sync.status.state, "local");
    void one.flow.enter("correct horse");
    await one.step("code", (s) => s.trouble === (relay ? "wrong password" : "needs link"));
    void one.flow.enter(await server.link());
    await one.step("done");
  }
  const offline = await open("Offline", { relay: "http://127.0.0.1:1" });
  await offline.flow.create();
  assert.equal((await offline.step("failed")).trouble, "offline");
  assert.equal(offline.sync.status.state, "local");
});

test("the password makes vaults, but not for whoever guesses", async () => {
  const own = await Server.start('create = "open"\npassword = "correct horse"');
  servers.push(own);
  const one = await open("One", { relay: own.origin });
  await put(one, "1");
  await one.flow.create();
  await one.step("code", (s) => s.trouble === "needs link" && s.code === undefined);
  for (const wrong of ["Correct horse", "short", "corr\u00e9ct horse"]) {
    await one.flow.enter(wrong);
    await one.step("code", (s) => s.trouble === "wrong password");
  }
  assert.equal(one.sync.status.state, "local");
  await one.flow.enter(" correct horse\n");
  await one.step("done");

  // An app that knows it does not ask.
  const two = await open("Two", { relay: own.origin, password: "correct horse" });
  await two.flow.create();
  await two.step("done");

  // An address has ten attempts, right or wrong. Those that no password can be are not sent.
  const guess = await open("Guess", { relay: own.origin, password: "wrong password" });
  for (let n = 3; n < 10; n++) {
    await guess.flow.create();
    await guess.step("code", (s) => s.trouble === "needs link");
  }
  await guess.flow.create();
  assert.equal((await guess.step("failed")).trouble, "too many");
  // Whoever has a link is not held up by that.
  const three = await open("Three", { relay: own.origin });
  void three.flow.enter(await own.link());
  await three.step("code", (s) => s.isCreated);
});

test("a password means the same as in the other implementation", () => {
  const key = passwordKey("https://sync.example.org", " correct horse\n");
  assert.equal(Buffer.from(key!).toString("hex"), "732140f976090eedb0524fda1ed250d1");
  for (const bad of ["", "seven77", "corr\u00e9ct horse", "two\nlines"]) {
    assert.equal(passwordKey("https://sync.example.org", bad), undefined);
  }
});
