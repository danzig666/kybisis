// A browser and a website for the tests in this directory. They use the Chrome that is installed.

import { readFileSync } from "node:fs";
import { createServer, type Server as Website } from "node:http";
import type { AddressInfo } from "node:net";
import { extname } from "node:path";

import { chromium, type Browser, type BrowserContext, type Page } from "playwright-core";

const TYPES: Record<string, string> = { ".js": "text/javascript", ".html": "text/html" };
const PAGE = `<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width">
<title>Test</title><main><ul></ul></main><script type="module" src="/page.js"></script></html>`;

/** Somebody else's page, for userscripts. */
const FOREIGN = `<!doctype html><html lang="en"><meta charset="utf-8"><title>Shop</title>
<style>button { display: none !important }</style><main><ul></ul><button>Buy</button></main></html>`;

/** Another origin than the service, with a policy as strict as a careful website's. */
export class Site {
  private readonly server: Website;
  private readonly browser: Browser;
  readonly origin: string;
  private readonly contexts: BrowserContext[] = [];
  /** Errors that pages reported by themselves. */
  readonly errors: string[] = [];

  private constructor(server: Website, browser: Browser) {
    this.server = server;
    this.browser = browser;
    this.origin = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  }

  static async open(service: string, args: string[] = []): Promise<Site> {
    const server = createServer((request, response) => {
      const { pathname, searchParams } = new URL(request.url!, "http://localhost");
      const connect = pathname === "/foreign" ? "'none'" : service;
      const styles = pathname === "/foreign" ? "style-src 'unsafe-inline'; " : "";
      if (!searchParams.has("lax")) {
        response.setHeader(
          "content-security-policy",
          `default-src 'none'; script-src 'self'; connect-src ${connect}; ${styles}frame-ancestors 'none'; ` +
            "require-trusted-types-for 'script'",
        );
      }
      try {
        const content = pathname === "/" ? PAGE : pathname === "/foreign" ? FOREIGN : readFileSync(new URL(`../dist/test${pathname}`, import.meta.url));
        response.setHeader("content-type", TYPES[extname(pathname) || ".html"] ?? "application/octet-stream");
        response.end(content);
      } catch {
        response.writeHead(404).end();
      }
    });
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    const executablePath = process.env.KYBISIS_BROWSER;
    const browser = await chromium.launch({ args, ...(executablePath ? { executablePath } : { channel: "chrome" }) });
    return new Site(server, browser);
  }

  /** Another device: a browser profile of its own. */
  async device(options: Parameters<Browser["newContext"]>[0] = {}): Promise<BrowserContext> {
    const context = await this.browser.newContext(options);
    this.contexts.push(context);
    // Tests look into the panel, which other scripts of a page cannot.
    await context.addInitScript(() => {
      const attach = Element.prototype.attachShadow;
      Element.prototype.attachShadow = function (init) {
        return attach.call(this, { ...init, mode: "open" });
      };
    });
    return context;
  }

  async page(context: BrowserContext, query: Record<string, string> = {}, at = `${this.origin}/`): Promise<Page> {
    const page = await context.newPage();
    page.on("pageerror", (error) => this.errors.push(String(error)));
    page.on("console", (message) => {
      if (/Content Security Policy|Trusted/i.test(message.text())) this.errors.push(message.text());
    });
    page.setDefaultTimeout(8000);
    await page.goto(`${at}?${new URLSearchParams(query)}`);
    return page;
  }

  async close(): Promise<void> {
    await Promise.all(this.contexts.map((c) => c.close()));
    await this.browser.close();
    this.server.close();
  }
}
