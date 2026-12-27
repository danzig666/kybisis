// Restore points: what the content was at earlier times.
//
// A point has no copy of everything. When a record is about to change for the first time since the
// newest point, what it was goes to that point. So the content at a point is the present one, with
// what this point and the later ones have in its place, where the earliest counts.
//
// Points stay on this device. They are never sent and not in an export. The Rust client has the same
// in crates/client/src/history.rs.

import { compareBytes, type Bytes } from "./bytes.ts";
import { decode, encode, type Value } from "./cbor.ts";
import type { Values } from "./history.ts";
import { valuesOf } from "./record.ts";
import { EditError, keyOf, type Replica } from "./replica.ts";

const HOUR_MS = 60 * 60 * 1000;
const DAY_MS = 24 * HOUR_MS;
export const MAX_POINTS = 60;
/** How much space the points take, unless the store has less. */
export const POINT_BYTES = 1024 * 1024;

const REASONS = ["change", "connect", "import", "restore"] as const;
/** What a point was made before. `change`: the first one in an hour, here or from another device. */
export type Why = (typeof REASONS)[number];

export interface Point {
  /** Rises, and is never used again. */
  readonly id: number;
  /** By this device's clock. */
  readonly atMs: number;
  readonly why: Why;
  /** By record, encoded as in the store: its place, and its fields or null if there was none. */
  readonly past: ReadonlyMap<string, Bytes>;
}

/** A record that is different now. Undefined: there was or is none. */
export interface Difference {
  collection: string;
  id: string;
  then: Values | undefined;
  now: Values | undefined;
}

export const samePast = (a: Values | undefined, b: Values | undefined) =>
  a === b || (a !== undefined && b !== undefined && compareBytes(encode(new Map(a)), encode(new Map(b))) === 0);

const kept = ({ collection, id, values }: { collection: string; id: string; values: Values | undefined }) =>
  encode([collection, id, values ? new Map(values) : null]);

/** Whether a point could hold everything there is, and stay for more than the next few changes. */
export function hasRoom(replica: Replica, room: number): boolean {
  let bytes = 0;
  for (const { collection, id, state } of replica.view()) {
    const values = valuesOf(state);
    if (values) bytes += kept({ collection, id, values }).length;
    if (bytes > room / 2) return false;
  }
  return true;
}

/**
 * The points after a step. `before` has the records that it changes, as they were. `nowMs` is
 * undefined if no new point can begin.
 */
export function keep(
  points: readonly Point[],
  before: readonly { collection: string; id: string; values: Values | undefined }[],
  step: { hadContent: boolean; marked: Why | undefined; nowMs: number | undefined; room: number },
): readonly Point[] {
  const { hadContent, marked, nowMs, room } = step;
  if (before.length === 0 && marked === undefined) return points;
  let newest = points[points.length - 1];
  const isDue = marked !== undefined || !newest || Math.floor(newest.atMs / HOUR_MS) !== Math.floor((nowMs ?? 0) / HOUR_MS);
  // An empty app is nothing that anyone wants back.
  if (nowMs !== undefined && isDue && hadContent) {
    // The time, so that numbers are not used again after all points were forgotten.
    newest = { id: Math.max((newest?.id ?? 0) + 1, nowMs), atMs: nowMs, why: marked ?? "change", past: new Map() };
    points = thin([...points, newest], nowMs, room);
  }
  if (!newest) return points;
  const fresh = before.filter((r) => !newest!.past.has(keyOf(r)));
  if (fresh.length === 0) return points;
  const past = new Map(newest.past);
  for (const r of fresh) past.set(keyOf(r), kept(r));
  return [...points.slice(0, -1), { ...newest, past }];
}

/**
 * Keeps all points of the last day, and before that the first one of each day and those that were
 * made on purpose. Nothing goes away because of its age alone: the clock may be wrong.
 */
function thin(points: readonly Point[], nowMs: number, room: number): readonly Point[] {
  const days = new Set<number>();
  const all: Point[] = [];
  points.forEach((point, n) => {
    const day = Math.floor(point.atMs / DAY_MS);
    const isFirst = !days.has(day);
    days.add(day);
    if (isFirst || point.atMs + DAY_MS > nowMs || point.why !== "change" || n === points.length - 1) {
      all.push(point);
      return;
    }
    // What the one before does not have has not changed between the two.
    const last = all[all.length - 1]!;
    all[all.length - 1] = { ...last, past: new Map([...point.past, ...last.past]) };
  });
  const sizes = all.map(({ past }) => [...past.values()].reduce((sum, b) => sum + b.length, 0));
  let bytes = sizes.reduce((a, b) => a + b, 0);
  let from = 0;
  while (all.length - from > 1 && (all.length - from > MAX_POINTS || bytes > room)) bytes -= sizes[from++]!;
  return all.slice(from);
}

/** The records that were different at a point, in no particular order. Undefined: no such point. */
export function differences(points: readonly Point[], id: number, replica: Replica): Difference[] | undefined {
  const at = points.findIndex((p) => p.id === id);
  if (at < 0) return undefined;
  const past = new Map<string, Bytes>();
  for (const point of points.slice(at)) {
    for (const [key, content] of point.past) if (!past.has(key)) past.set(key, content);
  }
  const now = new Map(replica.view().map((change) => [keyOf(change), valuesOf(change.state)]));
  const all: Difference[] = [];
  for (const [key, content] of past) {
    const [collection, record, values] = decode(content) as [string, string, Values | null];
    const difference = { collection, id: record, then: values ?? undefined, now: now.get(key) };
    if (!samePast(difference.then, difference.now)) all.push(difference);
  }
  return all;
}

/** Makes a record have just these fields, or deletes it. */
export function becomeLike(
  replica: Replica,
  { collection, id }: { collection: string; id: string },
  fields: Values | undefined,
  time: Parameters<Replica["put"]>[4],
  opId: () => Bytes,
): void {
  const state = replica.get(collection, id);
  const now = state && valuesOf(state);
  if (!fields) {
    if (now) replica.delete(collection, id, opId());
    return;
  }
  let changed = new Map(fields);
  if (now) {
    for (const name of now.keys()) if (!fields.has(name)) replica.clearField(collection, id, name, opId(), time);
    const same = (a: Value, b: Value | undefined) => b !== undefined && compareBytes(encode(a), encode(b)) === 0;
    // Others may be changing the rest at this moment.
    changed = new Map([...fields].filter(([name, value]) => !same(value, now.get(name))));
    if (changed.size === 0) return;
  }
  putAll(replica, { collection, id }, changed, time, opId);
}

/** Like `put`, for fields that may come from several edits. A record can be larger than one edit may be. */
export function putAll(
  replica: Replica,
  { collection, id }: { collection: string; id: string },
  fields: Values,
  time: Parameters<Replica["put"]>[4],
  opId: () => Bytes,
): void {
  try {
    replica.put(collection, id, new Map(fields), opId(), time);
  } catch (error) {
    if (!(error instanceof EditError && error.problem === "too large" && fields.size > 1)) throw error;
    for (const field of fields) replica.put(collection, id, new Map([field]), opId(), time);
  }
}

// In a store, `t<id>` has the point and `q<id>.<record>` what it keeps of a record.

const head = ({ atMs, why }: Point) => encode([atMs, REASONS.indexOf(why)]);

/** What is different from what the store has. */
export function pointChanges(
  stored: readonly Point[],
  points: readonly Point[],
  changes: Map<string, Bytes | undefined>,
): void {
  if (stored === points) return;
  const known = new Map(stored.map((p) => [p.id, p]));
  for (const point of points) {
    const before = known.get(point.id);
    known.delete(point.id);
    if (!before) changes.set(`t${point.id}`, head(point));
    if (before?.past === point.past) continue;
    // What a point has once never changes.
    for (const [key, content] of point.past) if (!before?.past.has(key)) changes.set(`q${point.id}.${key}`, content);
  }
  for (const { id, past } of known.values()) {
    changes.set(`t${id}`, undefined);
    for (const key of past.keys()) changes.set(`q${id}.${key}`, undefined);
  }
}

/** Oldest first. */
export function pointsIn(entries: ReadonlyMap<string, Bytes>): readonly Point[] {
  const points = new Map<number, Point & { past: Map<string, Bytes> }>();
  for (const [name, content] of entries) {
    if (!/^t\d+$/.test(name)) continue;
    const id = Number(name.slice(1));
    const [atMs, why] = decode(content) as [number, number];
    points.set(id, { id, atMs, why: REASONS[why] ?? "change", past: new Map() });
  }
  for (const [name, content] of entries) {
    if (!/^q\d+\./.test(name)) continue;
    const dot = name.indexOf(".");
    points.get(Number(name.slice(1, dot)))?.past.set(name.slice(dot + 1), content);
  }
  return [...points.values()].sort((a, b) => a.id - b.id);
}
