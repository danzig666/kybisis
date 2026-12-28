// What an app uses. Everything works at once and without a network. Connecting to other devices is up
// to the user, and what is here already goes along.

import { Background, isTelevision, page, type Surroundings } from "./background.ts";
import { compareBytes, toHex, type Bytes } from "./bytes.ts";
import { decode, encode, type Value } from "./cbor.ts";
import { EARLIEST_MS } from "./clock.ts";
import type { Import } from "./export.ts";
import type { HistoryEntry, Values } from "./history.ts";
import { IndexedDbStore } from "./indexeddb.ts";
import { confirm, heldRecovery, newRecovery, remove, removeRecovery, type NewSheet } from "./members.ts";
import { deviceKey } from "./place.ts";
import { becomeLike, differences, hasRoom, putAll } from "./points.ts";
import { valuesOf } from "./record.ts";
import { EditError, keyOf, type Change, type Replica } from "./replica.ts";
import { invalid, SyncError, type Host } from "./service.ts";
import { Session, type Outcome } from "./session.ts";
import type { Store } from "./store.ts";
import { webHost } from "./web.ts";

/** What a field can hold. Numbers are whole or with a fraction, but not infinite. */
export type AppValue = null | boolean | number | string | Uint8Array | AppValue[] | { [name: string]: AppValue };
export type Fields = { [name: string]: AppValue };

export type Item<T extends object = Fields> = { readonly id: string; readonly fields: Readonly<T> };

export interface Options {
  /** The app's name for itself in reverse domain style. It must never change. */
  app: string;
  /** Where codes for connecting are exchanged, such as `https://sync.example.org`. */
  relay?: string;
  /**
   * The password of that service, if the app knows it. Then the user of the first device is not asked. Whoever has
   * the app can find it there, so it only keeps out those who do not. On a web page, that is nobody.
   */
  password?: string;
  /** What other devices call this one, until the user changes it. */
  deviceName?: string;
  /** Default: IndexedDB. */
  store?: Store;
  /** Default: `fetch` and `crypto`. */
  host?: Host;
  /** Default: a page. */
  surroundings?: Surroundings;
  /**
   * Whether anyone in the room can use this device. If two new devices connect, the other one gets to
   * manage them, unless both are shared. Default: on televisions.
   */
  isShared?: boolean;
  /**
   * Whether changes from other devices arrive within a second while the page is visible. A request then stays
   * open all the time. Otherwise the app looks when it opens, becomes visible or changes something, and
   * about once an hour. Default: no.
   */
  isLive?: boolean;
}

/** What to tell the user. `messages.ts` has a sentence for each. */
export type State =
  /** Not connected to other devices. */
  | "local"
  | "syncing"
  | "current"
  | "offline"
  /** There is a network, but the service does not answer. */
  | "unavailable"
  /** This device's date is wrong, so that no secure connection is possible. */
  | "clock"
  /** The vault is full. Edits stay here. */
  | "full"
  /** The service was restored from a backup, or lost the vault. An administrator has to confirm. */
  | "restored"
  /** The vault is moving to another service. Edits stay here until it has arrived. */
  | "moving"
  | "removed"
  /** The device cannot store anything more. */
  | "storage"
  /** Something is wrong that waiting does not resolve. See `error`. */
  | "failing";

export interface Status {
  state: State;
  /** Edits that are stored here and not known to be at the service. */
  pending: number;
  isConnected: boolean;
  isAdmin: boolean;
  /** When this device last had everything, by its own clock. */
  syncedMs: number | undefined;
  /** Parts of the first copy that have arrived. */
  progress: { done: number; of: number } | undefined;
  /**
   * The address of a service that the vault has moved to and that this device has not reached yet. A page
   * may have to be allowed there, and an extension or userscript needs the user's permission for it.
   */
  movedTo: string | undefined;
  error: Error | undefined;
}

export interface DeviceInfo {
  /** Identifies the device in calls to this object. */
  key: string;
  name: string;
  isAdmin: boolean;
  isThis: boolean;
}

export type StorageUsage =
  | { connected: false }
  | {
      connected: true;
      /** When the service said so. While offline, this is some time ago. */
      observedMs: number;
      limitBytes: number;
      usedBytes: number;
      remainingBytes: number;
      overQuota: boolean;
    };

/** One step in "Recently changed". */
export interface Recent {
  id: string;
  atMs: number;
  /** `replaced`: an edit made here lost against one from another device. */
  why: "edited" | "replaced";
  /** Empty if they were too large to keep. Then Undo cannot take them back, but a restore point from before can. */
  changes: {
    collection: string;
    id: string;
    /** Undefined if there was no such record. For a changed record, only what is different. */
    before: Fields | undefined;
    after: Fields | undefined;
  }[];
}

/** An earlier time whose content can be restored, just before something happened. */
export interface RestorePoint {
  id: number;
  /** By this device's clock. */
  atMs: number;
  /** `change`: the first one in an hour, here or from another device. */
  why: "change" | "connect" | "import" | "restore";
}

/** A record that was different at a restore point. */
export interface Difference {
  collection: string;
  id: string;
  /** Undefined if there was no such record. */
  then: Fields | undefined;
  /** Undefined if there is none now. */
  now: Fields | undefined;
}

export interface ImportPreview {
  added: number;
  different: number;
  deletedHere: number;
  same: number;
  /** About how much the added records take. */
  addedBytes: number;
  createdMs: number;
  /** Adds what is missing. With `overwrite`, what differs or was deleted here gets the file's values. */
  apply(overwrite?: boolean): Promise<void>;
}

type Edit =
  | { do: "put" | "patch" | "recreate"; collection: string; id: string; fields: Map<string, Value> }
  | { do: "clear"; collection: string; id: string; field: string }
  | { do: "delete"; collection: string; id: string };

function toStored(value: AppValue): Value {
  if (value === null || typeof value !== "object") {
    if (value === undefined || typeof value === "function" || typeof value === "symbol" || typeof value === "bigint") {
      throw new EditError("unencodable", `a field cannot hold ${typeof value}`);
    }
    return value;
  }
  // The app may go on using its own.
  if (value instanceof Uint8Array) return new Uint8Array(value);
  if (Array.isArray(value)) return value.map(toStored);
  const proto = Object.getPrototypeOf(value);
  // Dates and maps, for example, would silently turn into empty objects.
  if (proto !== null && Object.getPrototypeOf(proto) !== null) {
    throw new EditError("unencodable", "a field can only hold plain objects");
  }
  return fieldsToStored(value);
}

function fieldsToStored(fields: object): Map<string, Value> {
  return new Map(Object.keys(fields).map((name) => [name, toStored((fields as Fields)[name] as AppValue)]));
}

/** Sets `target[name]`. An assignment to `__proto__` would not create a field. */
function show(target: object, name: string | number, value: Value): void {
  const about = { enumerable: true, configurable: true };
  if (value instanceof Uint8Array) {
    // Everyone who reads the record gets the same object, and nothing can protect the bytes in it. So
    // each look at them gives a copy.
    const set = (other: unknown) => void Object.defineProperty(target, name, { value: other, writable: true, ...about });
    Object.defineProperty(target, name, { get: () => new Uint8Array(value), set, ...about });
  } else {
    Object.defineProperty(target, name, { value: toApp(value), writable: true, ...about });
  }
}

function toApp(value: Exclude<Value, Uint8Array>): AppValue {
  if (value === null || typeof value !== "object") return value;
  if (!Array.isArray(value)) return fieldsToApp(value);
  const out: AppValue[] = [];
  value.forEach((inner, n) => show(out, n, inner));
  return out;
}

function fieldsToApp(values: Values): Fields {
  const out: Fields = {};
  for (const [name, value] of values) show(out, name, value);
  return out;
}

/** Collects edits that are stored together, or not at all. */
export class Batch {
  /** @internal */
  readonly edits: Edit[] = [];
  /** @internal */
  isOver = false;

  /** Creates a record, changes the named fields, or brings a deleted record back. */
  put(collection: string, id: string, fields: object): this {
    return this.add({ do: "put", collection, id, fields: fieldsToStored(fields) });
  }

  /** Changes the named fields. The record must exist. */
  patch(collection: string, id: string, fields: object): this {
    return this.add({ do: "patch", collection, id, fields: fieldsToStored(fields) });
  }

  /** Brings a deleted record back. */
  recreate(collection: string, id: string, fields: object): this {
    return this.add({ do: "recreate", collection, id, fields: fieldsToStored(fields) });
  }

  /** Removes one field. The record must exist. */
  clearField(collection: string, id: string, field: string): this {
    return this.add({ do: "clear", collection, id, field });
  }

  /** The record must exist. */
  delete(collection: string, id: string): this {
    return this.add({ do: "delete", collection, id });
  }

  private add(edit: Edit): this {
    if (this.isOver) throw new Error("this batch is over");
    this.edits.push(edit);
    return this;
  }
}

/** Records of one kind. Edits are stored on this device when their promise resolves. */
export class Collection<T extends object = Fields> {
  private readonly sync: Kybisis;
  readonly name: string;

  /** @internal */
  constructor(sync: Kybisis, name: string) {
    this.sync = sync;
    this.name = name;
  }

  get(id: string): Item<T> | undefined {
    return this.sync.items<T>(this.name).byId.get(id);
  }

  /** In the order of their IDs. For a part of them: at most `limit`, starting after the ID `after`. */
  list({ after, limit }: { after?: string; limit?: number } = {}): readonly Item<T>[] {
    const { all } = this.sync.items<T>(this.name);
    if (after === undefined && limit === undefined) return all;
    // `after` may have been deleted since. The order is that of the list and not JavaScript's.
    const from = after === undefined ? 0 : this.sync.position(this.name, after);
    return all.slice(from, limit === undefined ? undefined : from + limit);
  }

  put(id: string, fields: T): Promise<void> {
    return this.sync.batch((b) => b.put(this.name, id, fields));
  }

  patch(id: string, fields: Partial<T>): Promise<void> {
    return this.sync.batch((b) => b.patch(this.name, id, fields));
  }

  recreate(id: string, fields: T): Promise<void> {
    return this.sync.batch((b) => b.recreate(this.name, id, fields));
  }

  clearField(id: string, field: keyof T & string): Promise<void> {
    return this.sync.batch((b) => b.clearField(this.name, id, field));
  }

  delete(id: string): Promise<void> {
    return this.sync.batch((b) => b.delete(this.name, id));
  }

  /** Calls back with the list now and after every change of it. Gives a function that ends that. */
  subscribe(changed: (items: readonly Item<T>[]) => void): () => void {
    return this.sync.subscribe(this.name, changed as (items: readonly Item[]) => void);
  }
}

interface Items {
  all: readonly Item[];
  byId: ReadonlyMap<string, Item>;
}

const NONE: Items = { all: [], byId: new Map() };
/** Reports an app's mistake without letting it stop anything here. */
const report = (error: unknown) => void setTimeout(() => {
  throw error;
});

export class Kybisis {
  /** For the parts of this library. Apps should not need it. */
  readonly session: Session;
  readonly relay: string | undefined;
  readonly password: string | undefined;
  readonly deviceName: string;
  readonly isShared: boolean;
  private readonly around: Surroundings;
  private readonly background: Background;
  private readonly listeners = new Set<{ collection: string; changed: (items: readonly Item[]) => void; last: Items }>();
  private readonly watchers = new Set<(status: Status) => void>();
  /** The content as apps see it, or undefined if it has to be made again. */
  private shown: Map<string, Items> | undefined;
  /** Items by key, with the state they were made from. */
  private made = new Map<string, { state: Change["state"]; item: Item }>();
  private result: Outcome | Error | "busy" | undefined;
  private syncedMs: number | undefined;
  private last = "";
  /** The vault that `result` is about. */
  private vault = "";
  private planned = false;
  private closed = false;

  private constructor(session: Session, options: Options) {
    this.session = session;
    this.relay = options.relay?.replace(/\/+$/, "");
    this.password = options.password;
    this.deviceName = options.deviceName ?? "";
    this.isShared = options.isShared ?? isTelevision();
    this.around = options.surroundings ?? page;
    this.background = new Background(session, this.around, options.isLive ?? false, (result) => this.heard(result));
    this.vault = this.vaultNow();
    session.keeper.onChange = () => this.onChange();
  }

  /** Opens what is stored on this device. It does not wait for the network. */
  static async open(options: Options): Promise<Kybisis> {
    if (!/^[^\s]{1,128}$/.test(options.app)) throw invalid("the app needs a name without spaces");
    const store = options.store ?? new IndexedDbStore(options.app);
    const sync = new Kybisis(await Session.open(options.host ?? webHost, store, options.app), options);
    sync.background.start();
    return sync;
  }

  /**
   * Opens what is stored, synchronizes once and closes it again. For programs that the platform
   * wakes up now and then, such as the background of a browser extension. If they end in the middle
   * of it, the next time goes on from there.
   *
   * `work` is called before and after that, for what the program itself does with the content. What it
   * changes afterwards is sent as well.
   */
  static async once(options: Options, work?: (sync: Kybisis) => Promise<void>): Promise<Status> {
    const store = options.store ?? new IndexedDbStore(options.app);
    const sync = new Kybisis(await Session.open(options.host ?? webHost, store, options.app), options);
    try {
      await work?.(sync);
      const status = await sync.sync();
      await work?.(sync);
      return sync.status.pending > status.pending ? await sync.sync() : status;
    } finally {
      await sync.close();
    }
  }

  async close(): Promise<void> {
    this.closed = true;
    this.listeners.clear();
    this.watchers.clear();
    await this.background.stop();
    await this.session.close();
  }

  // Content -----------------------------------------------------------------------------------

  collection<T extends object = Fields>(name: string): Collection<T> {
    return new Collection<T>(this, name);
  }

  /**
   * Several edits as one step: all are stored or none, and Undo takes all of them back. `write` is
   * called once, and may take its time: nothing is stored before the promise it returns resolves, and
   * nothing at all if that rejects. What it reads from a collection does not have the edits of the batch yet.
   */
  async batch(write: (batch: Batch) => unknown): Promise<void> {
    const batch = new Batch();
    const result = write(batch) as PromiseLike<unknown> | undefined;
    // Without a promise the edits are on their way when this returns.
    if (typeof result?.then === "function") await result;
    batch.isOver = true;
    await this.apply(batch.edits);
  }

  private async apply(edits: readonly Edit[]): Promise<void> {
    if (edits.length === 0) return;
    await this.session.edit((replica, time, opId) => {
      for (const edit of edits) {
        const { collection, id } = edit;
        if (edit.do === "delete") replica.delete(collection, id, opId());
        else if (edit.do === "clear") replica.clearField(collection, id, edit.field, opId(), time);
        else replica[edit.do](collection, id, edit.fields, opId(), time);
      }
    });
    this.background.nudge();
  }

  /** @internal */
  items<T extends object>(collection: string): { all: readonly Item<T>[]; byId: ReadonlyMap<string, Item<T>> } {
    this.shown ??= this.build();
    return (this.shown.get(collection) ?? NONE) as unknown as { all: Item<T>[]; byId: Map<string, Item<T>> };
  }

  /** How many records there are, in all collections. */
  get count(): number {
    this.shown ??= this.build();
    let count = 0;
    for (const { all } of this.shown.values()) count += all.length;
    return count;
  }

  /** How many records come before `id` or are `id`. @internal */
  position(collection: string, id: string): number {
    const { all, byId } = this.items(collection);
    const item = byId.get(id);
    if (item) return all.indexOf(item) + 1;
    const utf8 = new TextEncoder();
    const wanted = utf8.encode(id);
    const at = all.findIndex((i) => compareBytes(utf8.encode(i.id), wanted) > 0);
    return at < 0 ? all.length : at;
  }

  private build(): Map<string, Items> {
    const { device } = this.session.keeper;
    const shown = new Map<string, { all: Item[]; byId: Map<string, Item> }>();
    const made: typeof this.made = new Map();
    for (const change of device?.client.replica.view() ?? []) {
      const { collection, id, state } = change;
      if (!state.fields) continue;
      const key = keyOf(change);
      // The same record stays the same object, so that an app can compare them.
      const known = this.made.get(key);
      const item = known && sameState(known.state, state) ? known.item : { id, fields: fieldsToApp(valuesOf(state)!) };
      made.set(key, { state, item });
      let items = shown.get(collection);
      if (!items) shown.set(collection, (items = { all: [], byId: new Map() }));
      items.all.push(item);
      items.byId.set(id, item);
    }
    this.made = made;
    return shown;
  }

  /** @internal */
  subscribe(collection: string, changed: (items: readonly Item[]) => void): () => void {
    const last = this.items(collection) as Items;
    const listener = { collection, changed, last };
    this.listeners.add(listener);
    // Not before this function has returned.
    void Promise.resolve().then(() => {
      if (this.listeners.has(listener)) this.call(listener.changed, listener.last.all);
    });
    return () => void this.listeners.delete(listener);
  }

  private vaultNow(): string {
    const { device } = this.session.keeper;
    return device && !this.session.isFree ? toHex(device.place.vault) : "";
  }

  private onChange() {
    this.shown = undefined;
    const vault = this.vaultNow();
    if (vault !== this.vault) {
      this.vault = vault;
      // Another tab may have connected this device. Nothing else would tell this one to begin.
      if (vault !== "") {
        this.result = undefined;
        this.background.nudge();
      }
    }
    // One callback for changes that follow each other closely.
    if (this.planned || this.closed) return;
    this.planned = true;
    setTimeout(() => {
      this.planned = false;
      if (this.closed) return;
      for (const listener of [...this.listeners]) {
        const now = this.items(listener.collection) as Items;
        const { all } = listener.last;
        if (now.all.length === all.length && now.all.every((item, n) => item === all[n])) continue;
        listener.last = now;
        this.call(listener.changed, now.all);
      }
      this.tell();
    });
  }

  private call<A>(callback: (argument: A) => void, argument: A) {
    try {
      callback(argument);
    } catch (error) {
      report(error);
    }
  }

  // Recently changed --------------------------------------------------------------------------

  /** What was changed here and which edits from here were replaced, newest first. */
  recent(limit = 100): Recent[] {
    const { history } = this.session.device;
    return history.slice(-limit).reverse().map(({ id, atMs, why, changes }) => ({
      id: toHex(id),
      atMs,
      why,
      changes: changes.map((c) => ({
        collection: c.collection,
        id: c.id,
        before: c.before && fieldsToApp(c.before),
        after: c.after && fieldsToApp(c.after),
      })),
    }));
  }

  /**
   * Takes back one step of `recent`, by default the newest edit. This is a new edit like any other,
   * so it can be taken back too. Only fields that the step had changed get their earlier values.
   */
  async undo(id?: string): Promise<void> {
    await this.session.edit((replica, time, opId, { history, points }) => {
      // Only here it is certain which one is the newest: another edit or another tab may have been faster.
      const entry =
        id === undefined ? [...history].reverse().find((e) => e.why === "edited") : history.find((e) => toHex(e.id) === id);
      if (!entry) throw invalid("there is nothing to undo");
      if (entry.changes.length === 0) {
        const isKept = points.some((p) => p.atMs <= entry.atMs);
        throw invalid(`this step was too large to keep${isKept ? ". A restore point has what was before" : ""}`);
      }
      takeBack(replica, entry, time, opId);
    });
    this.background.nudge();
  }

  // Earlier times -----------------------------------------------------------------------------

  /**
   * Earlier times whose content can be restored, newest first. This device makes them by itself:
   * before the first change of an hour, wherever that comes from, and before connecting, importing
   * and restoring. Other devices have their own.
   */
  points(): RestorePoint[] {
    return [...this.session.device.points].reverse().map(({ id, atMs, why }) => ({ id, atMs, why }));
  }

  /** The records that were different at a restore point, in the order of collections and IDs. */
  differences(point: number): Difference[] {
    const { points, client } = this.session.device;
    const utf8 = new TextEncoder();
    const order = (a: string, b: string) => (a === b ? 0 : compareBytes(utf8.encode(a), utf8.encode(b)));
    return found(differences(points, point, client.replica))
      .sort((a, b) => order(a.collection, b.collection) || order(a.id, b.id))
      .map(({ collection, id, then, now }) => ({
        collection,
        id,
        then: then && fieldsToApp(then),
        now: now && fieldsToApp(now),
      }));
  }

  /**
   * Makes records what they were at a restore point: changes them back, brings them back or deletes
   * them. `chosen` says which ones, by default all that were different. Like any edit it reaches the
   * other devices. It makes a restore point first, and Undo takes it back too. Gives how many
   * records were different.
   */
  async restore(point: number, chosen?: readonly { collection: string; id: string }[]): Promise<number> {
    const wanted = chosen && new Set(chosen.map(keyOf));
    let count = 0;
    await this.session.edit((replica, time, opId, device) => {
      const all = found(differences(device.points, point, replica)).filter((d) => !wanted || wanted.has(keyOf(d)));
      count = all.length;
      if (count > 0) device.marked = "restore";
      for (const d of all) becomeLike(replica, d, d.then, time, opId);
    });
    this.background.nudge();
    return count;
  }

  /** Whether what is here could be restored for a while if it was replaced now. It may be too much. */
  get isRestorable(): boolean {
    const { device, keeper } = this.session;
    return hasRoom(device.client.replica, keeper.pointBytes);
  }

  /** Forgets all restore points of this device, and with them what was deleted. */
  async forgetPoints(): Promise<void> {
    await this.session.keeper.update((device) => void (device.points = []));
  }

  // The connection ----------------------------------------------------------------------------

  get status(): Status {
    const { device } = this.session.keeper;
    const isConnected = device?.isConnected ?? false;
    const { result } = this;
    const pages = device?.client.download?.pages;
    let syncedMs = this.syncedMs;
    const stored = device?.extras.get("synced");
    if (stored) syncedMs = Math.max(syncedMs ?? 0, decode(stored) as number);
    return {
      state: this.state(isConnected),
      pending: device?.client.replica.state.outbox.length ?? 0,
      isConnected,
      isAdmin: isConnected && device!.place.isAdmin,
      syncedMs: isConnected ? syncedMs : undefined,
      progress: pages && { done: pages.filter((p) => p !== undefined).length, of: pages.length },
      movedTo: isConnected && device!.extras.has("moved") ? device!.identity.origin : undefined,
      error: result instanceof Error ? result : undefined,
    };
  }

  private state(isConnected: boolean): State {
    const { result } = this;
    if (result instanceof SyncError && result.problem === "storage") return "storage";
    if (!isConnected) return "local";
    if (this.session.isFree) return "removed";
    if (result === undefined || result === "busy") return "syncing";
    if (result instanceof Error) {
      if (!(result instanceof SyncError) || result.problem !== "offline") return "failing";
      if (this.session.host.now() < EARLIEST_MS) return "clock";
      return this.around.isOnline() ? "unavailable" : "offline";
    }
    if (result === "read only" || result === "unknown") return "restored";
    return result;
  }

  /** Calls back with the status now and whenever it is another one. */
  onStatus(changed: (status: Status) => void): () => void {
    this.watchers.add(changed);
    void Promise.resolve().then(() => {
      if (this.watchers.has(changed)) this.call(changed, this.status);
    });
    return () => void this.watchers.delete(changed);
  }

  private tell() {
    const { status } = this;
    // The time alone is no news.
    const now = JSON.stringify([{ ...status, syncedMs: 0, error: undefined }, status.error?.message]);
    if (now === this.last) return;
    this.last = now;
    for (const watcher of [...this.watchers]) this.call(watcher, status);
  }

  private heard(result: Outcome | Error | "busy") {
    // As far as anyone knows, it still has everything.
    if (result === "busy" && this.result === "current") return;
    this.result = result;
    if (result === "current") this.syncedMs = this.session.host.now();
    this.tell();
  }

  /** Synchronizes now. It does so by itself too, unless the app runs where there is no page. */
  async sync(): Promise<Status> {
    if (!this.session.isFree) {
      try {
        this.heard("busy");
        this.heard(await this.session.sync());
      } catch (error) {
        this.heard(error as Error);
      }
    }
    const { status } = this;
    this.background.nudge();
    return status;
  }

  /** The connection has changed. */
  async connected(): Promise<Status> {
    this.result = undefined;
    this.syncedMs = undefined;
    return this.sync();
  }

  devices(): DeviceInfo[] {
    const { device, isFree } = this.session;
    if (isFree) return [];
    const own = deviceKey(device.identity);
    return device.members.devices.map(({ key, name, isAdmin }) => ({
      key: toHex(key),
      name,
      isAdmin,
      isThis: compareBytes(key, own) === 0,
    }));
  }

  /**
   * Takes a device out of the vault. It keeps what it has, and gets nothing that is written from now
   * on. Only for administrators.
   */
  async removeDevice(key: string): Promise<void> {
    const member = this.session.device.members.devices.find((d) => toHex(d.key) === key);
    if (member) await remove(this.session, member.key);
    await this.sync();
  }

  /**
   * The present recovery sheet, to show it whenever the user wants. Undefined if there is none, or if this
   * device cannot know it, because another one made it: see `hasRecoverySheet`.
   */
  get recoverySheet(): NewSheet | undefined {
    return this.session.isFree ? undefined : heldRecovery(this.session);
  }

  /** Makes a recovery sheet. An earlier one stops working, so ask the user first if there is one. */
  newRecoverySheet(): Promise<NewSheet> {
    return newRecovery(this.session);
  }

  removeRecoverySheet(): Promise<boolean> {
    return removeRecovery(this.session);
  }

  get hasRecoverySheet(): boolean {
    const { device, isFree } = this.session;
    return !isFree && device.members.sheet !== null;
  }

  /** The user says that a service which was restored from a backup has the right copy. */
  async confirmRestored(): Promise<void> {
    await confirm(this.session);
    await this.sync();
  }

  /** Forgets the vault. The content stays here, and the other devices keep theirs. */
  async disconnect(): Promise<void> {
    await this.session.leave();
    this.result = undefined;
    this.syncedMs = undefined;
    this.tell();
    this.background.nudge();
  }

  /** Asks the service how full the vault is. While offline, this is what it said last. */
  async storageUsage(): Promise<StorageUsage> {
    const { session } = this;
    if (session.isFree) return { connected: false };
    try {
      const { limitBytes, usedBytes, remainingBytes, overQuota } = await session.usage();
      const observedMs = session.host.now();
      const { vault } = session.device.place;
      await session.keeper.update((device) => {
        if (!device.isConnected || compareBytes(device.place.vault, vault) !== 0) return;
        device.extras.set("usage", encode([observedMs, limitBytes, usedBytes, remainingBytes, overQuota]));
      });
      return { connected: true, observedMs, limitBytes, usedBytes, remainingBytes, overQuota };
    } catch (error) {
      const stored = session.device.extras.get("usage");
      if (!(error instanceof SyncError && error.problem === "offline") || !stored) throw error;
      const [observedMs, limitBytes, usedBytes, remainingBytes, overQuota] = decode(stored) as [
        number, number, number, number, boolean,
      ];
      return { connected: true, observedMs, limitBytes, usedBytes, remainingBytes, overQuota };
    }
  }

  // Files -------------------------------------------------------------------------------------

  /** An encrypted file with everything, and the passphrase for it, which is kept nowhere. */
  async export(): Promise<{ file: Bytes; passphrase: string }> {
    const { exportContent } = await import("./export.ts");
    return exportContent(this.session);
  }

  /** Opens an exported file and says what importing it would do. Nothing is changed yet. */
  async previewImport(file: Bytes, passphrase: string): Promise<ImportPreview> {
    const { importContent, openExport, previewImport } = await import("./export.ts");
    const archive = await openExport(file, passphrase);
    const { device, app } = this.session;
    const { added, different, deletedHere, same, addedBytes }: Import = previewImport(device.client.replica, app, archive);
    return {
      added: added.length,
      different: different.length,
      deletedHere: deletedHere.length,
      same,
      addedBytes,
      createdMs: archive.createdMs,
      apply: async (overwrite = false) => {
        await importContent(this.session, archive, overwrite);
        this.background.nudge();
      },
    };
  }
}

function found<T>(differences: T | undefined): T {
  if (!differences) throw invalid("there is no such restore point");
  return differences;
}

function sameState(a: Change["state"], b: Change["state"]): boolean {
  if (a === b) return true;
  const [x, y] = [valuesOf(a), valuesOf(b)];
  return x !== undefined && y !== undefined && compareBytes(encode(x), encode(y)) === 0;
}

function takeBack(replica: Replica, entry: HistoryEntry, time: Parameters<Replica["put"]>[4], opId: () => Bytes): void {
  // Backwards, in case a step has the same record twice.
  for (const { collection, id, before, after } of [...entry.changes].reverse()) {
    const state = replica.get(collection, id);
    const isLive = state?.fields !== undefined;
    if (!before) {
      if (isLive) replica.delete(collection, id, opId());
    } else {
      // Only some of its fields are known.
      if (after && !isLive) throw new EditError("not live");
      for (const name of after?.keys() ?? []) if (!before.has(name)) replica.clearField(collection, id, name, opId(), time);
      if (!after || before.size > 0) putAll(replica, { collection, id }, before, time, opId);
    }
  }
}
