// A device that brings the content of one vault into another.

import assert from "node:assert/strict";
import { after, before, test } from "node:test";

import { adjusted } from "../src/clock.ts";
import { publicKey } from "../src/hpke.ts";
import { admit } from "../src/members.ts";
import { Session } from "../src/session.ts";
import { webHost } from "../src/web.ts";
import { Flaky, Server, fields, inUserscript, insist, names, notes, put, storage, text, values } from "./server.ts";

let server: Server;
before(async () => void (server = await Server.start()));
after(() => server.stop());

const remove = (session: Session, id: string) =>
  session.edit((replica, _time, opId) => replica.delete("notes", id, opId()));

/** A slow answer can put a device's clock up to a second ahead. Waits until `session` is later than that. */
async function passed(ms: number, session: Session): Promise<void> {
  while (adjusted(session.time())! <= ms) await new Promise((r) => setTimeout(r, 5));
}

/** Leaves the vault it is in, and goes to another one with everything it has. */
async function change(session: Session, admin: Session, name: string): Promise<void> {
  await session.leave();
  const delivery = webHost.random(32);
  const granted = await admit(admin, name, publicKey(delivery), false);
  await session.join(delivery, granted, true);
}

test("two vaults are combined, whatever gets lost", async () => {
  const before = JSON.stringify([["again", "theirs"], ["both", "theirs"], ["deleted", "theirs"], ["gone", "theirs"]]);
  let isOver = false;
  for (let lost = 0; !isOver; lost++) {
    assert.ok(lost < 60);
    const to = await server.create("to");
    for (const id of ["deleted", "again", "both", "gone"]) await put(to, id, "theirs");
    await to.edit((replica, time, opId) => replica.patch("notes", "again", fields({ more: "kept" }), opId(), time));
    const theirs = adjusted(to.time())!;
    await to.sync();
    assert.equal(notes(to), before);

    const open = storage();
    const host = new Flaky();
    let it = await server.create("leaves", open(), host);
    const stays = await server.add(it, "stays", { isAdmin: true });
    for (const id of ["deleted", "again", "both", "own"]) await put(it, id, "early");
    await it.sync();
    for (const id of ["deleted", "again"]) await remove(it, id);
    await it.sync();
    await passed(theirs, it);
    await put(it, "again", "ours");
    await it.sync();
    await stays.sync();
    const left = notes(stays);
    // Not sent any more. That vault does not get it.
    await passed(theirs, it);
    await put(it, "both", "ours");

    const first = host.log.length;
    host.lose = (n) => (n === first + 1 + (lost >> 1) ? (lost % 2 === 0 ? "before" : "after") : undefined);
    await change(it, to, "came");
    await it.sync().catch(() => {});
    // As after the program was ended there.
    await it.close();
    it = await Session.open(host, open(), "test");
    await insist(() => it.sync());
    isOver = host.lost === 0;
    await to.sync();
    await insist(() => it.sync());
    const all = [["again", "ours"], ["both", "ours"], ["deleted", "theirs"], ["gone", "theirs"], ["own", "early"]];
    for (const session of [it, to]) {
      assert.equal(notes(session), JSON.stringify(all), `lost ${lost}`);
      assert.deepEqual(values(session, "notes", "again"), { text: "ours", more: "kept" });
    }
    assert.equal(it.device.client.replica.state.outbox.length, 0);
    assert.deepEqual(names(to), ["came", "to"]);
    // The vault it left is as it was, and still works.
    await stays.sync();
    assert.equal(notes(stays), left);
    assert.deepEqual(names(stays), ["leaves", "stays"]);
    await put(stays, "after", "it left");
    assert.equal(await stays.sync(), "current");
  }
});

test("a device that comes back to its vault brings its deletions", async () => {
  const a = await server.create("a");
  await put(a, "1", "hello");
  await put(a, "2", "hello");
  await a.sync();
  const b = await server.add(a, "b");
  await b.sync();
  await b.leave();
  await remove(b, "1");
  const delivery = webHost.random(32);
  await b.join(delivery, await admit(a, "b", publicKey(delivery), false), true);
  await b.sync();
  await a.sync();
  assert.equal(notes(a), notes(b));
  assert.equal(text(a, "1"), undefined);
  assert.equal(text(a, "2"), "hello");
});

test("a tab that has not heard of the other vault yet brings no deletions either", async () => {
  const to = await server.create("to");
  await put(to, "1", "theirs");
  await to.sync();
  const open = storage();
  const x = await server.create("x", open());
  await put(x, "1", "ours");
  await put(x, "2", "ours");
  await x.sync();
  const y = await Session.open(webHost, open(), "test");
  // In a userscript manager the other tab learns of it later, and so do both of the edits.
  const changed = change(x, to, "x");
  await remove(y, "1");
  await put(y, "3", "from the other tab");
  await changed;
  await new Promise((r) => setTimeout(r, inUserscript ? 300 : 0));
  for (let round = 0; round < 3; round++) {
    for (const session of [x, y, to]) {
      await session.keeper.refresh();
      await session.sync();
    }
  }
  assert.equal(notes(x), notes(to));
  assert.equal(notes(y), notes(to));
  assert.notEqual(text(to, "1"), undefined);
  assert.equal(text(to, "3"), "from the other tab");
});
