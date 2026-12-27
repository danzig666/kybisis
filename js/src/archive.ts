// What is inside an exported file, spec/PROTOCOL.md section 16. The age format around it is left to
// a library.

import { concat, toHex, type Bytes } from "./bytes.ts";
import { decode, encode, type Value } from "./cbor.ts";
import { fromValue, merge, toValue, type RecordState } from "./record.ts";

const MAX_FRAME = 1 << 20;

export interface Header {
  app: string;
  vault: Bytes;
  generation: number;
  createdMs: number;
}

export interface Item {
  collection: string;
  id: string;
  state: RecordState;
}

function frame(value: Value): Bytes {
  const body = encode(value);
  if (body.length > MAX_FRAME) throw new Error("the page is too large");
  const length = new Uint8Array(4);
  new DataView(length.buffer).setUint32(0, body.length);
  return concat(length, body);
}

export function writeArchive(header: Header, pages: Item[][]): Bytes {
  return concat(
    frame(["kybisis-export", 1, header.app, header.vault, header.generation, header.createdMs]),
    ...pages.map((page) => frame(["page", page.map((i) => [i.collection, i.id, toValue(i.state)])])),
    frame(["end", pages.length]),
  );
}

export function readArchive(content: Bytes): { header: Header; pages: Item[][]; records: Map<string, Item> } {
  const values: Value[][] = [];
  for (let at = 0; at < content.length; ) {
    if (at + 4 > content.length) throw new Error("cut off");
    const length = new DataView(content.buffer, content.byteOffset + at).getUint32(0);
    if (length > MAX_FRAME || at + 4 + length > content.length) throw new Error("cut off");
    const value = decode(content.slice(at + 4, at + 4 + length));
    if (!Array.isArray(value)) throw new Error("not a frame");
    values.push(value);
    at += 4 + length;
  }
  const [first, ...pageValues] = values;
  const last = pageValues.pop();
  if (first === undefined || first.length !== 6 || first[0] !== "kybisis-export" || first[1] !== 1) {
    throw new Error("not an export");
  }
  if (last === undefined || last.length !== 2 || last[0] !== "end" || last[1] !== pageValues.length) {
    throw new Error("incomplete");
  }
  const [, , app, vault, generation, createdMs] = first;
  if (
    typeof app !== "string" || !(vault instanceof Uint8Array) || vault.length !== 16 ||
    typeof generation !== "number" || typeof createdMs !== "number"
  ) {
    throw new Error("not an export");
  }
  const records = new Map<string, Item>();
  const pages = pageValues.map((value) => {
    const [kind, items] = value;
    if (value.length !== 2 || kind !== "page" || !Array.isArray(items)) throw new Error("not a page");
    return items.map((item): Item => {
      if (!Array.isArray(item) || item.length !== 3) throw new Error("not a change");
      const [collection, id, state] = item;
      if (typeof collection !== "string" || typeof id !== "string") throw new Error("not a change");
      const read = { collection, id, state: fromValue(state as Value) };
      const key = toHex(encode([collection, id]));
      const known = records.get(key);
      records.set(key, known === undefined ? read : { ...read, state: merge(known.state, read.state) });
      return read;
    });
  });
  return { header: { app, vault, generation, createdMs }, pages, records };
}
