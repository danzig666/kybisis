// Record states and the merge rule, spec/PROTOCOL.md section 4.

import { compareBytes, fromHex, toHex, type Bytes } from "./bytes.ts";
import { decode, encode, type Value } from "./cbor.ts";

export interface FieldWrite {
  ms: number;
  counter: number;
  replica: Bytes;
  /** Set to a value, or cleared. Null is a value. */
  op: { set: Value } | "clear";
}

export interface RecordState {
  /** Replica ID in hex to its deletion counter. No zero entries. */
  vector: Map<string, number>;
  /** Undefined for a deletion marker. */
  fields: Map<string, FieldWrite> | undefined;
}

/** The fields that have a value. Undefined for a deleted record. */
export function valuesOf(state: RecordState): Map<string, Value> | undefined {
  if (!state.fields) return undefined;
  const values = new Map<string, Value>();
  for (const [name, { op }] of state.fields) if (op !== "clear") values.set(name, op.set);
  return values;
}

/** How deep arrays and maps in one field may be nested. */
const MAX_VALUE_DEPTH = 16;

function fits(value: Value, levels: number): boolean {
  if (value === null || typeof value !== "object" || value instanceof Uint8Array) return true;
  return levels > 0 && [...value.values()].every((inner) => fits(inner, levels - 1));
}

/** The value as it travels, not connected to the one the app may still change. */
export function checkedValue(value: Value): Value {
  if (!fits(value, MAX_VALUE_DEPTH)) throw new Error("the value is nested too deep");
  return decode(encode(value));
}

const opValue = (op: FieldWrite["op"]): Value => (op === "clear" ? [0] : [1, op.set]);

export function compareWrites(a: FieldWrite, b: FieldWrite): number {
  return (
    a.ms - b.ms ||
    a.counter - b.counter ||
    compareBytes(a.replica, b.replica) ||
    compareBytes(encode(opValue(a.op)), encode(opValue(b.op)))
  );
}

export const sameVector = (a: Map<string, number>, b: Map<string, number>) =>
  a.size === b.size && [...a].every(([replica, n]) => b.get(replica) === n);

export function merge(a: RecordState, b: RecordState): RecordState {
  const vector = new Map(a.vector);
  for (const [replica, n] of b.vector) vector.set(replica, Math.max(n, vector.get(replica) ?? 0));
  let fields: RecordState["fields"];
  for (const side of [a, b]) {
    if (side.fields === undefined || !sameVector(side.vector, vector)) continue;
    fields ??= new Map();
    for (const [name, write] of side.fields) {
      const other = fields.get(name);
      if (other === undefined || compareWrites(other, write) < 0) fields.set(name, write);
    }
  }
  return { vector, fields };
}

export function toValue(state: RecordState): Value {
  const vector: Value[] = [...state.vector]
    .sort(([a], [b]) => (a < b ? -1 : 1))
    .map(([replica, n]) => [fromHex(replica), n]);
  const fields =
    state.fields === undefined ? null
    : new Map([...state.fields].map(([name, w]): [string, Value] => [
        name,
        [w.ms, w.counter, w.replica, opValue(w.op)],
      ]));
  return [vector, fields];
}

function check(condition: boolean, what: string): asserts condition {
  if (!condition) throw new Error(`invalid record state: ${what}`);
}

const isCount = (v: Value | undefined, max: number): v is number =>
  typeof v === "number" && Number.isInteger(v) && v >= 0 && v <= max;

const isId = (v: Value | undefined): v is Bytes => v instanceof Uint8Array && v.length === 16;

export function fromValue(value: Value): RecordState {
  check(Array.isArray(value) && value.length === 2, "two parts");
  const [entries, body] = value as [Value, Value];
  check(Array.isArray(entries), "deletion vector");
  const vector = new Map<string, number>();
  let previous = "";
  for (const entry of entries) {
    check(Array.isArray(entry) && entry.length === 2, "deletion entry");
    const [replica, n] = entry;
    check(isId(replica) && isCount(n, Number.MAX_SAFE_INTEGER) && n > 0, "deletion entry");
    const id = toHex(replica);
    check(id > previous, "deletion entries out of order");
    previous = id;
    vector.set(id, n);
  }
  if (body === null) return { vector, fields: undefined };
  check(body instanceof Map, "fields");
  const fields = new Map<string, FieldWrite>();
  for (const [name, write] of body) {
    check(Array.isArray(write) && write.length === 4, "field write");
    const [ms, counter, replica, op] = write;
    check(isCount(ms, Number.MAX_SAFE_INTEGER) && isCount(counter, 0xffffffff), "stamp");
    check(isId(replica) && Array.isArray(op), "field write");
    const isClear = op.length === 1 && op[0] === 0;
    check(isClear || (op.length === 2 && op[0] === 1), "field operation");
    check(isClear || fits(op[1]!, MAX_VALUE_DEPTH), "value nested too deep");
    fields.set(name, { ms, counter, replica, op: isClear ? "clear" : { set: op[1]! } });
  }
  return { vector, fields };
}
