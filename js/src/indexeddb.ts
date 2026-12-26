// A store in IndexedDB, for pages, web views and extensions. Tabs of one origin can share it.

import type { Bytes } from "./bytes.ts";
import type { Changes, Contents, Store } from "./store.ts";

const ENTRIES = "entries";
const META = "meta";
const REVISION = "revision";

function done(tx: IDBTransaction): Promise<void> {
  return new Promise((resolve, reject) => {
    tx.oncomplete = () => resolve();
    tx.onabort = () => reject(tx.error ?? new Error("the browser stopped the transaction"));
  });
}

function open(name: string): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    const request = indexedDB.open(name, 1);
    request.onupgradeneeded = () => {
      request.result.createObjectStore(ENTRIES);
      request.result.createObjectStore(META);
    };
    request.onerror = () => reject(request.error);
    request.onsuccess = () => resolve(request.result);
  });
}

export class IndexedDbStore implements Store {
  private readonly name: string;
  private db: IDBDatabase | undefined;
  private readonly channel: BroadcastChannel | undefined;

  /** One database for each `name`, which the app chooses. */
  constructor(name: string) {
    this.name = `kybisis ${name}`;
    // Without it, a tab notices the others when it writes or synchronizes.
    this.channel = typeof BroadcastChannel === "undefined" ? undefined : new BroadcastChannel(this.name);
  }

  /**
   * `run` makes its requests at once: a transaction without requests ends when the browser gets to
   * do something else.
   */
  private async transaction<T>(mode: IDBTransactionMode, run: (entries: IDBObjectStore, meta: IDBObjectStore) => () => T) {
    for (let attempt = 0; ; attempt++) {
      const db = (this.db ??= await this.open());
      let tx: IDBTransaction;
      try {
        // Engines that do not know the option always write through to the disk.
        tx = db.transaction([ENTRIES, META], mode, { durability: "strict" });
      } catch (error) {
        // The browser has closed the database.
        if (attempt > 0) throw error;
        this.db = undefined;
        continue;
      }
      const result = run(tx.objectStore(ENTRIES), tx.objectStore(META));
      await done(tx);
      return result();
    }
  }

  private async open(): Promise<IDBDatabase> {
    const db = await open(this.name);
    const forget = () => {
      if (this.db === db) this.db = undefined;
    };
    // The browser may close it, for example when the user deletes the site's data.
    db.onclose = forget;
    db.onversionchange = () => {
      db.close();
      forget();
    };
    return db;
  }

  load(): Promise<Contents> {
    return this.transaction("readonly", (entries, meta) => {
      const [names, values, revision] = [entries.getAllKeys(), entries.getAll(), meta.get(REVISION)];
      return () => {
        const found = new Map<string, Bytes>();
        names.result.forEach((name, n) => found.set(name as string, values.result[n]));
        return { revision: revision.result ?? 0, entries: found };
      };
    });
  }

  async commit(revision: number, changes: Changes): Promise<boolean> {
    const current = await this.transaction("readwrite", (entries, meta) => {
      let current = false;
      const read = meta.get(REVISION);
      read.onsuccess = () => {
        current = (read.result ?? 0) === revision;
        if (!current) return;
        for (const [name, value] of changes) {
          // A view would take all of its buffer along.
          if (value) entries.put(value.slice(), name);
          else entries.delete(name);
        }
        meta.put(revision + 1, REVISION);
      };
      return () => current;
    });
    if (current) this.channel?.postMessage(null);
    return current;
  }

  async clear(): Promise<void> {
    await this.transaction("readwrite", (entries, meta) => {
      entries.clear();
      const read = meta.get(REVISION);
      read.onsuccess = () => meta.put((read.result ?? 0) + 1, REVISION);
      return () => {};
    });
    this.channel?.postMessage(null);
  }

  watch(changed: () => void): void {
    if (this.channel) this.channel.onmessage = changed;
  }

  close(): void {
    this.channel?.close();
    this.db?.close();
    this.db = undefined;
  }
}
