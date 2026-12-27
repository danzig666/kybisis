// The library where it has the least to rely on: in old engines, and on other people's pages.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";

import type { BrowserContext, Page } from "playwright-core";

import { Server } from "../service/server.ts";
import { Storage } from "../test/manager.ts";
import { Site } from "./browser.ts";

let server: Server;
let site: Site;
before(async () => {
  server = await Server.start();
  site = await Site.open(server.origin);
});
after(async () => {
  await site?.close();
  await server?.stop();
});

const on = (page: Page) => page.locator("section");
const button = (page: Page, name: string | RegExp) => page.getByRole("button", { name });
const list = (page: Page, expected: string) =>
  page.waitForFunction(
    (expected) => [...document.querySelectorAll("main > ul > li")].map((e) => e.textContent).join() === expected,
    expected,
  );

async function setUp(page: Page) {
  await button(page, "Start syncing").click();
  await button(page, "Yes, connect to it").click();
  await page.getByRole("textbox").fill(await server.link());
  await button(page, "Continue").click();
  await on(page).getByText("Now connect your other devices").waitFor();
  const digits = on(page).getByText(/\d{3}-\d{3}-\d{3}$/);
  return (await digits.textContent())!.replace("Digits: ", "");
}

async function join(page: Page, digits: string, other: Page) {
  await button(page, "Start syncing").click();
  await button(page, "Yes, connect to it").click();
  await page.getByRole("textbox").fill(digits);
  await button(page, "Continue").click();
  await button(page, "Yes").click();
  await button(other, "Yes").click();
  await on(page).getByText(/^Connected\. .* synced\.$/).waitFor();
  await button(page, "Done").click();
  await button(other, "Done").click();
}

test("everything works without library functions newer than Chromium 68", async () => {
  const old = async () => {
    const context = await site.device();
    await context.addInitScript(() => {
      const missing: [object, string[]][] = [
        [Array.prototype, ["at", "flat", "flatMap", "findLast", "findLastIndex", "toSorted", "toReversed", "with", "toSpliced"]],
        [Object.getPrototypeOf(Uint8Array.prototype), ["at", "findLast", "findLastIndex", "toSorted", "toReversed", "with"]],
        [Uint8Array.prototype, ["toHex", "toBase64", "setFromHex", "setFromBase64"]],
        [Uint8Array, ["fromHex", "fromBase64"]],
        [Object, ["fromEntries", "hasOwn", "groupBy"]],
        [Map, ["groupBy"]],
        [Set.prototype, ["union", "difference", "intersection", "isSubsetOf", "isSupersetOf", "isDisjointFrom"]],
        [String.prototype, ["at", "matchAll", "replaceAll", "trimStart", "trimEnd", "isWellFormed", "toWellFormed"]],
        [Promise, ["allSettled", "any", "withResolvers", "try"]],
        [Element.prototype, ["replaceChildren", "toggleAttribute", "ariaLabel", "checkVisibility"]],
        [Blob.prototype, ["arrayBuffer", "text", "stream", "bytes"]],
        [AbortSignal, ["timeout", "any", "abort"]],
        [AbortSignal.prototype, ["reason", "throwIfAborted"]],
        [ShadowRoot.prototype, ["adoptedStyleSheets"]],
        [CSSStyleSheet.prototype, ["replaceSync", "replace"]],
        [Navigator.prototype, ["locks", "clipboard", "storage", "userAgentData"]],
        [Crypto.prototype, ["randomUUID"]],
        [IDBFactory.prototype, ["databases"]],
        [IDBTransaction.prototype, ["commit", "durability"]],
        [window, ["queueMicrotask", "structuredClone", "WeakRef", "FinalizationRegistry", "AggregateError", "scheduler", "globalThis"]],
      ];
      for (const [target, names] of missing) for (const name of names) delete (target as any)[name];
    });
    return context;
  };
  const query = { relay: server.origin, lax: "" };
  const [a, b] = [await site.page(await old(), { ...query, name: "a" }), await site.page(await old(), { ...query, name: "b" })];
  assert.equal(await a.evaluate(() => typeof (Promise as any).any), "undefined");
  assert.deepEqual(site.errors, []);
  await a.evaluate(async () => (await window.app).films.put("1", { title: "Ran" }));
  await join(b, await setUp(a), a);
  await list(b, "Ran");
  await b.evaluate(async () => (await window.app).films.put("2", { title: "Heat" }));
  await list(a, "Ran,Heat");
  await button(a, "Recovery code").click();
  await button(a, "Make a recovery code").click();
  await a.getByRole("img", { name: "Recovery code" }).waitFor();
  await button(a, "Done").click();
  await button(a, "Export and import").click();
  await button(a, "Export to a file").click();
  await button(a, "Save the file").waitFor();
  assert.deepEqual(site.errors, []);
});

/** A userscript manager: storage that all sites share, and requests that no page's policy stops. */
async function manager(context: BrowserContext, name: string) {
  const storage = new Storage(() => 20);
  const tabs = new Map<Page, ReturnType<Storage["tab"]>>();
  const tab = (page: Page) => {
    if (!tabs.has(page)) tabs.set(page, storage.tab());
    return tabs.get(page)!;
  };
  await context.exposeBinding("gmStorage", async ({ page }, what: "getValue" | "setValue" | "deleteValue" | "listValues", ...rest: string[]) =>
    (tab(page) as any)[what](...rest));
  await context.exposeBinding("gmListen", ({ page }, name: string) => {
    tab(page).addValueChangeListener!(name, () => void page.evaluate((name) => (window as any).gmNews[name](), name).catch(() => {}));
  });
  await context.exposeBinding("gmRequest", async (_source, method: string, url: string, headers: Record<string, string>, body?: number[]) => {
    const answer = await fetch(url, { method, headers, ...(body && { body: new Uint8Array(body) }) });
    return {
      status: answer.status,
      responseHeaders: [...answer.headers].map(([k, v]) => `${k}: ${v}`).join("\r\n"),
      response: [...new Uint8Array(await answer.arrayBuffer())],
    };
  });
  const library = readFileSync(fileURLToPath(new URL("../dist/kybisis.js", import.meta.url)), "utf8");
  // What a userscript has in it, after `@require` of the library.
  await context.addInitScript(`${library};(${script})(Kybisis, ${JSON.stringify({ name, relay: server.origin })})`);
}

function script(library: typeof import("../src/index.ts"), { name, relay }: { name: string; relay: string }) {
  const w = window as any;
  w.gmNews = {};
  const GM = {
    getValue: (key: string) => w.gmStorage("getValue", key),
    setValue: (key: string, value: string) => w.gmStorage("setValue", key, value),
    deleteValue: (key: string) => w.gmStorage("deleteValue", key),
    listValues: () => w.gmStorage("listValues"),
    addValueChangeListener: (key: string, changed: (name: string, before: unknown, after: unknown, remote: boolean) => void) => {
      w.gmNews[key] = () => changed(key, undefined, undefined, true);
      w.gmListen(key);
    },
    xmlHttpRequest: (details: any) => {
      let isStopped = false;
      void (async () => {
        const body = details.data && [...new Uint8Array(await new Response(details.data).arrayBuffer())];
        try {
          const answer = await w.gmRequest(details.method, details.url, details.headers, body);
          if (!isStopped) details.onload({ ...answer, finalUrl: details.url, response: new Uint8Array(answer.response).buffer });
        } catch {
          if (!isStopped) details.onerror();
        }
      })();
      return { abort: () => ((isStopped = true), details.onabort()) };
    },
  };
  document.addEventListener("DOMContentLoaded", async () => {
    const host = library.userscriptHost(GM);
    const store = new library.UserscriptStore(GM, "test", host);
    const sync = await library.Kybisis.open({ app: "test", relay, deviceName: name, store, host, isLive: true });
    const films = sync.collection<{ title: string }>("films");
    films.subscribe((items) => {
      const list = document.querySelector("ul")!;
      list.textContent = "";
      for (const { fields } of items) list.appendChild(document.createElement("li")).textContent = fields.title;
    });
    document.querySelector("main")!.appendChild(library.panel(sync, { language: "en" }).element);
    w.put = (id: string, title: string) => films.put(id, { title });
  });
}

test("a userscript syncs on sites that forbid every connection", async () => {
  const [a, b] = [await site.device(), await site.device()];
  await manager(a, "Laptop");
  await manager(b, "Desktop");
  const port = new URL(site.origin).port;
  const put = (page: Page, id: string, title: string) =>
    page.evaluate(([id, title]) => (window as any).put(id, title), [id, title]);
  // Two sites of one browser that know nothing of each other.
  const [shop, news] = [
    await site.page(a, {}, `http://127.0.0.1:${port}/foreign`),
    await site.page(a, {}, `http://localhost:${port}/foreign`),
  ];
  const other = await site.page(b, {}, `http://localhost:${port}/foreign`);
  // The page's own style hides every button. The panel's are not the page's.
  await button(shop, "Start syncing").waitFor();
  assert.equal(await shop.locator("main > button").isVisible(), false);
  await put(shop, "1", "Ran");
  await list(news, "Ran");
  await join(other, await setUp(shop), shop);
  await list(other, "Ran");
  await on(news).getByText("Everything is synced.").waitFor();
  await put(news, "2", "Heat");
  await put(other, "3", "Alien");
  for (const page of [shop, news, other]) await list(page, "Ran,Heat,Alien");
  assert.deepEqual(site.errors, []);
  // Nothing of this went through the page itself, which may not do it.
  assert.equal(await shop.evaluate((url) => fetch(url).then(() => "reached", () => "refused"), server.origin), "refused");
});
