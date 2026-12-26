// The bookmarks of real browsers, together in one vault: Chrome and Firefox, or two of the one that is
// there. `bookmarks.test.ts` has the cases that take thousands of tries.

import assert from "node:assert/strict";
import { after, before, test } from "node:test";

import { Server } from "../../js/service/server.ts";
import { browsers, type Browser, type Tab } from "./browsers.ts";
import { Computer, HERE, sleep, until } from "./computer.ts";

const API = "const api = globalThis.browser ?? chrome, { bookmarks } = api;";

/** The bookmarks as text, with the same names for the same folders, and without separators. */
const look = (tab: Tab) =>
  tab.run<string>(`${API}
    const show = (n) => n.type === "separator" ? [] : [n.title + (n.children ? "[" + n.children.flatMap(show).join(" ") + "]" : "")];
    const roots = { bar: "", menu: "", other: "" };
    const names = { 1: "bar", toolbar_____: "bar", 2: "other", unfiled_____: "other", menu________: "menu" };
    for (const root of (await bookmarks.getTree())[0].children) {
      if (!names[root.id]) continue;
      const standIn = root.id === "2" ? root.children.find((n) => n.title === "Bookmarks Menu") : undefined;
      if (standIn) roots.menu = standIn.children.flatMap(show).join(" ");
      roots[names[root.id]] = root.children.filter((n) => n !== standIn).flatMap(show).join(" ");
    }
    return JSON.stringify(roots)`);

/** What a user does: adds, moves within and between folders, renames, deletes. */
const use = (tab: Tab, name: string, times: number) =>
  tab.run(
    `${API}
    const [name, times, isFirefox] = args;
    const pick = (list) => list[Math.floor(Math.random() * list.length)];
    for (let n = 0; n < times; n++) {
      const other = (await bookmarks.getSubTree(isFirefox ? "unfiled_____" : "2"))[0];
      const all = [];
      const collect = (node) => { if (node.title !== "Bookmarks Menu") { all.push(node); node.children?.forEach(collect); } };
      collect(other);
      const folder = pick(all.filter((f) => f.children));
      const node = pick(all.slice(1));
      const what = Math.random();
      if (what < 0.4 || !node) {
        const index = Math.floor(Math.random() * (folder.children.length + 1));
        const title = name + n;
        await bookmarks.create(Math.random() < 0.3 ? { parentId: folder.id, index, title } : { parentId: folder.id, index, title, url: "https://" + title + ".example/" });
      } else if (what < 0.8) {
        const isSame = node.parentId === folder.id;
        const index = Math.floor(Math.random() * (folder.children.length + (isSame && isFirefox ? 0 : 1)));
        // Not into itself.
        await bookmarks.move(node.id, { parentId: folder.id, index }).catch(() => {});
      } else if (what < 0.9) await bookmarks.update(node.id, { title: node.title + "'" });
      else if (!node.children) await bookmarks.remove(node.id);
    }`,
    name,
    times,
    isFirefox(tab),
  );

const isFirefox = (tab: Tab) => tabs.findIndex((t) => t === tab) === 1 && second.name === "firefox";
const second = browsers[1] ?? browsers[0]!;
/** So that a log shows who took part. */
const who = `${browsers[0]!.name} and ${second.name}`;
const all: Browser[] = [];
const tabs: Tab[] = [];
let server: Server;
let computer: Computer;

const enable = (tab: Tab) => tab.run(`${API} await api.storage.local.set({ shareBookmarks: true }); await api.runtime.sendMessage("wake")`);
const agree = async (what: string) => {
  let looks: string[] = [];
  let since = 0;
  await until(what, async () => {
    looks = [await look(tabs[0]!), await look(tabs[1]!)];
    if (looks[0] !== looks[1]) since = 0;
    // They could be the same by chance while something is on its way.
    return looks[0] === looks[1] && ++since >= 8;
  }, 60).catch((error) => {
    throw new Error(`${(error as Error).message}\n${looks.join("\n")}`);
  });
  return looks[0]!;
};

before(async () => {
  server = await Server.start('create = "key"', "", []);
  computer = new Computer(server);
  await computer.create();
  for (const { start } of [browsers[0]!, second]) all.push(await start());
  for (const browser of all) await computer.admit(browser);
  for (const browser of all) tabs.push(await browser.open("page.html"));
});
after(async () => {
  for (const browser of all) await browser.close();
  await server?.stop();
});

test(`${who}: the bookmarks of both are put together, each of them once`, async () => {
  for (const [n, tab] of tabs.entries()) {
    await tab.run(
      `${API}
      const parentId = args[1] ? "unfiled_____" : "2";
      const folder = await bookmarks.create({ parentId, title: "both" });
      for (const title of ["one", "two", "own" + args[0]]) await bookmarks.create({ parentId: folder.id, title, url: "https://" + title + ".example" });`,
      n,
      isFirefox(tab),
    );
  }
  await Promise.all(tabs.map(enable));
  await until("all of them", async () => /own0.*own1|own1.*own0/.test(await look(tabs[0]!)));
  const { other } = JSON.parse(await agree("the first time")) as { other: string };
  assert.match(other, /^both\[one two own. own.\]$/);
});

const added = (looks: string) => looks.match(/r\d+b\dn\d+/g)!;

test(`${who}: they agree again after many changes`, async () => {
  for (let round = 0; round < 3; round++) {
    await Promise.all(tabs.map((tab, n) => use(tab, `r${round}b${n}n`, 6)));
    await sleep(round * 60);
  }
  const looks = await agree("the same bookmarks");
  assert.equal(new Set(added(looks)).size, added(looks).length, looks);
});

test(`${who}: they agree again after many changes, whatever is ended`, async () => {
  for (let round = 3; round < 8; round++) {
    await Promise.all(tabs.map((tab, n) => use(tab, `r${round}b${n}n`, 6)));
    await sleep((round % 4) * 60);
    for (const browser of all) await browser.stopBackground();
  }
  const looks = await agree("the same bookmarks");
  assert.ok(looks.length > 100, looks);
  // One that was just made when the extension ended, and that the user moved before it went on, counts as a
  // new one. That is rare, and nothing is lost.
  const twice = added(looks).length - new Set(added(looks)).size;
  if (twice > 0) console.log(`there twice: ${twice} of ${added(looks).length}`);
});

test(`${who}: it asks before it deletes many of them`, async () => {
  await tabs[0]!.run(`${API}
    const folder = await bookmarks.create({ parentId: "2", title: "many" });
    for (let n = 0; n < 80; n++) await bookmarks.create({ parentId: folder.id, title: "m" + n, url: "https://m.example/" + n });`);
  await until("the many", async () => /m79\b/.test(await look(tabs[1]!)));
  await agree("the many");
  await tabs[0]!.run(`${API}
    const [folder] = await bookmarks.search({ title: "many" });
    await bookmarks.removeTree(folder.id);`);
  const question = (tab: Tab) => tab.run<string>(`const gone = document.querySelector("#gone"); return gone.hidden ? "" : gone.innerText`);
  const answer = (tab: Tab, button: string) => tab.run(`document.querySelector(args[0]).click()`, button);
  await until("the question here", async () => /81 bookmarks are gone from this browser/.test(await question(tabs[0]!)));
  assert.match(await look(tabs[1]!), /m79\b/);
  await answer(tabs[0]!, "#goneRemove");
  await until("the question there", async () => /81 bookmarks were deleted on another device/.test(await question(tabs[1]!)));
  assert.match(await look(tabs[1]!), /m79\b/);
  await answer(tabs[1]!, "#goneKeep");
  await until("them back", async () => /many\[m0 .*m79\]/.test(await look(tabs[0]!)));
  await agree("the end");
  for (const tab of tabs) assert.equal(await question(tab), "");
});

test(`${who}: without it, everything stays as it is`, async () => {
  await tabs[0]!.run(`${API} await api.storage.local.set({ shareBookmarks: false }); await api.runtime.sendMessage("wake")`);
  const before = await look(tabs[0]!);
  await tabs[1]!.run(`${API} for (const n of await bookmarks.search({ title: "many" })) await bookmarks.update(n.id, { title: "changed" })`);
  await until("the change at the server", async () => (await tabs[0]!.run<string>(`${HERE} await sync.sync(); return JSON.stringify(sync.collection("bookmarks").list())`)).includes("changed"));
  await sleep(1000);
  assert.equal(await look(tabs[0]!), before);
  assert.deepEqual(await tabs[0]!.run(`${API} return Object.keys(await api.storage.local.get()).sort()`), ["server", "shareBookmarks"]);
});
