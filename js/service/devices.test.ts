import assert from "node:assert/strict";
import { rmSync } from "node:fs";
import { join } from "node:path";
import { after, beforeEach, test } from "node:test";

import { compareBytes } from "../src/bytes.ts";
import { confirm, heldRecovery, newRecovery, readSheet, recover, remove, removeRecovery } from "../src/members.ts";
import { deviceKey } from "../src/place.ts";
import { SyncError } from "../src/service.ts";
import { Session } from "../src/session.ts";
import { webHost } from "../src/web.ts";
import { Flaky, Server, insist, names, notes, put, storage, text } from "./server.ts";

const servers: Server[] = [];
let server: Server;
beforeEach(async () => void servers.push((server = await Server.start())));
after(() => Promise.all(servers.map((s) => s.stop())));

const key = (session: Session) => deviceKey(session.device.identity);
const sameVault = (a: Session, b: Session) => compareBytes(a.device.place.vault, b.device.place.vault) === 0;

test("a device that was away follows, and a removed one does not", async () => {
  const a = await server.create("a");
  const [b, away, c, d] = [await server.add(a, "b"), await server.add(a, "away"), await server.add(a, "c"), await server.add(a, "d")];
  await put(a, "1", "everyone");
  await a.sync();
  for (const session of [b, away, c, d]) assert.equal(await session.sync(), "current");
  await put(away, "2", "written on a journey");
  await put(c, "3", "written too late");
  // One waits for news while the vault is replaced under it.
  const waiting = b.wait(20);
  await new Promise((r) => setTimeout(r, 200));
  await remove(a, key(c));
  assert.equal(await waiting, "current");
  await remove(a, key(d));
  await put(a, "4", "without c and d");
  assert.equal(await a.sync(), "current");
  // It finds its way through both replacements and brings its edit.
  assert.equal(await away.sync(), "current");
  await a.sync();
  await b.sync();
  for (const session of [a, b, away]) {
    assert.ok(sameVault(session, a));
    assert.equal(notes(session), notes(a));
    assert.deepEqual(names(session), ["a", "away", "b"]);
  }
  assert.equal(text(a, "2"), "written on a journey");
  assert.equal(text(a, "3"), undefined);
  for (const session of [c, d]) {
    assert.equal(await session.sync(), "removed");
    assert.equal(await session.sync(), "removed");
    assert.equal(text(session, "1"), "everyone");
    assert.equal(text(session, "4"), undefined);
  }
  await assert.rejects(remove(b, key(away)), (e: SyncError) => e.code === "not_allowed");
  await assert.rejects(remove(a, key(a)), /cannot remove itself/);
  // It can come back when it is let in again.
  const e = await server.add(a, "e");
  assert.equal(await e.sync(), "current");
  assert.equal(notes(e), notes(a));
});

test("a removal by either implementation is followed by the other", async () => {
  const a = await server.create("web");
  const sheet = await newRecovery(a);
  await server.rust("r", "recover", sheet.link, "--name", "rust");
  const [b, c] = [await server.add(a, "b"), await server.add(a, "c")];
  await put(a, "1", "content");
  for (const session of [a, b, c]) await session.sync();
  await server.rust("r", "remove", "b");
  assert.equal(await a.sync(), "current");
  assert.equal(await b.sync(), "removed");
  await remove(a, key(c));
  assert.match(await server.rust("r", "list", "notes"), /content/);
  await server.rust("r", "put", "notes", "2", "text=after both");
  await server.rust("r", "sync");
  assert.equal(await a.sync(), "current");
  assert.equal(text(a, "2"), "after both");
  assert.deepEqual(names(a), ["rust", "web"]);
  assert.match(await server.rust("r", "devices"), /web/);
});

test("a removal survives lost requests and answers at every point", async () => {
  const [host, open] = [new Flaky(), storage()];
  let a = await server.create("a", open(), host);
  const stays = await server.add(a, "stays");
  for (let n = 0; n < 20; n++) await put(a, String(n), "some content");
  await a.sync();
  for (const how of ["before", "after"] as const) {
    const goes = await server.add(a, `goes ${how}`);
    await goes.sync();
    const [lost, target] = [host.lost, key(goes)];
    // The connection breaks one request later each time, and the program starts anew.
    for (let budget = 1; ; budget++) {
      assert.ok(budget < 60, "it makes no progress");
      a = await Session.open(host, open(), "test");
      const from = host.log.length;
      host.lose = (n) => (n - from >= budget ? how : undefined);
      const done = await remove(a, target).then(() => true, (error: SyncError) => {
        assert.equal(error.problem, "offline");
        return false;
      });
      host.lose = () => undefined;
      if (done) break;
    }
    assert.ok(host.lost - lost > 5);
    assert.equal(await goes.sync(), "removed");
    assert.deepEqual(names(a), ["a", "stays"]);
    assert.equal(JSON.parse(notes(a)).length, 20);
  }
  assert.equal(await stays.sync(), "current");
  assert.ok(sameVault(stays, a));
  assert.equal(notes(stays), notes(a));
});

test("two administrators who remove at the same time both succeed", async () => {
  const a = await server.create("a");
  const b = await server.add(a, "b", { isAdmin: true });
  for (let n = 0; n < 40; n++) await put(a, String(n), "content ".repeat(800));
  await a.sync();
  for (let round = 0; round < 6; round++) {
    const [c, d] = [await server.add(a, `c${round}`), await server.add(a, `d${round}`)];
    await b.sync();
    const later = new Promise((r) => setTimeout(r, 8 * round)).then(() => remove(b, key(d)));
    await Promise.all([remove(a, key(c)), later]);
    assert.equal(await a.sync(), "current");
    assert.equal(await b.sync(), "current");
    assert.ok(sameVault(a, b));
    assert.deepEqual(names(a), ["a", "b"]);
    assert.equal(notes(a), notes(b));
  }
});

test("an administrator with two tabs removes a device once", async () => {
  const open = storage();
  const a = await server.create("a", open());
  const again = await Session.open(webHost, open(), "test");
  const c = await server.add(a, "c");
  await put(again, "1", "content");
  await Promise.all([remove(a, key(c)), remove(again, key(c)), put(again, "2", "meanwhile")]);
  assert.equal(await a.sync(), "current");
  assert.equal(await again.sync(), "current");
  await a.keeper.refresh();
  assert.ok(sameVault(a, again));
  assert.deepEqual(names(a), ["a"]);
  assert.equal(notes(a), notes(again));
  assert.equal(text(a, "2"), "meanwhile");
  assert.equal(await c.sync(), "removed");
});

for (const forgets of [false, true]) {
  test(`a restored service ${forgets ? "that forgot the removal " : ""}is repaired by the administrator`, async () => {
    const a = await server.create("a");
    const [b, away, c] = [await server.add(a, "b"), await server.add(a, "away"), await server.add(a, "c")];
    await put(a, "1", "before the backup");
    await a.sync();
    for (const session of [b, away, c]) await session.sync();
    const made = (await server.command("backup", join(server.dir, "elsewhere"))).trim();
    await remove(a, key(c));
    const late = await server.add(a, "late");
    await put(late, "2", "after the backup");
    for (const session of [late, b, a]) await session.sync();
    await server.pause();
    if (forgets) rmSync(join(server.dir, "data"), { recursive: true });
    await server.command("restore", "--from", made);
    await server.resume();
    if (forgets) {
      await put(c, "3", "from the past");
      assert.equal(await c.sync(), "read only");
    } else {
      assert.equal(await c.sync(), "removed");
    }
    // The vault everyone moved to is gone.
    for (const session of [b, late, a]) assert.equal(await session.sync(), "unknown");
    await assert.rejects(confirm(b), (e: SyncError) => e.code === "not_allowed");
    assert.equal(await confirm(a), "current");
    for (const session of [b, late, away, a]) {
      assert.equal(await session.sync(), "current");
      assert.equal(text(session, "1"), "before the backup");
      assert.equal(text(session, "2"), "after the backup");
      assert.equal(text(session, "3"), undefined);
      assert.deepEqual(names(session), ["a", "away", "b", "late"]);
    }
    assert.equal(await c.sync(), "removed");
  });
}

test("a recovery sheet follows the vault, and a new one ends it", async () => {
  const a = await server.create("a");
  await put(a, "1", "everything");
  const first = await newRecovery(a);
  assert.equal(first.earlierLingers, undefined);
  assert.deepEqual(heldRecovery(a), first);
  const c = await server.add(a, "c");
  assert.equal(heldRecovery(c), undefined);
  await remove(a, key(c));
  // It goes on with the vault, and can be shown whenever the user wants.
  assert.deepEqual(heldRecovery(a), first);
  // Every device is lost.
  const open = () => Session.open(webHost, storage()(), "test");
  const b = await open();
  await recover(b, readSheet(` ${first.link}\n`), "b");
  assert.equal(await b.sync(), "current");
  assert.equal(text(b, "1"), "everything");
  assert.deepEqual(names(b), ["a", "b"]);
  assert.deepEqual(heldRecovery(b), first);
  const second = await newRecovery(b);
  assert.deepEqual(heldRecovery(b), second);
  await a.sync();
  assert.ok(a.device.members.sheet);
  assert.equal(heldRecovery(a), undefined);
  await assert.rejects(recover(await open(), readSheet(first.link), "x"), /does not know this access code/);
  await recover(await open(), readSheet(second.code.toLowerCase(), server.origin), "d");
  assert.equal(await removeRecovery(b), true);
  assert.equal(heldRecovery(b), undefined);
  assert.equal(await removeRecovery(b), false);
  await assert.rejects(recover(await open(), readSheet(second.link), "x"), /does not know this access code/);
  assert.throws(() => readSheet(second.code), /address/);
  assert.equal(await a.sync(), "current");
  assert.deepEqual(names(a), ["a", "b", "d"]);
});

test("recovering from a restored service needs the user's word", async () => {
  const a = await server.create("a");
  await put(a, "1", "in the backup");
  await a.sync();
  const sheet = readSheet((await newRecovery(a)).link);
  const made = (await server.command("backup", join(server.dir, "elsewhere"))).trim();
  await server.pause();
  await server.command("restore", "--from", made);
  await server.resume();
  const b = await Session.open(webHost, storage()(), "test");
  await assert.rejects(recover(b, sheet, "b"), (e: SyncError) => e.code === "read_only");
  assert.equal(b.isConnected, false);
  await recover(b, sheet, "b", { acceptRestored: true });
  assert.equal(await b.sync(), "current");
  assert.equal(text(b, "1"), "in the backup");
  assert.equal(await insist(() => a.sync()), "current");
});
