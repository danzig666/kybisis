// The platform for scripts that run in a userscript manager, such as Tampermonkey.
//
// The manager's storage is shared by every tab that runs the script, on every site. Each value is
// written as a whole, but there are no transactions, and a tab may see the others' values a little
// late. So no lock can be trusted, and no two tabs may write as one author.
//
// Each tab therefore has a document of its own, with its own identity as an author, and merges the
// other documents into it. Merging the same thing twice changes nothing, so it does not matter who
// was first or what a tab had not seen yet. A document whose tab is gone is merged by the next one
// that opens, and then deleted.
//
// No document is ever changed. A tab writes a new one and deletes its previous one. So whoever
// deletes a document deletes exactly what they have merged, and not something newer that they have
// not seen.
//
// What cannot be merged is the connection: which vault this is, and what an administrator has begun
// to do with it. Whoever changes that gives their document a higher number, and the others follow
// the highest one.

import { compareBytes, type Bytes } from "./bytes.ts";
import { decode, encode } from "./cbor.ts";
import { Device, type Extra } from "./device.ts";
import { remember } from "./history.ts";
import { base64, fromBase64, toText } from "./http.ts";
import type { Pending } from "./replica.ts";
import type { Host } from "./service.ts";
import type { Changes, Contents, Store } from "./store.ts";

/** What a script gets with `@grant`. Tampermonkey, Violentmonkey and Greasemonkey 4 have these. */
export interface Manager {
  getValue(name: string): Promise<unknown>;
  setValue(name: string, value: string): Promise<void>;
  deleteValue(name: string): Promise<void>;
  listValues(): Promise<string[]>;
  xmlHttpRequest?(details: any): any;
  addValueChangeListener?(
    name: string,
    changed: (name: string, before: unknown, after: unknown, remote: boolean) => void,
  ): unknown;
}

/** A tab says that it is alive this often, and counts as gone after a multiple of that. */
const ALIVE_MS = 2 * 60_000;
const GONE_MS = 10 * 60_000;
/** Not every manager announces changes. */
const LOOK_MS = 3_000;
/** An announcement can be faster than what it announces. */
const AFTER_NEWS_MS = [0, 100, 500];

/** Everything taken over gets a new identifier. */
const NONE = new Uint8Array(16);

/** What a device must not lose with the tab that began it. */
const BEGUN: readonly Extra[] = ["create", "decision", "sheet"];

interface Document {
  /** The tab that wrote it. */
  tab: string;
  seen: number;
  /** Rises with every change of the connection. */
  number: number;
  /** The content of documents with a lower number than this was given up. */
  since: number;
  /** None if the user deleted everything. */
  entries: ReadonlyMap<string, Bytes>;
}

/** With equal numbers, two tabs changed the connection at the same time. A connection counts for more. */
function leads(a: Document, b: Document): boolean {
  if (a.number !== b.number) return a.number > b.number;
  const [x, y] = [a.entries.has("identity"), b.entries.has("identity")];
  return x === y ? a.tab > b.tab : x;
}

const first = (documents: readonly Document[]) =>
  documents.reduce<Document | undefined>((best, d) => (best && !leads(d, best) ? best : d), undefined);

export class UserscriptStore implements Store {
  /** Every change writes everything again. */
  readonly pointBytes = 128 * 1024;
  private readonly manager: Manager;
  private readonly host: Pick<Host, "random" | "now">;
  private readonly prefix: string;
  private readonly tab: string;

  private entries = new Map<string, Bytes>();
  private number = 0;
  private since = 0;
  private revision = 0;
  /** The name of this tab's document, if there is one. */
  private written: string[] = [];
  /** Names of its earlier ones that could not be deleted yet. They do no harm until then. */
  private old: string[] = [];
  private count = 0;
  /** The others' documents by name, as of the last `load`. */
  private others = new Map<string, Document>();
  /** All names there were then, also of documents that cannot be read. */
  private known = new Set<string>();
  /** Names of those whose edits are in `entries`. */
  private merged = new Set<string>();

  /** One thing after the other: a document that is being replaced must not be written by two at once. */
  private last: Promise<unknown> = Promise.resolve();
  private isAlive = false;
  private changed: (() => void) | undefined;
  private timers: ReturnType<typeof setInterval>[] = [];
  private closed = false;

  constructor(manager: Manager, name: string, host: Pick<Host, "random" | "now">) {
    this.manager = manager;
    this.host = host;
    this.prefix = `kybisis ${name} `;
    this.tab = toText(host.random(12));
  }

  load(): Promise<Contents> {
    return this.queue(() => this.loadNow());
  }

  commit(revision: number, changes: Changes): Promise<boolean> {
    return this.queue(() => this.commitNow(revision, changes));
  }

  /** Leaves a document without content, so that tabs which are still open delete theirs. */
  clear(): Promise<void> {
    return this.queue(() => this.clearNow());
  }

  private queue<T>(run: () => Promise<T>): Promise<T> {
    const result = this.last.then(run);
    this.last = result.catch(() => {});
    return result;
  }

  private async loadNow(): Promise<Contents> {
    await this.readOthers();
    const all = [...this.others.values()];
    this.since = Math.max(this.since, ...all.map((d) => d.since));
    if (this.number < this.since) await this.giveUp();
    const valid = all.filter((d) => d.number >= this.since);

    let device = Device.load(this.entries);
    if (!device) {
      // Goes on from the leading one, or the latest of its equals, as a new author.
      const number = Math.max(this.number, ...valid.map((d) => d.number));
      const equals = valid.filter((d) => d.number === number && d.entries.size > 0);
      const base = equals.sort((a, b) => b.seen - a.seen)[0];
      this.number = number;
      device = base && Device.load(base.entries);
      if (base && device) {
        this.entries = new Map(base.entries);
        device.client.replica.adoptIdentity(this.host.random(16));
      }
    }
    if (device) {
      const leader = first(valid);
      const own = { tab: this.tab, seen: 0, number: this.number, since: this.since, entries: this.entries };
      // Of two vaults being created with one link, the service takes one. That one gets ahead then.
      const undecided = leader?.number === this.number && device.extras.has("create");
      if (leader && leads(leader, own) && !undecided) this.follow(device, leader);
      const { replica } = device.client;
      const id = () => this.host.random(16);
      for (const [name, { number, entries }] of this.others) {
        if (number < this.since || this.merged.has(name)) continue;
        this.merged.add(name);
        replica.absorb(this.editsFor(device, entries), id);
        device.history = remember(device.history, Device.historyIn(entries));
        // Without a service, there may be more in one copy than in the next.
        if (device.isConnected || entries.has("identity")) continue;
        const records = [...Device.recordsIn(entries).values()];
        replica.absorb(records.map((change) => ({ opId: NONE, change, phase: "sent" as const })), id);
      }
      replica.joinDrafts();
      this.apply(device.takeChanges(this.host.now(), this.pointBytes));
      // What others have written is safe where it is, until their documents are deleted. And whoever
      // only looks does not have to write anything.
      const gone = [...this.others].filter(([, d]) => Math.abs(this.host.now() - d.seen) > GONE_MS);
      if (gone.length > (this.written.length > 0 ? 0 : 1)) {
        await this.write();
        await this.forget(gone.map(([name]) => name));
      }
    }
    // Nobody needs these, and there may be keys in them.
    await this.forget([...this.others].filter(([, d]) => d.number < this.since).map(([name]) => name));
    return { revision: this.revision, entries: new Map(this.entries) };
  }

  private async commitNow(revision: number, changes: Changes): Promise<boolean> {
    // What others wrote since could be merged later as well. But a step should see it if it can.
    if (revision !== this.revision || (await this.hasNews())) return false;
    const before = { entries: this.entries, number: this.number, since: this.since };
    this.entries = new Map(before.entries);
    this.apply(changes);
    if (changes.has("identity") || BEGUN.some((name) => changes.has(name))) {
      this.number = Math.max(this.number, ...[...this.others.values()].map((d) => d.number)) + 1;
      // The content from before was given up.
      if (before.entries.size > 0 && changes.get("afresh")) this.since = this.number;
    }
    try {
      await this.write();
    } catch (error) {
      Object.assign(this, before);
      throw error;
    }
    this.revision++;
    return true;
  }

  private async clearNow(): Promise<void> {
    await this.readOthers();
    const before = { entries: this.entries, number: this.number, since: this.since };
    this.number = Math.max(this.number, ...[...this.others.values()].map((d) => d.number)) + 1;
    this.since = this.number;
    this.entries = new Map();
    try {
      await this.write();
    } catch (error) {
      Object.assign(this, before);
      throw error;
    }
    this.revision++;
    // Unlike after an edit, whoever asked for this has to know if something is still there.
    await this.forget([...this.others.keys(), ...this.old]);
    this.old = [];
  }

  watch(changed: () => void): void {
    this.changed = changed;
    const look = () => void this.look();
    this.every(LOOK_MS, look);
    // Names have to be known in advance here, so there is one for all announcements.
    this.manager.addValueChangeListener?.(`${this.prefix}news`, (_name, _before, _after, remote) => {
      if (remote) for (const ms of AFTER_NEWS_MS) setTimeout(look, ms);
    });
  }

  close(): void {
    this.closed = true;
    for (const timer of this.timers) clearInterval(timer);
  }

  /** The user did something with the connection in another tab. */
  private follow(device: Device, leader: Document): void {
    const content = leader.entries.get("identity");
    if (!content) {
      if (leader.entries.size > 0 && device.isConnected) device.disconnect();
      this.number = leader.number;
      return;
    }
    const { identity, place } = Device.linkOf(content);
    if (device.isConnected && compareBytes(device.identity.delivery, identity.delivery) === 0) {
      // When the vault was replaced, each copy finds its own way to the new one.
      if (compareBytes(device.place.vault, place.vault) !== 0) return;
      device.identity = identity;
    } else {
      device.connect(identity, place, this.host.random(16));
    }
    this.number = leader.number;
    for (const name of BEGUN) {
      const begun = leader.entries.get(name);
      if (begun) device.extras.set(name, begun);
      else device.extras.delete(name);
    }
  }

  /** Edits from a document. A tab that did not see that this device went to another vault wrote for the old one. */
  private editsFor(device: Device, entries: ReadonlyMap<string, Bytes>): readonly Pending[] {
    const edits = Device.editsIn(entries).map((e) => e.pending);
    if (!device.isConnected || edits.length === 0) return edits;
    const content = entries.get("identity");
    const delivery = content && Device.linkOf(content).identity.delivery;
    if (delivery && compareBytes(delivery, device.identity.delivery) === 0) return edits;
    const other = Device.load(entries);
    const from = other?.comesFrom;
    if (!other || (from && compareBytes(from, device.place.vault) === 0)) return edits;
    const { replica } = other.client;
    replica.leaveHistory(this.host.random(16));
    return replica.state.outbox;
  }

  private apply(changes: Changes) {
    for (const [name, value] of changes) {
      if (value) this.entries.set(name, value);
      else this.entries.delete(name);
    }
  }

  private async giveUp(): Promise<void> {
    this.entries = new Map();
    this.merged.clear();
    await this.forget(this.written);
    this.written = [];
  }

  /** What counts is that the document is there. What comes after that is made up for by the next one. */
  private async write(): Promise<void> {
    const content = encode([1, this.host.now(), this.number, this.since, new Map(this.entries)]);
    const name = `${this.prefix}tab ${this.tab} ${this.count++}`;
    try {
      await this.manager.setValue(name, base64(content));
    } catch (error) {
      // It may be there all the same, and nobody may find what was reported as not saved.
      await this.manager.deleteValue(name).catch(() => this.old.push(name));
      throw error;
    }
    const before = [...this.old, ...this.written];
    this.written = [name];
    this.old = [];
    for (const old of before) await this.manager.deleteValue(old).catch(() => this.old.push(old));
    // Without it, the others notice a little later.
    await this.manager.setValue(`${this.prefix}news`, name).catch(() => {});
    // Also brings the document back if another tab took this one for gone, after a long sleep.
    if (!this.isAlive) this.every(ALIVE_MS, () => void this.renew().catch(() => {}));
    this.isAlive = true;
  }

  private renew(): Promise<void> {
    return this.queue(async () => {
      // Others may have given up what is in it.
      if (await this.hasNews()) this.changed?.();
      else await this.write();
    });
  }

  private async forget(names: readonly string[]): Promise<void> {
    for (const name of names) {
      await this.manager.deleteValue(name);
      this.others.delete(name);
    }
  }

  private every(ms: number, run: () => void) {
    const timer = setInterval(() => {
      if (!this.closed) run();
    }, ms);
    // Node would otherwise wait for it.
    (timer as { unref?: () => void }).unref?.();
    this.timers.push(timer);
  }

  private async look(): Promise<void> {
    try {
      if (!this.closed && (await this.hasNews())) this.changed?.();
    } catch {
      // The next look may work.
    }
  }

  private async names(): Promise<string[]> {
    const [all, own] = [`${this.prefix}tab `, `${this.prefix}tab ${this.tab} `];
    const names = await this.manager.listValues();
    return names.filter((n) => n.slice(0, all.length) === all && n.slice(0, own.length) !== own);
  }

  /** Whether there is a document that has not been merged. One that is gone was merged by someone. */
  private async hasNews(): Promise<boolean> {
    return (await this.names()).some((name) => !this.known.has(name));
  }

  private async readOthers(): Promise<void> {
    const start = `${this.prefix}tab `.length;
    const found = new Map<string, Document>();
    const names = await this.names();
    for (const name of names) {
      // They never change, so each is read once.
      const known = this.others.get(name);
      const document = known ?? parse(name.slice(start).split(" ")[0]!, await this.manager.getValue(name));
      if (document) found.set(name, document);
    }
    this.others = found;
    this.merged.forEach((name) => found.has(name) || this.merged.delete(name));
    this.known = new Set(names);
  }
}

/** Undefined if it was deleted just now, or a newer version of this program wrote it. */
function parse(tab: string, text: unknown): Document | undefined {
  if (typeof text !== "string") return undefined;
  const value = decode(fromBase64(text));
  if (!Array.isArray(value) || value.length !== 5 || value[0] !== 1) return undefined;
  const [, seen, number, since, entries] = value as [number, number, number, number, Map<string, Bytes>];
  return { tab, seen, number, since, entries };
}

/** Requests through the manager, which a site's security policy does not stop. */
export function userscriptHost(manager: Manager): Host {
  return {
    request: ({ method, url, headers, body, timeoutMs, signal }) =>
      new Promise((resolve, reject) => {
        let running: { abort?: () => void } | undefined;
        const fail = (why: string) => () => {
          signal?.removeEventListener("abort", stop);
          reject(new Error(why));
        };
        const stop = () => {
          running?.abort?.();
          fail("stopped")();
        };
        if (signal?.aborted) return stop();
        signal?.addEventListener("abort", stop);
        running = manager.xmlHttpRequest!({
          method,
          url,
          headers,
          ...(body && { data: new Blob([body as Uint8Array<ArrayBuffer>]), binary: true }),
          responseType: "arraybuffer",
          timeout: timeoutMs,
          anonymous: true,
          redirect: "error",
          onerror: fail("the connection failed"),
          ontimeout: fail("no answer in time"),
          onabort: fail("stopped"),
          onload: (answer: any) => {
            signal?.removeEventListener("abort", stop);
            // Managers that do not know `redirect` follow it. Nothing here is ever moved.
            if (answer.finalUrl && answer.finalUrl !== url) return reject(new Error("the service was moved"));
            const found = new Map<string, string>();
            for (const line of String(answer.responseHeaders ?? "").split(/\r?\n/)) {
              const at = line.indexOf(":");
              if (at > 0) found.set(line.slice(0, at).trim().toLowerCase(), line.slice(at + 1).trim());
            }
            resolve({
              status: answer.status,
              header: (name) => found.get(name),
              body: new Uint8Array(answer.response ?? new ArrayBuffer(0)),
            });
          },
        });
        // Some managers return a promise that fails as well.
        (running as any)?.catch?.(() => {});
      }),
    random: (length) => crypto.getRandomValues(new Uint8Array(length)),
    now: () => Date.now(),
  };
}
