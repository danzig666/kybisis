// The browsers for the tests: the installed Chrome, and Firefox through geckodriver.
//
// Pages of an extension and its background are reached in different ways. The tests see neither.

import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { createServer } from "node:net";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

import { chromium, type BrowserContext, type CDPSession, type Page } from "playwright-core";

export interface Tab {
  /** Runs the body of an asynchronous function in the page. `args` has the arguments. */
  run<T>(body: string, ...args: unknown[]): Promise<T>;
  close(): Promise<void>;
}

export interface Browser {
  readonly name: string;
  /** Opens a page of the extension. */
  open(path: string): Promise<Tab>;
  /** Ends the background as the browser does it, whatever it is doing. False if it was not running. */
  stopBackground(): Promise<boolean>;
  close(): Promise<void>;
}

const packageOf = (browser: string) => fileURLToPath(new URL(`../dist/test-${browser}`, import.meta.url));

class Chrome implements Browser {
  readonly name = "Chrome";
  private readonly context: BrowserContext;
  private readonly control: CDPSession;
  private readonly id: string;
  private readonly profile: string;

  private constructor(context: BrowserContext, control: CDPSession, id: string, profile: string) {
    this.context = context;
    this.control = control;
    this.id = id;
    this.profile = profile;
  }

  static async start(extension = packageOf("chrome")): Promise<Browser> {
    const profile = mkdtempSync(join(tmpdir(), "kybisis-chrome-"));
    const forget = () => rmSync(profile, { recursive: true, force: true, maxRetries: 5 });
    const executablePath = process.env.KYBISIS_BROWSER;
    const context = await chromium.launchPersistentContext(profile, {
      ...(executablePath ? { executablePath } : { channel: "chrome" }),
      // Chrome itself no longer takes extensions from the command line.
      args: ["--enable-unsafe-extension-debugging"],
      ignoreDefaultArgs: ["--disable-extensions"],
    }).catch((error: unknown) => {
      forget();
      throw error;
    });
    try {
      const control = await context.browser()!.newBrowserCDPSession();
      // Newer than the types of the library.
      const send = control.send.bind(control) as unknown as (method: string, more: object) => Promise<{ id: string }>;
      const { id } = await send("Extensions.loadUnpacked", { path: extension });
      return new Chrome(context, control, id, profile);
    } catch (error) {
      // Nobody else could close it, and the tests would never end.
      await context.close();
      forget();
      throw error;
    }
  }

  async open(path: string): Promise<Tab> {
    const page: Page = await this.context.newPage();
    await page.goto(`chrome-extension://${this.id}/${path}`);
    return {
      run: (body, ...args) => page.evaluate(`(async (...args) => {${body}})(...${JSON.stringify(args)})`),
      close: () => page.close(),
    };
  }

  async stopBackground(): Promise<boolean> {
    const { targetInfos } = await this.control.send("Target.getTargets", { filter: [{ type: "service_worker" }] });
    const worker = targetInfos.find((t) => t.url.startsWith(`chrome-extension://${this.id}/`));
    if (!worker) return false;
    // It may have ended by itself just now.
    return this.control.send("Target.closeTarget", { targetId: worker.targetId }).then(() => true, () => false);
  }

  async close(): Promise<void> {
    await this.context.close();
    rmSync(this.profile, { recursive: true, force: true, maxRetries: 5 });
  }
}

const freePort = () =>
  new Promise<number>((resolve, reject) => {
    const probe = createServer();
    probe.on("error", reject);
    probe.listen(0, "127.0.0.1", () => {
      const { port } = probe.address() as AddressInfo;
      probe.close(() => resolve(port));
    });
  });

const geckodriver = () => (process.env.GECKOWEBDRIVER ? join(process.env.GECKOWEBDRIVER, "geckodriver") : "geckodriver");

class Firefox implements Browser {
  readonly name = "Firefox";
  private readonly driver: ChildProcess;
  private readonly session: string;
  private id = "";
  private host = "";
  /** WebDriver has one current window, so its commands must not mix. */
  private last: Promise<unknown> = Promise.resolve();

  private constructor(driver: ChildProcess, session: string) {
    this.driver = driver;
    this.session = session;
  }

  static async start(): Promise<Browser> {
    const port = await freePort();
    // The background can only be ended from the browser's own context.
    const driver = spawn(geckodriver(), ["--port", String(port), "--allow-system-access"], { stdio: "ignore" });
    try {
      const base = `http://127.0.0.1:${port}/session`;
      const capabilities = {
        alwaysMatch: { browserName: "firefox", "moz:firefoxOptions": { args: ["-headless"] } },
      };
      for (let n = 0; ; n++) {
        try {
          const { sessionId } = await Firefox.ask<{ sessionId: string }>("POST", base, { capabilities });
          const firefox = new Firefox(driver, `${base}/${sessionId}`);
          await firefox.install().catch(async (error: unknown) => {
            await firefox.close();
            throw error;
          });
          return firefox;
        } catch (error) {
          // Until it listens.
          if (n === 50 || !(error instanceof TypeError)) throw error;
          await new Promise((r) => setTimeout(r, 100));
        }
      }
    } catch (error) {
      driver.kill();
      throw error;
    }
  }

  private static async ask<T>(method: string, url: string, body?: object): Promise<T> {
    const headers = { "content-type": "application/json" };
    const response = await fetch(url, { method, headers, ...(body && { body: JSON.stringify(body) }) });
    const { value } = (await response.json()) as { value: T & { error?: string; message?: string } };
    if (!response.ok) throw new Error(`${value.error}: ${value.message}`);
    return value;
  }

  private ask<T>(method: string, path: string, body?: object): Promise<T> {
    return Firefox.ask(method, this.session + path, body);
  }

  private alone<T>(run: () => Promise<T>): Promise<T> {
    const result = this.last.then(run);
    this.last = result.catch(() => {});
    return result;
  }

  private execute<T>(body: string, args: unknown[]): Promise<T> {
    return this.ask("POST", "/execute/sync", { script: `return (async (...args) => {${body}})(...arguments)`, args });
  }

  /** Runs something as a part of the browser. */
  private async inside<T>(body: string): Promise<T> {
    await this.ask("POST", "/moz/context", { context: "chrome" });
    try {
      return await this.execute<T>(body, [this.id]);
    } finally {
      await this.ask("POST", "/moz/context", { context: "content" });
    }
  }

  private async install() {
    this.id = await this.ask("POST", "/moz/addon/install", { path: packageOf("firefox"), temporary: true });
    // Users can refuse what is in the manifest, so Firefox may leave it to them. This is their yes.
    this.host = await this.inside(`
      const policy = WebExtensionPolicy.getByID(args[0]);
      const { ExtensionPermissions } = ChromeUtils.importESModule("resource://gre/modules/ExtensionPermissions.sys.mjs");
      await ExtensionPermissions.add(args[0], { origins: ["http://127.0.0.1/*"], permissions: [] }, policy.extension);
      return policy.mozExtensionHostname;
    `);
  }

  open(path: string): Promise<Tab> {
    return this.alone(async () => {
      const { handle } = await this.ask<{ handle: string }>("POST", "/window/new", { type: "tab" });
      const enter = () => this.ask("POST", "/window", { handle });
      await enter();
      await this.ask("POST", "/url", { url: `moz-extension://${this.host}/${path}` });
      return {
        run: <T>(body: string, ...args: unknown[]) =>
          this.alone(async () => {
            await enter();
            return this.execute<T>(body, args);
          }),
        close: () =>
          this.alone(async () => {
            await enter();
            const [left] = await this.ask<string[]>("DELETE", "/window");
            await this.ask("POST", "/window", { handle: left });
          }),
      };
    });
  }

  stopBackground(): Promise<boolean> {
    return this.alone(() =>
      this.inside<boolean>(`
        const { extension } = WebExtensionPolicy.getByID(args[0]);
        if (extension.backgroundState !== "running") return false;
        // An event, such as a changed bookmark, can start it again at the same moment.
        for (let tries = 0; tries < 10; tries++) {
          await extension.terminateBackground({ ignoreDevToolsAttached: true });
          if (extension.backgroundState !== "running") return true;
        }
        throw new Error("the background is still running");
      `),
    );
  }

  async close(): Promise<void> {
    await this.ask("DELETE", "").catch(() => {});
    this.driver.kill();
  }
}

/** Those that KYBISIS_BROWSERS names, or else those that are there. */
export const browsers: { name: string; start: (extension?: string) => Promise<Browser> }[] = [
  { name: "chrome", start: Chrome.start },
  { name: "firefox", start: Firefox.start },
].filter(({ name }) => {
  const wanted = process.env.KYBISIS_BROWSERS;
  if (wanted) return wanted.split(",").includes(name);
  return name === "chrome" || spawnSync(geckodriver(), ["--version"]).status === 0;
});
