// Restore points, with devices that are stored and loaded again at any moment.

import assert from "node:assert/strict";
import { test } from "node:test";

import type { Bytes } from "../src/bytes.ts";
import type { Value } from "../src/cbor.ts";
import type { Time } from "../src/clock.ts";
import { Device } from "../src/device.ts";
import { Place } from "../src/place.ts";
import { becomeLike, differences, hasRoom, MAX_POINTS, POINT_BYTES } from "../src/points.ts";
import { valuesOf } from "../src/record.ts";
import { EditError, keyOf, Replica } from "../src/replica.ts";

const HOUR = 3_600_000;
const DAY = 24 * HOUR;
const START = Math.floor(1_800_000_000_000 / DAY) * DAY;
const TIME: Time = { wallMs: 1_800_000_000_000, offsetMs: undefined };
const id = (): Bytes => crypto.getRandomValues(new Uint8Array(16));

/** Random numbers that a failure can name. */
function numbers(seed: number) {
  let state = seed;
  return (below: number) => {
    state = (state + 0x6d2b79f5) | 0;
    let t = Math.imul(state ^ (state >>> 15), 1 | state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) % below;
  };
}

class Kept {
  entries = new Map<string, Bytes>();
  device = Device.fresh(id());
  nowMs = START;
  room: number | undefined;

  save() {
    for (const [name, content] of this.device.takeChanges(this.nowMs, this.room)) {
      if (content) this.entries.set(name, content);
      else assert.ok(this.entries.delete(name), `${name} was never stored`);
    }
  }
  reload() {
    this.device = Device.load(this.entries)!;
    assert.equal(this.device.takeChanges(this.nowMs).size, 0);
  }
  get replica() {
    return this.device.client.replica;
  }
  put(record: string, fields: Record<string, Value>) {
    this.replica.put("a", record, new Map(Object.entries(fields)), id(), TIME);
    this.save();
  }
  restore(point: number, wanted: (record: string) => boolean = () => true) {
    this.device.marked = "restore";
    for (const d of differences(this.device.points, point, this.replica)!) {
      if (wanted(d.id)) becomeLike(this.replica, d, d.then, TIME, id);
    }
    this.save();
  }
  content(): Map<string, string> {
    const all = this.replica.view().map((c): [string, string | undefined] => [keyOf(c), text(valuesOf(c.state))]);
    return new Map(all.filter((e): e is [string, string] => e[1] !== undefined).sort());
  }
  at(point: number): Map<string, string> {
    const content = this.content();
    for (const d of differences(this.device.points, point, this.replica)!) {
      assert.equal(content.get(keyOf(d)), text(d.now));
      const then = text(d.then);
      if (then === undefined) content.delete(keyOf(d));
      else content.set(keyOf(d), then);
    }
    return new Map([...content].sort());
  }
}

const text = (values: ReadonlyMap<string, Value> | undefined) =>
  values && JSON.stringify([...values].sort(([a], [b]) => (a < b ? -1 : 1)));

function change(replica: Replica, random: (below: number) => number) {
  const [collection, record, field] = [["a", "b"][random(2)]!, String(random(6)), ["x", "y"][random(2)]!];
  try {
    const what = random(4);
    if (what === 0) replica.delete(collection, record, id());
    else if (what === 1) replica.clearField(collection, record, field, id(), TIME);
    else replica.put(collection, record, new Map([[field, random(1000)]]), id(), TIME);
  } catch (error) {
    if (!(error instanceof EditError)) throw error;
  }
}

test("whatever happens in between, a point gives what was there", () => {
  const seed = (Math.random() * 2 ** 32) >>> 0;
  const random = numbers(seed);
  const kept = new Kept();
  const others = new Replica(id());
  const known = new Map<number, Map<string, string>>();
  let most = 0;
  for (let step = 0; step < 1200; step++) {
    const where = `seed ${seed}, step ${step}`;
    const jump = random(64);
    kept.nowMs += jump === 0 ? -5 * HOUR : jump === 1 ? 9 * DAY : (jump * HOUR) / 16;
    const before = kept.content();
    const what = random(18);
    if (what < 8) change(kept.replica, random);
    else if (what < 13) {
      change(others, random);
      const changes = [...kept.replica.state.outbox, ...others.state.outbox].map((p) => p.change);
      if (what === 12) {
        kept.replica.replaceConfirmed([...kept.replica.state.confirmed.changes(), ...changes], Infinity, id);
      } else {
        kept.replica.receive(changes, Infinity);
      }
    } else if (what === 13 && kept.device.points.length > 0) {
      const point = kept.device.points[random(kept.device.points.length)]!.id;
      kept.restore(point);
      assert.deepEqual(kept.content(), known.get(point), where);
    } else if (what === 14 && step % 5 === 0) {
      const place = Place.found(id(), 0, id());
      const identity = { origin: "https://example.test", app: "test", delivery: new Uint8Array(32).fill(7), chain: [] };
      kept.device.connect(identity, place, random(2) ? id() : undefined);
      kept.save();
      kept.device.disconnect();
    }
    else if (what === 15) {
      const batch = kept.replica.takeBatch(1 + random(4), 1e6);
      kept.save();
      for (const { opId } of batch) if (random(3) > 0) kept.replica.accepted(opId);
      kept.save();
      kept.replica.receive(batch.filter(() => random(2) === 0).map((p) => p.change), Infinity);
    } else if (what === 16) {
      kept.replica.absorb(others.state.outbox, id);
      kept.replica.joinDrafts();
    }
    kept.save();
    if (random(4) === 0) kept.reload();
    const { points } = kept.device;
    const newest = Math.max(0, ...known.keys());
    for (const point of points) if (point.id > newest) known.set(point.id, before);
    most = Math.max(most, points.length);
    assert.ok(points.length <= MAX_POINTS);
    for (const point of points) assert.deepEqual(kept.at(point.id), known.get(point.id), where);
  }
  assert.ok(most > 20 && known.size > 2 * MAX_POINTS, `${most} ${known.size}`);
});

test("a restore changes only what was chosen, and can be taken back", () => {
  const kept = new Kept();
  kept.put("changed", { x: 1, same: "s" });
  kept.put("deleted", { x: 1 });
  kept.put("other", { x: 1 });
  kept.nowMs += DAY;
  kept.put("changed", { x: 2, added: 2 });
  kept.put("other", { x: 2 });
  kept.put("new", { x: 2 });
  kept.replica.delete("a", "deleted", id());
  kept.save();
  const before = kept.content();
  const point = kept.device.points[kept.device.points.length - 1]!;
  assert.deepEqual([point.atMs, point.why], [START + DAY, "change"]);
  const edits = kept.replica.state.outbox.length;
  kept.restore(point.id, (record) => record !== "other");
  const values = (record: string) => {
    const state = kept.replica.get("a", record);
    return state && valuesOf(state);
  };
  assert.deepEqual(values("changed"), new Map<string, Value>([["same", "s"], ["x", 1]]));
  assert.deepEqual(values("deleted"), new Map([["x", 1]]));
  assert.equal(values("new"), undefined);
  assert.deepEqual(values("other"), new Map([["x", 2]]));
  // What is the same is not written again.
  assert.ok(kept.replica.state.outbox.slice(edits).every((p) => !p.change.state.fields?.has("same")));
  const back = kept.device.points[kept.device.points.length - 1]!;
  assert.equal(back.why, "restore");
  kept.reload();
  kept.restore(back.id);
  assert.deepEqual(kept.content(), before);
});

test("a record larger than one edit comes back", () => {
  const kept = new Kept();
  for (const name of ["one", "two", "three"]) kept.put("large", { [name]: "x".repeat(40_000) });
  const before = kept.content();
  kept.nowMs += HOUR;
  kept.replica.delete("a", "large", id());
  kept.save();
  kept.restore(kept.device.points[kept.device.points.length - 1]!.id);
  assert.deepEqual(kept.content(), before);
});

test("old points make room, and leave nothing behind", () => {
  const kept = new Kept();
  kept.room = 100_000;
  for (let day = 0; day < 40; day++) {
    kept.nowMs = START + day * DAY;
    kept.put(String(day % 3), { x: `${day}${"x".repeat(10_000)}` });
  }
  const { points } = kept.device;
  assert.ok(points.length > 5 && points.length < 12, String(points.length));
  const names = [...kept.entries.keys()].filter((name) => name[0] === "q" || name[0] === "t");
  const expected = points.flatMap((p) => [`t${p.id}`, ...[...p.past.keys()].map((key) => `q${p.id}.${key}`)]);
  assert.deepEqual(names.sort(), expected.sort());
  // More than fits is kept until the next point. Whoever replaces that much has to know.
  assert.ok(hasRoom(kept.replica, kept.room) && !hasRoom(kept.replica, 50_000));
  assert.ok(hasRoom(kept.replica, POINT_BYTES));
  // Not ours, and maybe from a later version.
  kept.entries.set("tab", new Uint8Array([0xff]));
  kept.entries.set("quota", new Uint8Array([0xff]));
  kept.reload();
  assert.equal(kept.device.points.length, points.length);
  assert.ok(kept.entries.delete("tab") && kept.entries.delete("quota"));
  kept.device.points = [];
  kept.save();
  assert.ok([...kept.entries.keys()].every((name) => name[0] !== "q" && name[0] !== "t"));
  kept.reload();
  assert.equal(kept.device.points.length, 0);
});
