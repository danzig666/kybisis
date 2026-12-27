// What fixtures do not show: that shortcuts change nothing, and limits at their edges.

import assert from "node:assert/strict";
import { test } from "node:test";

import { EARLIEST_MS, type Time } from "../src/clock.ts";
import type { Value } from "../src/cbor.ts";
import { valuesOf, type FieldWrite } from "../src/record.ts";
import { MAX_CHANGE_BYTES, Replica, sizeOf, split, type Change } from "../src/replica.ts";

const DAY = 86_400_000;
const T = EARLIEST_MS + 400 * DAY;
const at = (wallMs: number): Time => ({ wallMs, offsetMs: 0 });
const unchecked = (wallMs: number): Time => ({ wallMs, offsetMs: undefined });
let last = 0;
const op = () => {
  const id = new Uint8Array(16);
  new DataView(id.buffer).setUint32(12, ++last);
  return id;
};
const values = (all: Record<string, Value>) => new Map(Object.entries(all));

/** What everyone sees once both have sent all they have. */
function together(...replicas: Replica[]) {
  const sent = replicas.flatMap((r) => r.takeBatch(Infinity, Infinity).map((p) => p.change));
  for (const r of replicas) r.receive(sent, Infinity);
  const [first, ...others] = replicas.map((r) => r.view().map((c) => [c.collection, c.id, valuesOf(c.state)]));
  for (const other of others) assert.deepEqual(other, first);
  return first!;
}

test("a clock that jumps ahead does not make an earlier edit of the same record newer", () => {
  for (const joins of [false, true]) {
    const [a, b] = [new Replica(new Uint8Array(16).fill(1)), new Replica(new Uint8Array(16).fill(2))];
    a.put("films", "1", values({ title: "earlier" }), op(), unchecked(T));
    b.put("films", "1", values({ title: "later" }), op(), at(T + 10_000));
    a.put("films", "1", values({ color: "red" }), op(), unchecked(T + DAY));
    if (joins) a.joinDrafts();
    assert.equal(a.state.outbox.length, joins ? 1 : 2);
    assert.ok(a.settleDrafts(at(T + 20_000)) && b.settleDrafts(at(T + 20_000)));
    assert.deepEqual(together(a, b), [["films", "1", values({ color: "red", title: "later" })]]);
  }
});

test("joining drafts changes nothing about what wins", () => {
  let state = 7;
  const below = (n: number) => {
    state = (Math.imul(state, 1_103_515_245) + 12_345) >>> 0;
    return (state >>> 8) % n;
  };
  for (let round = 0; round < 1000; round++) {
    const [joined, apart, other] = [1, 1, 2].map((n) => new Replica(new Uint8Array(16).fill(n)));
    let now = T;
    // Not both: an edit from 1970 moves the later ones, but not once a deletion that it was joined to beat it.
    const isEarly = round % 2 === 0;
    for (let n = 0; n < 12; n++) {
      now += 1000 * (1 + below(5));
      const [id, field] = [`${below(2)}`, "abc"[below(3)]!];
      if (below(3) === 0) {
        other!.put("c", id, values({ [field]: `other ${n}` }), op(), at(now));
        continue;
      }
      const wall = unchecked([now, now, now - DAY, now + DAY, isEarly ? 5000 : now][below(5)]!);
      const deletes = !isEarly && below(8) === 0 && joined!.get("c", id)?.fields !== undefined;
      for (const r of [joined!, apart!]) {
        if (deletes) r.delete("c", id, op());
        else r.put("c", id, values({ [field]: `mine ${n}` }), op(), wall);
      }
      if (below(2) === 0) joined!.joinDrafts();
      if (below(6) === 0) for (const r of [joined!, apart!]) r.settleDrafts(at(now));
    }
    joined!.joinDrafts();
    for (const r of [joined!, apart!, other!]) assert.ok(r.settleDrafts(at(now + 1000)));
    const theirs = new Replica(other!.state);
    assert.deepEqual(together(joined!, other!), together(apart!, theirs), `round ${round}`);
  }
});

test("no part of a record is larger than it may be, whatever its number of fields", () => {
  const write = (size: number): FieldWrite => ({
    ms: T, counter: 0, replica: new Uint8Array(16), op: { set: "x".repeat(size) },
  });
  for (const count of [23, 24, 25, 255, 256, 257, 700]) {
    const fields = new Map(Array.from({ length: count }, (_, n) => [`f${String(n).padStart(3, "0")}`, write(100)]));
    const whole: Change = { collection: "c", id: "1", state: { vector: new Map(), fields } };
    for (let less = 0; less < 8; less++) {
      const max = sizeOf(whole) - less;
      const parts = split(whole, max);
      assert.equal(parts.length, less === 0 ? 1 : 2);
      for (const part of parts) assert.ok(sizeOf(part) <= max, `${count} fields, ${sizeOf(part)} > ${max}`);
      assert.deepEqual(new Map(parts.flatMap((p) => [...p.state.fields!])), fields);
    }
    for (const max of [3000, MAX_CHANGE_BYTES]) for (const part of split(whole, max)) assert.ok(sizeOf(part) <= max);
  }
});
