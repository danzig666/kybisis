// The packages in real browsers, with the real server and the Rust client. The browsers' backgrounds
// are ended all the time.

import assert from "node:assert/strict";
import { after, before, describe, test } from "node:test";

import { Server } from "../../js/service/server.ts";
import { browsers, type Browser, type Tab } from "./browsers.ts";

const APP = "io.github.danzig666.kybisis-list";
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

/** What the pages of the test packages have on `window`. */
const HERE = "const { sync, pages, add, Connecting } = await window.started;";

async function until(what: string, check: () => Promise<boolean>, seconds = 40) {
  for (const end = Date.now() + seconds * 1000; !(await check()); await sleep(200)) {
    if (Date.now() > end) throw new Error(`not within ${seconds} seconds: ${what}`);
  }
}

/** The titles in a page's own copy of the list. */
const titles = (tab: Tab) => tab.run<string[]>(`${HERE} return pages.list().map((i) => i.fields.title).sort()`);
const pending = (tab: Tab) => tab.run<number>(`${HERE} return sync.status.pending`);
const save = (tab: Tab, title: string) =>
  tab.run(`${HERE} await add("https://example.org/" + args[0], args[0])`, title);
const alarms = (tab: Tab) =>
  tab.run<string[]>("return (await (globalThis.browser ?? chrome).alarms.getAll()).map((a) => a.name).sort()");

class Computer {
  private readonly server: Server;
  constructor(server: Server) {
    this.server = server;
  }
  async create() {
    await this.server.rust("computer", "create", await this.server.link(), "--app", APP, "--name", "Computer");
  }
  async put(title: string) {
    await this.server.rust("computer", "put", "pages", title, `title=${title}`);
    await this.server.rust("computer", "sync");
  }
  async titles(): Promise<string[]> {
    await this.server.rust("computer", "sync");
    const listed = await this.server.rust("computer", "list", "pages");
    return [...listed.matchAll(/^\s*title: "(.*)"$/gm)].map((m) => m[1]!).sort();
  }

  /** Connects a browser with the digits that the command line shows. */
  async admit(browser: Browser): Promise<void> {
    const setup = await browser.open("page.html");
    await setup.run("await (globalThis.browser ?? chrome).storage.local.set({ server: args[0] })", this.server.origin);
    await setup.close();
    const tab = await browser.open("page.html");
    const command = this.server.rustProcess("computer", "connect");
    let said = "";
    command.stdout!.on("data", (part) => (said += part));
    command.stderr!.on("data", (part) => (said += part));
    const ended = new Promise((resolve) => command.once("exit", resolve));
    await until("the code", async () => /\b\d{3}-\d{3}-\d{3}\b/.test(said));
    const step = () => tab.run<{ is: string; value?: string }>("const { is, value } = window.flow.step; return { is, value }");
    await tab.run(
      `${HERE} window.flow = new Connecting(sync, () => {}); window.flow.start(); window.flow.enter(args[0])`,
      /\b\d{3}-\d{3}-\d{3}\b/.exec(said)![0],
    );
    await until("the question", async () => (await step()).is === "confirm" && /same number: /.test(said));
    const { value } = await step();
    assert.match(said, new RegExp(`same number: ${value}`));
    command.stdin!.write("y\n");
    await tab.run("window.flow.confirm(true)");
    await until("the connection", async () => (await step()).is === "done");
    await ended;
    await tab.close();
  }
}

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
