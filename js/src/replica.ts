// One device's copy of a vault, spec/PROTOCOL.md sections 4 and 7.
//
// What the service has confirmed, writes held back because their stamp is in the future, and own
// edits that are not confirmed yet are kept apart. The app sees the first with the last on top.

import { compareBytes, toHex, type Bytes } from "./bytes.ts";
import { encode, type Value } from "./cbor.ts";
import { adjusted, EARLIEST_MS, horizon, isLater, latest, tick, type Clock, type Time } from "./clock.ts";
import * as record from "./record.ts";
import { compareWrites, merge, sameVector, type FieldWrite, type RecordState } from "./record.ts";

/** Largest encoded change that an app may make. */
export const MAX_CHANGE_BYTES = 64 * 1024;

/** States are never changed in place, so copies can share them. */
export interface Change {
  readonly collection: string;
  readonly id: string;
  readonly state: RecordState;
}

export const toValue = (c: Change): Value => [c.collection, c.id, record.toValue(c.state)];
export const sizeOf = (c: Change): number => encode(toValue(c)).length;

export function fromValue(value: Value): Change {
  if (!Array.isArray(value) || value.length !== 3) throw new Error("a change has three parts");
  const [collection, id, state] = value;
  if (typeof collection !== "string" || typeof id !== "string") throw new Error("a key is text");
  return { collection, id, state: record.fromValue(state!) };
}

export const keyOf = (c: { collection: string; id: string }) => `${c.collection.length}:${c.collection}${c.id}`;

/** In the order of the UTF-8 bytes. JavaScript's own order differs above U+FFFF. */
function compareText(a: string, b: string): number {
  const n = Math.min(a.length, b.length);
  for (let i = 0; i < n; i++) {
    const [x, y] = [a.charCodeAt(i), b.charCodeAt(i)];
    if (x === y) continue;
    const rank = (unit: number) => (unit >= 0xd800 && unit < 0xe000 ? unit + 0x10000 : unit);
    return rank(x) - rank(y);
  }
  return a.length - b.length;
}

export type EditProblem = "not live" | "not deleted" | "unencodable" | "too large";

/** The edit is not possible. Nothing was changed. */
export class EditError extends Error {
  readonly problem: EditProblem;
  constructor(problem: EditProblem, detail?: string) {
    super(detail === undefined ? `the edit is not possible: ${problem}` : detail);
    this.problem = problem;
  }
}

/** Whether merging `b` into `a` would change nothing. */
function subsumes(a: RecordState, b: RecordState): boolean {
  for (const [replica, n] of b.vector) if ((a.vector.get(replica) ?? 0) < n) return false;
  if (b.fields === undefined || !sameVector(a.vector, b.vector)) return true;
  const ours = a.fields;
  if (ours === undefined) return false;
  return [...b.fields].every(([name, write]) => {
    const mine = ours.get(name);
    return mine !== undefined && compareWrites(mine, write) >= 0;
  });
}

function newest(state: RecordState): FieldWrite | undefined {
  let found: FieldWrite | undefined;
  for (const write of state.fields?.values() ?? []) {
    if (
      found === undefined ||
      isLater(write, found) ||
      (!isLater(found, write) && compareBytes(write.replica, found.replica) > 0)
    ) {
      found = write;
    }
  }
  return found;
}

const NOTHING: Clock = { ms: 0, counter: 0 };

/** All that the service has up to some cursor, as a snapshot carries it. */
export class View {
  readonly records = new Map<string, Change>();
  held: Change[] = [];
  /** Keys of the records that were merged into. Whoever stores them empties it. */
  readonly touched = new Set<string>();

  /**
   * Merges a change, but holds back fields stamped after `limit`. The vector applies at once.
   * Returns the later of `seen` and the newest stamp accepted.
   */
  apply(change: Change, limit: number, seen: Clock): Clock {
    const { vector, fields } = change.state;
    let now = change.state;
    if (fields !== undefined && [...fields.values()].some((w) => w.ms > limit)) {
      const early = new Map([...fields].filter(([, w]) => w.ms <= limit));
      const late = new Map([...fields].filter(([, w]) => w.ms > limit));
      // Without an accepted field there is nothing to show yet.
      now = { vector, fields: early.size > 0 ? early : undefined };
      this.hold({ ...change, state: { vector, fields: late } });
    }
    this.merge({ ...change, state: now });
    return latest(seen, newest(now));
  }

  merge(change: Change): void {
    const { vector, fields } = change.state;
    if (vector.size === 0 && fields === undefined) return;
    const key = keyOf(change);
    const mine = this.records.get(key);
    this.records.set(key, mine ? { ...change, state: merge(mine.state, change.state) } : change);
    this.touched.add(key);
  }

  private hold(change: Change) {
    const same = (h: Change) =>
      keyOf(h) === keyOf(change) && subsumes(h.state, change.state) && subsumes(change.state, h.state);
    if (!this.held.some(same)) this.held.push(change);
  }

  /** Applies held writes whose time has come, and drops those that a deletion has beaten. */
  release(limit: number, seen: Clock): Clock {
    const waiting = this.held;
    this.held = [];
    for (const change of waiting) seen = this.apply(change, limit, seen);
    this.held = this.held.filter((h) => {
      const mine = this.records.get(keyOf(h));
      return mine === undefined || sameVector(mine.state.vector, h.state.vector);
    });
    return seen;
  }

  /** Whether all of `change` is here, shown or held. */
  contains(change: Change): boolean {
    const key = keyOf(change);
    let state: RecordState = this.records.get(key)?.state ?? { vector: new Map(), fields: undefined };
    if (subsumes(state, change.state)) return true;
    for (const held of this.held) if (keyOf(held) === key) state = merge(state, held.state);
    return subsumes(state, change.state);
  }

  /** What it takes to build this view again, always in the same order. */
  changes(): Change[] {
    const records = [...this.records.values()];
    records.sort((a, b) => compareText(a.collection, b.collection) || compareText(a.id, b.id));
    return [...records, ...this.held];
  }
}

const LONGEST = { ms: Number.MAX_SAFE_INTEGER, counter: 0xffffffff, replica: new Uint8Array(16) };

/**
 * What counts towards `MAX_CHANGE_BYTES`: the size without the deletion vector, and with stamps as long as
 * they can get. So the same fields always weigh the same, and what was accepted once can be written again:
 * after a deletion, or with another stamp.
 */
export function weightOf({ collection, id, state }: Change): number {
  const fields = new Map([...(state.fields ?? [])].map(([name, { op }]) => [name, { ...LONGEST, op }]));
  return sizeOf({ collection, id, state: { vector: new Map(), fields } });
}

/** Divides a record that has grown past a weight of `max`. Merging the parts gives it back. */
export function split(change: Change, max: number): Change[] {
  const { vector, fields } = change.state;
  if (fields === undefined || weightOf(change) <= max) return [change];
  const part = (entries: [string, FieldWrite][]): Change => ({
    ...change,
    state: { vector, fields: new Map(entries) },
  });
  const empty = weightOf(part([]));
  // How much longer the head of a map gets with the number of its entries.
  const head = (count: number) => (count < 24 ? 0 : count < 256 ? 1 : count < 65_536 ? 2 : 4);
  const parts: Change[] = [];
  let open: [string, FieldWrite][] = [];
  let used = empty;
  for (const entry of [...fields].sort(([a], [b]) => compareText(a, b))) {
    const size = weightOf(part([entry])) - empty;
    if (open.length > 0 && used + size + head(open.length + 1) > max) {
      parts.push(part(open));
      open = [];
      used = empty;
    }
    open.push(entry);
    used += size;
  }
  parts.push(part(open));
  return parts;
}

/**
 * `draft`: only here, and stamps may still change. `sent`: possibly at the service, and final.
 * `accepted`: the service has it, but it has not been read back.
 */
export type Phase = "draft" | "sent" | "accepted";

export interface Pending {
  readonly opId: Bytes;
  readonly change: Change;
  readonly phase: Phase;
}

/** Whether this leaves nothing of the record but the marker. */
const isDeletion = ({ change }: Pending) => change.state.fields === undefined;

export interface Stored {
  id: Bytes;
  settled: Clock;
  clock: Clock;
  confirmed: View;
  outbox: readonly Pending[];
}

type Op = FieldWrite["op"];

export class Replica {
  private id: Bytes;
  private confirmed: View;
  private outbox: readonly Pending[];
  /** Over stamps that cannot change any more: seen, or possibly sent. */
  private settled: Clock;
  /** The same with drafts. */
  private clock: Clock;

  constructor(from: Bytes | Stored) {
    const stored =
      from instanceof Uint8Array ?
        { id: from, settled: NOTHING, clock: NOTHING, confirmed: new View(), outbox: [] }
      : from;
    this.id = stored.id;
    this.confirmed = stored.confirmed;
    this.outbox = stored.outbox;
    this.settled = stored.settled;
    this.clock = stored.clock;
  }

  get state(): Stored {
    return {
      id: this.id,
      settled: this.settled,
      clock: this.clock,
      confirmed: this.confirmed,
      outbox: this.outbox,
    };
  }

  /** Goes on as a new author, after a copy or a backup of this state was put to use. */
  adoptIdentity(id: Bytes): void {
    this.id = id;
  }

  /**
   * Keeps what the app sees, and forgets the history it comes from. Goes on as a new author.
   *
   * Call this before the content becomes part of another vault. Deletions only mean something in the
   * history they were made in. Elsewhere they would delete or replace records that have the same ID by
   * chance.
   */
  leaveHistory(id: Bytes): void {
    const seen = new Map(this.view().map((change) => [keyOf(change), change.state]));
    // Only the parts of what is seen. An earlier deletion has beaten all others.
    const kept = (change: Change): Change[] => {
      const { vector, fields } = change.state;
      const now = seen.get(keyOf(change));
      const counts = fields && now?.fields && sameVector(now.vector, vector);
      return counts ? [{ ...change, state: { vector: new Map(), fields } }] : [];
    };
    const confirmed = new View();
    for (const [key, change] of this.confirmed.records) {
      for (const record of kept(change)) {
        confirmed.records.set(key, record);
        confirmed.touched.add(key);
      }
    }
    confirmed.held = this.confirmed.held.flatMap(kept);
    this.confirmed = confirmed;
    this.outbox = this.outbox.flatMap((p) => kept(p.change).map((change) => ({ ...p, change })));
    this.id = id;
  }

  get(collection: string, id: string): RecordState | undefined {
    const key = keyOf({ collection, id });
    let state = this.confirmed.records.get(key)?.state;
    for (const { change } of this.outbox) {
      if (keyOf(change) === key) state = state ? merge(state, change.state) : change.state;
    }
    return state;
  }

  /** Every record as the app sees it, deleted ones included, in order. */
  view(): Change[] {
    const view = new View();
    for (const [key, change] of this.confirmed.records) view.records.set(key, change);
    for (const { change } of this.outbox) view.merge(change);
    return view.changes();
  }

  /** Creates a record, changes the named fields, or brings a deleted record back. */
  put(collection: string, id: string, fields: Map<string, Value>, opId: Bytes, time: Time): void {
    this.write(collection, id, this.get(collection, id), setAll(fields), opId, time);
  }

  /** Changes the named fields of a record that is not deleted. */
  patch(collection: string, id: string, fields: Map<string, Value>, opId: Bytes, time: Time): void {
    this.write(collection, id, this.live(collection, id), setAll(fields), opId, time);
  }

  clearField(collection: string, id: string, field: string, opId: Bytes, time: Time): void {
    this.write(collection, id, this.live(collection, id), new Map([[field, "clear"]]), opId, time);
  }

  /** Brings back a record that is known to be deleted, for Undo. */
  recreate(collection: string, id: string, fields: Map<string, Value>, opId: Bytes, time: Time): void {
    const state = this.get(collection, id);
    if (state === undefined || state.fields !== undefined) throw new EditError("not deleted");
    this.write(collection, id, state, setAll(fields), opId, time);
  }

  delete(collection: string, id: string, opId: Bytes): void {
    const vector = new Map(this.live(collection, id).vector);
    const own = toHex(this.id);
    vector.set(own, (vector.get(own) ?? 0) + 1);
    this.push({ opId, change: { collection, id, state: { vector, fields: undefined } }, phase: "draft" });
  }

  /**
   * Takes over edits that somebody else with this vault's keys has not brought to the service, or may
   * not have. Taking the same ones again changes nothing.
   */
  absorb(pending: readonly Pending[], freshOpId: () => Bytes): void {
    for (const { change, phase } of pending) {
      const state = this.get(change.collection, change.id);
      if (this.confirmed.contains(change) || (state && subsumes(state, change.state))) continue;
      // Another one's receipt says nothing about what has been read here.
      this.push({ opId: freshOpId(), change, phase: phase === "accepted" ? "sent" : phase });
      this.clock = latest(this.clock, newest(change.state));
    }
  }

  /** Takes back an edit that could not be saved. */
  withdraw(opId: Bytes): void {
    const id = toHex(opId);
    this.outbox = this.outbox.filter((p) => toHex(p.opId) !== id || p.phase !== "draft");
  }

  private live(collection: string, id: string): RecordState {
    const state = this.get(collection, id);
    if (state?.fields === undefined) throw new EditError("not live");
    return state;
  }

  private push(pending: Pending) {
    this.outbox = [...this.outbox, pending];
  }

  private write(
    collection: string,
    id: string,
    before: RecordState | undefined,
    ops: Map<string, Op>,
    opId: Bytes,
    time: Time,
  ) {
    // If the time is unusable, the stamp only keeps drafts in order until `settleDrafts`.
    const clock = tick(this.clock, adjusted(time) ?? 0);
    let change: Change;
    let size: number;
    try {
      const fields = new Map(
        [...ops].map(([name, op]): [string, FieldWrite] => [
          name,
          { ...clock, replica: this.id, op: op === "clear" ? op : { set: record.checkedValue(op.set) } },
        ]),
      );
      change = { collection, id, state: { vector: before?.vector ?? new Map(), fields } };
      size = weightOf(change);
    } catch (error) {
      throw new EditError("unencodable", (error as Error).message);
    }
    if (size > MAX_CHANGE_BYTES) throw new EditError("too large");
    this.clock = clock;
    this.push({ opId, change, phase: "draft" });
  }

  /**
   * Joins the drafts of each record into its first one, so that a device that stays offline or is
   * not connected yet does not collect an entry for every edit. Drafts from before the clock was
   * usable stay apart from later ones, because only they get new stamps.
   */
  joinDrafts(): void {
    const plausible = (state: RecordState) => {
      const last = newest(state);
      return last && last.ms >= EARLIEST_MS;
    };
    const last = new Map<string, number>();
    const kept: Pending[] = [];
    for (const pending of this.outbox) {
      if (pending.phase === "draft") {
        const key = keyOf(pending.change);
        const n = last.get(key);
        const first = n === undefined ? undefined : kept[n];
        if (n !== undefined && first) {
          const [a, b] = [first.change.state, pending.change.state];
          const [x, y] = [plausible(a), plausible(b)];
          const joined = { ...pending.change, state: merge(a, b) };
          if ((x === undefined || y === undefined || x === y) && weightOf(joined) <= MAX_CHANGE_BYTES) {
            kept[n] = { ...first, change: joined };
            continue;
          }
        }
        last.set(key, kept.length);
      }
      kept.push(pending);
    }
    if (kept.length < this.outbox.length) this.outbox = kept;
  }

  /**
   * Gives drafts their final stamps, before sending. A believable stamp stays, so an offline edit
   * stays older than what others wrote after it. Any other becomes now, and later ones move with it
   * as far as their order needs. A draft that others were joined to has several stamps, and each
   * counts by itself. What a later draft here has replaced goes away first: it can win nowhere, and so
   * its stamp must not move others. That makes it irrelevant which drafts were joined. False, without a
   * change, until the time has been checked.
   */
  settleDrafts(time: Time): boolean {
    const now = adjusted(time);
    const limit = horizon(time);
    if (time.offsetMs === undefined || now === undefined || limit === undefined) return false;
    this.dropReplaced();
    const nameOf = (w: FieldWrite) => `${w.ms} ${w.counter} ${toHex(w.replica)}`;
    const stamps = new Map<string, FieldWrite>();
    for (const { phase, change } of this.outbox) {
      if (phase === "draft") for (const w of change.state.fields?.values() ?? []) stamps.set(nameOf(w), w);
    }
    let clock = this.settled;
    let restamped = NOTHING;
    const moved = new Map<string, Clock>();
    // In the order the edits were made in.
    const inOrder = [...stamps].sort(
      ([, a], [, b]) => a.ms - b.ms || a.counter - b.counter || compareBytes(a.replica, b.replica),
    );
    for (const [name, old] of inOrder) {
      if (old.ms >= EARLIEST_MS && old.ms <= limit && isLater(old, restamped)) {
        clock = latest(clock, old);
      } else {
        clock = restamped = tick(clock, now);
        moved.set(name, clock);
      }
    }
    if (moved.size > 0) {
      this.outbox = this.outbox.map((pending) => {
        const { vector, fields } = pending.change.state;
        if (pending.phase !== "draft" || !fields) return pending;
        const stamped = new Map([...fields].map(([name, w]) => {
          const stamp = moved.get(nameOf(w));
          return [name, stamp ? { ...w, ...stamp, replica: this.id } : w];
        }));
        return { ...pending, change: { ...pending.change, state: { vector, fields: stamped } } };
      });
    }
    this.clock = clock;
    return true;
  }

  /**
   * Removes writes from drafts that do not survive the later drafts of the same record. All of them
   * together stay the same.
   */
  private dropReplaced(): void {
    const drafts = new Map<string, RecordState[]>();
    for (const { phase, change } of this.outbox) {
      if (phase !== "draft") continue;
      const key = keyOf(change);
      const states = drafts.get(key);
      if (states) states.push(change.state);
      else drafts.set(key, [change.state]);
    }
    const whole = new Map<string, RecordState>();
    for (const [key, states] of drafts) if (states.length > 1) whole.set(key, states.reduce(merge));
    if (whole.size === 0) return;
    this.outbox = this.outbox.map((pending) => {
      const { change } = pending;
      const { vector, fields } = change.state;
      const last = whole.get(keyOf(change));
      if (pending.phase !== "draft" || !fields || !last) return pending;
      const isCurrent = sameVector(vector, last.vector);
      const kept = new Map([...fields].filter(([name, w]) => {
        const now = isCurrent ? last.fields?.get(name) : undefined;
        return now && now.ms === w.ms && now.counter === w.counter && compareBytes(now.replica, w.replica) === 0;
      }));
      return kept.size === fields.size ? pending : { ...pending, change: { ...change, state: { vector, fields: kept } } };
    });
  }

  /** What to send next. It is final from here on: save that before sending it. */
  takeBatch(max: number, maxBytes: number, onlyDeletions = false): Pending[] {
    const batch: Pending[] = [];
    let used = 0;
    let full = false;
    const own = toHex(this.id);
    this.outbox = this.outbox.map((pending) => {
      full ||= batch.length === max;
      if (full || pending.phase === "accepted" || (onlyDeletions && !isDeletion(pending))) return pending;
      used += sizeOf(pending.change);
      if (used > maxBytes && batch.length > 0) {
        full = true;
        return pending;
      }
      // What is sent again for others has their stamps, which say nothing about this clock.
      const last = newest(pending.change.state);
      if (last !== undefined && toHex(last.replica) === own) this.settled = latest(this.settled, last);
      const sent: Pending = { ...pending, phase: "sent" };
      batch.push(sent);
      return sent;
    });
    return batch;
  }

  hasUnsent(): boolean {
    return this.outbox.some((p) => p.phase !== "accepted");
  }

  hasUnsentDeletions(): boolean {
    return this.outbox.some((p) => p.phase !== "accepted" && isDeletion(p));
  }

  /** What is confirmed, without what this device has deleted since. */
  confirmedAfterDeletions(): View {
    const view = new View();
    for (const change of this.confirmed.changes()) {
      // What waits for its time stays apart from the records.
      if (this.confirmed.held.includes(change)) view.held.push(change);
      else view.merge(change);
    }
    for (const pending of this.outbox) if (isDeletion(pending)) view.merge(pending.change);
    return view;
  }

  /** The service has it. It stays in the outbox until it has been read back. */
  accepted(opId: Bytes): void {
    const id = toHex(opId);
    this.outbox = this.outbox.map((p) => (toHex(p.opId) === id ? { ...p, phase: "accepted" } : p));
  }

  /** Merges what was read. Save it together with the new cursor. */
  receive(changes: readonly Change[], limit: number): void {
    let seen = this.confirmed.release(limit, NOTHING);
    for (const change of changes) seen = this.confirmed.apply(change, limit, seen);
    this.saw(seen);
    this.discharge();
  }

  /** Shows held writes whose time has come. */
  advanceTime(limit: number): void {
    this.saw(this.confirmed.release(limit, NOTHING));
  }

  /**
   * Replaces the confirmed state with a complete copy from the service. What this device had and
   * the copy lacks goes back into the outbox, in case the service was restored from a backup.
   */
  replaceConfirmed(changes: readonly Change[], limit: number, freshOpId: () => Bytes): void {
    const previous = this.confirmed;
    const confirmed = new View();
    let seen = NOTHING;
    for (const change of changes) seen = confirmed.apply(change, limit, seen);
    this.confirmed = confirmed;
    this.saw(seen);
    const missing: Pending[] = [];
    for (const change of previous.changes()) {
      if (confirmed.contains(change)) continue;
      for (const part of split(change, MAX_CHANGE_BYTES)) {
        missing.push({ opId: freshOpId(), change: part, phase: "sent" });
      }
    }
    const own = this.outbox.map((p): Pending => (p.phase === "accepted" ? { ...p, phase: "sent" } : p));
    this.outbox = [...missing, ...own];
    this.discharge();
  }

  private saw(seen: Clock) {
    this.settled = latest(this.settled, seen);
    this.clock = latest(this.clock, seen);
  }

  /** A receipt is not enough to drop an edit: until it is read back, it would vanish here. */
  private discharge() {
    this.outbox = this.outbox.filter((p) => !this.confirmed.contains(p.change));
  }
}

const setAll = (fields: Map<string, Value>) =>
  new Map([...fields].map(([name, value]): [string, Op] => [name, { set: value }]));
