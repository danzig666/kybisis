// The packages in real browsers, with the real server and the Rust client. The browsers' backgrounds
// are ended all the time.

import assert from "node:assert/strict";
import { after, before, describe, test } from "node:test";

import { Server } from "../../js/service/server.ts";
import { browsers, type Browser, type Tab } from "./browsers.ts";
import { Computer, HERE, sleep, until } from "./computer.ts";

/** The titles in a page's own copy of the list. */
const titles = (tab: Tab) => tab.run<string[]>(`${HERE} return pages.list().map((i) => i.fields.title).sort()`);
const pending = (tab: Tab) => tab.run<number>(`${HERE} return sync.status.pending`);
const save = (tab: Tab, title: string) =>
  tab.run(`${HERE} await add("https://example.org/" + args[0], args[0])`, title);
const alarms = (tab: Tab) =>
  tab.run<string[]>("return (await (globalThis.browser ?? chrome).alarms.getAll()).map((a) => a.name).sort()");

for (const { name, start } of browsers) {
  describe(name, () => {
    let server: Server;
    let browser: Browser;
    let computer: Computer;
    const expected: string[] = [];
    before(async () => {
      // No web page may use this server. The extension has the user's permission instead.
      server = await Server.start('create = "key"', "", []);
      computer = new Computer(server);
      await computer.create();
      browser = await start();
    });
    after(async () => {
      await browser?.close();
      await server?.stop();
    });

    test("nothing wakes it up before it is connected", async () => {
      const tab = await browser.open("popup.html");
      await save(tab, "before");
      expected.push("before");
      await until("rest", async () => (await alarms(tab)).length === 0);
      await tab.close();
    });

    test("it connects by digits, and what was there goes along", async () => {
      await computer.admit(browser);
      await until("the first page", async () => (await computer.titles()).includes("before"));
    });

    test("edits survive a background that is ended at any moment", async () => {
      let ended = 0;
      let halfway = 0;
      for (let n = 0; n < 24; n++) {
        const tab = await browser.open("popup.html");
        await save(tab, `edit ${n}`);
        expected.push(`edit ${n}`);
        await sleep((n % 8) * 15);
        if (await browser.stopBackground()) ended++;
        if ((await alarms(tab)).includes("retry")) halfway++;
        await tab.close();
        if (n % 6 === 0) {
          await computer.put(`computer ${n}`);
          expected.push(`computer ${n}`);
        }
      }
      assert.ok(ended >= 12, `ended ${ended} times`);
      assert.ok(halfway >= 4, `halfway ${halfway} times`);
      await until("all edits on the computer", async () => (await computer.titles()).join() === expected.sort().join());
    });

    test("an alarm sends what was saved without a server", async () => {
      await server.pause();
      const tab = await browser.open("popup.html");
      await save(tab, "offline");
      expected.push("offline");
      assert.ok((await pending(tab)) > 0);
      await tab.close();
      await browser.stopBackground();
      await server.resume();
      await until("the edit on the computer", async () => (await computer.titles()).includes("offline"));
    });

    test("an alarm fetches what others changed while no page is open", async () => {
      await browser.stopBackground();
      await computer.put("from the computer");
      expected.push("from the computer");
      // Whatever a page shows after this, the background had fetched.
      await sleep(12_000);
      await server.pause();
      const tab = await browser.open("popup.html");
      assert.deepEqual(await titles(tab), expected.sort());
      assert.equal(await pending(tab), 0);
      await tab.close();
      await server.resume();
    });

    test("a lost alarm comes back", async () => {
      const tab = await browser.open("popup.html");
      await tab.run("await (globalThis.browser ?? chrome).alarms.clearAll()");
      await browser.stopBackground();
      await save(tab, "again");
      await until("the alarm", async () => (await alarms(tab)).includes("look"));
      await tab.close();
    });
  });
}
