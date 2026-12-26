// A vault that moves to another service. The Rust client moves it, and devices in browsers follow.

import assert from "node:assert/strict";
import { createServer, request as ask } from "node:http";
import type { AddressInfo } from "node:net";
import { join } from "node:path";
import { after, beforeEach, test } from "node:test";

import { Kybisis } from "../src/kybisis.ts";
import { newRecovery } from "../src/members.ts";
import { SyncError, type Host } from "../src/service.ts";
import { Session } from "../src/session.ts";
import { webHost } from "../src/web.ts";
import { Server, names, notes, put, storage, text } from "./server.ts";

const servers: Server[] = [];
let [from, to]: Server[] = [];
beforeEach(async () => {
  from = await Server.start();
  to = await Server.start();
  servers.push(from, to);
});
after(() => Promise.all(servers.map((s) => s.stop())));

/** An administrator on the command line, who can move the vault. */
async function mover(server: Server, admin: Session): Promise<void> {
  const sheet = await newRecovery(admin);
  await server.rust("r", "recover", sheet.link, "--name", "rust");
  await server.rust("r", "sync");
}

/** Its requests to one address fail, as if a browser did not allow them. */
function barred(): Host & { from: string } {
  const host = {
    ...webHost,
    from: "",
    request: async (request: Parameters<Host["request"]>[0]) => {
      if (host.from !== "" && request.url.startsWith(host.from)) throw new Error("not allowed");
      return webHost.request(request);
    },
  };
  return host;
}

test("devices follow a vault to another service", async () => {
  const [open, away] = [storage(), storage()];
  let a = await from!.create("a", open());
  let b = await from!.add(a, "b", { store: away() });
  const c = await from!.add(a, "c", { isAdmin: true });
  await put(a, "1", "before");
  for (const session of [a, b, c]) await session.sync();
  await mover(from!, a);
  await put(b, "2", "on a journey");
  assert.match(await from!.rust("r", "move", await to!.link()), /The vault is at .* now/);
  for (const session of [a, b, c, a]) {
    assert.equal(await session.sync(), "current");
    assert.equal(session.service.origin, to!.origin);
    assert.equal(session.device.identity.chain.length, 0);
  }
  assert.equal(text(a, "2"), "on a journey");
  assert.deepEqual(names(a), ["a", "b", "c", "rust"]);
  // They still know when they start again, and the old service is not needed any more.
  await from!.pause();
  a = await Session.open(webHost, open(), "test");
  b = await Session.open(webHost, away(), "test");
  await put(a, "3", "after it");
  for (const session of [a, b, c]) assert.equal(await session.sync(), "current");
  assert.equal(text(b, "3"), "after it");
  assert.equal(notes(b), notes(c));
  // Managing devices and a new sheet work there too.
  const d = await to!.add(c, "d");
  await d.sync();
  assert.equal(text(d, "3"), "after it");
  assert.match((await newRecovery(a)).link, new RegExp(`^${to!.origin}/`));
});

test("while a vault moves, edits wait and nothing else happens", async () => {
  // The way to the new service loses the request that would let the vault take writes there.
  let isBroken = true;
  let port = 0;
  const way = createServer((request, answer) => {
    if (isBroken && request.url!.endsWith("/arrival/activate")) return void request.socket.destroy();
    const { method, headers, url: path } = request;
    const there = ask({ host: "127.0.0.1", port, method, headers, path }, (response) => {
      answer.writeHead(response.statusCode!, response.headers);
      response.pipe(answer);
    });
    there.on("error", () => request.socket.destroy());
    request.pipe(there);
  });
  await new Promise<void>((resolve) => way.listen(0, "127.0.0.1", resolve));
  const origin = `http://127.0.0.1:${(way.address() as AddressInfo).port}`;
  try {
    const behind = await Server.start('create = "key"', "", ["*"], origin, (at) => (port = at));
    servers.push(behind);
    const a = await from!.create("a");
    await mover(from!, a);
    await assert.rejects(from!.rust("r", "move", await behind.link()));
    await put(a, "1", "waits");
    assert.equal(await a.sync(), "moving");
    assert.equal(a.device.client.replica.state.outbox.length, 1);
    await assert.rejects(newRecovery(a), (e: SyncError) => e.code === "read_only");
    isBroken = false;
    await from!.rust("r", "move");
    assert.equal(await a.sync(), "current");
    assert.equal(a.service.origin, origin);
    assert.equal(text(a, "1"), "waits");
  } finally {
    way.close();
    way.closeAllConnections();
  }
});

test("a page that may not use the new service keeps everything", async () => {
  const [open, host] = [storage(), barred()];
  const a = await from!.create("a");
  const b = await from!.add(a, "b", { store: open(), host });
  await b.sync();
  await b.close();
  await mover(from!, a);
  let sync = await Kybisis.open({ app: "test", store: open(), host });
  host.from = to!.origin;
  await from!.rust("r", "move", await to!.link());
  let status = await sync.sync();
  assert.equal(status.movedTo, to!.origin);
  await sync.collection("notes").put("1", { text: "kept" });
  await sync.close();
  sync = await Kybisis.open({ app: "test", store: open(), host });
  status = await sync.sync();
  assert.equal(status.movedTo, to!.origin);
  assert.equal(status.pending, 1);
  // Now it is allowed.
  host.from = "";
  status = await sync.sync();
  assert.deepEqual([status.state, status.pending, status.movedTo], ["current", 0, undefined]);
  await a.sync();
  assert.equal(text(a, "1"), "kept");
  await sync.close();
});

test("a device that first hears of a restore together with a note still starts again", async () => {
  const open = storage();
  const a = await from!.create("a");
  let b = await from!.add(a, "b", { store: open() });
  await put(a, "1", "before");
  await a.sync();
  await b.sync();
  const made = (await from!.command("backup", join(from!.dir, "elsewhere"))).trim();
  await mover(from!, a);
  await from!.rust("r", "move", await to!.link());
  await from!.pause();
  await from!.command("restore", "--from", made);
  await from!.resume();
  assert.equal(await b.sync(), "current");
  b = await Session.open(webHost, open(), "test");
  assert.equal(await b.sync(), "current");
  assert.equal(b.service.origin, to!.origin);
  assert.equal(text(b, "1"), "before");
});
