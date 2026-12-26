// Several users of one store, such as the tabs of a browser.

import assert from "node:assert/strict";
import { after, before, test } from "node:test";

import { toHex } from "../src/bytes.ts";
import { Device } from "../src/device.ts";
import { sameClient } from "../src/fixtures.ts";
import { Session } from "../src/session.ts";
import { MemoryStore } from "../src/store.ts";
import { Flaky, Server, insist, notes, put, text } from "./server.ts";

let server: Server;
before(async () => void (server = await Server.start()));
after(() => server.stop());

async function consistent(tabs: Session[], store: MemoryStore) {
  const { entries } = await store.load();
  const stored = Device.load(entries)!;
  for (const tab of tabs) {
    await tab.keeper.refresh();
    assert.ok(sameClient(tab.device.client, stored.client));
  }
  assert.equal(stored.takeChanges().size, 0);
}

test("tabs that edit and synchronize at the same time lose nothing", async () => {
  const store = new MemoryStore();
  const first = await server.create("tabs", store);
  const other = await server.add(first, "other");
  const hosts = [new Flaky(), new Flaky(), new Flaky()];
  const tabs = await Promise.all(hosts.map((host) => Session.open(host, new MemoryStore(store), "test")));
  hosts.forEach((host, h) => {
    host.lose = (n) => ((n * 7 + h) % 5 === 0 ? "after" : (n * 3 + h) % 11 === 0 ? "before" : undefined);
  });
  const work = tabs.map(async (tab, t) => {
    for (let n = 0; n < 25; n++) {
      await put(tab, `${t}/${n}`, `tab ${t}`);
      await put(tab, "shared", `tab ${t}, ${n}`);
      if (n % 2 === t % 2) await insist(() => tab.sync());
    }
  });
  const others = (async () => {
    for (let n = 0; n < 25; n++) {
      await put(other, `other/${n}`, "elsewhere");
      await other.sync();
    }
  })();
  await Promise.all([...work, others]);
  for (const tab of tabs) assert.equal(await insist(() => tab.sync()), "current");
  await consistent([first, ...tabs], store);
  await other.sync();
  assert.equal(notes(other), notes(tabs[0]!));
  assert.equal(JSON.parse(notes(other)).length, 3 * 25 + 25 + 1);
  assert.equal(tabs[0]!.device.client.replica.state.outbox.length, 0);
  assert.ok(hosts.reduce((sum, h) => sum + h.lost, 0) > 20);
});

test("two tabs send the same batch, and it counts once", async () => {
  const store = new MemoryStore();
  const first = await server.create("tabs", store);
  await first.sync();
  const [x, y] = [new Flaky(), new Flaky()];
  const a = await Session.open(x, new MemoryStore(store), "test");
  const b = await Session.open(y, new MemoryStore(store), "test");
  // The answer to the first arrives after the second tab has asked the same.
  let arrived = () => {};
  const asked = new Promise<void>((resolve) => (arrived = resolve));
  const slow = x.request;
  const late = { ...x, request: async (r: Parameters<typeof slow>[0]) => {
    const answer = await slow(r);
    if (r.url.endsWith("/log")) await asked;
    return answer;
  } };
  const c = await Session.open(late, new MemoryStore(store), "test");
  await put(a, "1", "once");
  const slowly = c.sync();
  while (!x.log.some((r) => r.path.endsWith("/log"))) await new Promise((r) => setTimeout(r, 5));
  assert.equal(await b.sync(), "current");
  arrived();
  assert.equal(await slowly, "current");
  const sent = [...x.log, ...y.log].filter((r) => r.path.endsWith("/log")).map((r) => toHex(r.body!));
  assert.equal(sent.length, 2);
  assert.equal(sent[0], sent[1]);
  await consistent([a, b, c], store);
  assert.equal(text(b, "1"), "once");
});

test("a tab follows what another one does with the connection", async () => {
  const store = new MemoryStore();
  const a = await Session.open(new Flaky(), new MemoryStore(store), "test");
  const b = await Session.open(new Flaky(), new MemoryStore(store), "test");
  await put(b, "1", "before");
  const link = await server.link();
  const results = await Promise.allSettled([a.create(link, "tabs"), b.create(link, "tabs")]);
  assert.ok(results.some((r) => r.status === "fulfilled"));
  await a.keeper.refresh();
  await b.keeper.refresh();
  assert.equal(await b.sync(), "current");
  assert.equal(await a.sync(), "current");
  await a.leave();
  await b.keeper.refresh();
  assert.equal(b.isConnected, false);
  assert.equal(text(b, "1"), "before");
});

test("an edit that cannot be stored disappears again", async () => {
  const store = new MemoryStore();
  let full = false;
  const wrapped = new MemoryStore(store);
  const commit = wrapped.commit.bind(wrapped);
  wrapped.commit = async (revision, changes) => {
    if (full) throw new Error("no space left");
    return commit(revision, changes);
  };
  const a = await Session.open(new Flaky(), wrapped, "test");
  await put(a, "1", "kept");
  full = true;
  await assert.rejects(put(a, "2", "gone"), /no space left/);
  assert.equal(text(a, "2"), undefined);
  full = false;
  await put(a, "3", "kept too");
  await consistent([a], store);
  assert.equal(text(a, "1"), "kept");
});
