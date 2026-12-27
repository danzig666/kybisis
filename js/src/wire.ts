// What requests and answers contain, spec/PROTOCOL.md sections 5, 8 and 12. The service refuses
// unknown fields. This side ignores them.

import { sha256 } from "@noble/hashes/sha2.js";

import type { Bytes } from "./bytes.ts";
import { decode, encode, type Value } from "./cbor.ts";
import { fromValue, toValue, type Change } from "./replica.ts";

export const VERSION = 1;

/**
 * The `authorization` of a creation with the password of the service at `origin`. No other service can use it.
 * Undefined if it cannot be a password, which has 8 to 200 characters that every keyboard has.
 */
export function passwordKey(origin: string, password: string): Bytes | undefined {
  const typed = password.trim();
  if (!/^[ -~]{8,200}$/.test(typed)) return undefined;
  return sha256(new TextEncoder().encode(`kybisis/password/v1\0${origin}\0${typed}`)).subarray(0, 16);
}

/** An answer that breaks the protocol. */
const malformed = (what: string) => new Error(`the service gave a malformed answer: ${what}`);

/** Reads a map field by field. */
class Fields {
  private readonly map: Map<string, Value>;
  constructor(content: Bytes) {
    const value = decode(content);
    if (!(value instanceof Map)) throw malformed("not a map");
    this.map = value;
  }

  has(name: string): boolean {
    return this.map.has(name);
  }

  bytes(name: string, length?: number): Bytes {
    return bytes(this.map.get(name), length, name);
  }

  maybe(name: string, length: number): Bytes | undefined {
    return this.has(name) ? this.bytes(name, length) : undefined;
  }

  count(name: string): number {
    return count(this.map.get(name), name);
  }

  text(name: string): string {
    const value = this.map.get(name);
    if (typeof value !== "string") throw malformed(name);
    return value;
  }

  flag(name: string): boolean {
    const value = this.map.get(name);
    if (typeof value !== "boolean") throw malformed(name);
    return value;
  }

  /** Byte counts travel as decimal text. */
  size(name: string): number {
    const text = this.text(name);
    if (!/^[0-9]{1,20}$/.test(text)) throw malformed(name);
    return Number(text);
  }

  list(name: string): Value[] {
    const value = this.map.get(name);
    if (!Array.isArray(value)) throw malformed(name);
    return value;
  }

  /** For what is only there if it is true. */
  maybeFlag(name: string): boolean {
    return this.map.get(name) === true;
  }
}

function bytes(value: Value | undefined, length: number | undefined, what: string): Bytes {
  if (!(value instanceof Uint8Array) || (length !== undefined && value.length !== length)) throw malformed(what);
  return value;
}

function count(value: Value | undefined, what: string): number {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) throw malformed(what);
  return value;
}

/** Leaves out what is undefined. */
function message(fields: Record<string, Value | undefined>): Bytes {
  const map = new Map<string, Value>();
  for (const name of Object.keys(fields)) {
    const value = fields[name];
    if (value !== undefined) map.set(name, value);
  }
  return encode(map);
}

/** The payload of a batch and of a data page. */
export const encodeChanges = (changes: readonly Change[]): Bytes => encode(changes.map(toValue));

export function decodeChanges(payload: Bytes): Change[] {
  const value = decode(payload);
  if (!Array.isArray(value)) throw new Error("changes are a list");
  return value.map(fromValue);
}

/**
 * The payload of a snapshot's manifest. It commits to every page through the root digest, so a
 * service cannot leave one out or mix two snapshots.
 */
export interface Manifest {
  app: string;
  through: Bytes;
  dataPages: number;
  indexPages: number;
  pagesRoot: Bytes;
}

export const encodeManifest = (m: Manifest): Bytes =>
  encode([1, m.app, m.through, m.dataPages, m.indexPages, m.pagesRoot]);

export function decodeManifest(payload: Bytes): Manifest {
  const value = decode(payload);
  if (!Array.isArray(value) || value.length !== 6 || value[0] !== 1) throw new Error("unknown kind of manifest");
  const [, app, through, data, index, root] = value;
  if (typeof app !== "string") throw malformed("app");
  return {
    app,
    through: bytes(through, 16, "through"),
    dataPages: count(data, "data_pages"),
    indexPages: count(index, "index_pages"),
    pagesRoot: bytes(root, 32, "pages_root"),
  };
}

export interface Create {
  adminPub: Bytes;
  memberPub: Bytes;
  /** The first cursor. Its sequence number is zero and its tag is random. */
  cursor: Bytes;
  snapshot: Bytes;
  /** Sealed manifest of an empty snapshot. */
  manifest: Bytes;
  /** The first device list. Empty for a successor, which gets its list when it takes over. */
  roster: Bytes;
  /** From a setup link. */
  authorization?: Bytes | undefined;
}

export const encodeCreate = (c: Create): Bytes =>
  message({
    admin_pub: c.adminPub,
    member_pub: c.memberPub,
    cursor: c.cursor,
    snapshot: c.snapshot,
    manifest: c.manifest,
    roster: c.roster,
    authorization: c.authorization,
  });

/** What this side needs again from a creation it has stored. */
export function decodeCreate(content: Bytes): { cursor: Bytes; snapshot: Bytes } {
  const fields = new Fields(content);
  return { cursor: fields.bytes("cursor", 16), snapshot: fields.bytes("snapshot", 16) };
}

export const encodeAppend = (after: Bytes, opId: Bytes, batch: Bytes): Bytes =>
  message({ after, op_id: opId, batch });

/** The answer to reading and to appending. */
export interface Page {
  entries: { cursor: Bytes; opId: Bytes; batch: Bytes }[];
  through: Bytes;
  head: Bytes;
  snapshot: Bytes;
  readOnly: boolean;
  /** The reason is that the vault moves to another service. */
  moving: boolean;
  /** Tells a device to fetch the device list again. */
  rosterRev: number;
  receipt: Bytes | undefined;
  /** Size of the log since the active snapshot, for deciding when to compact. */
  tailCount: number;
  tailBytes: number;
  snapshotBytes: number;
}

export function decodePage(content: Bytes): Page {
  const fields = new Fields(content);
  return {
    entries: fields.list("entries").map((entry) => {
      if (!Array.isArray(entry) || entry.length !== 3) throw malformed("entry");
      return {
        cursor: bytes(entry[0], 16, "cursor"),
        opId: bytes(entry[1], 16, "op_id"),
        batch: bytes(entry[2], undefined, "batch"),
      };
    }),
    through: fields.bytes("through", 16),
    head: fields.bytes("head", 16),
    snapshot: fields.bytes("snapshot", 16),
    readOnly: fields.flag("read_only"),
    moving: fields.maybeFlag("moving"),
    rosterRev: fields.count("roster_rev"),
    receipt: fields.maybe("receipt", 16),
    tailCount: fields.count("tail_count"),
    tailBytes: fields.size("tail_bytes"),
    snapshotBytes: fields.size("snapshot_bytes"),
  };
}

/** The answer to pinning a snapshot. */
export function decodeSnapshot(content: Bytes): { through: Bytes; dataPages: number; manifest: Bytes } {
  const fields = new Fields(content);
  return {
    through: fields.bytes("through", 16),
    dataPages: fields.count("data_pages"),
    manifest: fields.bytes("manifest"),
  };
}

export const encodeUpload = (u: { snapshot: Bytes; previous: Bytes; through: Bytes; bytes: number }): Bytes =>
  message({ snapshot: u.snapshot, previous: u.previous, through: u.through, bytes: String(u.bytes) });

export const encodeCommit = (dataPages: number, pagesRoot: Bytes, manifest: Bytes): Bytes =>
  message({ data_pages: dataPages, index_pages: 0, pages_root: pagesRoot, manifest });

/** A sealed device list. `recovery` goes with it when it is written. */
export interface StoredRoster {
  revision: number;
  roster: Bytes;
  recovery?: { lookup: Bytes; note: Bytes } | undefined;
}

export const encodeRoster = ({ revision, roster, recovery }: StoredRoster): Bytes =>
  message({ revision, roster, recovery: recovery && [recovery.lookup, recovery.note] });

export function decodeRoster(content: Bytes): StoredRoster {
  const fields = new Fields(content);
  return { revision: fields.count("revision"), roster: fields.bytes("roster") };
}

export const encodeSuccessor = (vault: Bytes, create: Bytes, proof: Bytes): Bytes => message({ vault, create, proof });

/** A signed transition as it is stored and passed on. */
export interface Note {
  body: Bytes;
  signature: Bytes;
}

export const noteValue = (note: Note): Value => [note.body, note.signature];

export function noteOf(value: Value | undefined): Note {
  if (!Array.isArray(value) || value.length !== 2) throw malformed("note");
  return { body: bytes(value[0], undefined, "note"), signature: bytes(value[1], 64, "note") };
}

export const encodeNotes = (notes: readonly Note[]): Bytes => encode(notes.map(noteValue));

export function decodeNotes(content: Bytes): Note[] {
  const value = decode(content);
  if (!Array.isArray(value)) throw malformed("notes");
  return value.map(noteOf);
}

export interface Replace {
  /** Absent if the service has lost the vault. */
  head: Bytes | undefined;
  rosterRev: number;
  roster: StoredRoster;
  snapshot: Bytes;
  note: Note;
}

export const encodeReplace = (r: Replace): Bytes =>
  message({
    head: r.head,
    roster_rev: r.rosterRev,
    roster: r.roster.roster,
    snapshot: r.snapshot,
    note: noteValue(r.note),
    recovery: r.roster.recovery && [r.roster.recovery.lookup, r.roster.recovery.note],
  });

export interface Usage {
  limitBytes: number;
  usedBytes: number;
  remainingBytes: number;
  overQuota: boolean;
  inherited: boolean;
}

export function decodeUsage(content: Bytes): Usage {
  const fields = new Fields(content);
  return {
    limitBytes: fields.size("limit_bytes"),
    usedBytes: fields.size("used_bytes"),
    remainingBytes: fields.size("remaining_bytes"),
    overQuota: fields.flag("over_quota"),
    inherited: fields.flag("inherited"),
  };
}

export function decodeInfo(content: Bytes): { versions: Value[]; cell: number; create: string } {
  const fields = new Fields(content);
  return { versions: fields.list("versions"), cell: fields.count("cell"), create: fields.text("create") };
}

export const encodeOpen = (join: Bytes, token: Bytes, digits: boolean): Bytes => message({ join, token, digits });
export const encodeJoin = (join: Bytes | string, token: Bytes): Bytes => message({ join, token });

export function decodeExchange(content: Bytes): { session: Bytes; expiresS: number; locator: string | undefined } {
  const fields = new Fields(content);
  return {
    session: fields.bytes("session", 16),
    expiresS: fields.count("expires_s"),
    locator: fields.has("locator") ? fields.text("locator") : undefined,
  };
}

/** The body of every answer that is not a success. */
export interface Failure {
  /** One of the codes in section 11, or one this version does not know. */
  code: string;
  /** The active snapshot, with `full_required`. */
  snapshot: Bytes | undefined;
  /** With `vault_quota`. */
  neededBytes: number | undefined;
  limitBytes: number | undefined;
  /** With `closed`. */
  note: Note | undefined;
}

export function decodeFailure(content: Bytes): Failure {
  const fields = new Fields(content);
  return {
    code: fields.text("error"),
    snapshot: fields.maybe("snapshot", 16),
    neededBytes: fields.has("needed_bytes") ? fields.size("needed_bytes") : undefined,
    limitBytes: fields.has("limit_bytes") ? fields.size("limit_bytes") : undefined,
    note: fields.has("note") ? noteOf(fields.list("note")) : undefined,
  };
}
