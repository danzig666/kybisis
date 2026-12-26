// Deterministic CBOR as defined in spec/PROTOCOL.md section 3. Written from the text, not from the
// Rust code, so that the shared fixtures test the specification.

import { compareBytes, concat, type Bytes } from "./bytes.ts";

export type Value = null | boolean | number | string | Bytes | Value[] | Map<string, Value>;

const MAX_DEPTH = 32;
const utf8 = new TextEncoder();
const strictUtf8 = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });

export class CborError extends Error {}

export function encode(value: Value): Bytes {
  return write(value, 0);
}

function head(major: number, n: number): Bytes {
  const m = major << 5;
  if (n < 24) return Uint8Array.of(m | n);
  if (n < 0x100) return Uint8Array.of(m | 24, n);
  if (n < 0x10000) return Uint8Array.of(m | 25, n >> 8, n & 0xff);
  const wide = n >= 0x100000000;
  const out = new Uint8Array(wide ? 9 : 5);
  const view = new DataView(out.buffer);
  out[0] = m | (wide ? 27 : 26);
  if (wide) view.setUint32(1, Math.floor(n / 0x100000000));
  view.setUint32(wide ? 5 : 1, n % 0x100000000);
  return out;
}

function write(value: Value, depth: number): Bytes {
  if (depth > MAX_DEPTH) throw new CborError("nesting is too deep");
  if (value === null) return Uint8Array.of(0xf6);
  if (typeof value === "boolean") return Uint8Array.of(value ? 0xf5 : 0xf4);
  if (typeof value === "number") return writeNumber(value);
  if (typeof value === "string") return writeText(value);
  if (value instanceof Uint8Array) return concat(head(2, value.length), value);
  if (Array.isArray(value)) {
    return concat(head(4, value.length), ...value.map((item) => write(item, depth + 1)));
  }
  const entries = [...value].map(([k, v]) => [writeText(k), write(v, depth + 1)] as const);
  entries.sort((a, b) => compareBytes(a[0], b[0]));
  return concat(head(5, entries.length), ...entries.map(([k, v]) => concat(k, v)));
}

function writeText(text: string): Bytes {
  // TextEncoder would silently replace lone surrogates.
  if (/[\ud800-\udbff](?![\udc00-\udfff])|(?:[^\ud800-\udbff]|^)[\udc00-\udfff]/.test(text)) {
    throw new CborError("text is not valid Unicode");
  }
  const bytes = utf8.encode(text);
  return concat(head(3, bytes.length), bytes);
}

function writeNumber(n: number): Bytes {
  if (Number.isInteger(n)) {
    if (!Number.isSafeInteger(n)) throw new CborError("integer is out of range");
    return n >= 0 ? head(0, n) : head(1, -1 - n);
  }
  if (!Number.isFinite(n)) throw new CborError("number is not finite");
  const half = toHalf(n);
  if (half !== undefined) return Uint8Array.of(0xf9, half >> 8, half & 0xff);
  const single = Math.fround(n) === n;
  const out = new Uint8Array(single ? 5 : 9);
  const view = new DataView(out.buffer);
  out[0] = single ? 0xfa : 0xfb;
  if (single) view.setFloat32(1, n);
  else view.setFloat64(1, n);
  return out;
}

/** The binary16 bits of `n` if it is exactly representable. */
function toHalf(n: number): number | undefined {
  const sign = n < 0 ? 0x8000 : 0;
  const a = Math.abs(n);
  if (a >= 65536) return undefined;
  let exponent = -14;
  while (a >= 2 ** (exponent + 1)) exponent++;
  // Units of the last place: 2^(exponent - 10), and 2^-24 below the normal range.
  const units = a / 2 ** (exponent - 10);
  if (!Number.isInteger(units)) return undefined;
  return a < 2 ** -14 ? sign | units : sign | ((exponent + 15) << 10) | (units - 1024);
}

function fromHalf(bits: number): number {
  const exponent = (bits >> 10) & 0x1f;
  const mantissa = bits & 0x3ff;
  const a =
    exponent === 0 ? mantissa * 2 ** -24
    : exponent === 31 ? (mantissa === 0 ? Infinity : NaN)
    : (1024 + mantissa) * 2 ** (exponent - 25);
  return bits & 0x8000 ? -a : a;
}

/** Accepts exactly the bytes `encode` produces. */
export function decode(bytes: Bytes): Value {
  const reader = new Reader(bytes);
  const value = reader.item(0);
  if (reader.at !== bytes.length) throw new CborError("bytes follow the value");
  return value;
}

class Reader {
  at = 0;
  readonly bytes: Bytes;
  readonly view: DataView;

  constructor(bytes: Bytes) {
    this.bytes = bytes;
    this.view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  }

  skip(n: number): number {
    const start = this.at;
    if (n > this.bytes.length - start) throw new CborError("input ended early");
    this.at += n;
    return start;
  }

  argument(info: number): number {
    let n: number;
    let least: number;
    if (info < 24) return info;
    if (info === 24) [n, least] = [this.view.getUint8(this.skip(1)), 24];
    else if (info === 25) [n, least] = [this.view.getUint16(this.skip(2)), 0x100];
    else if (info === 26) [n, least] = [this.view.getUint32(this.skip(4)), 0x10000];
    else if (info === 27) {
      const at = this.skip(8);
      n = this.view.getUint32(at) * 0x100000000 + this.view.getUint32(at + 4);
      least = 0x100000000;
    } else throw new CborError("unsupported length");
    if (n < least) throw new CborError("not the shortest form");
    return n;
  }

  text(info: number): string {
    const n = this.argument(info);
    const start = this.skip(n);
    try {
      return strictUtf8.decode(this.bytes.subarray(start, start + n));
    } catch {
      throw new CborError("text is not valid UTF-8");
    }
  }

  item(depth: number): Value {
    if (depth > MAX_DEPTH) throw new CborError("nesting is too deep");
    const first = this.view.getUint8(this.skip(1));
    const info = first & 0x1f;
    switch (first >> 5) {
      case 0:
      case 1: {
        const n = this.argument(info);
        const value = first >> 5 === 0 ? n : -1 - n;
        if (!Number.isSafeInteger(n) || !Number.isSafeInteger(value)) {
          throw new CborError("integer is out of range");
        }
        return value;
      }
      case 2: {
        const n = this.argument(info);
        const start = this.skip(n);
        return this.bytes.slice(start, start + n);
      }
      case 3:
        return this.text(info);
      case 4: {
        const n = this.argument(info);
        if (n > this.bytes.length - this.at) throw new CborError("input ended early");
        const out: Value[] = [];
        for (let i = 0; i < n; i++) out.push(this.item(depth + 1));
        return out;
      }
      case 5: {
        const n = this.argument(info);
        const out = new Map<string, Value>();
        let previous: Bytes | undefined;
        for (let i = 0; i < n; i++) {
          const start = this.at;
          const key = this.view.getUint8(this.skip(1));
          if (key >> 5 !== 3) throw new CborError("map keys are text");
          const name = this.text(key & 0x1f);
          const raw = this.bytes.subarray(start, this.at);
          if (previous && compareBytes(previous, raw) >= 0) {
            throw new CborError("map keys repeat or are out of order");
          }
          previous = raw;
          out.set(name, this.item(depth + 1));
        }
        return out;
      }
      case 7:
        return this.simple(first);
      default:
        throw new CborError("tags are not used");
    }
  }

  simple(first: number): Value {
    let n: number;
    if (first === 0xf4) return false;
    if (first === 0xf5) return true;
    if (first === 0xf6) return null;
    if (first === 0xf9) n = fromHalf(this.view.getUint16(this.skip(2)));
    else if (first === 0xfa) n = this.view.getFloat32(this.skip(4));
    else if (first === 0xfb) n = this.view.getFloat64(this.skip(8));
    else throw new CborError("unsupported value");
    if (!Number.isFinite(n) || Number.isInteger(n) || writeNumber(n)[0] !== first) {
      throw new CborError("number is not in its only valid form");
    }
    return n;
  }
}
