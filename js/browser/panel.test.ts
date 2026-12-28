import assert from "node:assert/strict";
import { mkdirSync } from "node:fs";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";

import type { BrowserContext, Page } from "playwright-core";

import { Server } from "../service/server.ts";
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

const pictures = process.env.KYBISIS_PICTURES;
async function picture(page: Page, name: string) {
  if (!pictures) return;
  mkdirSync(pictures, { recursive: true });
  await page.screenshot({ path: `${pictures}/${name}.png`, fullPage: true });
}

const open = (context: BrowserContext, name: string, more: Record<string, string> = {}) =>
  site.page(context, { name, relay: server.origin, ...more });
const put = (page: Page, id: string, title: string) =>
  page.evaluate(async ([id, title]) => (await window.app).films.put(id!, { title: title! }), [id, title]);
const button = (page: Page, name: string | RegExp) => page.getByRole("button", { name });
const titles = async (page: Page) => (await page.locator("main > ul > li").allTextContents()).join();
const list = (page: Page, expected: string) =>
  page.waitForFunction(
    (expected) => [...document.querySelectorAll("main > ul > li")].map((e) => e.textContent).join() === expected,
    expected,
  );
/** What is visible of the panel. Announcements for screen readers repeat some of it. */
const on = (page: Page) => page.locator("section");
/** The text that both screens have to show. */
const value = (page: Page) => page.locator(".value").last().textContent();

test("two browsers connect with digits and stay in sync", async () => {
  const [a, b] = [await site.device(), await site.device({ viewport: { width: 390, height: 800 }, colorScheme: "dark" })];
  const [computer, phone] = [await open(a, "Computer"), await open(b, "Phone")];
  await put(computer, "1", "Ran");
  await put(phone, "2", "Heat");
  await picture(computer, "home-local");
  await button(computer, "Start syncing").click();
  await button(computer, "Yes, connect to it").click();
  await computer.getByRole("textbox").fill(await server.link());
  await computer.getByRole("textbox").press("Enter");
  await on(computer).getByText("Now connect your other devices").waitFor();
  const digits = await on(computer).getByText(/^(Digits: )?\d{3}-\d{3}-\d{3}$/).textContent();
  await picture(computer, "code");

  await button(phone, "Start syncing").click();
  await button(phone, "Yes, connect to it").click();
  await button(phone, "Copy link").waitFor();
  await phone.getByRole("textbox").fill(digits!.replace("Digits: ", ""));
  await picture(phone, "code-phone");
  await button(phone, "Continue").click();
  await on(phone).getByText("Connect to Computer?").waitFor();
  await on(computer).getByText("Let Phone in?").waitFor();
  assert.equal(await value(phone), await value(computer));
  await picture(phone, "confirm-phone");
  await button(phone, "Yes").click();
  await on(phone).getByText("Now confirm on Computer").waitFor();
  await button(computer, "Yes").click();
  await on(phone).getByText("Connected. 2 items synced.").waitFor();
  await on(computer).getByText("Connected.").waitFor();
  await list(phone, "Ran,Heat");
  await list(computer, "Ran,Heat");
  await button(phone, "Done").click();
  await button(computer, "Done").click();
  await on(phone).getByText("Everything is synced.").waitFor();

  await put(phone, "3", "Alien");
  await list(computer, "Ran,Heat,Alien");
  // What is stored survives, and a second tab shares it.
  await phone.reload();
  await list(phone, "Ran,Heat,Alien");
  const tab = await open(b, "Phone");
  await put(tab, "4", "Mirror");
  await list(phone, "Ran,Heat,Alien,Mirror");
  await list(computer, "Ran,Heat,Alien,Mirror");
  await picture(computer, "home");

  await button(computer, "Recently changed").click();
  await on(computer).getByText("Ran: added").waitFor();
  await picture(computer, "recent");
  await button(computer, "Undo: Ran: added").click();
  await list(phone, "Heat,Alien,Mirror");
  await on(computer).getByText("Ran: deleted").waitFor();
  await button(computer, "Back").click();

  // What someone chose of an earlier time, on both.
  await button(computer, "Earlier versions").click();
  await picture(computer, "earlier");
  await button(computer, /^Show: .*before connecting$/).click();
  await on(computer).getByText("Ran: comes back").waitFor();
  await on(computer).getByText("Mirror: is deleted, because it was added later").waitFor();
  for (const name of ["Heat", "Alien", "Mirror"]) await computer.getByLabel(new RegExp(`^${name}: `)).uncheck();
  await picture(computer, "restore");
  await button(computer, "Restore 1 item").click();
  await on(computer).getByText("1 item restored.").waitFor();
  await list(phone, "Ran,Heat,Alien,Mirror");
  await button(computer, "Earlier versions").click();
  await button(computer, /^Show: .*before a restore$/).click();
  await button(computer, "Restore 1 item").click();
  await list(phone, "Heat,Alien,Mirror");

  await button(computer, "Access code").click();
  await button(computer, "Make an access code").click();
  await on(computer).getByText(/^(\w{4}-){7}\w{4}$/).waitFor();
  await computer.getByRole("img", { name: "Access code" }).waitFor();
  await picture(computer, "recovery");
  const code = () => on(computer).getByText(/^(\w{4}-){7}\w{4}$/).textContent();
  const first = await code();
  await button(computer, "Done").click();
  // It is there whenever the user wants it, and only a user who says so gets another one.
  await button(computer, "Access code").click();
  assert.equal(await code(), first);
  await button(computer, "Replace the access code").click();
  await on(computer).getByText("Do this only if somebody else may know it.").waitFor();
  await button(computer, "Cancel").click();
  assert.equal(await code(), first);
  await button(computer, "Replace the access code").click();
  await button(computer, "Replace the access code").click();
  await button(computer, "Done").waitFor();
  assert.notEqual(await code(), first);
  await button(computer, "Done").click();

  await button(computer, "Remove: Phone").click();
  await on(computer).getByText("Remove Phone?").waitFor();
  await button(computer, /^Remove$/).click();
  await on(phone).getByText("This device was disconnected.").waitFor();
  assert.equal(await titles(phone), "Heat,Alien,Mirror");
  assert.deepEqual(site.errors, []);
});

test("two browsers that are connected elsewhere combine what they have", async () => {
  const [computer, phone] = [await open(await site.device(), "Computer"), await open(await site.device(), "Phone")];
  for (const page of [computer, phone]) {
    await button(page, "Start syncing").click();
    await button(page, "Yes, connect to it").click();
    await page.getByRole("textbox").fill(await server.link());
    await page.getByRole("textbox").press("Enter");
    await on(page).getByText("Now connect your other devices").waitFor();
  }
  await put(computer, "1", "Ran");
  await put(phone, "1", "Old");
  await put(phone, "2", "Heat");
  await phone.evaluate(async () => (await window.app).films.delete("1"));
  const digits = async () => {
    const shown = on(computer).getByText(/^(Digits: )?\d{3}-\d{3}-\d{3}$/);
    return (await shown.textContent())!.replace("Digits: ", "");
  };
  await phone.getByRole("textbox").fill(await digits());
  await button(phone, "Continue").click();
  await on(phone).getByText("but not to each other").waitFor();
  await on(computer).getByText("but not to each other").waitFor();
  await button(phone, "Bring everything from here").click();
  await on(phone).getByText("This device leaves the devices").waitFor();
  await picture(phone, "combine");
  await button(phone, "Bring everything from here").click();
  await button(phone, "Copy link").waitFor();
  await button(computer, "Try again").click();
  await phone.getByRole("textbox").fill(await digits());
  await button(phone, "Continue").click();
  await button(phone, "Yes").click();
  await button(computer, "Yes").click();
  for (const page of [computer, phone]) await list(page, "Ran,Heat");
  assert.deepEqual(site.errors, []);
});

test("a remote control is enough", async () => {
  const [a, b] = [await site.device(), await site.device({ viewport: { width: 1280, height: 720 } })];
  const phone = await open(a, "Telefon", { language: "hu-HU" });
  const tv = await open(b, "Television", { remote: "" });
  await put(phone, "1", "Stalker");
  await button(phone, "Szinkronizálás bekapcsolása").click();
  await button(phone, "Igen, csatlakozás hozzá").click();
  await phone.getByRole("textbox").fill(await server.link());
  await button(phone, "Tovább").click();
  await on(phone).getByText("Most csatlakoztasd a többi eszközt").waitFor();
  const digits = (await phone.locator(".value").first().textContent())!.replace(/\D/g, "");

  const focused = () => tv.evaluate(() => {
    const active = document.activeElement?.shadowRoot?.activeElement;
    return (active as HTMLElement | null)?.dataset.name;
  });
  // As an app does when the user moves to the panel.
  await tv.evaluate(() => document.querySelector<HTMLElement>("main > div")!.focus());
  assert.equal(await focused(), "connect");
  await tv.keyboard.press("Enter");
  assert.equal(await focused(), "existing");
  await tv.keyboard.press("Enter");
  await tv.locator(".qr").waitFor();
  await picture(tv, "code-tv");
  // Some with the number keys, the rest on the screen.
  for (const digit of digits.slice(0, 5)) await tv.keyboard.press(digit);
  for (const digit of digits.slice(5)) {
    const place = (name: string) => {
      const at = ["1", "2", "3", "4", "5", "6", "7", "8", "9", "erase", "0", "go"].indexOf(name.replace("digit ", ""));
      return [at % 3, Math.floor(at / 3)] as const;
    };
    const [x, y] = place((await focused())!);
    const [tx, ty] = place(digit);
    for (let n = 0; n < Math.abs(ty - y); n++) await tv.keyboard.press(ty > y ? "ArrowDown" : "ArrowUp");
    for (let n = 0; n < Math.abs(tx - x); n++) await tv.keyboard.press(tx > x ? "ArrowRight" : "ArrowLeft");
    assert.equal(await focused(), `digit ${digit}`);
    await tv.keyboard.press("Enter");
  }
  assert.equal((await tv.locator(".entry").textContent())!.replace(/\D/g, ""), digits);
  await picture(tv, "typed-tv");
  await tv.locator("[data-name=go]").focus();
  await tv.keyboard.press("Enter");
  await on(tv).getByText("Connect to Telefon?").waitFor();
  assert.equal(await focused(), "yes");
  await picture(tv, "confirm-tv");
  await tv.keyboard.press("Enter");
  await on(phone).getByText("Beengeded ezt: Television?").waitFor();
  await picture(phone, "confirm-hu");
  await button(phone, "Igen, ugyanaz").click();
  await on(tv).getByText("Connected. 1 item synced.").waitFor();
  await list(tv, "Stalker");
  await tv.keyboard.press("Enter");
  await on(tv).getByText("Everything is synced.").waitFor();
  await picture(tv, "home-tv");

  // An earlier time, too. The list is drawn again with each choice, and the focus has to stay.
  await put(phone, "2", "Solaris");
  await list(tv, "Stalker,Solaris");
  /** Goes one way until that ends, then the next. */
  const press = async (keys: string[], name: RegExp) => {
    for (const key of keys) {
      for (let before: string | undefined; before !== (await focused()); ) {
        before = await focused();
        if (name.test(before ?? "")) return tv.keyboard.press("Enter");
        await tv.keyboard.press(key);
      }
    }
    assert.fail(`${name} is out of reach, at ${await focused()}`);
  };
  await press(["ArrowDown", "ArrowRight"], /^points$/);
  await on(tv).getByText("Choose a time").waitFor();
  await press(["ArrowUp", "ArrowDown"], /^point /);
  await on(tv).getByText("Solaris: is deleted").waitFor();
  await tv.keyboard.press("Escape");
  await on(tv).getByText("Choose a time").waitFor();
  await press(["ArrowUp", "ArrowDown"], /^point /);
  await on(tv).getByText("Solaris: is deleted").waitFor();
  await press(["ArrowDown"], /^want .*2$/);
  await button(tv, "Restore 1 item").waitFor({ state: "detached" });
  assert.match((await focused())!, /^want .*2$/);
  await tv.keyboard.press("Enter");
  await button(tv, "Restore 1 item").waitFor();
  assert.match((await focused())!, /^want .*2$/);
  await picture(tv, "restore-tv");
  await press(["ArrowUp", "ArrowLeft"], /^restore$/);
  await list(phone, "Stalker");
  await put(phone, "2", "Solaris");
  await list(tv, "Stalker,Solaris");
  assert.equal(await tv.evaluate(() => document.documentElement.scrollWidth > innerWidth), false);
  assert.deepEqual(site.errors, []);
});

test("two new devices need nothing but each other", async () => {
  const own = await Server.start('create = "open"');
  const other = await Site.open(own.origin);
  try {
    const page = async (name: string) =>
      other.page(await other.device(), { name, relay: own.origin, ...(name === "Television" && { remote: "" }) });
    const [tv, laptop] = [await page("Television"), await page("Laptop")];
    await put(laptop, "1", "Ran");
    for (const p of [tv, laptop]) {
      await button(p, "Start syncing").click();
      await button(p, "Yes, connect to it").click();
    }
    const digits = await tv.locator(".value").first().textContent();
    await laptop.getByRole("textbox").fill(digits!.replace("Digits: ", ""));
    await laptop.getByRole("textbox").press("Enter");
    await on(laptop).getByText("Sync with Television, and manage it from here?").waitFor();
    await on(tv).getByText("Connect to Laptop?").waitFor();
    await button(tv, "Yes").click();
    await button(laptop, "Yes").click();
    await on(tv).getByText("Connected. 1 item synced.").waitFor();
    await list(tv, "Ran");
    await button(laptop, "Done").click();
    await button(laptop, "Remove: Television").waitFor();
    assert.deepEqual(other.errors, []);
  } finally {
    await other.close();
    await own.stop();
  }
});

test("a file goes from one browser to another", async () => {
  const [a, b] = [await open(await site.device(), "a"), await open(await site.device(), "b")];
  for (const n of ["1", "2", "3"]) await put(a, n, `Film ${n}`);
  await put(b, "1", "Mine");
  await button(a, "Export and import").click();
  await button(a, "Export to a file").click();
  const passphrase = await on(a).getByText(/^(\w{4}-){6}\w{4}$/).textContent();
  await picture(a, "export");
  const [download] = await Promise.all([a.waitForEvent("download"), button(a, "Save the file").click()]);
  assert.match(download.suggestedFilename(), /^test-\d{4}-\d\d-\d\d\.age$/);
  await button(b, "Export and import").click();
  await b.getByLabel("Import a file").setInputFiles(await download.path());
  await b.getByLabel("Passphrase").fill("wrong");
  await button(b, "Open").click();
  await on(b).getByText(/That didn't work/).waitFor();
  await b.getByLabel("Passphrase").fill(passphrase!);
  await button(b, "Open").click();
  await on(b).getByText("2 items will be added.").waitFor();
  await picture(b, "import");
  await button(b, "Add what is missing").click();
  await on(b).getByText("Imported.").first().waitFor();
  await list(b, "Mine,Film 2,Film 3");
  assert.deepEqual(site.errors, []);
});

test("the store in IndexedDB keeps its promises", async () => {
  const context = await site.device();
  const [one, two] = [await site.page(context), await site.page(context)];
  const result = await one.evaluate(async () => {
    const store = new window.IndexedDbStore("contract");
    const content = (text: string) => new TextEncoder().encode(text);
    const empty = await store.load();
    const buffer = content("..value..").subarray(2, 7);
    const first = await store.commit(0, new Map([["a", buffer], ["b", content("b")]]));
    // Two commits on one revision: exactly one counts, also between two users.
    const other = new window.IndexedDbStore("contract");
    const race = await Promise.all([
      store.commit(1, new Map([["a", undefined], ["c", content("store")]])),
      other.commit(1, new Map([["b", undefined], ["c", content("other")]])),
    ]);
    const { revision, entries } = await other.load();
    return { empty: [empty.revision, empty.entries.size], first, race, revision, entries: [...entries].map(([k, v]) => [k, new TextDecoder().decode(v), v.byteLength, v.buffer.byteLength]) };
  });
  assert.deepEqual(result.empty, [0, 0]);
  assert.equal(result.first, true);
  assert.equal(result.race.filter(Boolean).length, 1);
  assert.equal(result.revision, 2);
  const expected = result.race[0] ? [["b", "b", 1, 1], ["c", "store", 5, 5]] : [["a", "value", 5, 5], ["c", "other", 5, 5]];
  assert.deepEqual(result.entries, expected);

  // Another tab hears of it, and of the end.
  const heard = two.evaluate(() => {
    const store = new window.IndexedDbStore("contract");
    let calls = 0;
    return new Promise<number[]>((resolve) => {
      const seen: number[] = [];
      store.watch(async () => {
        calls++;
        const { revision, entries } = await store.load();
        seen.push(revision, entries.size);
        if (calls === 2) resolve(seen);
      });
      document.title = "ready";
    });
  });
  await two.waitForFunction(() => document.title === "ready");
  await one.evaluate(async () => {
    const store = new window.IndexedDbStore("contract");
    await store.commit(2, new Map([["d", new Uint8Array(3)]]));
    await new Promise((r) => setTimeout(r, 200));
    await store.clear();
  });
  assert.deepEqual(await heard, [3, 3, 4, 0]);

  // The browser throws the database away while it is in use.
  const again = await one.evaluate(async () => {
    const store = new window.IndexedDbStore("contract");
    await store.load();
    await new Promise((resolve) => (indexedDB.deleteDatabase("kybisis contract").onsuccess = resolve));
    const { revision } = await store.load();
    return [revision, await store.commit(0, new Map([["x", new Uint8Array(1)]]))];
  });
  assert.deepEqual(again, [0, true]);
});

test("a first device needs nothing but the address of an open server, or a password", async () => {
  const anyone = await Server.start('create = "open"');
  const other = await Site.open(anyone.origin);
  try {
    const page = await other.page(await other.device(), { name: "Computer", relay: anyone.origin });
    await put(page, "1", "Ran");
    await button(page, "Start syncing").click();
    await picture(page, "another");
    await button(page, "No, this is the first one").click();
    await on(page).getByText("Ready. Now connect your other devices.").waitFor();
    await button(page, "Done").click();
    await on(page).getByText("Everything is synced.").waitFor();
    // The next one connects to it.
    await button(page, "Connect a device").click();
    await button(page, "Copy link").waitFor();
  } finally {
    await other.close();
    await anyone.stop();
  }

  // Elsewhere it takes the password or a link, and there is a place to enter it.
  for (const remote of [false, true]) {
    const own = await Server.start('create = "key"\npassword = "correct horse 2"');
    const there = await Site.open(own.origin);
    try {
      const page = await there.page(await there.device(), { name: "Computer", relay: own.origin, ...(remote && { remote: "" }) });
      await button(page, "Start syncing").click();
      await button(page, "No, this is the first one").click();
      await on(page).getByText("has a password for the first device").waitFor();
      const entry = page.getByRole("textbox", { name: "Password or setup link" });
      await entry.fill("wrong password");
      await entry.press("Enter");
      await on(page).getByText("That isn't the password").waitFor();
      if (!remote) await picture(page, "password");
      await entry.fill(remote ? "" : await own.link());
      if (remote) await entry.pressSequentially("correct horse 2");
      await entry.press("Enter");
      await on(page).getByText("Ready. Now connect your other devices.").waitFor();
    } finally {
      await there.close();
      await own.stop();
    }
  }
});
