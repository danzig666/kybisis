// Keeps the browser's bookmarks and the shared records the same.
//
// `reconcile` compares three things: the browser, the records, and what both were when they last
// agreed (`Base`). It does not matter which events led to it, or how many got lost. If the browser
// ends it in the middle, the next time finds the same or less to do, because whatever is on one side
// only is first compared with the other side's.

import { sha256 } from "@noble/hashes/sha2.js";

import { toHex } from "../../js/src/bytes.ts";

export const ROOTS = ["bar", "menu", "other", "mobile"] as const;
export type Root = (typeof ROOTS)[number];
export type Kind = "page" | "folder" | "separator";

/** What browsers have in common. */
export interface Node {
  id: string;
  parentId?: string;
  index?: number;
  title: string;
  url?: string;
  /** Firefox only. */
  type?: string;
  /** Chrome only. */
  folderType?: string;
  syncing?: boolean;
  children?: Node[];
}

export interface Bookmarks {
  getTree(): Promise<Node[]>;
  create(made: { parentId: string; index: number; title?: string; url?: string; type?: "separator" }): Promise<Node>;
  move(id: string, to: { parentId: string; index: number }): Promise<Node>;
  update(id: string, to: { title: string; url?: string }): Promise<Node>;
  /** Refuses folders that are not empty. */
  remove(id: string): Promise<void>;
}

export interface Fields {
  kind: Kind;
  title: string;
  url?: string;
  /** The ID of a folder's record, or a root. */
  parent: string;
  /** Orders the content of a folder, see `between`. */
  place: string;
}

export type Edit =
  | { do: "put"; id: string; fields: Fields }
  | { do: "patch"; id: string; fields: Partial<Fields> }
  | { do: "delete"; id: string };

export interface Records {
  list(): readonly { id: string; fields: object }[];
  write(edits: readonly Edit[]): Promise<void>;
}

/** A bookmark for which both sides agreed. */
interface Entry {
  node: string;
  parent: string;
  place: string;
  title: string;
  url: string;
  /** What the browser made of them, if that is something else. */
  nodeTitle?: string;
  nodeUrl?: string;
}

const entryOf = (node: { id: string; title: string; url: string }, item: Omit<Entry, "node">): Entry => {
  const { parent, place, title, url } = item;
  return {
    node: node.id, parent, place, title, url,
    ...(node.title !== title && { nodeTitle: node.title }),
    ...(node.url !== url && { nodeUrl: node.url }),
  };
};
const hasNewTitle = (entry: Entry, node: { title: string }) => node.title !== (entry.nodeTitle ?? entry.title);
const hasNewUrl = (entry: Entry, node: { url: string }) => node.url !== (entry.nodeUrl ?? entry.url);

export interface Base {
  /** The browser's own folders. If they are others now, the rest says nothing about them. */
  roots: Partial<Record<Root, string>>;
  /** Folders for roots that this browser does not have. */
  standIns: Partial<Record<Root, string>>;
  entries: Record<string, Entry>;
}

/** Many bookmarks are gone on one side. The user has to say whether they meant that. */
export interface Question {
  /** Where they are gone. */
  gone: "here" | "elsewhere";
  count: number;
}

export interface Options {
  /** Firefox: it has separators, and counts places in a folder without the node that moves. */
  isFirefox: boolean;
  /** The user's answer. It does not cover more than `count`. */
  answer?: Question & { remove: boolean };
  random?: () => number;
  /** Called now and then with the state so far. */
  save?: (base: Base) => Promise<void>;
}

const STAND_INS: Record<Root, string> = {
  bar: "Bookmarks Toolbar",
  menu: "Bookmarks Menu",
  other: "Other Bookmarks",
  mobile: "Mobile Bookmarks",
};
const FOLDERS: Record<string, Root> = {
  "bookmarks-bar": "bar", "1": "bar", toolbar_____: "bar",
  menu________: "menu",
  other: "other", "2": "other", unfiled_____: "other",
  mobile: "mobile", "3": "mobile", mobile______: "mobile",
};
/** One edit has to fit into 64 KiB, encrypted. */
const MAX_TEXT = 16 * 1024;
const MANY = 20;

const isRoot = (id: string): id is Root => (ROOTS as readonly string[]).includes(id);
const compare = (a: string, b: string) => (a < b ? -1 : a > b ? 1 : 0);

export const emptyBase = (): Base => ({ roots: {}, standIns: {}, entries: {} });

// Order -------------------------------------------------------------------------------------------

const DIGITS = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const STEP = 62n ** 2n;

/**
 * Places are fractions between 0 and 1 in base 62, without "0." and without zeros at the end. So there
 * is always one between two others. Gives `count` of them, partly random, so that two devices that
 * insert at the same spot do not choose the same.
 */
export function between(
  lower: string | undefined,
  upper: string | undefined,
  count: number,
  random: () => number = Math.random,
): string[] {
  for (let length = Math.max(6, lower?.length ?? 0, upper?.length ?? 0); ; length++) {
    const number = (place: string) =>
      [...place.padEnd(length, "0")].reduce((sum, digit) => sum * 62n + BigInt(DIGITS.indexOf(digit)), 0n);
    const end = 62n ** BigInt(length);
    let low = lower === undefined ? 0n : number(lower);
    const high = upper === undefined ? end : number(upper);
    if (lower === undefined && upper === undefined) low = end / 2n;
    let step = (high - low) / BigInt(count + 1);
    if (step < 4n) continue;
    // At an open end, small steps leave room for many more.
    if ((lower === undefined || upper === undefined) && step > STEP) {
      step = STEP;
      if (upper !== undefined) low = high - step * BigInt(count + 1);
    }
    const free = Number(step / 2n < STEP ? step / 2n : STEP);
    return Array.from({ length: count }, (_, n) => {
      let rest = low + step * BigInt(n + 1) - BigInt(Math.floor(random() * free));
      let place = "";
      for (let i = 0; i < length; i++, rest /= 62n) place = DIGITS[Number(rest % 62n)] + place;
      return place.replace(/0+$/, "");
    });
  }
}

const placeOf = (value: unknown) =>
  typeof value === "string" && /^[0-9A-Za-z]{0,255}[1-9A-Za-z]$/.test(value) ? value : "";

/** The positions of a longest part of `values` that is in order already. */
function inOrder<T>(values: readonly T[], isLess: (a: T, b: T) => boolean): Set<number> {
  const ends: number[] = [];
  const before: number[] = [];
  values.forEach((value, i) => {
    let [from, to] = [0, ends.length];
    while (from < to) {
      const middle = (from + to) >> 1;
      if (isLess(values[ends[middle]!]!, value)) from = middle + 1;
      else to = middle;
    }
    before[i] = from > 0 ? ends[from - 1]! : -1;
    ends[from] = i;
  });
  const kept = new Set<number>();
  for (let i = ends.at(-1) ?? -1; i >= 0; i = before[i]!) kept.add(i);
  return kept;
}

// The two sides -----------------------------------------------------------------------------------

interface Item extends Fields {
  id: string;
  url: string;
}

/** What the records say, made into a tree. All devices make the same one, whatever the records are. */
class View {
  /** Also those that this version cannot show. They are not deleted. */
  readonly known = new Set<string>();
  readonly items = new Map<string, Item>();
  private readonly inside = new Map<string, Item[]>();
  /** Those that cannot be where they should, by the folder that the record names. */
  private readonly strays = new Map<string, Item[]>();

  constructor(records: ReturnType<Records["list"]>) {
    for (const { id, fields } of records) {
      this.known.add(id);
      const { kind, title, url, parent, place } = fields as Record<string, unknown>;
      if (isRoot(id) || (kind !== "page" && kind !== "folder" && kind !== "separator")) continue;
      if (kind === "page" && typeof url !== "string") continue;
      this.items.set(id, {
        id,
        kind,
        title: typeof title === "string" ? title : "",
        url: kind === "page" ? (url as string) : "",
        parent: typeof parent === "string" ? parent : "other",
        place: placeOf(place),
      });
    }
    // The folder may have been deleted while something was put into it.
    for (const item of this.items.values()) {
      if (!isRoot(item.parent) && this.items.get(item.parent)?.kind !== "folder") item.parent = "other";
    }
    // Two devices may have moved two folders into each other.
    const safe = new Set<string>(ROOTS);
    for (const id of [...this.items.keys()].sort(compare)) {
      const path: string[] = [];
      let at = id;
      while (!safe.has(at) && !path.includes(at)) {
        path.push(at);
        at = this.items.get(at)!.parent;
      }
      if (!safe.has(at)) this.items.get(path.slice(path.indexOf(at)).sort(compare)[0]!)!.parent = "other";
      for (const passed of path) safe.add(passed);
    }
    for (const { id, fields } of records) {
      const item = this.items.get(id);
      if (!item) continue;
      const add = (to: Map<string, Item[]>, folder: string) => {
        const items = to.get(folder);
        if (items) items.push(item);
        else to.set(folder, [item]);
      };
      add(this.inside, item.parent);
      const { parent } = fields as { parent?: unknown };
      if (typeof parent === "string" && parent !== item.parent) add(this.strays, parent);
    }
    for (const siblings of this.inside.values()) {
      siblings.sort((a, b) => compare(a.place, b.place) || compare(a.id, b.id));
    }
  }

  in(folder: string): readonly Item[] {
    return this.inside.get(folder) ?? [];
  }

  /** What was put into a folder that is deleted, or that is inside of itself. */
  strayed(folder: string): readonly Item[] {
    return this.strays.get(folder) ?? [];
  }
}

interface Shown {
  id: string;
  parent: string;
  kind: Kind;
  title: string;
  url: string;
  /** Not for other devices: a query of Firefox's, or too large. */
  isLeftOut: boolean;
}

class Tree {
  readonly roots: Partial<Record<Root, string>> = {};
  readonly nodes = new Map<string, Shown>();
  readonly inside = new Map<string, string[]>();

  constructor([top]: Node[]) {
    const folders = top?.children ?? [];
    for (const folder of folders) {
      const root = FOLDERS[folder.folderType ?? folder.id];
      // Chrome can have two of a kind, one of them for the user's Google account.
      if (!root || (this.roots[root] !== undefined && !folder.syncing)) continue;
      this.roots[root] = folder.id;
    }
    const queue = folders.filter((f) => Object.values(this.roots).includes(f.id));
    for (const folder of queue) {
      const children = folder.children ?? [];
      this.inside.set(folder.id, children.map((c) => c.id));
      for (const { id, type, title, url = "", ...node } of children) {
        const kind = type === "separator" ? "separator" : url || type === "bookmark" ? "page" : "folder";
        const isLeftOut = kind === "page" && (/^place:/i.test(url) || title.length + url.length > MAX_TEXT);
        const text = kind === "separator" ? { title: "", url: "" } : { title, url };
        this.nodes.set(id, { id, parent: folder.id, kind, ...text, isLeftOut });
        if (kind === "folder") queue.push({ id, title, ...node });
      }
    }
  }
}

function sameAddress(a: string, b: string): boolean {
  return a === b || normal(a) === normal(b);
}

function normal(url: string): string {
  try {
    return new URL(url).href;
  } catch {
    return url;
  }
}

const likeness = (x: { kind: Kind; title: string; url: string }) =>
  JSON.stringify([x.kind, x.title.replace(/\s+/g, " ").trim(), normal(x.url)]);

const freshId = () => toHex(crypto.getRandomValues(new Uint8Array(16)));

/**
 * Two browsers that begin at the same moment, before they know of each other, make the same records of
 * the same bookmarks. Not for later ones: if somebody else had deleted the same one, that would count.
 */
function firstId({ kind, title, url }: Shown, parent: string, isTaken: (id: string) => boolean): string {
  for (let n = 0; ; n++) {
    const text = JSON.stringify([parent, kind, title, normal(url), n]);
    const id = toHex(sha256(new TextEncoder().encode(text))).slice(0, 32);
    if (!isTaken(id)) return id;
  }
}

// Reconciling -------------------------------------------------------------------------------------

/**
 * Brings the browser's changes to the records, and then the browser to what the records say. Changes
 * `base` as it goes. If it has a question, it changes nothing, and wants the answer the next time.
 */
export async function reconcile(
  base: Base,
  browser: Bookmarks,
  records: Records,
  options: Options,
): Promise<Question | undefined> {
  const tree = new Tree(await browser.getTree());
  if (tree.roots.other === undefined) throw new Error("the browser has no place for other bookmarks");
  for (const root of ROOTS) {
    // Chrome makes some of its folders later. The one in use goes on, or everything in it would move.
    if (tree.nodes.has(base.standIns[root] ?? "")) delete tree.roots[root];
  }
  if (ROOTS.some((root) => base.roots[root] !== tree.roots[root])) {
    // Such as another account's. That they do not have a bookmark does not mean that it was deleted.
    base.standIns = {};
    base.entries = {};
    base.roots = { ...tree.roots };
  }
  const view = new View(records.list());
  const { entries } = base;
  const goneHere: string[] = [];
  for (const [id, entry] of Object.entries(entries)) {
    if (tree.nodes.has(entry.node)) continue;
    const item = view.items.get(id);
    const isSame = item && item.title === entry.title && item.url === entry.url && item.parent === entry.parent;
    if (isSame) goneHere.push(id);
    // Gone on both sides, or changed by somebody else since. That counts for more, so it comes back.
    else delete entries[id];
  }
  const isFirst = Object.keys(entries).length === 0;
  const matched = match(base, tree, view);

  const goneElsewhere = () => Object.keys(entries).filter((id) => !view.known.has(id) && !isChanged(id));
  const idOf = new Map(Object.entries(entries).map(([id, { node }]) => [node, id]));
  for (const root of ROOTS) {
    const node = tree.roots[root] ?? base.standIns[root];
    if (node !== undefined) idOf.set(node, root);
  }
  const isChanged = (id: string) => {
    const [entry, node] = [entries[id]!, tree.nodes.get(entries[id]!.node)!];
    const isMoved = idOf.get(node.parent) !== entry.parent;
    return !node.isLeftOut && (isMoved || hasNewTitle(entry, node) || hasNewUrl(entry, node));
  };

  const total = Object.keys(entries).length;
  const { answer } = options;
  /** False if the user has to be asked. */
  const decide = (gone: Question["gone"], ids: string[]) => {
    if (ids.length <= MANY || ids.length <= total / 4) return true;
    if (answer?.gone !== gone || ids.length > answer.count) return false;
    // Without what it knows about them, it takes them for new ones on the side that still has them.
    if (!answer.remove) for (const id of ids.splice(0)) delete entries[id];
    return true;
  };
  const elsewhere = goneElsewhere();
  if (!decide("here", goneHere)) return { gone: "here", count: goneHere.length };
  if (!decide("elsewhere", elsewhere)) return { gone: "elsewhere", count: elsewhere.length };
  for (const [node, id] of idOf) if (!isRoot(id) && !entries[id]) idOf.delete(node);

  const edits: Edit[] = goneHere.map((id) => ({ do: "delete", id }));
  collect(edits, base, tree, view, idOf, matched, isFirst, options.random);
  for (let from = 0; from < edits.length; from += 100) await records.write(edits.slice(from, from + 100));
  for (const id of goneHere) delete entries[id];
  if (edits.length > 0) await options.save?.(base);

  await show(base, browser, tree, new View(records.list()), new Set(elsewhere), options);
  return undefined;
}

/** Finds bookmarks that both sides have and that `base` does not know as the same. Gives their IDs. */
function match(base: Base, tree: Tree, view: View): Set<string> {
  const matched = new Set<string>();
  const { entries, standIns } = base;
  const idOf = new Map(Object.entries(entries).map(([id, { node }]) => [node, id]));
  for (const root of ROOTS) {
    if (tree.roots[root] !== undefined) continue;
    if (standIns[root] !== undefined && !tree.nodes.has(standIns[root])) delete standIns[root];
    standIns[root] ??= tree.inside.get(tree.roots.other!)!.find((id) => {
      const { kind, title } = tree.nodes.get(id)!;
      return kind === "folder" && title === STAND_INS[root] && !idOf.has(id);
    });
  }
  const queue: [node: string, id: string][] = [];
  for (const root of ROOTS) {
    const node = tree.roots[root] ?? standIns[root];
    if (node !== undefined) queue.push([node, root]);
  }
  const taken = new Set(Object.values(standIns));
  for (const [folder, parent] of queue) {
    const free = new Map<string, Item[]>();
    for (const item of [...view.in(parent), ...view.strayed(parent)]) {
      if (entries[item.id]) continue;
      const key = likeness(item);
      free.set(key, [...(free.get(key) ?? []), item]);
    }
    for (const id of tree.inside.get(folder)!) {
      const node = tree.nodes.get(id)!;
      if (taken.has(id) || node.isLeftOut) continue;
      if (!idOf.has(id)) {
        const item = free.get(likeness(node))?.shift();
        if (!item) continue;
        entries[item.id] = entryOf(node, { ...item, parent });
        idOf.set(id, item.id);
        matched.add(item.id);
      }
      if (node.kind === "folder") queue.push([id, idOf.get(id)!]);
    }
  }
  return matched;
}

/** Finds what was made, changed and moved in the browser. */
function collect(
  edits: Edit[],
  base: Base,
  tree: Tree,
  view: View,
  idOf: Map<string, string>,
  matched: Set<string>,
  isFirst: boolean,
  random?: () => number,
): void {
  const { entries } = base;
  const isShared = (id: string) => !tree.nodes.get(id)!.isLeftOut && !isRoot(idOf.get(id) ?? "");
  const queue = ROOTS.map((root) => tree.roots[root] ?? base.standIns[root]).filter((n) => n !== undefined);
  for (const folder of queue) {
    const parent = idOf.get(folder)!;
    const nodes = tree.inside.get(folder)!.filter(isShared).map((id) => tree.nodes.get(id)!);
    for (const { id, kind } of nodes) if (kind === "folder") queue.push(id);

    // Those that were here before and are still in the order of that time stay where they are. So do
    // those that were just found on both sides: the order of the records counts for them.
    const isOld = ({ id }: Shown) => entries[idOf.get(id) ?? ""]?.parent === parent;
    const old = nodes.filter((node) => isOld(node) && !matched.has(idOf.get(node.id)!));
    const kept = inOrder(old, (a, b) => {
      const [x, y] = [idOf.get(a.id)!, idOf.get(b.id)!];
      return (compare(entries[x]!.place, entries[y]!.place) || compare(x, y)) < 0;
    });
    const isKept = new Set(old.filter((_, i) => kept.has(i)));
    for (const node of nodes) if (matched.has(idOf.get(node.id) ?? "")) isKept.add(node);

    const others = view.in(parent).filter(({ id }) => {
      const node = entries[id] && tree.nodes.get(entries[id].node);
      return !node || node.parent !== folder || isKept.has(node);
    });
    let from = 0;
    while (from < nodes.length) {
      if (isKept.has(nodes[from]!)) {
        patch(edits, entries, view, idOf.get(nodes[from]!.id)!, nodes[from]!, {});
        from++;
        continue;
      }
      let to = from;
      while (to < nodes.length && !isKept.has(nodes[to]!)) to++;
      // Behind the one before, wherever that is now.
      let at = -1;
      for (let i = from - 1; i >= 0 && at < 0; i--) at = others.findIndex(({ id }) => id === idOf.get(nodes[i]!.id));
      const lower = others[at]?.place || undefined;
      const upper = others.slice(at + 1).find(({ place }) => place > (lower ?? ""))?.place;
      const places = between(lower, upper, to - from, random);
      for (const place of places) {
        const node = nodes[from++]!;
        let id = idOf.get(node.id);
        if (id !== undefined && view.known.has(id)) {
          patch(edits, entries, view, id, node, { parent, place });
          continue;
        }
        // New here, or deleted elsewhere while it was changed here.
        if (id !== undefined && !isChangedHere(entries[id]!, node, parent)) continue;
        id ??= isFirst ? firstId(node, parent, (id) => view.known.has(id) || entries[id] !== undefined) : freshId();
        idOf.set(node.id, id);
        const { kind, title, url } = node;
        const fields: Fields = { kind, title, parent, place, ...(kind === "page" && { url }) };
        edits.push({ do: "put", id, fields });
        entries[id] = entryOf(node, { parent, place, title, url });
      }
    }
  }
}

const isChangedHere = (entry: Entry, node: Shown, parent: string) =>
  entry.parent !== parent || hasNewTitle(entry, node) || hasNewUrl(entry, node);

function patch(
  edits: Edit[],
  entries: Base["entries"],
  view: View,
  id: string,
  node: Shown,
  where: { parent?: string; place?: string },
): void {
  const entry = entries[id]!;
  if (!view.known.has(id)) {
    // Deleted elsewhere. What was changed here since is worth more than that.
    if (!isChangedHere(entry, node, entry.parent)) return;
    const { kind, title, url } = node;
    const { parent, place } = { ...entry, ...where };
    edits.push({ do: "put", id, fields: { kind, title, parent, place, ...(kind === "page" && { url }) } });
    return;
  }
  const item = view.items.get(id);
  if (!item) return;
  const fields: Partial<Fields> = { ...where };
  if (hasNewTitle(entry, node) && node.title !== item.title) fields.title = node.title;
  if (item.kind === "page" && hasNewUrl(entry, node) && !sameAddress(node.url, item.url)) fields.url = node.url;
  if (Object.keys(fields).length > 0) edits.push({ do: "patch", id, fields });
}

/** Makes the browser look like the records, in as few steps as it can. */
async function show(
  base: Base,
  browser: Bookmarks,
  tree: Tree,
  view: View,
  gone: ReadonlySet<string>,
  options: Options,
): Promise<void> {
  const { entries, standIns } = base;
  const { isFirefox, save } = options;
  let steps = 0;
  // What it made and could not save anymore is a new bookmark the next time, if the user has moved it by
  // then. So it saves often, and with many bookmarks after every hundredth part of them.
  const stepped = async () => {
    if (++steps * 100 < Object.keys(entries).length) return;
    steps = 0;
    await save?.(base);
  };
  let failed: unknown;
  /** One bookmark that this browser refuses must not stop the others. It tries again the next time. */
  const attempt = async (step: () => Promise<void>): Promise<boolean> => {
    try {
      await step();
      await stepped();
      return true;
    } catch (error) {
      failed ??= error;
      return false;
    }
  };

  const queue: [id: string, node: string][] = [];
  for (const root of ROOTS) {
    let node = tree.roots[root] ?? standIns[root];
    if (node === undefined && view.in(root).some(({ kind }) => isFirefox || kind !== "separator")) {
      const parentId = tree.roots.other!;
      const siblings = tree.inside.get(parentId)!;
      const made = await browser.create({ parentId, index: siblings.length, title: STAND_INS[root] });
      node = standIns[root] = made.id;
      siblings.push(node);
      tree.inside.set(node, []);
    }
    if (node !== undefined) queue.push([root, node]);
  }

  for (const [folder, parentId] of queue) {
    const inside = tree.inside.get(parentId)!;
    const items = view.in(folder).filter(({ id, kind }) => {
      if (kind === "separator" && !isFirefox) return false;
      const node = entries[id] && tree.nodes.get(entries[id].node);
      return !node || node.kind === kind;
    });
    const at = new Map(inside.map((node, i) => [node, i]));
    const here = items.filter(({ id }) => at.has(entries[id]?.node ?? ""));
    const kept = inOrder(here, (a, b) => at.get(entries[a.id]!.node)! < at.get(entries[b.id]!.node)!);
    const stays = new Set(here.filter((_, i) => kept.has(i)));

    let last: string | undefined;
    for (const item of items) {
      const { id, kind, title, url, place } = item;
      const index = last === undefined ? 0 : inside.indexOf(last) + 1;
      const entry = entries[id];
      if (!entry) {
        const made = await attempt(async () => {
          const what = kind === "separator" ? { type: kind } : kind === "folder" ? { title } : { title, url };
          const node = await browser.create({ parentId, index, ...what });
          inside.splice(index, 0, node.id);
          const [nodeTitle, nodeUrl] = kind === "separator" ? ["", ""] : [node.title, node.url ?? ""];
          const shown = { id: node.id, parent: parentId, kind, title: nodeTitle, url: nodeUrl, isLeftOut: false };
          entries[id] = entryOf(shown, { parent: folder, place, title, url });
          tree.nodes.set(node.id, shown);
          if (kind === "folder") tree.inside.set(node.id, []);
        });
        if (!made) continue;
      } else {
        const node = tree.nodes.get(entry.node)!;
        if (!stays.has(item)) {
          const moved = await attempt(async () => {
            const siblings = tree.inside.get(node.parent)!;
            const from = siblings.indexOf(node.id);
            const isBehind = siblings === inside && from < index;
            await browser.move(node.id, { parentId, index: isFirefox && isBehind ? index - 1 : index });
            siblings.splice(from, 1);
            inside.splice(isBehind ? index - 1 : index, 0, node.id);
            node.parent = parentId;
          });
          if (!moved) continue;
        }
        entry.parent = folder;
        entry.place = place;
        const isOther = node.title !== title || !sameAddress(node.url, url);
        const isNews = entry.title !== title || entry.url !== url;
        if (isNews && isOther && !node.isLeftOut && kind !== "separator") {
          const changed = await attempt(async () => {
            const now = await browser.update(node.id, kind === "page" ? { title, url } : { title });
            [node.title, node.url] = [now.title, now.url ?? ""];
          });
          if (!changed) {
            last = node.id;
            continue;
          }
        }
        if (!node.isLeftOut) entries[id] = entryOf(node, { parent: folder, place, title, url });
      }
      last = entries[id]!.node;
      if (kind === "folder") queue.push([id, last]);
    }
  }

  // From the inside out. A folder that got something else in the meantime stays, and counts as new.
  const depth = (node: string): number => (tree.nodes.has(node) ? 1 + depth(tree.nodes.get(node)!.parent) : 0);
  const rest = Object.entries(entries).filter(([id]) => gone.has(id) && !view.known.has(id));
  rest.sort(([, a], [, b]) => depth(b.node) - depth(a.node));
  for (const [id, { node }] of rest) {
    await attempt(() => browser.remove(node));
    delete entries[id];
  }
  if (failed !== undefined) console.warn(`some bookmarks are left out for now: ${failed}`);
}
