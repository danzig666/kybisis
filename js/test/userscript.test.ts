import assert from "node:assert/strict";
import { test } from "node:test";

import { toHex } from "../src/bytes.ts";
import { base64, fromBase64 } from "../src/http.ts";
import type { Host } from "../src/service.ts";
import { Session } from "../src/session.ts";
import { UserscriptStore } from "../src/userscript.ts";
import { Storage } from "./manager.ts";

/** The same numbers on every run for one seed. */
function numbers(seed: number) {
  let state = seed;
  return (below: number) => {
    state = (Math.imul(state, 1103515245) + 12345) >>> 0;
    return Math.floor((state / 2 ** 32) * below);
  };
}

const pause = (ms: number) => new Promise((r) => setTimeout(r, ms));

test("base64 reads what it writes", () => {
  for (let n = 0; n < 70; n++) {
    const bytes = crypto.getRandomValues(new Uint8Array(n));
    assert.equal(toHex(fromBase64(base64(bytes))), toHex(bytes));
  }
});

function script(storage: Storage, clock: { ms: number }) {
  const host: Host = {
    request: () => Promise.reject(new Error("offline")),
    random: (n) => crypto.getRandomValues(new Uint8Array(n)),
    now: () => clock.ms,
  };
  return async () => {
    const tab = storage.tab();
    const store = new UserscriptStore(tab, "test", host);
    const session = await Session.open(host, store, "test");
    return {
      session,
      author: () => toHex(session.device.client.replica.state.id),
      put: (id: string, text: string) =>
        session.edit((replica, time, op) => replica.put("notes", id, new Map([["text", text]]), op(), time)),
      delete: (id: string) => session.edit((replica, _, op) => replica.delete("notes", id, op())),
      read: () => {
        const view = session.device.client.replica.view().filter((c) => c.state.fields);
        return new Map(view.map((c) => [c.id, c.state.fields!.get("text")!.op]));
      },
      // The browser ends the page without asking.
      close: async () => {
        storage.close(tab);
        await session.close();
      },
    };
  };
}

test("tabs that see each other late lose no edit", async () => {
  await Promise.all(
    Array.from({ length: 60 }, async (_, seed) => {
      const random = numbers(seed + 1);
      const storage = new Storage(() => random(12));
      const clock = { ms: 1_800_000_000_000 };
      const open = script(storage, clock);
      const tabs = [await open()];
      const [expected, authors] = [new Set<string>(), new Set<string>()];
      for (let step = 0; step < 60; step++) {
        clock.ms += random(4) === 0 ? random(8 * 60_000) : random(1000);
        const tab = tabs[random(tabs.length)];
        const what = random(10);
        if (!tab || (what === 0 && tabs.length < 5)) {
          tabs.push(await open());
        } else if (what === 1) {
          await tab.close();
          tabs.splice(tabs.indexOf(tab), 1);
        } else if (what < 8) {
          const id = `${seed}/${step}`;
          const written = tab.put(id, "content");
          expected.add(id);
          // Sometimes two tabs write at exactly the same time.
          if (random(2)) await written;
          else await Promise.all([written, tabs[random(tabs.length)]!.put("shared", String(step))]);
          authors.add(tab.author());
        } else {
          await pause(random(15));
        }
      }
      await pause(30);
      for (const tab of tabs) await tab.close();
      const last = await open();
      const found = last.read();
      const documents = [...storage.values.keys()].filter((name) => / tab /.test(name)).length;
      assert.ok(documents <= authors.size + 1, `${documents} documents of ${authors.size} tabs`);
      for (const id of expected) assert.ok(found.has(id), `seed ${seed}: ${id} is lost`);
      await last.close();
    }),
  );
});

test("open tabs show each other's edits, and never write as the same author", async () => {
  const storage = new Storage(() => 2);
  const open = script(storage, { ms: 1_800_000_000_000 });
  const tabs = [await open(), await open(), await open()];
  await Promise.all(tabs.map((tab, n) => tab.put(String(n), "mine")));
  await tabs[0]!.put("4", "gone");
  await pause(60);
  await tabs[1]!.delete("4");
  await pause(100);
  for (const tab of tabs) assert.deepEqual([...tab.read().keys()].sort(), ["0", "1", "2"]);
  assert.equal(new Set(tabs.map((t) => t.author())).size, 3);
  // They have nothing more to tell each other.
  const { writes } = storage;
  await pause(60);
  assert.equal(storage.writes, writes);
  for (const tab of tabs) await tab.close();
});

test("a page that only reads writes nothing, and old documents go away", async () => {
  const storage = new Storage(() => 1);
  const clock = { ms: 1_800_000_000_000 };
  const open = script(storage, clock);
  for (let n = 0; n < 6; n++) {
    const tab = await open();
    await tab.put(String(n), "content");
    await tab.close();
  }
  const { writes } = storage;
  for (let n = 0; n < 5; n++) {
    const tab = await open();
    assert.equal(tab.read().size, 6);
    await tab.close();
  }
  assert.equal(storage.writes, writes);
  const documents = () => [...storage.values.keys()].filter((name) => / tab /.test(name)).length;
  assert.equal(documents(), 6);
  clock.ms += 3_600_000;
  const tab = await open();
  assert.equal(documents(), 1);
  assert.equal(tab.read().size, 6);
  await tab.close();
});
