// Where a device keeps its state. The platform provides it.

import type { Bytes } from "./bytes.ts";

/** Entries to write, and to delete where the value is undefined. */
export type Changes = ReadonlyMap<string, Bytes | undefined>;

export interface Contents {
  /** Counts commits. 0 for a store that was never written. */
  readonly revision: number;
  readonly entries: ReadonlyMap<string, Bytes>;
}

/**
 * Small values under short names. Several users of one store, such as the tabs of a browser, need
 * no lock: each commit says what it is based on.
 */
export interface Store {
  /** About how many bytes restore points may take, if that is less than usual. */
  readonly pointBytes?: number;
  /** Everything, as after one commit. */
  load(): Promise<Contents>;
  /**
   * Writes all of `changes` or nothing, and resolves once they survive a crash as well as the
   * platform allows. If the store is no longer at `revision`, it changes nothing and gives false.
   */
  commit(revision: number, changes: Changes): Promise<boolean>;
  /** Deletes everything, for good. */
  clear(): Promise<void>;
  /** Calls back after somebody else's commit. Optional: without it, others are noticed later. */
  watch?(changed: () => void): void;
  close(): void;
}

/** For tests, and for apps that want to forget everything. Several users can share `data`. */
export class MemoryStore implements Store {
  private readonly data: { revision: number; entries: Map<string, Bytes>; watchers: Set<() => void> };
  private watcher: (() => void) | undefined;

  constructor(shared?: MemoryStore) {
    this.data = shared?.data ?? { revision: 0, entries: new Map(), watchers: new Set() };
  }

  async load(): Promise<Contents> {
    return { revision: this.data.revision, entries: new Map(this.data.entries) };
  }

  async commit(revision: number, changes: Changes): Promise<boolean> {
    if (revision !== this.data.revision) return false;
    for (const [name, value] of changes) {
      if (value) this.data.entries.set(name, value.slice());
      else this.data.entries.delete(name);
    }
    this.data.revision++;
    for (const watcher of this.data.watchers) if (watcher !== this.watcher) watcher();
    return true;
  }

  async clear(): Promise<void> {
    this.data.entries.clear();
    this.data.revision++;
  }

  watch(changed: () => void): void {
    this.watcher = changed;
    this.data.watchers.add(changed);
  }

  close(): void {
    if (this.watcher) this.data.watchers.delete(this.watcher);
  }
}
