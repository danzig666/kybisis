import assert from "node:assert/strict";
import { after, before, test } from "node:test";

import { newRecovery } from "../src/members.ts";
import { Server, fields, values } from "./server.ts";

let server: Server;
before(async () => void (server = await Server.start()));
after(() => server.stop());

test("both implementations read and write one vault", async () => {
  const a = await server.create("web");
  await a.edit((replica, time, id) => replica.put("notes", "1", fields({ text: "from TypeScript" }), id(), time));
  assert.equal(await a.sync(), "current");
  const sheet = await newRecovery(a);
  await server.rust("b", "recover", sheet.link, "--name", "rust");
  assert.match(await server.rust("b", "get", "notes", "1"), /from TypeScript/);
  await server.rust("b", "put", "notes", "2", "text=from Rust");
  await server.rust("b", "sync");
  assert.equal(await a.sync(), "current");
  assert.deepEqual(values(a, "notes", "2"), { text: "from Rust" });
  assert.deepEqual(a.device.members.devices.map((d) => d.name).sort(), ["rust", "web"]);
});
