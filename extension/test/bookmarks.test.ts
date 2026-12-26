// Several browsers that share their bookmarks, with users who change everything at once and browsers
// that are ended at any moment. The merging is the real one. The browsers are made after the answers
// of a real Chrome; `sharing.test.ts` has the real ones.

import assert from "node:assert/strict";
import { test } from "node:test";

import type { Value } from "../../js/src/cbor.ts";
import type { Time } from "../../js/src/clock.ts";
import { valuesOf } from "../../js/src/record.ts";
import { Replica } from "../../js/src/replica.ts";
import {
  between, emptyBase, reconcile,
  type Bookmarks, type Edit, type Node, type Options, type Question, type Records,
} from "../src/bookmarks.ts";

type Random = (below: number) => number;

/** Random numbers that a failure can name. */
function numbers(seed: number): Random {
  let state = seed;
  return (below) => {
    state = (state + 0x6d2b79f5) | 0;
    let t = Math.imul(state ^ (state >>> 15), 1 | state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) % below;
  };
}

const opId = () => crypto.getRandomValues(new Uint8Array(16));
let clock = 1_800_000_000_000;
const time = (): Time => ({ wallMs: (clock += 1000), offsetMs: undefined });

class Browser implements Bookmarks {
  readonly isFirefox: boolean;
  readonly top: Node = { id: "0", title: "", children: [] };
  readonly byId = new Map<string, Node>();
  private last = 100;
  changes = 0;
  /** After so many more steps, the browser ends the extension. */
  endsAfter = Infinity;
  ended = () => {};

  constructor(isFirefox: boolean) {
    this.isFirefox = isFirefox;
    const roots = isFirefox ? ["menu________", "toolbar_____", "unfiled_____", "mobile______"] : ["1", "2"];
    for (const id of roots) this.addRoot(id);
  }
  addRoot(id: string) {
    const node = { id, parentId: "0", title: id, children: [] };
    this.top.children!.push(node);
    this.byId.set(id, node);
  }
  /** An extension that has ended never hears the answer. */
  async step() {
    if (this.endsAfter-- > 0) return;
    this.ended();
    await new Promise(() => {});
  }
  async getTree() {
    await this.step();
    return structuredClone([this.top]);
  }
  async create({ parentId, index, title = "", url, type }: Parameters<Bookmarks["create"]>[0]) {
    await this.step();
    assert.ok(!type || this.isFirefox, "Chrome has no separators");
    assert.ok(!url?.startsWith("refused:"), "Invalid URL.");
    const inside = this.byId.get(parentId)!.children!;
    assert.ok(index <= inside.length, "Index out of bounds.");
    const node: Node = { id: String(++this.last), parentId, title: title.replace(/\n/g, " ") };
    if (url !== undefined) node.url = new URL(url).href;
    else if (!type) node.children = [];
    if (this.isFirefox) node.type = type ?? (url !== undefined ? "bookmark" : "folder");
    if (type) node.url = "data:";
    inside.splice(index, 0, node);
    this.byId.set(node.id, node);
    this.changes++;
    return structuredClone(node);
  }
  has(folder: string, id: string): boolean {
    for (let at: string | undefined = id; at !== undefined; at = this.byId.get(at)?.parentId) if (at === folder) return true;
    return false;
  }
  async move(id: string, { parentId, index }: { parentId: string; index: number }) {
    await this.step();
    const node = this.byId.get(id)!;
    assert.ok(!this.has(id, parentId), "Can't move a folder to itself or its descendant.");
    const from = this.byId.get(node.parentId!)!.children!;
    const to = this.byId.get(parentId)!.children!;
    const at = from.indexOf(node);
    assert.ok(index <= to.length - (this.isFirefox && from === to ? 1 : 0), "Index out of bounds.");
    from.splice(at, 1);
    to.splice(!this.isFirefox && from === to && at < index ? index - 1 : index, 0, node);
    node.parentId = parentId;
    this.changes++;
    return structuredClone(node);
  }
  async update(id: string, { title, url }: { title: string; url?: string }) {
    await this.step();
    const node = this.byId.get(id)!;
    node.title = title.replace(/\n/g, " ");
    if (url !== undefined) node.url = new URL(url).href;
    this.changes++;
    return structuredClone(node);
  }
  async remove(id: string) {
    await this.step();
    const node = this.byId.get(id);
    assert.ok(node, "Can't find bookmark for id.");
    assert.ok(!node.children?.length, "Can't remove non-empty folder (use recursive to force).");
    this.drop(node);
  }
  /** What a user can do. Gives the addresses that are gone. */
  drop(node: Node): string[] {
    const inside = this.byId.get(node.parentId!)!.children!;
    inside.splice(inside.indexOf(node), 1);
    this.changes++;
    const urls: string[] = [];
    const forget = (n: Node) => {
      this.byId.delete(n.id);
      if (n.url) urls.push(n.url);
      n.children?.forEach(forget);
    };
    forget(node);
    return urls;
  }
  /** As a user sees it. Folders that stand in for others count as those. */
  look(withSeparators = true): string {
    const roots: Record<string, string[]> = { bar: [], menu: [], other: [], mobile: [] };
    const show = (n: Node): string[] => {
      if (n.type === "separator") return withSeparators ? ["---"] : [];
      if (n.url?.startsWith("place:")) return [];
      return [n.children ? `${n.title}[${n.children.flatMap(show).join(" ")}]` : `${n.title}<${n.url}>`];
    };
    const names: Record<string, string> = { "1": "bar", toolbar_____: "bar", "2": "other", unfiled_____: "other", menu________: "menu", mobile______: "mobile" };
    for (const root of this.top.children!) {
      roots[names[root.id]!]!.push(
        ...root.children!.flatMap((n) => {
          const root = this.isFirefox ? undefined : { "Bookmarks Menu": "menu", "Mobile Bookmarks": "mobile" }[n.title];
          if (!root) return show(n);
          roots[root]!.push(...n.children!.flatMap(show));
          return [];
        }),
      );
    }
    return JSON.stringify(roots);
  }
  urls(): string[] {
    return [...this.byId.values()].filter((n) => n.url && n.type !== "separator").map((n) => n.url!);
  }
}

class Device implements Records {
  readonly browser: Browser;
  replica = new Replica(opId());
  base = emptyBase();
  writes = 0;
  constructor(isFirefox: boolean) {
    this.browser = new Browser(isFirefox);
  }
  list() {
    return this.replica.view().flatMap(({ id, state }) => {
      const values = valuesOf(state);
      return values ? [{ id, fields: Object.fromEntries(values) }] : [];
    });
  }
  async write(edits: readonly Edit[]) {
    await this.browser.step();
    for (const edit of edits) {
      this.writes++;
      if (edit.do === "delete") this.replica.delete("bookmarks", edit.id, opId());
      else this.replica[edit.do]("bookmarks", edit.id, new Map(Object.entries(edit.fields) as [string, Value][]), opId(), time());
    }
  }
  async run(options: Partial<Options> = {}): Promise<Question | undefined> {
    // Only what was saved survives.
    const base = structuredClone(this.base);
    const save = async (now: typeof base) => void (this.base = structuredClone(now));
    const question = await reconcile(base, this.browser, this, { isFirefox: this.browser.isFirefox, save, ...options });
    await save(base);
    return question;
  }
}

/** Everybody gets everything, several times, until nobody has anything more to say. */
async function settle(devices: Device[]) {
  for (let round = 0; ; round++) {
    assert.ok(round < 8, "they never agree");
    const before = devices.map(({ browser, writes }) => browser.changes + writes).join();
    for (const device of devices) assert.equal(await device.run(), undefined);
    for (const a of devices) for (const b of devices) if (a !== b) a.replica.absorb(b.replica.state.outbox, opId);
    if (round > 1 && devices.map(({ browser, writes }) => browser.changes + writes).join() === before) return;
  }
}

/** One thing that a user does. */
async function use(browser: Browser, random: Random, deleted: Set<string>, name: string) {
  const all = [...browser.byId.values()].filter((n) => n.parentId !== undefined);
  const nodes = all.filter((n) => n.parentId !== "0" && !["Bookmarks Menu", "Mobile Bookmarks"].includes(n.title));
  const pick = <T>(list: T[]) => list[random(list.length)]!;
  const folder = () => pick(all.filter((n) => n.children));
  const what = random(12);
  if (what < 4 || nodes.length === 0) {
    const to = folder();
    const kind = random(browser.isFirefox ? 9 : 8);
    const made = kind < 6 ? { title: name, url: `https://${name}.example` } : kind < 8 ? { title: `F${name}` } : { type: "separator" as const };
    await browser.create({ parentId: to.id, index: random(to.children!.length + 1), ...made });
  } else if (what < 9) {
    const node = pick(nodes);
    const to = random(2) ? folder() : browser.byId.get(node.parentId!)!;
    if (browser.has(node.id, to.id)) return;
    const room = to.children!.length - (to.id === node.parentId && browser.isFirefox ? 1 : 0);
    await browser.move(node.id, { parentId: to.id, index: random(room + 1) });
  } else if (what < 10) {
    const node = pick(nodes);
    if (node.type !== "separator") await browser.update(node.id, { title: `${node.title.slice(0, 20)}'` });
  } else {
    for (const url of browser.drop(pick(nodes))) deleted.add(url);
  }
}

const seeds = Number(process.env.SEEDS ?? 60);
const first = Number(process.env.SEED ?? 1);

for (const mode of ["", "ended at any moment", "ended, and used before it goes on"]) {
  test(`browsers agree and lose nothing ${mode}`, async () => {
    let twice = 0;
    for (let seed = first; seed < first + seeds; seed++) {
      const random = numbers(seed);
      const devices = [new Device(false), new Device(true), new Device(random(2) === 0)];
      const deleted = new Set<string>();
      const made = new Set<string>();
      try {
        for (let n = 0; n < 120; n++) {
          const device = devices[random(3)]!;
          const { browser } = device;
          if (random(3) > 0) {
            await use(browser, random, deleted, `n${n}`);
            for (const url of browser.urls()) made.add(url);
            continue;
          }
          if (random(2)) device.replica.absorb(devices[random(3)]!.replica.state.outbox, opId);
          if (mode && random(2)) {
            browser.endsAfter = random(12);
            const end = new Promise<boolean>((resolve) => (browser.ended = () => resolve(true)));
            const ended = await Promise.race([end, device.run().then(() => false)]);
            browser.endsAfter = Infinity;
            if (ended && mode.includes("used")) continue;
          }
          assert.equal(await device.run(), undefined);
        }
        await settle(devices);
        const looks = devices.map(({ browser }) => browser.look(false));
        assert.equal(looks[1], looks[0]);
        assert.equal(looks[2], looks[0]);
        const urls = devices[0]!.browser.urls();
        for (const url of made) assert.ok(deleted.has(url) || urls.includes(url), `${url} is lost`);
        const more = urls.length - new Set(urls).size;
        // What was just made when the browser ended the extension, and was moved before it went on, counts as new.
        if (mode.includes("used")) twice += more;
        else assert.equal(more, 0, "something is there twice");
      } catch (error) {
        throw new Error(`seed ${seed}`, { cause: error });
      }
    }
    assert.ok(twice * 50 <= seeds, `${twice} are there twice after ${seeds} runs`);
  });
}

test("places are always between", () => {
  const random = numbers(7);
  const places = between(undefined, undefined, 1, () => random(1000) / 1000);
  for (let n = 0; n < 3000; n++) {
    const at = [0, places.length, random(places.length + 1)][random(3)]!;
    const [lower, upper] = [places[at - 1], places[at]];
    const made = between(lower, upper, 1 + random(4), () => random(1000) / 1000);
    places.splice(at, 0, ...made);
  }
  assert.deepEqual(places, [...new Set(places)].sort());
  assert.ok(places.every((p) => /^[0-9A-Za-z]*[1-9A-Za-z]$/.test(p)));
  assert.ok(Math.max(...places.map((p) => p.length)) < 40);
});

/** Fills "Other bookmarks" with folders of ten. */
async function fill(browser: Browser, count: number, from = 0) {
  const parentId = browser.isFirefox ? "unfiled_____" : "2";
  for (let n = from; n < from + count; n += 10) {
    const folder = await browser.create({ parentId, index: 0, title: `folder ${n}` });
    for (let i = 0; i < 10; i++) {
      await browser.create({ parentId: folder.id, index: i, title: `page ${n + i}`, url: `https://example.org/${n + i}` });
    }
  }
}
const steps = ({ browser, writes }: Device) => browser.changes + writes;

test("two browsers with the same bookmarks keep one of each", async () => {
  const devices = [new Device(false), new Device(true)];
  for (const { browser } of devices) await fill(browser, 200);
  await fill(devices[1]!.browser, 10, 500);
  await settle(devices);
  assert.equal(devices[0]!.browser.look(), devices[1]!.browser.look());
  assert.equal(devices[0]!.browser.urls().length, 210);
  // Nothing was moved or made again: only what the first one did not have.
  assert.equal(devices[1]!.browser.changes, 20 * 11 + 11);
});

test("a bookmark that is there twice stays there twice", async () => {
  const devices = [new Device(false), new Device(true)];
  const { browser } = devices[0]!;
  for (let n = 0; n < 2; n++) await browser.create({ parentId: "1", index: 0, title: "same", url: "https://same.example" });
  await settle(devices);
  for (const device of devices) assert.equal(device.browser.urls().length, 2);
});

for (const gone of ["here", "elsewhere"] as const) {
  test(`it asks before it removes many that are gone ${gone}`, async () => {
    for (const remove of [true, false]) {
      const [a, b] = [new Device(false), new Device(true)];
      await fill(a.browser, 100);
      await settle([a, b]);
      const [asked, other] = gone === "here" ? [a, b] : [b, a];
      if (gone === "here") {
        for (const node of [...a.browser.byId.get("2")!.children!]) a.browser.drop(node);
      } else {
        await a.write(a.list().map(({ id }) => ({ do: "delete", id })));
        b.replica.absorb(a.replica.state.outbox, opId);
      }
      const before = steps(asked);
      const question = await asked.run();
      assert.deepEqual(question, { gone, count: 110 });
      // It asks again until there is an answer, and an answer covers no more than was asked.
      assert.deepEqual(await asked.run({ answer: { gone, count: 109, remove } }), question);
      assert.equal(steps(asked), before);
      assert.equal(await asked.run({ answer: { ...question!, remove } }), undefined);
      await settle([asked]);
      other.replica.absorb(asked.replica.state.outbox, opId);
      if (gone === "here" && remove) assert.equal((await other.run())?.count, 110);
      else if (gone === "here") await settle([a, b]);
      assert.equal(asked.browser.urls().length, remove ? 0 : 100);
      assert.equal(asked.list().length, remove ? 0 : 110);
    }
  });
}

test("other folders of the browser do not count as deleted bookmarks", async () => {
  const [a, b] = [new Device(false), new Device(true)];
  await fill(a.browser, 10);
  await settle([a, b]);
  // Such as those of the user's Google account.
  const { browser } = a;
  browser.top.children!.pop();
  browser.addRoot("9");
  Object.assign(browser.byId.get("9")!, { folderType: "other", syncing: true });
  assert.equal(await a.run(), undefined);
  assert.equal(a.list().length, 11);
  assert.equal(browser.byId.get("9")!.children![0]!.children!.length, 10);
});

test("what one browser cannot show stays on the others", async () => {
  const [chrome, firefox] = [new Device(false), new Device(true)];
  const { browser } = firefox;
  const parentId = "menu________";
  await browser.create({ parentId, index: 0, title: "first", url: "https://first.example" });
  await browser.create({ parentId, index: 1, type: "separator" });
  await browser.create({ parentId, index: 2, title: "often", url: "place:sort=8" });
  await browser.create({ parentId, index: 3, title: "large", url: `data:,${"x".repeat(20_000)}` });
  await firefox.write([
    { do: "put", id: "refused", fields: { kind: "page", title: "no", url: "refused:", parent: "menu", place: "V" } },
    { do: "put", id: "strange", fields: { kind: "tab group", title: "new", parent: "menu", place: "V" } as never },
  ]);
  await settle([chrome, firefox]);
  assert.deepEqual(chrome.browser.urls(), ["https://first.example/"]);
  assert.equal(browser.byId.get(parentId)!.children!.length, 4);
  // Moving around them, in both directions.
  const inMenu = () => browser.byId.get(parentId)!.children!.map(({ title, type }) => title || type).join();
  await chrome.browser.create({ parentId: chrome.browser.byId.get("2")!.children![0]!.id, index: 1, title: "last", url: "https://last.example" });
  await settle([chrome, firefox]);
  assert.deepEqual([...inMenu().split(",")].sort(), ["first", "large", "last", "often", "separator"]);
  assert.equal(chrome.list().length, 5);
});

test("records from elsewhere can say anything", async () => {
  const device = new Device(false);
  const strange: Edit[] = [
    { do: "put", id: "a", fields: { kind: "folder", title: "a", parent: "b", place: "V" } },
    { do: "put", id: "b", fields: { kind: "folder", title: "b", parent: "c", place: "V" } },
    { do: "put", id: "c", fields: { kind: "folder", title: "c", parent: "a", place: "0" } },
    { do: "put", id: "d", fields: { kind: "folder", title: "d", parent: "d", place: "!" } },
    { do: "put", id: "bar", fields: { kind: "folder", title: "not the bar", parent: "bar", place: "V" } },
    { do: "put", id: "e", fields: { kind: "page", title: 7, url: "https://e.example", parent: 1, place: null } as never },
    { do: "put", id: "f", fields: { kind: "page", title: "no address", parent: "a", place: "V" } },
    { do: "put", id: "g", fields: { kind: "page", title: "g", url: "https://g.example", parent: "nobody", place: "V" } },
  ];
  await device.write(strange);
  await settle([device]);
  assert.equal(device.browser.look(), '{"bar":[],"menu":[],"other":["d[]","<https://e.example/>","a[c[b[]]]","g<https://g.example/>"],"mobile":[]}');
  assert.equal(device.list().length, strange.length);
});

test("deleting wins over changing at the same time, but not over adding the same", async () => {
  for (const change of ["title", "url", "move", "add"]) {
    for (const isFirst of [true, false]) {
      const [a, b] = [new Device(false), new Device(true)];
      await fill(a.browser, 10);
      await settle([a, b]);
      const find = ({ browser }: Device) => [...browser.byId.values()].find((n) => n.title === "page 3")!;
      const again = { index: 0, title: "again", url: "https://again.example" };
      if (change === "add") {
        const { id } = await a.browser.create({ parentId: "2", ...again });
        await a.run();
        a.browser.drop(a.browser.byId.get(id)!);
      } else a.browser.drop(find(a));
      if (change === "add") await b.browser.create({ parentId: "unfiled_____", ...again });
      else if (change === "move") await b.browser.move(find(b).id, { parentId: "toolbar_____", index: 0 });
      else if (change === "title") await b.browser.update(find(b).id, { title: "changed" });
      else await b.browser.update(find(b).id, { title: "page 3", url: "https://changed.example" });
      await settle(isFirst ? [a, b] : [b, a]);
      assert.equal(a.browser.look(), b.browser.look());
      assert.equal(a.browser.urls().length, change === "add" ? 11 : 9, `${change} ${isFirst}`);
    }
  }
});
