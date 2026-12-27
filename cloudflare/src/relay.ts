// Passes messages between two devices that want to connect, spec/PROTOCOL.md section 14. The messages are
// encrypted with keys this service does not have. Each side proves with its token that it is the same side
// as before.
//
// Unlike the other server, this one keeps them in the database: the object can lose its memory at any quiet
// moment. They are deleted after ten minutes.

import { sha256 } from "@noble/hashes/sha2.js";

import type { Bytes } from "../../js/src/bytes.ts";
import { Refused, same } from "./requests.ts";
import { blob, type Database } from "./store.ts";

export const MAX_MESSAGE = 4096;
const LIFETIME = 600_000;
const MESSAGES = 8;
const EXCHANGES = 1000;
/** More than there can be exchanges, so there is always a free one, and a guess rarely hits. */
const LOCATORS = 10_000;

export type Side = "display" | "reader";
const SIDES: readonly Side[] = ["display", "reader"];

/** A place in an exchange. */
export interface Seat {
  session: Bytes;
  expiresS: number;
  locator?: string | undefined;
}

export class Relay {
  private readonly db: Database;
  constructor(db: Database) {
    this.db = db;
  }

  /** Opens an exchange. `fresh` becomes its ID. With `digits`, it can also be found by the locator. */
  open(join: Bytes, token: Bytes, digits: boolean, fresh: Bytes, now: number): Seat {
    this.db.run("DELETE FROM exchanges WHERE join_id = ? AND expires_at <= ?", join, now);
    const row = this.db.one("SELECT id, display, locator, expires_at FROM exchanges WHERE join_id = ?", join);
    if (row) {
      // Comparing digests takes a time that tells nothing about the tokens.
      if (!same(blob(row.display), sha256(token))) throw new Refused("conflict");
      return seat(blob(row.id), row.expires_at as number, now, row.locator as number | null);
    }
    const count = this.db.one("SELECT count(*) AS n FROM exchanges")!.n as number;
    if (count >= EXCHANGES) throw new Refused("busy");
    const locator = digits ? this.locator(fresh) : null;
    const expires = now + LIFETIME;
    this.db.run(
      "INSERT INTO exchanges VALUES (?, ?, ?, ?, NULL, ?)",
      fresh, join, locator, sha256(token), expires,
    );
    return seat(fresh, expires, now, locator);
  }

  /** A free locator, starting from a random one. */
  private locator(fresh: Bytes): number {
    const digest = sha256(fresh);
    const start = new DataView(digest.buffer, digest.byteOffset).getUint32(0) % LOCATORS;
    for (let n = start; ; n = (n + 1) % LOCATORS) {
      if (!this.db.one("SELECT 1 FROM exchanges WHERE locator = ?", n)) return n;
    }
  }

  /** Takes the reader's place. */
  join(place: Bytes | string, token: Bytes, now: number): Seat {
    const isText = typeof place === "string";
    if (isText && !/^[0-9]{4}$/.test(place)) throw new Refused("not_found");
    const row = this.db.one(
      `SELECT id, reader, expires_at FROM exchanges WHERE ${isText ? "locator" : "join_id"} = ? AND expires_at > ?`,
      isText ? Number(place) : place, now,
    );
    if (!row) throw new Refused("not_found");
    const digest = sha256(token);
    if (row.reader === null) {
      this.db.run("UPDATE exchanges SET reader = ? WHERE id = ?", digest, row.id);
    } else if (!same(blob(row.reader), digest)) {
      throw new Refused("conflict");
    }
    return seat(blob(row.id), row.expires_at as number, now, null);
  }

  /** Fails unless the exchange exists and `token` belongs to that side of it. */
  authorize(session: Bytes, side: Side, token: Bytes, now: number) {
    const row = this.db.one(`SELECT ${side} AS token FROM exchanges WHERE id = ? AND expires_at > ?`, session, now);
    if (!row || row.token === null || !same(blob(row.token), sha256(token))) throw new Refused("not_found");
  }

  send(session: Bytes, side: Side, n: number, message: Bytes) {
    const own = SIDES.indexOf(side);
    const earlier = this.message(session, own, n);
    if (earlier) {
      if (same(earlier, message)) return;
      throw new Refused("conflict");
    }
    const sent = this.db.one("SELECT count(*) AS n FROM messages WHERE exchange = ? AND side = ?", session, own)!.n;
    if (message.length === 0 || n !== sent) throw new Refused("bad_request");
    if (message.length > MAX_MESSAGE || n >= MESSAGES) throw new Refused("too_large");
    this.db.run("INSERT INTO messages VALUES (?, ?, ?, ?)", session, own, n, message);
  }

  /** The other side's message `n`, if there is one. */
  receive(session: Bytes, side: Side, n: number): Bytes | undefined {
    return this.message(session, 1 - SIDES.indexOf(side), n);
  }

  private message(session: Bytes, side: number, n: number): Bytes | undefined {
    const row = this.db.one("SELECT body FROM messages WHERE exchange = ? AND side = ? AND n = ?", session, side, n);
    return row && blob(row.body);
  }

  end(session: Bytes) {
    this.db.run("DELETE FROM exchanges WHERE id = ?", session);
  }
}

const seat = (session: Bytes, expires: number, now: number, locator: number | null): Seat => ({
  session,
  expiresS: Math.floor((expires - now) / 1000),
  locator: locator === null ? undefined : String(locator).padStart(4, "0"),
});

/** How often one address may make calls that need no key: `burst` at once, and then one in `refill` ms. */
const BUDGETS = {
  /** For calls about connecting devices. */
  calls: { burst: 20, refill: 3000 },
  /** For new vaults without a link. A household needs a few at a time, one for each app. */
  vaults: { burst: 10, refill: 600_000 },
};

/** An IPv6 subscriber usually has a whole /64 to choose addresses from. */
export function subscriber(address: string): string {
  if (!address.includes(":")) return address;
  const [head = "", tail] = address.toLowerCase().split("::");
  const groups = (text: string | undefined) => (text ? text.split(":") : []);
  const [first, last] = [groups(head), groups(tail)];
  const gap = tail === undefined ? 0 : Math.max(0, 8 - first.length - last.length);
  return [...first, ...Array<string>(gap).fill("0"), ...last].slice(0, 4).join(":");
}

export function spend(db: Database, kind: keyof typeof BUDGETS, address: string, now: number) {
  const { burst, refill } = BUDGETS[kind];
  const from = subscriber(address);
  const row = db.one("SELECT full_at FROM budgets WHERE kind = ? AND address = ?", kind, from);
  const next = Math.max((row?.full_at as number | undefined) ?? 0, now) + refill;
  if (next > now + refill * burst) throw new Refused("rate_limited");
  db.run("INSERT OR REPLACE INTO budgets VALUES (?, ?, ?)", kind, from, next);
}
