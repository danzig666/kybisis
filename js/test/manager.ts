// A userscript manager's storage as its tabs see it: every tab has its own copy, and what one tab
// writes reaches the others a little later, value by value.

import type { Manager } from "../src/userscript.ts";

export class Storage {
  private readonly tabs = new Set<Tab>();
  readonly values = new Map<string, string>();
  readonly delay: () => number;
  writes = 0;

  constructor(delay: () => number) {
    this.delay = delay;
  }

  tab(): Tab {
    const tab = new Tab(this, new Map(this.values));
    this.tabs.add(tab);
    return tab;
  }

  close(tab: Tab) {
    this.tabs.delete(tab);
  }

  write(from: Tab, name: string, value: string | undefined) {
    this.writes++;
    if (value === undefined) this.values.delete(name);
    else this.values.set(name, value);
    for (const tab of this.tabs) {
      if (tab !== from) setTimeout(() => tab.learn(name), this.delay());
    }
  }
}

export class Tab implements Manager {
  private readonly storage: Storage;
  private readonly seen: Map<string, string>;
  private readonly listeners = new Map<string, () => void>();

  constructor(storage: Storage, seen: Map<string, string>) {
    this.storage = storage;
    this.seen = seen;
  }

  /** The value of a name arrives. Values do not arrive in the order in which they were written. */
  learn(name: string) {
    const value = this.storage.values.get(name);
    if (value === undefined) this.seen.delete(name);
    else this.seen.set(name, value);
    this.listeners.get(name)?.();
  }

  async getValue(name: string) {
    return this.seen.get(name);
  }

  async setValue(name: string, value: string) {
    this.seen.set(name, value);
    this.storage.write(this, name, value);
  }

  async deleteValue(name: string) {
    this.seen.delete(name);
    this.storage.write(this, name, undefined);
  }

  async listValues() {
    return [...this.seen.keys()];
  }

  addValueChangeListener(name: string, changed: (n: string, b: unknown, a: unknown, remote: boolean) => void) {
    this.listeners.set(name, () => changed(name, undefined, undefined, true));
  }
}
