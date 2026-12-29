// Several users of one store, such as the tabs of a browser.

import assert from "node:assert/strict";
import { after, before, test } from "node:test";

import { toHex } from "../src/bytes.ts";
import { Device } from "../src/device.ts";
import { sameClient } from "../src/fixtures.ts";
import { heldRecovery, newRecovery } from "../src/members.ts";
import { Session } from "../src/session.ts";
import type { Store } from "../src/store.ts";
import { Flaky, Server, inUserscript, insist, notes, put, storage, text } from "./server.ts";

let server: Server;
before(async () => void (server = await Server.start()));
after(() => server.stop());

async function consistent(tabs: Session[], open: () => Store) {
  // Every tab has its own copy there, and the test after this compares what they show.
  if (inUserscript) return;
  const { entries } = await open().load();
  const stored = Device.load(entries)!;
  for (const tab of tabs) {
    await tab.keeper.refresh();
    assert.ok(sameClient(tab.device.client, stored.client));
  }
  assert.equal(stored.takeChanges().size, 0);
}

/** Until every tab has seen what the others did. */
const settle = async (...tabs: Session[]) => {
  if (inUserscript) await new Promise((r) => setTimeout(r, 250));
  for (const tab of tabs) await tab.keeper.refresh();
};

test("tabs that edit and synchronize at the same time lose nothing", async () => {
  const open = storage();
  const first = await server.create("tabs", open());
  const other = await server.add(first, "other");
  const hosts = [new Flaky(), new Flaky(), new Flaky()];
  const tabs = await Promise.all(hosts.map((host) => Session.open(host, open(), "test")));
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
  await consistent([first, ...tabs], open);
  await other.sync();
  assert.equal(notes(other), notes(tabs[0]!));
  assert.equal(JSON.parse(notes(other)).length, 3 * 25 + 25 + 1);
  // In a userscript manager, a tab can take over edits that another one was just sending. It then sends them
  // again, which changes nothing.
  const waiting = () => tabs.reduce((sum, tab) => sum + tab.device.client.replica.state.outbox.length, 0);
  for (let round = 0; round < 5 && waiting() > 0; round++) for (const tab of tabs) await insist(() => tab.sync());
  assert.equal(waiting(), 0);
  assert.equal(notes(tabs[0]!), notes(other));
  assert.ok(hosts.every((h) => h.lost > 0));
});

// In a userscript manager, tabs do not share batches.
test("two tabs send the same batch, and it counts once", { skip: inUserscript }, async () => {
  const open = storage();
  const first = await server.create("tabs", open());
  await first.sync();
  const [x, y] = [new Flaky(), new Flaky()];
  const a = await Session.open(x, open(), "test");
  const b = await Session.open(y, open(), "test");
  // The answer to the first arrives after the second tab has asked the same.
  let arrived = () => {};
  const asked = new Promise<void>((resolve) => (arrived = resolve));
  const slow = x.request;
  const late = { ...x, request: async (r: Parameters<typeof slow>[0]) => {
    const answer = await slow(r);
    if (r.url.endsWith("/log")) await asked;
    return answer;
  } };
  const c = await Session.open(late, open(), "test");
  await put(a, "1", "once");
  const slowly = c.sync();
  while (!x.log.some((r) => r.path.endsWith("/log"))) await new Promise((r) => setTimeout(r, 5));
  assert.equal(await b.sync(), "current");
  arrived();
  assert.equal(await slowly, "current");
  const sent = [...x.log, ...y.log].filter((r) => r.path.endsWith("/log")).map((r) => toHex(r.body!));
  assert.equal(sent.length, 2);
  assert.equal(sent[0], sent[1]);
  await consistent([a, b, c], open);
  assert.equal(text(b, "1"), "once");
});

test("a tab follows what another one does with the connection", async () => {
  const open = storage();
  const a = await Session.open(new Flaky(), open(), "test");
  const b = await Session.open(new Flaky(), open(), "test");
  await put(b, "1", "before");
  const link = await server.link();
  const results = await Promise.allSettled([a.create(link, "tabs"), b.create(link, "tabs")]);
  assert.ok(results.some((r) => r.status === "fulfilled"));
  // Whoever was slower is in the same vault, or was told no.
  await settle(a, b);
  assert.equal(await b.sync(), "current");
  assert.equal(await a.sync(), "current");
  await a.leave();
  await settle(b);
  assert.equal(b.isConnected, false);
  assert.equal(text(b, "1"), "before");
});

test("every tab can show the access code, and none starts over because of it", async () => {
  const open = storage();
  const a = await server.create("tabs", open());
  await put(a, "1", "before");
  await a.sync();
  const b = await Session.open(new Flaky(), open(), "test");
  await put(b, "2", "in the other tab");
  const first = await newRecovery(a);
  await settle(a, b);
  await b.sync();
  assert.deepEqual(heldRecovery(b), first);
  assert.equal(text(b, "2"), "in the other tab");
  const second = await newRecovery(b);
  await settle(a, b);
  await a.sync();
  assert.deepEqual(heldRecovery(a), second);
  for (const tab of [a, b]) assert.deepEqual([text(tab, "1"), text(tab, "2")], ["before", "in the other tab"]);
  await a.leave();
  await settle(b);
  assert.equal(b.device.extras.get("sheet"), undefined);
});

test("an edit that cannot be stored disappears again", async () => {
  const open = storage();
  let full = false;
  const wrapped = open();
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
  await consistent([a], open);
  assert.equal(text(a, "1"), "kept");
});
