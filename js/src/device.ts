// The state of one device, and how it is laid out in a store.
//
//   identity     who this device is, and the present vault's keys. Absent until it is connected
//   state        the small part of the exchange, see `Client.smallState`
//   r...         a confirmed record
//   held         writes whose stamp is in the future
//   o<n>         an edit that is not confirmed yet. Their numbers give the order
//   download     a copy in progress, with its pages in p<n>
//   roster       the device list as the service has it
//   batch        the sealed batch being sent
//   pages_root   what the copy's manifest promises about its pages
//   create       a request to create the vault, until it is known to have arrived
//   decision     what this administrator decided about the present vault
//   sheet        the recovery code, and while it is being replaced also the one before
//   synced       when this device last had everything
//   usage        what the service said last about the vault's size, and when
//   h...         an entry of the local history
//   t..., q...   restore points and what they keep, see points.ts

import { compareBytes, toHex, type Bytes } from "./bytes.ts";
import { decode, encode, type Value } from "./cbor.ts";
import { decodeIdentity, encodeIdentity, NOBODY, type Identity, type Members, type Place } from "./place.ts";
import { decodeEntry, encodeEntry, remember, type HistoryEntry } from "./history.ts";
import { keep, POINT_BYTES, pointChanges, pointsIn, samePast, type Point, type Why } from "./points.ts";
import { merge, valuesOf, type RecordState } from "./record.ts";
import { fromValue, keyOf, Replica, toValue, View, type Change, type Pending, type Phase } from "./replica.ts";
import { SyncError } from "./service.ts";
import type { Changes } from "./store.ts";
import { Client, type StoredDownload } from "./sync.ts";
import { decodeRoster } from "./wire.ts";

const PHASES: readonly Phase[] = ["draft", "sent", "accepted"];
const EXTRAS = ["roster", "batch", "pages_root", "create", "decision", "synced", "usage", "moved", "left", "afresh", "sheet"] as const;
export type Extra = (typeof EXTRAS)[number];

/** Stands for the vault while there is none. */
const NOWHERE = new Uint8Array(16);

const incomplete = (what: string) => new SyncError("storage", `the local copy is damaged: ${what}`);

export class Device {
  private link: { identity: Identity; place: Place } | undefined;
  client: Client;
  /**
   * Counts the steps of the exchange with the service. An answer is only used if this is what it was
   * when the question was asked. Otherwise another tab went on, and the answer counts as lost.
   */
  epoch = 0;
  members: Members = NOBODY;
  readonly extras = new Map<Extra, Bytes>();
  /** Of the pages of the copy in progress, by number. */
  readonly digests = new Map<number, Bytes>();
  /** Oldest first. */
  history: readonly HistoryEntry[] = [];
  /** Oldest first. */
  points: readonly Point[] = [];
  /** This step begins a restore point for this reason, if there is anything to restore. */
  marked: Why | undefined;
  /** When this step was noted in the history. Its restore point must not seem to be a later one. */
  toldMs: number | undefined;

  // What the store has.
  private told = new Set<string>();
  private readonly small = new Map<string, Bytes>();
  private confirmed: View | undefined;
  private keys = new Map<string, Change>();
  private pointed: readonly Point[] = [];
  private outbox = new Map<string, { at: number; pending: Pending }>();
  private pages: readonly (readonly Change[] | undefined)[] = [];

  constructor(client: Client, link?: { identity: Identity; place: Place }) {
    this.client = client;
    this.link = link;
  }

  /** A device without content that is not connected. */
  static fresh(replicaId: Bytes): Device {
    return new Device(new Client(new Replica(replicaId), NOWHERE));
  }

  get isConnected(): boolean {
    return this.link !== undefined;
  }

  private get linked() {
    if (!this.link) throw new SyncError("not connected", "this app is not connected");
    return this.link;
  }

  get identity(): Identity {
    return this.linked.identity;
  }

  set identity(identity: Identity) {
    this.linked.identity = identity;
  }

  get place(): Place {
    return this.linked.place;
  }

  /** Undefined if the store has no device. */
  static load(entries: ReadonlyMap<string, Bytes>): Device | undefined {
    if (entries.size === 0) return undefined;
    try {
      return Device.read(entries);
    } catch (error) {
      if (error instanceof SyncError && error.problem === "storage") throw error;
      throw incomplete((error as Error).message);
    }
  }

  private static read(entries: ReadonlyMap<string, Bytes>): Device {
    const access = entries.get("identity");
    const link = access && decodeIdentity(access);
    const need = (name: string): Value => {
      const content = entries.get(name);
      if (!content) throw incomplete(name);
      return decode(content);
    };
    const view = new View();
    const outbox = Device.editsIn(entries);
    for (const [key, record] of Device.recordsIn(entries)) view.records.set(key, record);
    if (entries.has("held")) view.held = (need("held") as Value[]).map(fromValue);

    const digests = new Map<number, Bytes>();
    let download: StoredDownload | undefined;
    if (entries.has("download")) {
      const [snapshot, through, count] = parts(need("download"), 3);
      const pages =
        count === null ? undefined : (
          Array.from({ length: count as number }, (_, n) => {
            if (!entries.has(`p${n}`)) return undefined;
            const [digest, changes] = parts(need(`p${n}`), 2);
            digests.set(n, digest as Bytes);
            return (changes as Value[]).map(fromValue);
          })
        );
      download = { snapshot: snapshot as Bytes, through: (through as Bytes | null) ?? undefined, pages };
    }
    const [epoch, small] = parts(need("state"), 2);
    const client = Client.fromStored(small!, view, outbox.map((o) => o.pending), download);
    if (compareBytes(client.vault, link ? link.place.vault : NOWHERE) !== 0) throw incomplete("two vaults");

    const device = new Device(client, link);
    device.epoch = epoch as number;
    for (const [n, digest] of digests) device.digests.set(n, digest);
    for (const name of EXTRAS) {
      const content = entries.get(name);
      if (content) device.extras.set(name, content);
    }
    const roster = entries.get("roster");
    if (roster && link) device.members = link.place.openRoster(decodeRoster(roster));

    for (const name of ["identity", "state", "held", "download", ...EXTRAS]) {
      const content = entries.get(name);
      if (content) device.small.set(name, content);
    }
    device.history = Device.historyIn(entries);
    device.told = new Set(device.history.map((e) => toHex(e.id)));
    device.points = device.pointed = pointsIn(entries);
    device.confirmed = view;
    device.keys = new Map(view.records);
    device.outbox = new Map(outbox.map((o) => [toHex(o.pending.opId), o]));
    device.pages = client.download?.pages?.slice() ?? [];
    return device;
  }

  /** Moves on to another vault and forgets what belongs to the one before it. */
  enter(identity: Identity, place: Place): void {
    this.link = { identity, place };
    this.members = NOBODY;
    // A recovery code goes on to the vault's successor.
    const sheet = this.extras.get("sheet");
    this.extras.clear();
    if (sheet) this.extras.set("sheet", sheet);
  }

  /** The vault that the content is from. */
  get comesFrom(): Bytes | undefined {
    return this.link ? this.link.place.vault : this.extras.get("left");
  }

  /** What `identity` in a store says. */
  static linkOf(content: Bytes): { identity: Identity; place: Place } {
    return decodeIdentity(content);
  }

  /** The edits in a store that are not confirmed yet, in order, with their numbers. */
  static editsIn(entries: ReadonlyMap<string, Bytes>): { at: number; pending: Pending }[] {
    const edits: { at: number; pending: Pending }[] = [];
    for (const [name, content] of entries) {
      if (name[0] !== "o") continue;
      const [opId, phase, change] = parts(decode(content), 3);
      const pending = { opId: opId as Bytes, phase: PHASES[phase as number]!, change: fromValue(change!) };
      edits.push({ at: Number(name.slice(1)), pending });
    }
    return edits.sort((a, b) => a.at - b.at);
  }

  static historyIn(entries: ReadonlyMap<string, Bytes>): readonly HistoryEntry[] {
    const history = [...entries].filter(([name]) => name[0] === "h" && name !== "held");
    return remember([], history.map(([, content]) => decodeEntry(content)));
  }

  /** The confirmed records in a store. */
  static recordsIn(entries: ReadonlyMap<string, Bytes>): Map<string, Change> {
    const records = new Map<string, Change>();
    for (const [name, content] of entries) {
      if (name[0] === "r" && name !== "roster") records.set(name.slice(1), fromValue(decode(content)));
    }
    return records;
  }

  /**
   * Connects to a vault as a new author with this `id`. What is here becomes part of it, unless this
   * device starts `afresh`. Its deletions only count if it comes back to the vault that they were made in.
   */
  connect(identity: Identity, place: Place, id: Bytes, afresh = false): void {
    this.marked = "connect";
    const left = this.comesFrom;
    if (afresh) {
      this.client = new Client(new Replica(id), place.vault);
      this.history = [];
    } else {
      if (!left || compareBytes(left, place.vault) !== 0) this.client.replica.leaveHistory(id);
      this.client.follow(place.vault);
    }
    this.enter(identity, place);
    // Other tabs of a userscript have to give up what was here too.
    if (afresh) this.extras.set("afresh", id);
    this.epoch++;
  }

  /** Forgets the vault and its keys, and keeps the content. */
  disconnect(): void {
    const left = this.comesFrom;
    this.link = undefined;
    this.members = NOBODY;
    this.extras.clear();
    // Where the content comes from.
    if (left) this.extras.set("left", left);
    this.client.follow(NOWHERE);
    this.epoch++;
  }

  /**
   * What is different from the store. This device takes it as stored from then on, so it has to be
   * loaded again if storing fails. Without a time, no restore point can begin.
   */
  takeChanges(nowMs?: number, room = POINT_BYTES): Changes {
    const changes = new Map<string, Bytes | undefined>();
    this.keepPast(nowMs === undefined ? undefined : Math.min(nowMs, this.toldMs ?? nowMs), room);
    this.toldMs = undefined;
    pointChanges(this.pointed, this.points, changes);
    this.pointed = this.points;
    this.records(changes);
    this.edits(changes);
    const history = new Map(this.history.map((e) => [toHex(e.id), e]));
    for (const id of this.told) if (!history.has(id)) changes.set(`h${id}`, undefined);
    for (const [id, entry] of history) if (!this.told.has(id)) changes.set(`h${id}`, encodeEntry(entry));
    this.told = new Set(history.keys());
    const held = this.client.replica.state.confirmed.held;
    const copy = this.copy(changes);
    const small: [string, Bytes | undefined][] = [
      ["identity", this.link && encodeIdentity(this.link.identity, this.link.place)],
      ["state", encode([this.epoch, this.client.smallState()])],
      ["held", held.length > 0 ? encode(held.map(toValue)) : undefined],
      ["download", copy],
      ...EXTRAS.map((name): [string, Bytes | undefined] => [name, this.extras.get(name)]),
    ];
    for (const [name, content] of small) {
      const stored = this.small.get(name);
      if (content === stored || (content && stored && compareBytes(content, stored) === 0)) continue;
      changes.set(name, content);
      if (content) this.small.set(name, content);
      else this.small.delete(name);
    }
    return changes;
  }

  /** Before the rest, while it is known what was stored. */
  private keepPast(nowMs: number | undefined, room: number) {
    const { confirmed, outbox } = this.client.replica.state;
    const places = new Map<string, Change>();
    const add = (change: Change) => void places.set(keyOf(change), change);
    if (confirmed !== this.confirmed) {
      this.keys.forEach(add);
      confirmed.records.forEach(add);
    } else {
      for (const key of confirmed.touched) places.set(key, confirmed.records.get(key)!);
    }
    const stored = [...this.outbox.values()].map((o) => o.pending);
    const [was, will] = [new Set(stored), new Set(outbox)];
    for (const pending of stored) if (!will.has(pending)) add(pending.change);
    for (const pending of outbox) if (!was.has(pending)) add(pending.change);

    const [then, now] = [byRecord(stored), byRecord(outbox)];
    const visible = (known: Change | undefined, edits: readonly RecordState[] = []) => {
      const states = known ? [known.state, ...edits] : edits;
      return states.length > 0 ? valuesOf(states.reduce(merge)) : undefined;
    };
    const before = [];
    for (const [key, { collection, id }] of places) {
      const values = visible(this.keys.get(key), then.get(key));
      if (samePast(values, visible(confirmed.records.get(key), now.get(key)))) continue;
      before.push({ collection, id, values });
    }
    const hadContent = stored.length > 0 || [...this.keys.values()].some((c) => c.state.fields !== undefined);
    this.points = keep(this.points, before, { hadContent, marked: this.marked, nowMs, room });
    this.marked = undefined;
  }

  private records(changes: Map<string, Bytes | undefined>) {
    const { confirmed } = this.client.replica.state;
    if (confirmed !== this.confirmed) {
      for (const key of this.keys.keys()) if (!confirmed.records.has(key)) changes.set(`r${key}`, undefined);
      this.keys = new Map(confirmed.records);
      this.confirmed = confirmed;
    }
    for (const key of confirmed.touched) {
      const record = confirmed.records.get(key);
      if (!record) continue;
      changes.set(`r${key}`, encode(toValue(record)));
      this.keys.set(key, record);
    }
    confirmed.touched.clear();
  }

  private edits(changes: Map<string, Bytes | undefined>) {
    const { outbox } = this.client.replica.state;
    const known = this.outbox;
    const now = new Map<string, { at: number; pending: Pending }>();
    const places = [...known.values()].map((o) => o.at);
    let last = places.length > 0 ? places[places.length - 1]! : 0;
    // What a repair puts in front of everything else gets numbers before those in use.
    const ids = outbox.map((p) => toHex(p.opId));
    const first = ids.findIndex((id) => known.has(id));
    let before = (places[0] ?? 0) - Math.max(first, 0);
    outbox.forEach((pending, n) => {
      const id = ids[n]!;
      const stored = known.get(id);
      const at = stored ? stored.at : n < first ? before++ : ++last;
      now.set(id, { at, pending });
      if (stored?.pending !== pending) {
        changes.set(`o${at}`, encode([pending.opId, PHASES.indexOf(pending.phase), toValue(pending.change)]));
      }
    });
    for (const [id, { at }] of known) if (!now.has(id)) changes.set(`o${at}`, undefined);
    this.outbox = now;
  }

  /** The copy in progress. Its pages are written once each. */
  private copy(changes: Map<string, Bytes | undefined>): Bytes | undefined {
    const copy = this.client.download;
    const pages = copy?.pages ?? [];
    if (!copy?.pages) this.digests.clear();
    this.pages.forEach((page, n) => {
      if (page && !pages[n]) changes.set(`p${n}`, undefined);
    });
    pages.forEach((page, n) => {
      if (!page || page === this.pages[n]) return;
      changes.set(`p${n}`, encode([this.digests.get(n) ?? new Uint8Array(0), page.map(toValue)]));
    });
    this.pages = pages.slice();
    if (!copy) return undefined;
    return encode([copy.snapshot, copy.through ?? null, copy.pages ? copy.pages.length : null]);
  }
}

function byRecord(edits: readonly Pending[]): Map<string, RecordState[]> {
  const all = new Map<string, RecordState[]>();
  for (const { change } of edits) {
    const key = keyOf(change);
    const states = all.get(key);
    if (states) states.push(change.state);
    else all.set(key, [change.state]);
  }
  return all;
}

function parts(value: Value, length: number): Value[] {
  if (!Array.isArray(value) || value.length !== length) throw incomplete("an entry");
  return value;
}
