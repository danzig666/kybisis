// What was changed on this device and what others' edits replaced, for "Recently changed" and Undo.
// It stays on this device: it is never sent and not in an export.

import { compareBytes, toHex, type Bytes } from "./bytes.ts";
import { decode, encode, type Value } from "./cbor.ts";
import { merge, valuesOf, type RecordState } from "./record.ts";
import { keyOf, type Pending, type Stored } from "./replica.ts";

const MAX_ENTRIES = 100;
const MAX_BYTES = 128 * 1024;

export type Values = ReadonlyMap<string, Value>;

/** One record. Undefined values mean that it did not exist or was deleted. */
export interface HistoryChange {
  collection: string;
  id: string;
  /** All fields if the record was deleted or created. Otherwise those that are different. */
  before: Values | undefined;
  after: Values | undefined;
}

export interface HistoryEntry {
  id: Bytes;
  /** Rises with every entry. The clock may stand still or go back. */
  order: number;
  /** By this device's clock. */
  atMs: number;
  /** `edited`: on this device. `replaced`: an edit from here lost against one from elsewhere. */
  why: "edited" | "replaced";
  /** Empty if they were too large to keep. */
  changes: HistoryChange[];
}

export function encodeEntry({ id, order, atMs, why, changes }: HistoryEntry): Bytes {
  const values = (v: Values | undefined): Value => (v ? new Map(v) : null);
  const list = changes.map((c): Value => [c.collection, c.id, values(c.before), values(c.after)]);
  return encode([id, order, atMs, why === "edited", list]);
}

export function decodeEntry(content: Bytes): HistoryEntry {
  type Change = [string, string, Values | null, Values | null];
  const [id, order, atMs, edited, list] = decode(content) as [Bytes, number, number, boolean, Change[]];
  const changes = list.map(([collection, record, before, after]) => ({
    collection,
    id: record,
    before: before ?? undefined,
    after: after ?? undefined,
  }));
  return { id, order, atMs, why: edited ? "edited" : "replaced", changes };
}

const sameValue = (a: Value | undefined, b: Value | undefined) =>
  a === b || (a !== undefined && b !== undefined && compareBytes(encode(a), encode(b)) === 0);

/**
 * The history with one more entry, and without the oldest ones if it gets too long. An entry that is too
 * long by itself stays without its changes: Undo must not take an older one for what the user did last.
 */
export function remember(history: readonly HistoryEntry[], added: readonly HistoryEntry[]): readonly HistoryEntry[] {
  const known = new Set(history.map((e) => toHex(e.id)));
  const fresh = added
    .filter((e) => !known.has(toHex(e.id)))
    .map((e) => (encodeEntry(e).length > MAX_BYTES ? { ...e, changes: [] } : e));
  if (fresh.length === 0) return history;
  const all = [...history, ...fresh].sort((a, b) => a.order - b.order || compareBytes(a.id, b.id));
  let bytes = 0;
  let from = all.length;
  while (from > 0 && all.length - from < MAX_ENTRIES) {
    bytes += encodeEntry(all[from - 1]!).length;
    if (bytes > MAX_BYTES) break;
    from--;
  }
  return all.slice(from);
}

/** The records in `edits` as the app sees them. */
export function visible(stored: Stored, edits: readonly Pending[]): Map<string, RecordState | undefined> {
  const states = new Map<string, RecordState | undefined>();
  for (const { change } of edits) {
    const key = keyOf(change);
    states.set(key, stored.confirmed.records.get(key)?.state);
  }
  if (states.size === 0) return states;
  for (const { change } of stored.outbox) {
    const key = keyOf(change);
    if (!states.has(key)) continue;
    const state = states.get(key);
    states.set(key, state ? merge(state, change.state) : change.state);
  }
  return states;
}

/** Describes what happened to the records in `edits`. `before` and `after` are from `visible`. */
export function compare(
  edits: readonly Pending[],
  before: ReadonlyMap<string, RecordState | undefined>,
  after: ReadonlyMap<string, RecordState | undefined>,
  why: HistoryEntry["why"],
): HistoryChange[] {
  // Of what others changed, only what this device had written is worth telling.
  const written = new Map<string, Set<string>>();
  const places = new Map<string, { collection: string; id: string }>();
  for (const { change } of edits) {
    const key = keyOf(change);
    places.set(key, change);
    const names = written.get(key) ?? new Set<string>();
    for (const name of change.state.fields?.keys() ?? []) names.add(name);
    written.set(key, names);
  }
  const changes: HistoryChange[] = [];
  for (const [key, { collection, id }] of places) {
    const [was, is] = [before.get(key), after.get(key)].map((state) => state && valuesOf(state));
    if (!was && (!is || why === "replaced")) continue;
    if (!was || !is) {
      changes.push({ collection, id, before: was, after: is });
      continue;
    }
    const names = [...new Set([...was.keys(), ...is.keys()])].filter(
      (name) => !sameValue(was.get(name), is.get(name)) && (why === "edited" || written.get(key)!.has(name)),
    );
    if (names.length === 0) continue;
    const only = (values: Values) => new Map([...values].filter(([name]) => names.indexOf(name) >= 0));
    changes.push({ collection, id, before: only(was), after: only(is) });
  }
  return changes;
}
