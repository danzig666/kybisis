// The platform for scripts that run in a userscript manager, such as Tampermonkey.
//
// The manager's storage is shared by every tab that runs the script, on every site. Each value is
// written as a whole, but there are no transactions, and a tab may see the others' values a little
// late. So no lock can be trusted, and no two tabs may write as one device.
//
// Each tab therefore has a document of its own, with its own identity as an author, and merges the
// other documents into it. Merging the same thing twice changes nothing, so it does not matter who
// was first or what a tab had not seen yet. A document whose tab is gone is merged by the next one
// that opens, and then deleted.
//
// No document is ever changed. A tab writes a new one and deletes its previous one. So whoever
// deletes a document deletes exactly what they have merged, and not something newer that they have
// not seen.

import { compareBytes, type Bytes } from "./bytes.ts";
import { decode, encode } from "./cbor.ts";
import { Device } from "./device.ts";
import { base64, fromBase64, toText } from "./http.ts";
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

/** Everything taken over gets a new identifier. */
const NONE = new Uint8Array(16);

/**
 * Which vault the script is connected to. All tabs follow the entry with the highest number. Its
 * content is `identity` as a device stores it.
 */
interface Link {
  number: number;
  /** Documents of earlier entries than this one have content that was given up. */
  since: number;
  identity: Bytes | undefined;
}

export class UserscriptStore implements Store {
  private readonly manager: Manager;
  private readonly prefix: string;
  private readonly own: string;
  private readonly host: Pick<Host, "random" | "now">;
  private entries = new Map<string, Bytes>();
  private revision = 0;
  private link: Link = { number: 0, since: 0, identity: undefined };
  /** Names of this tab's documents. There is more than one only for a moment. */
  private written: string[] = [];
  private count = 0;
  private closed = false;
  private timer: ReturnType<typeof setInterval> | undefined;

  constructor(manager: Manager, name: string, host: Pick<Host, "random" | "now">) {
    this.manager = manager;
    this.prefix = `kybisis ${name} `;
    this.own = `${this.prefix}tab ${toText(host.random(12))} `;
    this.host = host;
  }

  async load(): Promise<Contents> {
    const link = await this.readLink();
    const all = await this.others();
    const others = all.filter((o) => o.link >= link.since);
    let device = Device.load(this.entries);
    if (!device) {
      // Goes on from the one that got furthest, as a new author. What it has read stays read.
      const base = [...others].sort((a, b) => b.link - a.link || b.seen - a.seen)[0];
      device = base && Device.load(base.entries);
      if (base && device) {
        this.entries = new Map(base.entries);
        device.client.replica.adoptIdentity(this.host.random(16));
        this.link = { number: base.link, since: link.since, identity: base.entries.get("identity") };
      }
    }
    if (device) {
      // With equal numbers, two tabs were connected at the same time. The entry decides for both.
      if (link.number > 0 && link.number >= this.link.number) this.follow(device, link);
      const { replica } = device.client;
      for (const { entries } of others) {
        replica.absorb(Device.editsIn(entries).map((e) => e.pending), () => this.host.random(16));
        // Without a service, there may be more in one copy than in the next.
        if (device.isConnected || entries.has("identity")) continue;
        const records = [...Device.recordsIn(entries).values()];
        replica.absorb(records.map((change) => ({ opId: NONE, change, phase: "sent" as const })), () => this.host.random(16));
      }
      replica.joinDrafts();
      const changes = device.takeChanges();
      this.apply(changes);
      // Whoever only looks does not have to write anything.
      const gone = all.filter((o) => Math.abs(this.host.now() - o.seen) > GONE_MS);
      if ((this.written.length > 0 && changes.size > 0) || gone.length > 1) await this.write();
      if (this.written.length > 0) {
        for (const { name } of gone) await this.manager.deleteValue(name);
      }
    }
    return { revision: this.revision, entries: new Map(this.entries) };
  }

  /** Never fails because of another tab: this document has one writer. */
  async commit(revision: number, changes: Changes): Promise<boolean> {
    if (revision !== this.revision) return false;
    const before = this.entries;
    this.entries = new Map(before);
    this.apply(changes);
    try {
      if (changes.has("identity")) {
        const latest = await this.readLink();
        const number = Math.max(latest.number, this.link.number) + 1;
        // A new author without the content of the one before means that it was given up.
        const same = compareBytes(Device.authorIn(before), Device.authorIn(this.entries)) === 0;
        this.link = { number, since: same ? latest.since : number, identity: this.entries.get("identity") };
      }
      await this.write();
      if (changes.has("identity")) await this.writeLink();
    } catch (error) {
      this.entries = before;
      throw error;
    }
    this.revision++;
    return true;
  }

  async clear(): Promise<void> {
    for (const name of await this.manager.listValues()) {
      if (name.slice(0, this.prefix.length) === this.prefix) await this.manager.deleteValue(name);
    }
    this.entries = new Map();
    this.written = [];
    this.revision++;
  }

  watch(changed: () => void): void {
    const listen = this.manager.addValueChangeListener?.bind(this.manager);
    if (!listen) return;
    // Every change of a document is announced under one name, because names have to be known here.
    listen(`${this.prefix}news`, (_name, _before, _after, remote) => {
      if (remote && !this.closed) changed();
    });
  }

  close(): void {
    this.closed = true;
    if (this.timer !== undefined) clearInterval(this.timer);
  }

  private follow(device: Device, link: Link): void {
    const present = this.entries.get("identity");
    const fresh = this.link.number < link.since ? this.host.random(16) : undefined;
    this.link = link;
    const same = link.identity === undefined ? present === undefined
      : present !== undefined && compareBytes(present, link.identity) === 0;
    if (same) return;
    const target = link.identity && Device.linkOf(link.identity);
    if (!target) device.disconnect();
    // The same device finds its own way when its vault was replaced.
    else if (!device.isConnected || compareBytes(device.identity.delivery, target.identity.delivery) !== 0) {
      device.connect(target.identity, target.place, fresh);
    }
  }

  private apply(changes: Changes) {
    for (const [name, value] of changes) {
      if (value) this.entries.set(name, value);
      else this.entries.delete(name);
    }
  }

  private async write(): Promise<void> {
    await this.save();
    await this.manager.setValue(`${this.prefix}news`, toText(this.host.random(6)));
    // Also brings the document back if another tab took this one for gone, after a long sleep.
    this.timer ??= setInterval(() => {
      if (!this.closed) this.save().catch(() => {});
    }, ALIVE_MS);
  }

  private async save(): Promise<void> {
    const content = encode([1, this.host.now(), this.link.number, new Map(this.entries)]);
    const name = this.own + this.count++;
    await this.manager.setValue(name, base64(content));
    const before = this.written;
    this.written = [name];
    for (const old of before) await this.manager.deleteValue(old);
  }

  private async others() {
    const start = `${this.prefix}tab `;
    const names = (await this.manager.listValues()).filter(
      (name) => name.slice(0, start.length) === start && name.slice(0, this.own.length) !== this.own,
    );
    const found: { name: string; entries: Map<string, Bytes>; link: number; seen: number }[] = [];
    for (const name of names) {
      const text = await this.manager.getValue(name);
      if (typeof text !== "string") continue;
      const value = decode(fromBase64(text));
      if (!Array.isArray(value) || value.length !== 4 || value[0] !== 1) continue;
      const [, seen, link, entries] = value as [number, number, number, Map<string, Bytes>];
      found.push({ name, entries, link, seen });
    }
    return found;
  }

  private async readLink(): Promise<Link> {
    const text = await this.manager.getValue(`${this.prefix}link`);
    if (typeof text !== "string") return { number: 0, since: 0, identity: undefined };
    const [number, since, identity] = decode(fromBase64(text)) as [number, number, Bytes | null];
    return { number, since, identity: identity ?? undefined };
  }

  private writeLink(): Promise<void> {
    const { number, since, identity } = this.link;
    return this.manager.setValue(`${this.prefix}link`, base64(encode([number, since, identity ?? null])));
  }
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
