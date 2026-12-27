// Reading requests strictly and writing answers, spec/PROTOCOL.md sections 11 and 12. An unknown field in
// a request is an error.

import { compareBytes, type Bytes } from "../../js/src/bytes.ts";
import { decode, encode, type Value } from "../../js/src/cbor.ts";
import { openTransition, verify, type Transition } from "../../js/src/control.ts";
import type { Note } from "../../js/src/wire.ts";
import { sha256 } from "@noble/hashes/sha2.js";
import { concat } from "../../js/src/bytes.ts";

export const MAX_NOTE = 128 * 1024;
export const MAX_ROSTER = 64 * 1024;
export const MAX_ESCROW = 1024;

const STATUS = {
  bad_request: 400,
  clock_skew: 401,
  bad_signature: 401,
  replayed: 401,
  not_allowed: 403,
  not_found: 404,
  unknown_vault: 404,
  snapshot_gone: 404,
  full_required: 409,
  conflict: 409,
  compaction_required: 409,
  operation_reused: 409,
  closed: 410,
  too_large: 413,
  read_only: 423,
  rate_limited: 429,
  internal: 500,
  busy: 503,
  vault_quota: 507,
  staging_capacity: 507,
  host_disk_full: 507,
} as const;
export type Code = keyof typeof STATUS;

/** Thrown for every answer that is not a success. Whatever was written before is undone. */
export class Refused extends Error {
  readonly code: Code;
  readonly extra: Record<string, Value>;
  constructor(code: Code, extra: Record<string, Value> = {}) {
    super(code);
    this.code = code;
    this.extra = extra;
  }

  get status(): number {
    return STATUS[this.code];
  }

  encode(): Bytes {
    return message({ error: this.code, ...this.extra });
  }
}

export const same = (a: Bytes | undefined, b: Bytes | undefined): boolean =>
  a !== undefined && b !== undefined && compareBytes(a, b) === 0;

/** Leaves out what is undefined. */
export function message(fields: Record<string, Value | undefined>): Bytes {
  const map = new Map<string, Value>();
  for (const [name, value] of Object.entries(fields)) if (value !== undefined) map.set(name, value);
  return encode(map);
}

const malformed = () => new Refused("bad_request");

function strictly<T>(read: () => T): T {
  try {
    return read();
  } catch {
    throw malformed();
  }
}

function fixed(value: Value | undefined, length: number): Bytes {
  if (!(value instanceof Uint8Array) || value.length !== length) throw malformed();
  return value;
}

function list(value: Value | undefined, length?: number): Value[] {
  if (!Array.isArray(value) || (length !== undefined && value.length !== length)) throw malformed();
  return value;
}

/** Takes a map apart. */
class Reader {
  private readonly map: Map<string, Value>;
  constructor(body: Bytes) {
    const value = strictly(() => decode(body));
    if (!(value instanceof Map)) throw malformed();
    this.map = value;
  }

  take(name: string): Value | undefined {
    const value = this.map.get(name);
    this.map.delete(name);
    return value;
  }

  has(name: string): boolean {
    return this.map.has(name);
  }

  fixed(name: string, length: number): Bytes {
    return fixed(this.take(name), length);
  }

  maybe(name: string, length: number): Bytes | undefined {
    return this.has(name) ? this.fixed(name, length) : undefined;
  }

  bytes(name: string): Bytes {
    const value = this.take(name);
    if (!(value instanceof Uint8Array)) throw malformed();
    return value;
  }

  uint(name: string, max = Number.MAX_SAFE_INTEGER): number {
    const value = this.take(name);
    if (typeof value !== "number" || !Number.isInteger(value) || value < 0 || value > max) throw malformed();
    return value;
  }

  flag(name: string): boolean {
    const value = this.take(name);
    if (typeof value !== "boolean") throw malformed();
    return value;
  }

  /** Byte counts travel as decimal text. */
  size(name: string): number {
    const value = this.take(name);
    if (typeof value !== "string" || !/^[0-9]{1,20}$/.test(value)) throw malformed();
    return Number(value);
  }

  /** Fails if a field is left over. */
  end<T>(content: T): T {
    if (this.map.size > 0) throw malformed();
    return content;
  }
}

export interface Create {
  adminPub: Bytes;
  memberPub: Bytes;
  cursor: Bytes;
  snapshot: Bytes;
  manifest: Bytes;
  roster: Bytes;
  authorization: Bytes | undefined;
}

export function readCreate(body: Bytes): Create {
  const r = new Reader(body);
  return r.end({
    adminPub: r.fixed("admin_pub", 32),
    memberPub: r.fixed("member_pub", 32),
    cursor: r.fixed("cursor", 16),
    snapshot: r.fixed("snapshot", 16),
    manifest: r.bytes("manifest"),
    roster: r.bytes("roster"),
    authorization: r.maybe("authorization", 16),
  });
}

export interface Append {
  after: Bytes;
  opId: Bytes;
  batch: Bytes;
}

export function readAppend(body: Bytes): Append {
  const r = new Reader(body);
  return r.end({ after: r.fixed("after", 16), opId: r.fixed("op_id", 16), batch: r.bytes("batch") });
}

export interface Upload {
  snapshot: Bytes;
  previous: Bytes;
  through: Bytes;
  bytes: number;
}

export function readUpload(body: Bytes): Upload {
  const r = new Reader(body);
  return r.end({
    snapshot: r.fixed("snapshot", 16),
    previous: r.fixed("previous", 16),
    through: r.fixed("through", 16),
    bytes: r.size("bytes"),
  });
}

export interface Commit {
  dataPages: number;
  indexPages: number;
  pagesRoot: Bytes;
  manifest: Bytes;
}

export function readCommit(body: Bytes): Commit {
  const r = new Reader(body);
  return r.end({
    dataPages: r.uint("data_pages", 0xffffffff),
    indexPages: r.uint("index_pages", 0xffffffff),
    pagesRoot: r.fixed("pages_root", 32),
    manifest: r.bytes("manifest"),
  });
}

/** Access that only the user's recovery sheet opens. */
export interface Escrow {
  lookup: Bytes;
  note: Bytes;
}

function escrow(r: Reader): Escrow | undefined {
  if (!r.has("recovery")) return undefined;
  const [lookup, note] = list(r.take("recovery"), 2);
  if (!(note instanceof Uint8Array)) throw malformed();
  return { lookup: fixed(lookup, 16), note };
}

export interface NewRoster {
  revision: number;
  roster: Bytes;
  recovery: Escrow | undefined;
}

export function readRoster(body: Bytes): NewRoster {
  const r = new Reader(body);
  return r.end({ revision: r.uint("revision"), roster: r.bytes("roster"), recovery: escrow(r) });
}

export interface Successor {
  vault: Bytes;
  create: Create;
  /** The create message as it was signed. There is only one way to write it. */
  statement: Bytes;
  proof: Bytes;
}

export function readSuccessor(body: Bytes): Successor {
  const r = new Reader(body);
  const statement = r.bytes("create");
  const create = readCreate(statement);
  return r.end({ vault: r.fixed("vault", 16), create, statement, proof: r.fixed("proof", 64) });
}

/** Whether whoever prepares a successor has its administrator key. */
export const isProven = (s: Successor, source: Bytes): boolean =>
  verify(s.create.adminPub, "successor", concat(source, s.vault, sha256(s.statement)), s.proof);

function note(value: Value | undefined): Note {
  const [body, signature] = list(value, 2);
  if (!(body instanceof Uint8Array)) throw malformed();
  if (body.length > MAX_NOTE) throw new Refused("too_large");
  return { body, signature: fixed(signature, 64) };
}

export const readNotes = (body: Bytes): Note[] => list(strictly(() => decode(body))).map(note);

export interface Replacement {
  head: Bytes | undefined;
  rosterRev: number;
  roster: Bytes;
  snapshot: Bytes;
  note: Note;
  recovery: Escrow | undefined;
}

export function readReplace(body: Bytes): Replacement {
  const r = new Reader(body);
  return r.end({
    head: r.maybe("head", 16),
    rosterRev: r.uint("roster_rev"),
    roster: r.bytes("roster"),
    snapshot: r.fixed("snapshot", 16),
    note: note(r.take("note")),
    recovery: escrow(r),
  });
}

export interface Departure {
  position: { head: Bytes; rosterRev: number } | undefined;
  note: Note;
  roster: Bytes;
}

export function readDeparture(body: Bytes): Departure {
  const r = new Reader(body);
  const head = r.maybe("head", 16);
  return r.end({
    position: head && { head, rosterRev: r.uint("roster_rev") },
    note: note(r.take("note")),
    roster: r.bytes("roster"),
  });
}

export function readActivate(body: Bytes): { snapshot: Bytes; roster: Bytes } {
  const r = new Reader(body);
  return r.end({ snapshot: r.fixed("snapshot", 16), roster: r.bytes("roster") });
}

export function readOpen(body: Bytes): { join: Bytes; token: Bytes; digits: boolean } {
  const r = new Reader(body);
  return r.end({ join: r.fixed("join", 16), token: r.fixed("token", 16), digits: r.flag("digits") });
}

/** `join` is what the code says, or the locator as text. */
export function readJoin(body: Bytes): { join: Bytes | string; token: Bytes } {
  const r = new Reader(body);
  const join = r.take("join");
  return r.end({ join: typeof join === "string" ? join : fixed(join, 16), token: r.fixed("token", 16) });
}

/** The content of a note, if this administrator signed it. */
export function verified(note: Note, adminPub: Bytes): Transition | undefined {
  try {
    return openTransition(adminPub, note.body, note.signature);
  } catch {
    return undefined;
  }
}

/** What a note says, without trusting it: to find the key to check it with, and to sort. */
export function claims(note: Note): { source: Bytes; opId: Bytes; generation: number; isMove: boolean } {
  const parts = list(strictly(() => decode(note.body)));
  const generation = parts[4];
  if (typeof generation !== "number") throw malformed();
  return { source: fixed(parts[2], 16), opId: fixed(parts[5], 16), generation, isMove: parts[1] === "move" };
}
