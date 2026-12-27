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
      /** What the timer does. */
      look: async () => {
        await (store as unknown as { look(): Promise<void> }).look();
        await session.keeper.refresh();
      },
      store,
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

type Tab = Awaited<ReturnType<ReturnType<typeof script>>>;

/** Waits until every tab has seen what there is. They look by themselves only every few seconds. */
async function settled(tabs: Tab[]) {
  for (let n = 0; n < 4; n++) {
    await pause(15);
    for (const tab of tabs) await tab.look();
  }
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
      await settled(tabs);
      for (const tab of tabs) {
        assert.deepEqual([...tab.read()], [...tabs[0]!.read()], `seed ${seed}: two tabs do not agree`);
        await tab.close();
      }
      await pause(15);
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

test("a tab notices the others where the manager announces nothing", async () => {
  const storage = new Storage(() => 1, false);
  const open = script(storage, { ms: 1_800_000_000_000 });
  const [a, b] = [await open(), await open()];
  await a.put("1", "content");
  await pause(3500);
  assert.equal(b.read().size, 1);
  for (const tab of [a, b]) await tab.close();
});

test("what the user deleted does not come back from another tab", async () => {
  const storage = new Storage(() => 1);
  const clock = { ms: 1_800_000_000_000 };
  const open = script(storage, clock);
  const [a, b, asleep] = [await open(), await open(), await open()];
  await a.put("1", "secret");
  await b.put("2", "secret");
  await asleep.put("3", "secret");
  await settled([a, b, asleep]);
  await a.session.keeper.clear();
  await settled([b]);
  assert.equal(b.session.keeper.device, undefined);
  await assert.rejects(b.put("4", "too late"), /was deleted/);
  await settled([asleep]);
  const later = await open();
  assert.equal(later.read().size, 0);
  await later.put("5", "new");
  clock.ms += 3_600_000;
  const last = await open();
  assert.deepEqual([...last.read().keys()], ["5"]);
  const kept = [...storage.values.values()].map((v) => new TextDecoder("latin1").decode(fromBase64(v.replace(/[^A-Za-z0-9+/=]/g, ""))));
  assert.ok(kept.every((text) => !text.includes("secret")));
  for (const tab of [a, b, asleep, later, last]) await tab.close();
});

test("a document from a newer version does no harm", async () => {
  const storage = new Storage(() => 1);
  storage.values.set("kybisis test tab x 0", base64(new Uint8Array([0x81, 0x02])));
  const tab = await script(storage, { ms: 1_800_000_000_000 })();
  await tab.put("1", "content");
  assert.equal(tab.read().size, 1);
  assert.ok(storage.values.has("kybisis test tab x 0"));
  await tab.close();
});

/** Storage whose calls wait or fail when a test says so. */
class Faulty extends Storage {
  wait: (() => Promise<void>) | undefined;
  fails: (call: "set" | "delete", name: string) => boolean = () => false;

  override tab() {
    const tab = super.tab();
    const [set, remove] = [tab.setValue.bind(tab), tab.deleteValue.bind(tab)];
    tab.setValue = async (name, value) => {
      if (this.fails("set", name)) throw new Error("no space");
      await set(name, value);
      await this.wait?.();
    };
    tab.deleteValue = async (name) => {
      if (this.fails("delete", name)) throw new Error("not now");
      await remove(name);
    };
    return tab;
  }
}

test("a sign of life takes nothing away that is saved at the same moment", async () => {
  for (const lifeFirst of [true, false]) {
    const storage = new Faulty(() => 1);
    const open = script(storage, { ms: 1_800_000_000_000 });
    const tab = await open();
    await tab.put("1", "initial");
    let go = () => {};
    let waits = 1;
    storage.wait = () => (waits-- > 0 ? new Promise((resolve) => (go = resolve)) : Promise.resolve());
    const renew = () => (tab.store as unknown as { renew(): Promise<void> }).renew();
    const steps = lifeFirst ? [renew(), tab.put("1", "saved")] : [tab.put("1", "saved"), renew()];
    await pause(10);
    go();
    await Promise.all(steps);
    storage.wait = undefined;
    assert.deepEqual([...tab.read().values()], [{ set: "saved" }]);
    await tab.close();
    const later = await open();
    assert.deepEqual([...later.read().values()], [{ set: "saved" }]);
    await later.close();
  }
});

test("what is reported about an edit is what is found later", async () => {
  const cases: [string, Faulty["fails"], boolean][] = [
    ["the document", (call, name) => call === "set" && / tab /.test(name), false],
    ["the announcement", (call, name) => call === "set" && / news$/.test(name), true],
    ["the old document", (call) => call === "delete", true],
  ];
  for (const [what, fails, isSaved] of cases) {
    const storage = new Faulty(() => 1);
    const open = script(storage, { ms: 1_800_000_000_000 });
    const tab = await open();
    await tab.put("1", "initial");
    storage.fails = fails;
    const edit = tab.put("2", "second");
    if (isSaved) await edit;
    else await assert.rejects(edit, /no space/);
    assert.equal(tab.read().size, isSaved ? 2 : 1, what);
    storage.fails = () => false;
    const other = await open();
    assert.equal(other.read().size, isSaved ? 2 : 1, what);
    await other.close();
    // The next edit cleans up.
    await tab.put("3", "third");
    assert.equal([...storage.values.keys()].filter((name) => / tab /.test(name)).length, 1, what);
    await tab.close();
  }
});

test("a deletion that failed can be tried again", async () => {
  const storage = new Faulty(() => 1);
  const open = script(storage, { ms: 1_800_000_000_000 });
  const tab = await open();
  await tab.put("1", "secret");
  storage.fails = (call) => call === "set";
  await assert.rejects(tab.session.keeper.clear(), /no space/);
  assert.equal(tab.read().size, 1);
  storage.fails = () => false;
  await tab.put("2", "goes on");
  await tab.session.keeper.clear();
  const later = await open();
  assert.equal(later.read().size, 0);
  for (const t of [tab, later]) await t.close();
});
