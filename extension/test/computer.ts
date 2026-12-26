// The command line as another device, and what the tests have in common.

import assert from "node:assert/strict";

import { Server } from "../../js/service/server.ts";
import type { Browser } from "./browsers.ts";

const APP = "io.github.danzig666.kybisis-list";
export const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

/** What the pages of the test packages have on `window`. */
export const HERE = "const { sync, pages, add, Connecting } = await window.started;";

export async function until(what: string, check: () => Promise<boolean>, seconds = 40) {
  for (const end = Date.now() + seconds * 1000; !(await check()); await sleep(200)) {
    if (Date.now() > end) throw new Error(`not within ${seconds} seconds: ${what}`);
  }
}

export class Computer {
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
