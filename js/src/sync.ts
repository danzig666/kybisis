// The client side of ordinary sync, spec/PROTOCOL.md section 9: which request to make next, and what
// an answer means.
//
// Nothing here waits, sends or encrypts. The host performs one request at a time and hands the
// answer back. A request whose answer never came is simply asked for again. All of `Client` is
// durable state: save it as one unit before sending a request and after handling an answer. The app
// may edit in between.

import { compareBytes, toHex, type Bytes } from "./bytes.ts";
import { encode, type Value } from "./cbor.ts";
import { horizon, type Clock, type Time } from "./clock.ts";
import {
  fromValue,
  keyOf,
  MAX_CHANGE_BYTES,
  Replica,
  sizeOf,
  split,
  toValue,
  View,
  type Change,
  type Pending,
} from "./replica.ts";

/** Fresh random identifiers of 16 bytes, from the host. */
export type Ids = () => Bytes;

export interface Budget {
  changes: number;
  bytes: number;
}

/** Every service accepts envelopes of 256 KiB, so this fits everywhere. */
export const BATCH: Budget = { changes: 64, bytes: 192 * 1024 };
/** Snapshot pages. A page is read as a whole, so many small records share one. */
export const PAGE: Budget = { changes: Infinity, bytes: 240 * 1024 };

export interface Batch {
  readonly opId: Bytes;
  readonly changes: readonly Change[];
}

/** Positions (`after`, `through`, `head`) are 16 bytes that only the service can interpret. */
export type Request = { readonly vault: Bytes } & (
  | { readonly do: "read"; readonly after: Bytes | undefined }
  | { readonly do: "append"; readonly after: Bytes; readonly batch: Batch }
  /** Reads the manifest and pins the snapshot, or renews the pin. */
  | { readonly do: "pin"; readonly snapshot: Bytes }
  | { readonly do: "page"; readonly snapshot: Bytes; readonly page: number }
  /** Replaces the active snapshot in the same generation. */
  | {
      readonly do: "publish";
      readonly previous: Bytes;
      readonly snapshot: Bytes;
      readonly through: Bytes;
      readonly pages: readonly (readonly Change[])[];
    }
);

export type Reply =
  /** A bounded run of changes after the position in the request. */
  | {
      readonly is: "changes";
      readonly entries: readonly { readonly cursor: Bytes; readonly batch: Batch }[];
      /** Position after the last entry returned, not the newest one that exists. */
      readonly through: Bytes;
      readonly head: Bytes;
      readonly snapshot: Bytes;
      /** The vault accepts no writes at the moment. */
      readonly readOnly: boolean;
      /** The appended operation, new or repeated. */
      readonly receipt?: Bytes | undefined;
    }
  /** The position is missing, compacted or not from this history. Nothing was appended. */
  | { readonly is: "full required"; readonly snapshot: Bytes }
  | { readonly is: "manifest"; readonly through: Bytes; readonly pages: number }
  | { readonly is: "page"; readonly changes: readonly Change[] }
  | { readonly is: "published" }
  /** The head, the previous snapshot or the covered position moved. Read again. */
  | { readonly is: "conflict" }
  /** Someone has to compact before anything can be appended. */
  | { readonly is: "compaction required" }
  /** The snapshot, or the pin that kept it, is gone. */
  | { readonly is: "snapshot gone" }
  | { readonly is: "read only" }
  /** The append does not fit the vault's allowance. Reading goes on. */
  | { readonly is: "no space" }
  /** Only after the note was verified. Without a successor, this device was removed or the vault closed. */
  | { readonly is: "closed"; readonly successor?: Bytes | undefined }
  /** The service does not know this vault. Never a reason to create it again. */
  | { readonly is: "unknown" };

export interface Response {
  /**
   * 8 bytes that change when the service was restored from a backup. A position from before the
   * lost changes is still valid afterwards, so nothing else would tell that edits are missing.
   */
  readonly restoreId: Bytes;
  readonly reply: Reply;
}

/**
 * `needs admin`: the service does not know the vault, and an administrator has to repair it.
 * `disconnected`: removed, or the vault was closed. The local copy stays in both cases.
 */
export type Status = "connected" | "needs admin" | "disconnected";
const STATUSES: readonly Status[] = ["connected", "needs admin", "disconnected"];

/** A copy in progress as it has to be stored. What was read after the pages is read again. */
export interface StoredDownload {
  readonly snapshot: Bytes;
  /** Position the pages stand for. This and the pages are known once the manifest has been read. */
  readonly through: Bytes | undefined;
  readonly pages: readonly (readonly Change[] | undefined)[] | undefined;
}

/** A full copy in progress, kept apart from the live view until complete. */
interface Download {
  snapshot: Bytes;
  through: Bytes | undefined;
  pages: (readonly Change[] | undefined)[] | undefined;
  /**
   * The pages merged, with the log read since. Built when the first part of the log arrives: after
   * a restart that is also the first moment with a verified time.
   */
  staged: View | undefined;
  /** Position the staged view has reached. */
  cursor: Bytes | undefined;
  /** The head when reading the log began. The copy is complete there, however busy the vault is. */
  target: Bytes | undefined;
}

const same = (a: Bytes | undefined, b: Bytes | undefined) =>
  a !== undefined && b !== undefined && compareBytes(a, b) === 0;

const NOTHING: Clock = { ms: 0, counter: 0 };

export class Client {
  readonly replica: Replica;
  private place: Bytes;
  private position: Bytes | undefined;
  private active: Bytes | undefined;
  private restoreId: Bytes | undefined;
  /** The batch being submitted. It is repeated byte for byte until its fate is known. */
  private batch: Batch | undefined;
  private copy: Download | undefined;
  private paused = false;
  private crowded = false;
  private full = false;
  /** Not even a deletion fits. */
  private stuffed = false;
  private state: Status = "connected";

  constructor(replica: Replica, vault: Bytes) {
    this.replica = replica;
    this.place = vault;
  }

  get vault(): Bytes {
    return this.place;
  }

  get status(): Status {
    return this.state;
  }

  /** The position that the confirmed records correspond to, unless a full copy is needed. */
  get cursor(): Bytes | undefined {
    return this.position;
  }

  get snapshot(): Bytes | undefined {
    return this.active;
  }

  /** Operation ID of the batch being submitted. */
  get sending(): Bytes | undefined {
    return this.batch?.opId;
  }

  get isReadOnly(): boolean {
    return this.paused;
  }

  /** The log reached its hard bound: compact before trying to append again. */
  get compactionRequired(): boolean {
    return this.crowded;
  }

  /** The allowance is used up: compact, or wait for the operator to raise it. */
  get isOutOfSpace(): boolean {
    return this.full;
  }

  /** Tries appending again, because the policy changed or someone made room. */
  retrySpace(): void {
    this.full = false;
    this.stuffed = false;
  }

  /** There is no space, but deletions wait that may still fit. They come first then. */
  get canMakeRoom(): boolean {
    return this.full && !this.stuffed && this.replica.hasUnsentDeletions();
  }

  /**
   * Not even deletions fit, and some wait. An administrator can still make room, with a successor
   * that is made without what they delete.
   */
  get needsSuccessor(): boolean {
    return this.full && this.stuffed && this.replica.hasUnsentDeletions();
  }

  /** The copy in progress. */
  get download(): StoredDownload | undefined {
    return this.copy && { snapshot: this.copy.snapshot, through: this.copy.through, pages: this.copy.pages };
  }

  /**
   * Continues as a new author after this state was restored or cloned. The position is forgotten
   * because the batch in progress may have been resolved since.
   */
  restoredLocally(id: Bytes): void {
    this.replica.adoptIdentity(id);
    this.restart();
  }

  /** Moves to a vault this device was granted access to by a verified transition. */
  follow(successor: Bytes): void {
    this.place = successor;
    this.state = "connected";
    this.restart();
  }

  /** Moves to a vault whose content through `cursor` is exactly `content`: this device created it. */
  adopt(vault: Bytes, content: readonly Change[], cursor: Bytes, snapshot: Bytes, time: Time, ids: Ids): void {
    this.follow(vault);
    this.replica.replaceConfirmed(content, horizon(time) ?? 0, ids);
    this.position = cursor;
    this.active = snapshot;
  }

  /** Forgets the position, keeping the local data. */
  private restart() {
    this.position = undefined;
    this.active = undefined;
    this.batch = undefined;
    this.copy = undefined;
    this.paused = false;
    this.crowded = false;
    this.retrySpace();
  }

  /** `undefined` if there is nothing this device can usefully ask. */
  nextRequest(time: Time, ids: Ids): Request | undefined {
    if (this.state === "disconnected") return undefined;
    const vault = this.place;
    if (this.copy) {
      const { snapshot, pages, cursor } = this.copy;
      if (pages === undefined) return { do: "pin", vault, snapshot };
      const page = pages.indexOf(undefined);
      return page >= 0 ? { do: "page", vault, snapshot, page } : { do: "read", vault, after: cursor };
    }
    const after = this.position;
    if (after !== undefined && !this.paused && !this.crowded && (!this.full || this.canMakeRoom)) {
      this.batch ??= this.nextBatch(time, ids);
      if (this.batch) return { do: "append", vault, after, batch: this.batch };
    }
    return { do: "read", vault, after };
  }

  private nextBatch(time: Time, ids: Ids): Batch | undefined {
    if (!this.replica.hasUnsent() || !this.replica.settleDrafts(time)) return undefined;
    const changes = this.replica.takeBatch(BATCH.changes, BATCH.bytes, this.full).map((p) => p.change);
    return { opId: ids(), changes };
  }

  /**
   * A snapshot of what this device has confirmed, to replace the active one. `undefined` without a
   * settled position. Edits that are still in the outbox are never included.
   */
  compaction(page: Budget, ids: Ids): Request | undefined {
    if (this.copy || this.paused || this.state !== "connected") return undefined;
    if (this.active === undefined || this.position === undefined) return undefined;
    return {
      do: "publish",
      vault: this.place,
      previous: this.active,
      snapshot: ids(),
      through: this.position,
      pages: paginate(this.replica.state.confirmed.changes(), page),
    };
  }

  /** Handles the answer to `request`, which must be the latest one this client issued. */
  handle(request: Request, response: Response, time: Time, ids: Ids): void {
    const previous = this.restoreId;
    this.restoreId = response.restoreId;
    if (previous !== undefined && !same(previous, response.restoreId)) {
      // The history may differ from here on, even though the position is still recognized.
      this.restart();
      return;
    }
    // Only a clock that has never been usable leaves this at zero, and then every stamped field
    // waits. Reading an answer gives the host a verified time first.
    const limit = horizon(time) ?? 0;
    const reply = response.reply;
    switch (reply.is) {
      case "changes": {
        this.state = "connected";
        this.paused = reply.readOnly;
        this.active = reply.snapshot;
        if (this.copy) {
          this.stage(this.copy, reply, limit, ids);
          return;
        }
        if (reply.receipt) this.accept(reply.receipt);
        const received: Change[] = [];
        for (const { batch } of reply.entries) for (const change of batch.changes) received.push(change);
        this.replica.receive(received, limit);
        this.position = reply.through;
        return;
      }
      case "full required":
        this.state = "connected";
        this.position = undefined;
        this.batch = undefined;
        this.copy = {
          snapshot: reply.snapshot,
          through: undefined,
          pages: undefined,
          staged: undefined,
          cursor: undefined,
          target: undefined,
        };
        return;
      case "manifest":
        if (this.copy) {
          this.copy.through = reply.through;
          this.copy.cursor = reply.through;
          this.copy.pages ??= Array.from({ length: reply.pages }, () => undefined);
        }
        return;
      case "page": {
        const pages = this.copy?.pages;
        if (pages && request.do === "page" && request.page < pages.length) pages[request.page] = reply.changes;
        return;
      }
      case "snapshot gone":
        // Pages of one snapshot are useless for the next: identifiers and nonces differ.
        this.restart();
        return;
      case "published":
        this.crowded = false;
        this.retrySpace();
        if (request.do === "publish") this.active = request.snapshot;
        return;
      case "conflict":
        this.crowded = false;
        return;
      case "compaction required":
        this.crowded = true;
        return;
      case "read only":
        this.paused = true;
        return;
      case "no space":
        // It was not accepted, now or earlier. What it held can go in other batches.
        this.batch = undefined;
        this.stuffed = this.full;
        this.full = true;
        return;
      case "closed":
        if (reply.successor) {
          this.follow(reply.successor);
        } else {
          this.state = "disconnected";
          this.restart();
        }
        return;
      case "unknown":
        this.state = "needs admin";
    }
  }

  private accept(opId: Bytes) {
    const batch = this.batch;
    if (batch === undefined || !same(batch.opId, opId)) return;
    this.batch = undefined;
    // After a restart the batch and the outbox no longer share objects.
    const content = (c: Change) => toHex(encode(toValue(c)));
    const sent = new Map<string, Set<string>>();
    for (const change of batch.changes) {
      const key = keyOf(change);
      const known = sent.get(key);
      if (known) known.add(content(change));
      else sent.set(key, new Set([content(change)]));
    }
    for (const { opId: id, change } of this.replica.state.outbox) {
      if (sent.get(keyOf(change))?.has(content(change))) this.replica.accepted(id);
    }
  }

  private stage(copy: Download, reply: Reply & { is: "changes" }, limit: number, ids: Ids) {
    const target = (copy.target ??= reply.head);
    if (copy.staged === undefined) {
      copy.staged = new View();
      for (const page of copy.pages ?? []) {
        for (const change of page ?? []) copy.staged.apply(change, limit, NOTHING);
      }
    }
    let complete = same(reply.through, target) || same(reply.through, reply.head);
    for (const { cursor, batch } of reply.entries) {
      complete ||= same(cursor, target);
      for (const change of batch.changes) copy.staged.apply(change, limit, NOTHING);
    }
    copy.cursor = reply.through;
    if (!complete) return;
    this.copy = undefined;
    this.position = reply.through;
    this.crowded = false;
    this.replica.replaceConfirmed(copy.staged.changes(), limit, ids);
  }

  /** Everything except the confirmed records, the outbox and the copy in progress. */
  smallState(): Value {
    const { id, settled, clock } = this.replica.state;
    return [
      1,
      id,
      [settled.ms, settled.counter],
      [clock.ms, clock.counter],
      this.place,
      this.position ?? null,
      this.active ?? null,
      this.restoreId ?? null,
      this.batch ? [this.batch.opId, this.batch.changes.map(toValue)] : null,
      this.paused,
      this.crowded,
      this.full,
      STATUSES.indexOf(this.state),
      this.stuffed,
    ];
  }

  /** Continues from what was stored. */
  static fromStored(
    small: Value,
    confirmed: View,
    outbox: readonly Pending[],
    download: StoredDownload | undefined,
  ): Client {
    // It had 13 parts before the last one was stored.
    if (!Array.isArray(small) || small.length < 13 || small.length > 14 || small[0] !== 1) {
      throw new Error("unknown stored state");
    }
    const [, id, settled, clock, vault, cursor, snapshot, restoreId, batch, paused, crowded, full, status, stuffed] =
      small;
    const replica = new Replica({
      id: bytes(id, 16),
      settled: readClock(settled),
      clock: readClock(clock),
      confirmed,
      outbox,
    });
    const client = new Client(replica, bytes(vault, 16));
    client.position = cursor === null ? undefined : bytes(cursor, 16);
    client.active = snapshot === null ? undefined : bytes(snapshot, 16);
    client.restoreId = restoreId === null ? undefined : bytes(restoreId, 8);
    if (batch !== null) {
      if (!Array.isArray(batch) || !Array.isArray(batch[1])) throw new Error("the stored state is damaged");
      client.batch = { opId: bytes(batch[0], 16), changes: batch[1].map(fromValue) };
    }
    client.paused = paused === true;
    client.crowded = crowded === true;
    client.full = full === true;
    client.stuffed = stuffed === true;
    const state = STATUSES[status as number];
    if (state === undefined) throw new Error("the stored state is damaged");
    client.state = state;
    if (download) {
      const { through, pages } = download;
      client.copy = {
        snapshot: download.snapshot,
        through,
        pages: pages && [...pages],
        staged: undefined,
        cursor: through,
        target: undefined,
      };
    }
    return client;
  }
}

function bytes(value: Value | undefined, length: number): Bytes {
  if (!(value instanceof Uint8Array) || value.length !== length) throw new Error("the stored state is damaged");
  return value;
}

function readClock(value: Value | undefined): Clock {
  if (Array.isArray(value)) {
    const [ms, counter] = value;
    if (typeof ms === "number" && typeof counter === "number") return { ms, counter };
  }
  throw new Error("the stored state is damaged");
}

/** Splits content at change boundaries. Without any there is still one page. */
export function paginate(changes: readonly Change[], page: Budget): Change[][] {
  let last: Change[] = [];
  const pages = [last];
  let used = 0;
  for (const whole of changes) {
    for (const change of split(whole, MAX_CHANGE_BYTES)) {
      // The array head and the frame of the page fit in what a budget leaves unused.
      const size = sizeOf(change);
      if (last.length > 0 && (last.length >= page.changes || used + size > page.bytes)) {
        last = [];
        pages.push(last);
        used = 0;
      }
      last.push(change);
      used += size;
    }
  }
  return pages;
}
