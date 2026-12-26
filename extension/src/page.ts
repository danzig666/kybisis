// The popup, which saves the open page, and the page with the list and the devices.

import { sha256 } from "@noble/hashes/sha2.js";

import { toHex } from "../../js/src/bytes.ts";
import { Kybisis, type Item } from "../../js/src/kybisis.ts";
import { Connecting } from "../../js/src/connecting.ts";
import { panel } from "../../js/src/panel.ts";
import { checkOrigin } from "../../js/src/service.ts";
import { api } from "./api.ts";
import { options, serverOf, WAKE } from "./shared.ts";
import { store, stored } from "./sharing.ts";

type Page = { url: string; title: string; added: number };

const text = (name: string, ...values: string[]) => api.i18n.getMessage(name, values);
const find = <E extends HTMLElement>(selector: string) => document.querySelector<E>(selector);

function make<K extends keyof HTMLElementTagNameMap>(tag: K, content?: string): HTMLElementTagNameMap[K] {
  const element = document.createElement(tag);
  if (content !== undefined) element.textContent = content;
  return element;
}

/** Two devices that save the same address make the same record. */
const idOf = (url: string) => toHex(sha256(new TextEncoder().encode(url))).slice(0, 32);

/** Other devices can write anything into the list. Only the web's own addresses become links. */
function webAddress(value: unknown): URL | undefined {
  try {
    const url = new URL(String(value));
    return url.protocol === "https:" || url.protocol === "http:" ? url : undefined;
  } catch {
    return undefined;
  }
}

const wake = () => void api.runtime.sendMessage(WAKE).catch(() => {});

function draw(list: HTMLElement, items: readonly Item<Page>[], remove: (id: string) => void) {
  const time = ({ fields }: Item<Page>) => (typeof fields.added === "number" ? fields.added : 0);
  const rows = [...items].sort((a, b) => time(b) - time(a)).map(({ id, fields }) => {
    const row = make("li");
    const url = webAddress(fields.url);
    const title = String(fields.title || fields.url || id);
    const name = url ? make("a", title) : make("span", title);
    if (name instanceof HTMLAnchorElement) {
      name.href = url!.href;
      name.target = "_blank";
      name.rel = "noreferrer";
    }
    const button = make("button", text("remove"));
    button.setAttribute("aria-label", text("removeOne", title));
    button.onclick = () => remove(id);
    row.append(name, button);
    if (url) row.append(make("small", url.host));
    return row;
  });
  list.replaceChildren(...rows);
  find("#empty")!.hidden = rows.length > 0;
}

/** The browser asks the user. Without their yes, the server's answers cannot be read. */
const patternOf = (origin: string) => {
  const { protocol, hostname } = new URL(origin);
  return `${protocol}//${hostname}/*`;
};

async function serverForm(sync: Kybisis) {
  const form = find<HTMLFormElement>("form")!;
  const entry = find<HTMLInputElement>("#server")!;
  const problem = find("#problem")!;
  entry.value = (await serverOf()) ?? "";
  form.onsubmit = async (event) => {
    event.preventDefault();
    problem.textContent = "";
    let origin: string;
    try {
      const typed = entry.value.trim();
      origin = new URL(typed.includes("://") ? typed : `https://${typed}`).origin;
      checkOrigin(origin);
    } catch {
      problem.textContent = text("notAnAddress");
      return;
    }
    // First of all, because it only counts as an answer to the click for a moment.
    if (!(await api.permissions.request({ origins: [patternOf(origin)] }))) {
      problem.textContent = text("notAllowed", new URL(origin).host);
      return;
    }
    await api.storage.local.set({ server: origin });
    location.reload();
  };

  // The vault can be on another server than the one that was entered.
  const allow = find<HTMLButtonElement>("#allow")!;
  const look = async () => {
    const { session } = sync;
    const origin = session.isFree ? undefined : session.device.identity.origin;
    const isMissing = origin !== undefined && !(await api.permissions.contains({ origins: [patternOf(origin)] }));
    allow.hidden = !isMissing;
    if (!isMissing) return;
    allow.textContent = text("allow", new URL(origin).host);
    allow.onclick = async () => {
      if (await api.permissions.request({ origins: [patternOf(origin)] })) await sync.sync();
      await look();
    };
  };
  sync.onStatus(() => void look());
}

async function bookmarks() {
  const box = find<HTMLInputElement>("#share")!;
  const gone = find("#gone")!;
  const draw = async () => {
    box.checked = (await stored("shareBookmarks")) === true && api.bookmarks !== undefined;
    const question = await stored("bookmarkQuestion");
    gone.hidden = !question || (await stored("bookmarkAnswer")) !== undefined;
    if (!question) return;
    const isHere = question.gone === "here";
    gone.querySelector("p")!.textContent = text(isHere ? "goneHere" : "goneElsewhere", String(question.count));
    for (const remove of [true, false]) {
      const button = find<HTMLButtonElement>(remove ? "#goneRemove" : "#goneKeep")!;
      button.textContent = text(remove ? (isHere ? "removeEverywhere" : "removeHere") : isHere ? "bringBack" : "keepHere");
      button.onclick = () => void store({ bookmarkAnswer: { ...question, remove } }).then(wake);
    }
  };
  box.onchange = async () => {
    const isWanted = box.checked;
    const permission = { permissions: ["bookmarks"] } as { permissions: ["bookmarks"] };
    // First of all, because it only counts as an answer to the click for a moment.
    const isAllowed = isWanted && (await api.permissions.request(permission));
    await store({ shareBookmarks: isAllowed });
    if (!isWanted) await api.permissions.remove(permission).catch(() => {});
    await draw();
    wake();
  };
  api.storage.onChanged.addListener(() => void draw());
  await draw();
}

async function start() {
  document.documentElement.lang = api.i18n.getUILanguage();
  for (const element of document.querySelectorAll<HTMLElement>("[data-text]")) {
    element.textContent = text(element.dataset.text!);
  }
  const sync = await Kybisis.open(await options());
  const pages = sync.collection<Page>("pages");
  const failed = (error: unknown) => {
    find("#problem")!.textContent = text("notSaved", String((error as Error)?.message ?? error));
  };
  const change = (edit: Promise<void>) => edit.then(wake, failed);
  const add = (url: string, title: string) => change(pages.put(idOf(url), { url, title, added: Date.now() }));
  pages.subscribe((items) => draw(find("#list")!, items, (id) => void change(pages.delete(id))));

  // The browser may close this page at any moment, and then the worker has to go on.
  let last = "";
  sync.onStatus(({ isConnected, pending }) => {
    const now = `${isConnected} ${pending > 0}`;
    if (now !== last) wake();
    last = now;
  });

  const save = find<HTMLButtonElement>("#save");
  if (save) {
    const [tab] = await api.tabs.query({ active: true, currentWindow: true });
    const url = webAddress(tab?.url);
    save.disabled = !url;
    save.onclick = () => void add(url!.href, tab!.title || url!.href);
    find<HTMLButtonElement>("#more")!.onclick = () => void api.runtime.openOptionsPage().then(() => window.close());
  }
  const devices = find("#devices");
  if (devices) {
    devices.append(panel(sync, { language: api.i18n.getUILanguage() }).element);
    await serverForm(sync);
    await bookmarks();
  }
  return { sync, pages, add, Connecting };
}

const started = start();
if (TEST) Object.assign(window, { started });
