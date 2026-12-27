// The vaults, in the SQLite database of the Durable Object. The tables and rules are those of
// crates/server/src/store.rs, so that a copy of one database works in the other service.
//
// Everything here is synchronous. The caller provides time and randomness, and wraps what writes into
// one transaction, which a refusal undoes.

import { sha256 } from "@noble/hashes/sha2.js";

import audit from "../../crates/server/src/audit.sql";
import moves from "../../crates/server/src/moves.sql";
import schema from "../../crates/server/src/schema.sql";
import { toText } from "../../js/src/http.ts";
import { concat, type Bytes } from "../../js/src/bytes.ts";
import type { Transition } from "../../js/src/control.ts";
import { follows } from "../../js/src/control.ts";
import { pagesRoot } from "../../js/src/envelope.ts";
import type { Note } from "../../js/src/wire.ts";
import { admitCompaction, admitGrowth, allowance } from "./quota.ts";
import {
  claims, isProven, MAX_ESCROW, MAX_ROSTER, Refused, same, verified,
  type Append, type Commit, type Create, type Departure, type Escrow, type NewRoster, type Replacement,
  type Successor, type Upload,
} from "./requests.ts";

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;
const PIN = 10 * MINUTE;
const UPLOAD = HOUR;
export const RECEIPT = 30 * DAY;
const PENDING = DAY;
const MAX_RETAINED = 4;
const MAX_UPLOADS = 4;
const MAX_PENDING = 4;
const DELETE_AT_ONCE = 32;

/** Bounds of single requests and of what all vaults share. */
export const LIMITS = {
  /** Largest sealed batch or manifest. */
  fragment: 256 * 1024,
  snapshotPage: 256 * 1024,
  /** Entries and bytes in one answer. There is always room for one entry. */
  readEntries: 1024,
  readBytes: 1024 * 1024,
  tailEntries: 1024,
  /** Reserved by all unfinished uploads together. */
  stagingPool: 256 * 1024 * 1024,
};

/** Tables that only this service has. They are not part of a copy. */
const OWN = `
CREATE TABLE own (key TEXT PRIMARY KEY, value ANY NOT NULL) STRICT, WITHOUT ROWID;
CREATE TABLE exchanges (
    id BLOB PRIMARY KEY,
    join_id BLOB NOT NULL UNIQUE,
    locator INTEGER UNIQUE,
    display BLOB NOT NULL,
    reader BLOB,
    expires_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE TABLE messages (
    exchange BLOB NOT NULL REFERENCES exchanges(id) ON DELETE CASCADE,
    side INTEGER NOT NULL,
    n INTEGER NOT NULL,
    body BLOB NOT NULL,
    PRIMARY KEY (exchange, side, n)
) STRICT, WITHOUT ROWID;
CREATE TABLE budgets (
    kind TEXT NOT NULL,
    address TEXT NOT NULL,
    full_at INTEGER NOT NULL,
    PRIMARY KEY (kind, address)
) STRICT, WITHOUT ROWID;`;

/** What a copy consists of, in an order in which it can be written back. */
export const TABLES = [
  "meta", "vaults", "transitions", "recovery", "images", "pages", "log", "receipts", "authorizations",
  "moves", "arrivals",
] as const;

type Row = Record<string, SqlStorageValue>;
type Param = SqlStorageValue | Bytes | undefined;

export class Database {
  private readonly sql: SqlStorage;
  constructor(sql: SqlStorage) {
    this.sql = sql;
  }

  run(query: string, ...params: Param[]): SqlStorageCursor<Row> {
    return this.sql.exec<Row>(query, ...params.map((p) => (p ?? null) as SqlStorageValue));
  }

  all(query: string, ...params: Param[]): Row[] {
    return this.run(query, ...params).toArray();
  }

  one(query: string, ...params: Param[]): Row | undefined {
    return this.all(query, ...params)[0];
  }

  get size(): number {
    return this.sql.databaseSize;
  }
}

export const blob = (value: SqlStorageValue | undefined): Bytes => new Uint8Array(value as ArrayBuffer);
const maybeBlob = (value: SqlStorageValue | undefined) => (value == null ? undefined : blob(value));
const int = (value: SqlStorageValue | undefined): number => value as number;

export function cursor(seq: number, tag: Bytes): Bytes {
  const out = new Uint8Array(16);
  const view = new DataView(out.buffer);
  view.setUint32(0, Math.floor(seq / 0x100000000));
  view.setUint32(4, seq % 0x100000000);
  out.set(tag, 8);
  return out;
}

/** Positions that no number here can express were never given out, and compare like any other. */
function parts(at: Bytes): { seq: number; tag: Bytes } {
  const view = new DataView(at.buffer, at.byteOffset, 16);
  return { seq: view.getUint32(0) * 0x100000000 + view.getUint32(4), tag: at.subarray(8) };
}

export const cellOf = (vault: Bytes): number => new DataView(vault.buffer, vault.byteOffset, 16).getUint32(0);

export interface Settings {
  defaultMib: number;
  /** Nobody needs a link to create a vault while there are fewer than this. */
  openVaults: number;
}

interface Vault {
  vid: number;
  pending: boolean;
  source: Bytes | undefined;
  generation: number;
  rosterRev: number;
  held: boolean;
  /** It is on its way to another service. */
  frozen: boolean;
  head: Bytes;
  quota: number | undefined;
  policyRev: number;
  snapshotBytes: number;
  tailBytes: number;
  tailCount: number;
}

interface Image {
  iid: number;
  id: Bytes;
  through: Bytes;
}

export interface Page {
  entries: [Bytes, Bytes, Bytes][];
  through: Bytes;
  head: Bytes;
  snapshot: Bytes;
  readOnly: boolean;
  moving: boolean;
  rosterRev: number;
  receipt: Bytes | undefined;
  tailCount: number;
  tailBytes: number;
  snapshotBytes: number;
}

export interface Snapshot {
  through: Bytes;
  dataPages: number;
  indexPages: number;
  bytes: number;
  manifest: Bytes;
  pinnedUntil: number | undefined;
}

export interface Usage {
  limit: number;
  used: number;
  inherited: boolean;
  revision: string;
}

type Arrival = { state: "waiting" | "active"; snapshot: Bytes } | { state: "withdrawn" };

const used = (v: Vault) => v.snapshotBytes + v.tailBytes;

function checkSize(bytes: Bytes, max: number): void {
  if (bytes.length === 0) throw new Refused("bad_request");
  if (bytes.length > max) throw new Refused("too_large");
}

function checkWritable(v: Vault): void {
  if (v.held || v.frozen) throw new Refused("read_only");
}

const closed = (note: Note) => new Refused("closed", { note: [note.body, note.signature] });

/** Another vault, snapshot or sheet has this ID already. */
function unique<T>(insert: () => T): T {
  try {
    return insert();
  } catch (error) {
    if (/constraint/i.test(String((error as Error).message))) throw new Refused("conflict");
    throw error;
  }
}

function createDigest(c: Create): Bytes {
  return sha256(concat(c.adminPub, c.memberPub, c.cursor, c.snapshot, sha256(c.manifest), c.roster));
}

const READABLE = "phase IN ('active','retained')";

export class Store {
  readonly db: Database;
  private readonly settings: Settings;

  constructor(db: Database, settings: Settings, random: (length: number) => Bytes) {
    this.db = db;
    this.settings = settings;
    if (db.one("SELECT 1 FROM sqlite_master WHERE name = 'meta'") === undefined) {
      db.run(schema);
      db.run(moves);
      db.run(OWN);
      const set = (key: string, value: Param) => db.run("INSERT INTO meta VALUES (?, ?)", key, value);
      set("service", random(16));
      set("restore_id", random(8));
      this.setNumber("cell", 0);
      this.setNumber("default_bytes", allowance(settings.defaultMib));
      this.setNumber("policy_rev", 0);
    }
    this.applyDefault();
  }

  /** As an integer, also where the column takes anything. */
  private setNumber(key: string, value: number) {
    this.db.run("INSERT OR REPLACE INTO meta VALUES (?, CAST(? AS INTEGER))", key, value);
  }

  private meta(key: string): SqlStorageValue | undefined {
    return this.db.one("SELECT value FROM meta WHERE key = ?", key)?.value;
  }

  private applyDefault() {
    const bytes = allowance(this.settings.defaultMib);
    if (int(this.meta("default_bytes")) === bytes) return;
    this.setNumber("default_bytes", bytes);
    this.setNumber("policy_rev", int(this.meta("policy_rev")) + 1);
  }

  get service(): Bytes {
    return blob(this.meta("service"));
  }

  get restoreId(): Bytes {
    return blob(this.meta("restore_id"));
  }

  get defaultBytes(): number {
    return int(this.meta("default_bytes"));
  }

  /** What only this service remembers. */
  own(key: string): number | undefined {
    return this.db.one("SELECT value FROM own WHERE key = ?", key)?.value as number | undefined;
  }

  setOwn(key: string, value: number) {
    this.db.run("INSERT OR REPLACE INTO own VALUES (?, ?)", key, value);
  }

  // Vaults -----------------------------------------------------------------------------------

  /** The keys of a vault that is here, or that a transition names. */
  keys(id: Bytes): { member: Bytes; admin: Bytes } {
    const row = this.db.one(
      `SELECT member_pub, admin_pub FROM vaults WHERE id = ?1
       UNION ALL SELECT member_pub, admin_pub FROM transitions WHERE successor_id = ?1
       UNION ALL SELECT member_pub, admin_pub FROM arrivals WHERE id = ?1 LIMIT 1`,
      id,
    );
    if (!row) throw new Refused("unknown_vault");
    return { member: blob(row.member_pub), admin: blob(row.admin_pub) };
  }

  /** A vault that is open or being prepared. The refusal for a replaced one has the transition. */
  private vault(id: Bytes): Vault {
    const vault = this.openVault(id);
    if (vault) return vault;
    const note = this.transition(id);
    throw note ? closed(note) : new Refused("unknown_vault");
  }

  private openVault(id: Bytes): Vault | undefined {
    const row = this.db.one(
      `SELECT vid, held, seq, tag, quota_bytes, policy_rev, snapshot_bytes, tail_bytes, tail_count,
              state = 'pending' AS pending, source_id, generation, roster_rev,
              EXISTS (SELECT 1 FROM moves WHERE source_id = vaults.id AND NOT finished) AS frozen
       FROM vaults WHERE id = ? AND state IN ('active','pending')`,
      id,
    );
    return row && {
      vid: int(row.vid),
      pending: row.pending === 1,
      source: maybeBlob(row.source_id),
      generation: int(row.generation),
      rosterRev: int(row.roster_rev),
      held: row.held === 1,
      frozen: row.frozen === 1,
      head: cursor(int(row.seq), blob(row.tag)),
      quota: (row.quota_bytes as number | null) ?? undefined,
      policyRev: int(row.policy_rev),
      snapshotBytes: int(row.snapshot_bytes),
      tailBytes: int(row.tail_bytes),
      tailCount: int(row.tail_count),
    };
  }

  /** A successor takes over what its source holds, also if that is over the allowance. */
  private limit(v: Vault): number {
    const limit = v.quota ?? this.defaultBytes;
    if (!v.pending || !v.source) return limit;
    const row = this.db.one("SELECT snapshot_bytes + tail_bytes AS used FROM vaults WHERE id = ?", v.source);
    return Math.max(limit, row ? int(row.used) : 0);
  }

  private active(vid: number): Image {
    const row = this.db.one(
      "SELECT iid, image_id, through_seq, through_tag FROM images WHERE vid = ? AND phase = 'active'",
      vid,
    )!;
    const through = cursor(int(row.through_seq), blob(row.through_tag));
    return { iid: int(row.iid), id: blob(row.image_id), through };
  }

  /** Whether the position is one this vault's current history went through and still has. */
  private recognizes(vid: number, at: Bytes): boolean {
    const { seq, tag } = parts(at);
    if (!Number.isSafeInteger(seq)) return false;
    // The entries after a retained snapshot are kept, so its position stays valid.
    const row = this.db.one(
      `SELECT EXISTS (SELECT 1 FROM log WHERE vid = ?1 AND seq = ?2 AND tag = ?3)
           OR EXISTS (SELECT 1 FROM images WHERE vid = ?1 AND through_seq = ?2 AND through_tag = ?3
                      AND ${READABLE}) AS known`,
      vid, seq, tag,
    );
    return row!.known === 1;
  }

  // Creating ---------------------------------------------------------------------------------

  /** Allows one vault to be created with this secret until `expires`. */
  authorize(token: Bytes, expires: number) {
    this.db.run("INSERT INTO authorizations VALUES (?, ?)", sha256(token), expires);
  }

  /** Repeating the same creation succeeds without another permission, so a lost answer is harmless. */
  create(id: Bytes, request: Create, now: number, password?: Bytes) {
    // Also one that was withdrawn. Its ID is used up.
    if (this.db.one("SELECT 1 FROM arrivals WHERE id = ?", id)) throw new Refused("conflict");
    const existing = this.db.one("SELECT create_digest FROM vaults WHERE id = ?", id);
    if (existing) {
      if (same(blob(existing.create_digest), createDigest(request))) return;
      throw new Refused("conflict");
    }
    checkSize(request.roster, MAX_ROSTER);
    this.checkNew(id, request);
    this.permit(request, now, password);
    this.insert(id, request, { generation: 0 });
  }

  /** Uses up the permission in the request, if a permission is needed. `password` can be used again. */
  private permit({ authorization }: Create, now: number, password: Bytes | undefined) {
    const allowed =
      // Comparing digests takes a time that tells nothing about the password.
      authorization && password && same(sha256(authorization), sha256(password)) ? true
      : authorization ?
        this.db.one(
          "DELETE FROM authorizations WHERE token_digest = ? AND expires_at > ? RETURNING 1",
          sha256(authorization), now,
        ) !== undefined
      : this.hasRoom();
    if (!allowed) throw new Refused("not_allowed");
  }

  /** Whether the request has an unused setup link. Anything else can be a guess. */
  hasLink({ authorization }: Create, now: number): boolean {
    const sql = "SELECT 1 FROM authorizations WHERE token_digest = ? AND expires_at > ?";
    return authorization !== undefined && this.db.one(sql, sha256(authorization), now) !== undefined;
  }

  /** Whether a vault can be created without a link or a password. */
  hasRoom(): boolean {
    const most = this.settings.openVaults;
    if (most === 0) return false;
    const row = this.db.one(
      `SELECT count(*) AS n FROM (SELECT 1 FROM vaults
         WHERE state = 'active' OR (state = 'pending' AND source_id IS NULL) LIMIT ?)`,
      most,
    );
    return int(row!.n) < most;
  }

  exists(id: Bytes): boolean {
    return this.db.one("SELECT 1 FROM vaults WHERE id = ?", id) !== undefined;
  }

  private checkNew(id: Bytes, request: Create) {
    checkSize(request.manifest, LIMITS.fragment);
    if (parts(request.cursor).seq !== 0 || cellOf(id) !== 0) throw new Refused("bad_request");
  }

  private insert(
    id: Bytes,
    request: Create,
    origin: { generation: number; source?: Bytes; quota?: number | undefined; expires?: number },
  ) {
    this.checkNew(id, request);
    const { tag } = parts(request.cursor);
    const bytes = request.manifest.length;
    admitGrowth(0, bytes, origin.quota ?? this.defaultBytes);
    const row = this.db.one(
      `INSERT INTO vaults (id, state, member_pub, admin_pub, create_digest, seq, tag, snapshot_bytes,
           source_id, generation, expires_at, roster_rev, roster, quota_bytes, policy_rev)
       VALUES (?, ?, ?, ?, ?, 0, ?, ?, ?, ?, ?, ?, ?, ?, 0) RETURNING vid`,
      id, origin.expires === undefined ? "active" : "pending", request.memberPub, request.adminPub,
      createDigest(request), tag, bytes, origin.source, origin.generation, origin.expires,
      request.roster.length > 0 ? 1 : 0, request.roster, origin.quota,
    );
    unique(() =>
      this.db.run(
        `INSERT INTO images (vid, image_id, phase, through_seq, through_tag, manifest, stored_bytes)
         VALUES (?, ?, 'active', 0, ?, ?, ?)`,
        row!.vid, request.snapshot, tag, request.manifest, bytes,
      ),
    );
  }

  // Replacing --------------------------------------------------------------------------------

  /** What took the place of `source`. */
  private transition(source: Bytes): Note | undefined {
    const row = this.db.one(
      `SELECT note, signature FROM transitions WHERE source_id = ?1 UNION ALL
       SELECT note, signature FROM moves WHERE source_id = ?1 AND finished`,
      source,
    );
    return row && { body: blob(row.note), signature: blob(row.signature) };
  }

  /** The transition `back` steps before the vault, 0 being the one that led to it. */
  history(id: Bytes, back: number): Note | undefined {
    if (!this.openVault(id)) throw new Refused("unknown_vault");
    let vault = id;
    for (let n = 0; ; n++) {
      const row = this.db.one("SELECT source_id FROM transitions WHERE successor_id = ?", vault);
      if (!row) return undefined;
      vault = blob(row.source_id);
      if (n === back) return this.transition(vault);
    }
  }

  private transitions(): Note[] {
    const rows = this.db.all(
      "SELECT note, signature FROM transitions UNION ALL SELECT note, signature FROM moves WHERE finished",
    );
    return rows.map((row) => ({ body: blob(row.note), signature: blob(row.signature) }));
  }

  /** The generation of a vault whose content is gone and that only a transition names. */
  private lostGeneration(id: Bytes): number {
    const row = this.db.one("SELECT generation FROM transitions WHERE successor_id = ?", id);
    if (!row) throw new Refused("unknown_vault");
    return int(row.generation);
  }

  /**
   * Prepares the vault that may replace `source`. It needs no permission from the operator: it adds nothing
   * that lasts beyond what `source` may use anyway. Repeating the request extends its time.
   *
   * The caller has checked that the administrator of `source` sent this.
   */
  prepareSuccessor(source: Bytes, request: Successor, now: number) {
    const note = this.transition(source);
    if (note) throw closed(note);
    const { create } = request;
    if (create.roster.length > 0 || create.authorization || !isProven(request, source)) throw new Refused("bad_request");
    const present = this.openVault(source);
    if (present?.pending) throw new Refused("conflict");
    if (present?.frozen) throw new Refused("read_only");
    const generation = (present ? present.generation : this.lostGeneration(source)) + 1;
    const expires = now + PENDING;
    const existing = this.db.one("SELECT create_digest, state, source_id FROM vaults WHERE id = ?", request.vault);
    if (existing) {
      // Its remains are being deleted. Then there is room for a new one.
      if (existing.state === "dropped") throw new Refused("busy");
      const isSame =
        existing.state === "pending" &&
        same(blob(existing.create_digest), createDigest(create)) &&
        same(maybeBlob(existing.source_id), source);
      if (!isSame) throw new Refused("conflict");
      this.db.run("UPDATE vaults SET expires_at = ? WHERE id = ?", expires, request.vault);
      return;
    }
    const others = this.db.one(
      "SELECT count(*) AS n FROM vaults WHERE state <> 'active' AND state = 'pending' AND source_id = ?",
      source,
    );
    if (int(others!.n) >= MAX_PENDING) throw new Refused("staging_capacity");
    this.insert(request.vault, create, { source, generation, quota: present?.quota, expires });
  }

  /**
   * Closes `source` and opens the successor its administrator prepared, in one step. Repeating the same
   * replacement succeeds, whatever happened to the successor since.
   */
  replace(source: Bytes, request: Replacement) {
    const note = verified(request.note, this.keys(source).admin);
    if (!note || !same(note.source, source) || note.origin !== undefined) throw new Refused("bad_request");
    const done = this.transition(source);
    if (done) {
      if (sameNote(done, request.note)) return;
      throw closed(done);
    }
    checkSize(request.roster, MAX_ROSTER);
    const present = this.openVault(source);
    let generation: number;
    if (present) {
      // Without a head, somebody believes the vault is lost, and it is here.
      if (!request.head) throw new Refused("conflict");
      checkWritable(present);
      if (present.pending || !same(present.head, request.head) || present.rosterRev !== request.rosterRev) {
        throw new Refused("conflict");
      }
      generation = present.generation;
    } else {
      if (request.head) throw new Refused("unknown_vault");
      generation = this.lostGeneration(source);
    }
    if (note.generation !== generation + 1) throw new Refused("bad_request");
    const next = this.openVault(note.successor);
    if (!next?.pending || !same(next.source, source)) throw new Refused("conflict");
    const keys = this.keys(note.successor);
    if (!same(keys.member, note.memberPub) || !same(keys.admin, note.adminPub)) throw new Refused("conflict");
    if (!same(this.active(next.vid).id, request.snapshot)) throw new Refused("conflict");
    this.record(note, request.note);
    this.db.run(
      "UPDATE vaults SET state = 'active', expires_at = NULL, roster_rev = ?, roster = ? WHERE vid = ?",
      request.rosterRev + 1, request.roster, next.vid,
    );
    this.setRecovery(next.vid, request.recovery);
  }

  /** Stores a transition and closes its source, whose content is deleted in small steps later. */
  private record(t: Transition, note: Note) {
    unique(() =>
      this.db.run(
        "INSERT INTO transitions VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        t.source, t.successor, t.opId, t.generation, t.adminPub, t.memberPub, note.body, note.signature,
      ),
    );
    this.close(t.source, t.successor);
  }

  /** Closes a vault that something else took the place of, and gives up other plans for it. */
  private close(source: Bytes, successor?: Bytes) {
    const row = this.db.one("SELECT vid FROM vaults WHERE id = ?", source);
    if (row) this.retire(int(row.vid), "closed");
    const others = this.db.all(
      `SELECT vid FROM vaults WHERE state <> 'active' AND state = 'pending' AND source_id = ? AND id IS NOT ?`,
      source, successor,
    );
    for (const other of others) this.retire(int(other.vid), "dropped");
  }

  /** Takes a vault out of use. `sweep` deletes its content. */
  private retire(vid: number, state: "closed" | "dropped") {
    this.db.run(
      `UPDATE arrivals SET state = 'withdrawn'
       WHERE state = 'waiting' AND id = (SELECT id FROM vaults WHERE vid = ?)`,
      vid,
    );
    this.db.run(
      `UPDATE vaults SET state = ?, expires_at = NULL, held = 0, snapshot_bytes = 0, tail_bytes = 0,
              tail_count = 0 WHERE vid = ?`,
      state, vid,
    );
    this.db.run("UPDATE images SET phase = 'dropped', reserved_bytes = 0 WHERE vid = ?", vid);
    this.setRecovery(vid, undefined);
  }

  /**
   * Learns after a restore which vaults were replaced since the copy. Each note has to be signed by the
   * administrator of its source, whose key is here already or comes from the note before.
   *
   * Returns how many were new. Vaults that take writes are left alone: they are either newer than the
   * notes, or an administrator has confirmed them.
   */
  handOver(notes: readonly Note[]): number {
    let added = 0;
    for (const note of notes) {
      const { source } = claims(note);
      const content = verified(note, this.keys(source).admin);
      if (!content) throw new Refused("bad_request");
      const stored = this.transition(source);
      if (stored) {
        if (sameNote(stored, note)) continue;
        throw new Refused("conflict");
      }
      const present = this.openVault(source);
      if (present && (present.pending || !present.held)) throw new Refused("conflict");
      if (!follows(content, source, present ? present.generation : this.lostGeneration(source))) {
        throw new Refused("bad_request");
      }
      if (content.origin !== undefined) {
        this.finished(source, content.opId, note);
      } else if (cellOf(content.successor) === 0) {
        this.record(content, note);
      } else {
        throw new Refused("bad_request");
      }
      added++;
    }
    return added;
  }

  // Leaving for another service --------------------------------------------------------------

  private departure(source: Bytes): { attempt: Bytes; note: Note; roster: Bytes } | undefined {
    const row = this.db.one(
      "SELECT attempt, note, signature, roster FROM moves WHERE source_id = ? AND NOT finished",
      source,
    );
    return row && {
      attempt: blob(row.attempt),
      note: { body: blob(row.note), signature: blob(row.signature) },
      roster: blob(row.roster),
    };
  }

  /** What an administrator needs to go on with a move. */
  departing(source: Bytes): { note: Note; roster: Bytes } {
    this.vault(source);
    const departure = this.departure(source);
    if (!departure) throw new Refused("not_found");
    return departure;
  }

  /** Freezes a vault whose content is complete at another service. Repeating the request succeeds. */
  depart(source: Bytes, request: Departure) {
    const vault = this.vault(source);
    const note = verified(request.note, this.keys(source).admin);
    if (note?.origin === undefined || !follows(note, source, vault.generation)) throw new Refused("bad_request");
    checkSize(request.roster, MAX_ROSTER);
    if (!request.position) throw new Refused("bad_request");
    const { head, rosterRev } = request.position;
    const present = this.departure(source);
    if (present) {
      if (sameNote(present.note, request.note)) return;
      throw new Refused("conflict");
    }
    checkWritable(vault);
    if (vault.pending || !same(vault.head, head) || vault.rosterRev !== rosterRev) throw new Refused("conflict");
    this.db.run(
      "INSERT INTO moves VALUES (?, ?, 0, ?, ?, ?)",
      source, note.opId, request.note.body, request.note.signature, request.roster,
    );
  }

  /** Lets a vault take writes again, because the new one at the other service was withdrawn. */
  stay(source: Bytes, attempt: Bytes) {
    this.vault(source);
    const present = this.departure(source);
    // The answer to an earlier request was lost.
    if (!present) return;
    if (!same(present.attempt, attempt)) throw new Refused("conflict");
    this.db.run("DELETE FROM moves WHERE source_id = ?", source);
  }

  /**
   * Closes a vault that takes writes at the other service now. If a copy from before the vault was frozen was
   * restored, only the administrator has the note, and gives it.
   */
  finish(source: Bytes, attempt: Bytes, given: Note | undefined) {
    const done = this.transition(source);
    if (done) {
      const { isMove, opId } = claims(done);
      if (isMove && same(opId, attempt)) return;
      throw closed(done);
    }
    const vault = this.vault(source);
    const present = this.departure(source);
    if (present) {
      if (!same(present.attempt, attempt)) throw new Refused("conflict");
      return this.finished(source, attempt, present.note);
    }
    if (!given || vault.pending) throw new Refused("conflict");
    const note = verified(given, this.keys(source).admin);
    const fits = note?.origin !== undefined && follows(note, source, vault.generation) && same(note.opId, attempt);
    if (!fits) throw new Refused("bad_request");
    this.finished(source, attempt, given);
  }

  private finished(source: Bytes, attempt: Bytes, note: Note) {
    this.db.run(
      "INSERT OR REPLACE INTO moves VALUES (?, ?, 1, ?, ?, x'')",
      source, attempt, note.body, note.signature,
    );
    this.close(source);
  }

  // Coming from another service --------------------------------------------------------------

  /**
   * Announces a vault from another service. It can be filled, and takes writes once it is activated. Repeating
   * the request gives it more time.
   */
  announce(id: Bytes, request: Create, now: number, password?: Bytes) {
    if (request.roster.length > 0) throw new Refused("bad_request");
    const expires = now + PENDING;
    if (this.db.one("SELECT 1 FROM arrivals WHERE id = ?", id)) {
      const isSame =
        this.arrival(id).state === "waiting" &&
        this.db.one(
          "UPDATE vaults SET expires_at = ? WHERE id = ? AND create_digest = ? RETURNING 1",
          expires, id, createDigest(request),
        );
      if (!isSame) throw new Refused("conflict");
      return;
    }
    if (this.exists(id)) throw new Refused("conflict");
    this.checkNew(id, request);
    this.permit(request, now, password);
    this.insert(id, request, { generation: 0, expires });
    this.db.run("INSERT INTO arrivals VALUES (?, ?, ?, 'waiting', NULL)", id, request.memberPub, request.adminPub);
  }

  /** How far a vault from another service is. */
  arrival(id: Bytes): Arrival {
    const row = this.db.one("SELECT state, snapshot_id FROM arrivals WHERE id = ?", id);
    if (!row) throw new Refused("unknown_vault");
    if (row.snapshot_id !== null) return { state: "active", snapshot: blob(row.snapshot_id) };
    if (row.state !== "waiting") return { state: "withdrawn" };
    return { state: "waiting", snapshot: this.active(this.vault(id).vid).id };
  }

  /** Lets it take writes, if its content is the snapshot that the administrator means. */
  activate(id: Bytes, snapshot: Bytes, roster: Bytes) {
    checkSize(roster, MAX_ROSTER);
    const arrival = this.arrival(id);
    if (arrival.state === "withdrawn" || !same(arrival.snapshot, snapshot)) throw new Refused("conflict");
    if (arrival.state === "active") return;
    const { vid } = this.vault(id);
    this.db.run(
      "UPDATE vaults SET state = 'active', expires_at = NULL, roster_rev = 1, roster = ? WHERE vid = ?",
      roster, vid,
    );
    // A late upload must not take the place of what the devices build on now.
    this.db.run(
      "UPDATE images SET phase = 'dropped', reserved_bytes = 0 WHERE vid = ? AND phase = 'staging'",
      vid,
    );
    this.db.run("UPDATE arrivals SET state = 'active', snapshot_id = ? WHERE id = ?", snapshot, id);
  }

  /** Gives it up for good, unless it takes writes already. */
  withdraw(id: Bytes) {
    const { state } = this.arrival(id);
    if (state === "active") throw new Refused("conflict");
    if (state === "waiting") this.retire(this.vault(id).vid, "dropped");
  }

  // Device list ------------------------------------------------------------------------------

  roster(id: Bytes): { revision: number; roster: Bytes } {
    const row = this.db.one("SELECT roster_rev, roster FROM vaults WHERE vid = ?", this.vault(id).vid)!;
    return { revision: int(row.roster_rev), roster: blob(row.roster) };
  }

  /**
   * Replaces the list if nobody else did since the administrator read it. After a restore the administrator
   * may know a much later revision, which is welcome as long as nothing else is written.
   */
  setRoster(id: Bytes, request: NewRoster) {
    checkSize(request.roster, MAX_ROSTER);
    const vault = this.vault(id);
    if (vault.pending) throw new Refused("conflict");
    if (vault.frozen) throw new Refused("read_only");
    const isNext = vault.held ? request.revision > vault.rosterRev : request.revision === vault.rosterRev + 1;
    if (!isNext) throw new Refused("conflict");
    this.db.run(
      "UPDATE vaults SET roster_rev = ?, roster = ? WHERE vid = ?",
      request.revision, request.roster, vault.vid,
    );
    this.setRecovery(vault.vid, request.recovery);
  }

  /** Keeps what the vault's present recovery sheet opens, and forgets any earlier one. */
  private setRecovery(vid: number, escrow: Escrow | undefined) {
    this.db.run("DELETE FROM recovery WHERE vid = ?", vid);
    if (!escrow) return;
    checkSize(escrow.note, MAX_ESCROW);
    unique(() => this.db.run("INSERT INTO recovery VALUES (?, ?, ?)", vid, escrow.lookup, escrow.note));
  }

  /** What is kept for the sheet with this ID. */
  recovery(cell: number, lookup: Bytes): Bytes {
    const row = cell === 0 ? this.db.one("SELECT note FROM recovery WHERE lookup = ?", lookup) : undefined;
    if (!row) throw new Refused("not_found");
    return blob(row.note);
  }

  // Ordinary sync ----------------------------------------------------------------------------

  private fullRequired(vid: number): Refused {
    return new Refused("full_required", { snapshot: this.active(vid).id });
  }

  /** The entries after a position the vault recognizes. */
  private after(vault: Vault, at: Bytes, receipt?: Bytes): Page {
    const entries: Page["entries"] = [];
    let bytes = 0;
    const rows = this.db.run(
      "SELECT seq, tag, op_id, body FROM log WHERE vid = ? AND seq > ? ORDER BY seq LIMIT ?",
      vault.vid, parts(at).seq, LIMITS.readEntries,
    );
    for (const row of rows) {
      const body = blob(row.body);
      bytes += body.length;
      if (bytes > LIMITS.readBytes && entries.length > 0) break;
      entries.push([cursor(int(row.seq), blob(row.tag)), blob(row.op_id), body]);
    }
    return {
      entries,
      through: entries[entries.length - 1]?.[0] ?? at,
      head: vault.head,
      snapshot: this.active(vault.vid).id,
      readOnly: vault.held || vault.frozen,
      moving: vault.frozen,
      rosterRev: vault.rosterRev,
      receipt,
      tailCount: vault.tailCount,
      tailBytes: vault.tailBytes,
      snapshotBytes: vault.snapshotBytes,
    };
  }

  read(id: Bytes, at: Bytes | undefined): Page {
    const vault = this.vault(id);
    if (!at || !this.recognizes(vault.vid, at)) throw this.fullRequired(vault.vid);
    return this.after(vault, at);
  }

  append(id: Bytes, request: Append, tag: Bytes, now: number): Page {
    const vault = this.vault(id);
    const { vid } = vault;
    const digest = sha256(request.batch);
    const stored = this.db.one("SELECT body_digest FROM receipts WHERE vid = ? AND op_id = ?", vid, request.opId);
    if (stored) {
      if (!same(blob(stored.body_digest), digest)) throw new Refused("operation_reused");
      // The position may have moved on since the first attempt. Only the content counts.
      if (!this.recognizes(vid, request.after)) throw this.fullRequired(vid);
      return this.after(vault, request.after, request.opId);
    }
    checkSize(request.batch, LIMITS.fragment);
    checkWritable(vault);
    if (vault.pending) throw new Refused("conflict");
    if (!this.recognizes(vid, request.after)) throw this.fullRequired(vid);
    if (vault.tailCount >= LIMITS.tailEntries) throw new Refused("compaction_required");
    const bytes = request.batch.length;
    admitGrowth(used(vault), bytes, this.limit(vault));
    const seq = parts(vault.head).seq + 1;
    this.db.run(
      "INSERT INTO log (vid, seq, tag, op_id, body) VALUES (?, ?, ?, ?, ?)",
      vid, seq, tag, request.opId, request.batch,
    );
    this.db.run("INSERT INTO receipts VALUES (?, ?, ?, ?)", vid, request.opId, digest, now + RECEIPT);
    this.db.run(
      `UPDATE vaults SET seq = ?, tag = ?, tail_bytes = tail_bytes + ?, tail_count = tail_count + 1
       WHERE vid = ?`,
      seq, tag, bytes, vid,
    );
    return this.after(this.vault(id), request.after, request.opId);
  }

  /** An administrator confirms that a restored vault is the latest generation. */
  confirm(id: Bytes) {
    const vault = this.vault(id);
    if (vault.pending) throw new Refused("conflict");
    this.db.run("UPDATE vaults SET held = 0 WHERE vid = ?", vault.vid);
  }

  // Snapshots --------------------------------------------------------------------------------

  snapshot(id: Bytes, snapshot: Bytes): Snapshot {
    const row = this.db.one(
      `SELECT through_seq, through_tag, data_pages, index_pages, stored_bytes, manifest
       FROM images WHERE vid = ? AND image_id = ? AND ${READABLE}`,
      this.vault(id).vid, snapshot,
    );
    if (!row) throw new Refused("snapshot_gone");
    return {
      through: cursor(int(row.through_seq), blob(row.through_tag)),
      dataPages: int(row.data_pages),
      indexPages: int(row.index_pages),
      bytes: int(row.stored_bytes),
      manifest: blob(row.manifest),
      pinnedUntil: undefined,
    };
  }

  /** Keeps the snapshot and the log after it for a reader. */
  pin(id: Bytes, snapshot: Bytes, now: number): Snapshot {
    const found = this.snapshot(id, snapshot);
    const until = now + PIN;
    this.db.run("UPDATE images SET expires_at = max(expires_at, ?) WHERE image_id = ?", until, snapshot);
    return { ...found, pinnedUntil: until };
  }

  page(id: Bytes, snapshot: Bytes, kind: 0 | 1, number: number): Bytes {
    const row = this.db.one(
      `SELECT body FROM pages WHERE kind = ? AND page_no = ? AND iid =
           (SELECT iid FROM images WHERE vid = ? AND image_id = ? AND ${READABLE})`,
      kind, number, this.vault(id).vid, snapshot,
    );
    if (!row) throw new Refused("snapshot_gone");
    return blob(row.body);
  }

  // Uploading --------------------------------------------------------------------------------

  /** The log a snapshot through `through` leaves: bytes and entries. */
  private tailAfter(vid: number, through: Bytes): { bytes: number; count: number } {
    const row = this.db.one(
      "SELECT coalesce(sum(length(body)), 0) AS bytes, count(*) AS n FROM log WHERE vid = ? AND seq > ?",
      vid, parts(through).seq,
    )!;
    return { bytes: int(row.bytes), count: int(row.n) };
  }

  /** Whether a snapshot that replaces `previous` and covers `through` may be published now. */
  private checkBasis(vault: Vault, previous: Bytes, through: Bytes): Image {
    checkWritable(vault);
    const active = this.active(vault.vid);
    const fits =
      same(active.id, previous) &&
      parts(through).seq >= parts(active.through).seq &&
      this.recognizes(vault.vid, through);
    if (!fits) throw new Refused("conflict");
    return active;
  }

  /** Starts an upload, or continues the same one. */
  beginUpload(id: Bytes, request: Upload, now: number) {
    const vault = this.vault(id);
    this.checkBasis(vault, request.previous, request.through);
    const tail = this.tailAfter(vault.vid, request.through);
    admitCompaction(used(vault), request.bytes + tail.bytes, this.limit(vault));
    const { seq, tag } = parts(request.through);
    const renewed = this.db.one(
      `UPDATE images SET expires_at = ? WHERE vid = ? AND image_id = ? AND phase = 'staging'
           AND previous_id = ? AND through_seq = ? AND through_tag = ? AND reserved_bytes = ? RETURNING 1`,
      now + UPLOAD, vault.vid, request.snapshot, request.previous, seq, tag, request.bytes,
    );
    if (renewed) return;
    const others = this.db.one(
      `SELECT coalesce(sum(reserved_bytes), 0) AS reserved, count(*) FILTER (WHERE vid = ?) AS own
       FROM images WHERE phase <> 'active' AND phase = 'staging'`,
      vault.vid,
    )!;
    if (int(others.own) >= MAX_UPLOADS || int(others.reserved) + request.bytes > LIMITS.stagingPool) {
      throw new Refused("staging_capacity");
    }
    unique(() =>
      this.db.run(
        `INSERT INTO images (vid, image_id, phase, previous_id, through_seq, through_tag, reserved_bytes, expires_at)
         VALUES (?, ?, 'staging', ?, ?, ?, ?, ?)`,
        vault.vid, request.snapshot, request.previous, seq, tag, request.bytes, now + UPLOAD,
      ),
    );
  }

  private staged(vid: number, snapshot: Bytes) {
    const row = this.db.one(
      `SELECT iid, previous_id, through_seq, through_tag, stored_bytes, reserved_bytes
       FROM images WHERE vid = ? AND image_id = ? AND phase = 'staging'`,
      vid, snapshot,
    );
    if (!row) throw new Refused("not_found");
    return {
      iid: int(row.iid),
      previous: blob(row.previous_id),
      through: cursor(int(row.through_seq), blob(row.through_tag)),
      stored: int(row.stored_bytes),
      reserved: int(row.reserved_bytes),
    };
  }

  /** Stores one page. The same page may be sent again. */
  putPage(id: Bytes, snapshot: Bytes, kind: 0 | 1, number: number, body: Bytes) {
    checkSize(body, LIMITS.snapshotPage);
    const staged = this.staged(this.vault(id).vid, snapshot);
    const digest = sha256(body);
    const old = this.db.one(
      "SELECT digest, length(body) AS bytes FROM pages WHERE iid = ? AND kind = ? AND page_no = ?",
      staged.iid, kind, number,
    );
    if (old && same(blob(old.digest), digest)) return;
    const stored = staged.stored - (old ? int(old.bytes) : 0) + body.length;
    if (stored > staged.reserved) throw new Refused("too_large");
    this.db.run(
      "INSERT OR REPLACE INTO pages (iid, kind, page_no, digest, body) VALUES (?, ?, ?, ?, ?)",
      staged.iid, kind, number, digest, body,
    );
    this.db.run("UPDATE images SET stored_bytes = ? WHERE iid = ?", stored, staged.iid);
  }

  /** Digest over the pages of one image, which must be numbered without gaps. */
  private storedRoot(iid: number, counts: readonly [number, number]): Bytes | undefined {
    const digests: [Bytes[], Bytes[]] = [[], []];
    for (const row of this.db.run("SELECT kind, page_no, digest FROM pages WHERE iid = ? ORDER BY kind, page_no", iid)) {
      const list = digests[row.kind as 0 | 1];
      if (row.page_no !== list.length) return undefined;
      list.push(blob(row.digest));
    }
    const isComplete = digests[0].length === counts[0] && digests[1].length === counts[1];
    return isComplete ? pagesRoot(...digests) : undefined;
  }

  /** Makes an uploaded snapshot the active one, in one step. */
  commitUpload(id: Bytes, snapshot: Bytes, request: Commit, now: number) {
    const vault = this.vault(id);
    const staged = this.staged(vault.vid, snapshot);
    const old = this.checkBasis(vault, staged.previous, staged.through);
    checkSize(request.manifest, LIMITS.fragment);
    const root = this.storedRoot(staged.iid, [request.dataPages, request.indexPages]);
    if (!same(root, request.pagesRoot)) throw new Refused("bad_request");
    const bytes = staged.stored + request.manifest.length;
    if (bytes > staged.reserved) throw new Refused("too_large");
    const tail = this.tailAfter(vault.vid, staged.through);
    admitCompaction(used(vault), bytes + tail.bytes, this.limit(vault));
    // The old one first: only one image may be active.
    this.db.run("UPDATE images SET phase = 'retained' WHERE iid = ?", old.iid);
    this.db.run(
      `UPDATE images SET phase = 'active', manifest = ?, data_pages = ?, index_pages = ?, stored_bytes = ?,
              reserved_bytes = 0, expires_at = 0 WHERE iid = ?`,
      request.manifest, request.dataPages, request.indexPages, bytes, staged.iid,
    );
    this.db.run(
      "UPDATE vaults SET snapshot_bytes = ?, tail_bytes = ?, tail_count = ? WHERE vid = ?",
      bytes, tail.bytes, tail.count, vault.vid,
    );
    this.reclaim(vault.vid, now);
  }

  discardUpload(id: Bytes, snapshot: Bytes) {
    const { iid } = this.staged(this.vault(id).vid, snapshot);
    this.db.run("UPDATE images SET phase = 'dropped', reserved_bytes = 0 WHERE iid = ?", iid);
  }

  // Making room ------------------------------------------------------------------------------

  /** Lets go of superseded snapshots whose readers are done, and of the log nobody can need. */
  private reclaim(vid: number, now: number) {
    this.db.run(
      `UPDATE images SET phase = 'dropped' WHERE vid = ?1 AND phase = 'retained'
       AND (expires_at <= ?2 OR iid NOT IN (SELECT iid FROM images
            WHERE vid = ?1 AND phase = 'retained' ORDER BY through_seq DESC, iid DESC LIMIT ?3))`,
      vid, now, MAX_RETAINED,
    );
    this.db.run(
      `DELETE FROM log WHERE vid = ?1 AND seq <=
           (SELECT min(through_seq) FROM images WHERE vid = ?1 AND ${READABLE})`,
      vid,
    );
  }

  /** Housekeeping in small steps. Returns whether there is more to do right away. */
  sweep(now: number): boolean {
    const { db } = this;
    db.run("DELETE FROM exchanges WHERE expires_at <= ?", now);
    db.run("DELETE FROM budgets WHERE full_at <= ?", now);
    db.run("DELETE FROM authorizations WHERE expires_at <= ?", now);
    db.run(
      `UPDATE images SET phase = 'dropped', reserved_bytes = 0
       WHERE phase <> 'active' AND phase = 'staging' AND expires_at <= ?`,
      now,
    );
    const vaults = db.all(
      `SELECT DISTINCT vid FROM images WHERE phase <> 'active' AND phase = 'retained' AND expires_at <= ?
       LIMIT 100`,
      now,
    );
    for (const { vid } of vaults) this.reclaim(int(vid), now);
    // Not in one statement, for which SQLite goes through all receipts.
    const receipts = db.all("SELECT vid, op_id FROM receipts WHERE expires_at <= ? LIMIT 1000", now);
    for (const row of receipts) db.run("DELETE FROM receipts WHERE vid = ? AND op_id = ?", row.vid, row.op_id);
    const expired = db.all(
      `SELECT vid FROM vaults WHERE state <> 'active' AND state = 'pending' AND expires_at <= ? LIMIT 100`,
      now,
    );
    for (const { vid } of expired) this.retire(int(vid), "dropped");
    const entries = db.all(
      `DELETE FROM log WHERE n IN (SELECT n FROM log WHERE vid IN
           (SELECT vid FROM vaults WHERE state <> 'active' AND state IN ('closed','dropped')) LIMIT ?) RETURNING 1`,
      DELETE_AT_ONCE,
    );
    const image = db.one("SELECT iid FROM images WHERE phase <> 'active' AND phase = 'dropped' LIMIT 1");
    if (image) {
      const deleted = db.all(
        "DELETE FROM pages WHERE pid IN (SELECT pid FROM pages WHERE iid = ? LIMIT ?) RETURNING 1",
        image.iid, DELETE_AT_ONCE,
      );
      if (deleted.length < DELETE_AT_ONCE) db.run("DELETE FROM images WHERE iid = ?", image.iid);
      return true;
    }
    if (entries.length === DELETE_AT_ONCE || receipts.length === 1000 || vaults.length === 100) return true;
    // Never used, so nobody will ask what became of it.
    db.run("DELETE FROM vaults WHERE state <> 'active' AND state = 'dropped'");
    return false;
  }

  /** When `sweep` has something to do next. Zero means now. */
  nextSweep(): number | undefined {
    const isDropped = this.db.one(
      `SELECT 1 FROM images WHERE phase <> 'active' AND phase = 'dropped'
       UNION ALL SELECT 1 FROM vaults WHERE state <> 'active' AND state = 'dropped' LIMIT 1`,
    );
    if (isDropped) return 0;
    const times = [
      "expires_at) AS at FROM images WHERE phase <> 'active' AND phase IN ('staging','retained')",
      "expires_at) AS at FROM vaults WHERE state <> 'active' AND state = 'pending'",
      "expires_at) AS at FROM receipts",
      "expires_at) AS at FROM authorizations",
      "expires_at) AS at FROM exchanges",
      "full_at) AS at FROM budgets",
    ].map((rest) => (this.db.one(`SELECT min(${rest}`)!.at as number | null) ?? Infinity);
    const next = Math.min(...times);
    return next === Infinity ? undefined : next;
  }

  // Allowances -------------------------------------------------------------------------------

  /** Sets a vault's own allowance, or returns it to the default. */
  setQuota(id: Bytes, mib: number | undefined): Usage {
    const vault = this.vault(id);
    const bytes = mib === undefined ? undefined : allowance(mib);
    this.db.run("UPDATE vaults SET quota_bytes = ?, policy_rev = policy_rev + 1 WHERE vid = ?", bytes, vault.vid);
    return this.usage(id);
  }

  usage(id: Bytes): Usage {
    const vault = this.vault(id);
    return {
      limit: vault.quota ?? this.defaultBytes,
      used: used(vault),
      inherited: vault.quota === undefined,
      revision: `${int(this.meta("policy_rev"))}:${vault.policyRev}`,
    };
  }

  /** The vaults that are in use, for the operator. */
  vaults(): { id: Bytes; held: boolean; usage: Usage }[] {
    return this.db.all("SELECT id, held FROM vaults WHERE state = 'active' ORDER BY vid").map((row) => {
      const id = blob(row.id);
      return { id, held: row.held === 1, usage: this.usage(id) };
    });
  }

  // Copies -----------------------------------------------------------------------------------

  /**
   * Puts a copy in place of everything here. That is the start of a new history: a new restore ID, and no
   * writes until each vault's administrator confirms it. What is known to have happened since the copy is
   * applied to it.
   */
  restore(rows: Iterable<{ table: string; names: string[]; values: Param[] }>, restoreId: Bytes) {
    const notes = this.transitions();
    for (const table of [...TABLES].reverse()) this.db.run(`DELETE FROM ${table}`);
    this.db.run("DELETE FROM exchanges");
    for (const { table, names, values } of rows) {
      if (table === "meta" && typeof values[1] === "number") {
        this.setNumber(String(values[0]), values[1]);
        continue;
      }
      const isKnown = (TABLES as readonly string[]).includes(table) && names.every((name) => /^[a-z_]+$/.test(name));
      if (!isKnown) throw new Refused("bad_request");
      const marks = names.map(() => "?").join(", ");
      this.db.run(`INSERT INTO ${table} (${names.join(", ")}) VALUES (${marks})`, ...values);
    }
    if (this.meta("cell") !== 0 || this.meta("service") === undefined) throw new Refused("bad_request");
    const problems = this.audit();
    if (problems.length > 0) throw new Error(problems.slice(0, 10).join("; "));
    this.db.run("UPDATE meta SET value = ? WHERE key = 'restore_id'", restoreId);
    this.db.run("UPDATE vaults SET held = 1 WHERE state = 'active'");
    // Its administrator starts again, from what the vault holds now.
    const pending = this.db.all("SELECT vid FROM vaults WHERE state <> 'active' AND state = 'pending'");
    for (const { vid } of pending) this.retire(int(vid), "dropped");
    this.db.run("DELETE FROM authorizations");
    this.applyDefault();
    return this.catchUp(notes);
  }

  /** Compares the running totals with what is stored, as the other server does. A line for each problem. */
  audit(): string[] {
    const checks = audit.split("-- : ").slice(1).map((part) => {
      const end = part.indexOf("\n");
      return { what: part.slice(0, end), query: part.slice(end + 1).replace(/;\s*$/, "") };
    });
    return checks.flatMap(({ what, query }) => this.db.all(query).map((row) => `vault ${toText(blob(row.id))}: ${what}`));
  }

  /** Applies what is known to have happened after the copy. */
  private catchUp(notes: Note[]): { closed: number; wrong: number } {
    // What left for another service did so last.
    const sorted = notes
      .map((note) => ({ note, ...claims(note) }))
      .sort((a, b) => Number(a.isMove) - Number(b.isMove) || a.generation - b.generation);
    let [closed, wrong] = [0, 0];
    for (const { note } of sorted) {
      try {
        closed += this.handOver([note]);
      } catch (error) {
        if (!(error instanceof Refused)) throw error;
        // Otherwise it is about a vault created after the copy.
        if (error.code !== "unknown_vault") wrong++;
      }
    }
    return { closed, wrong };
  }
}

const sameNote = (a: Note, b: Note) => same(a.body, b.body) && same(a.signature, b.signature);
