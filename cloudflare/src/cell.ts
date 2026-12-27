// The service. All of it is one Durable Object: vaults replace each other in one transaction, and apps that
// wait at the same time keep one object awake, not one each.

import { DurableObject } from "cloudflare:workers";
import { sha256 } from "@noble/hashes/sha2.js";

import type { Bytes } from "../../js/src/bytes.ts";
import type { Value } from "../../js/src/cbor.ts";
import { base64, fromText, toText } from "../../js/src/http.ts";
import { encodeNotes, passwordKey, VERSION } from "../../js/src/wire.ts";
import { AHEAD_S, checkTime, Replays, verify, type Signature } from "./auth.ts";
import { command } from "./operator.ts";
import { MAX_MESSAGE, Relay, spend, type Seat } from "./relay.ts";
import {
  message, readActivate, readAppend, readCommit, readCreate, readDeparture, readJoin, readNotes, readOpen,
  readReplace, readRoster, readSuccessor, readUpload, Refused,
} from "./requests.ts";
import { largestBody, MAX_WAIT_S, roleOf, route, type Route } from "./routes.ts";
import { Database, LIMITS, RECEIPT, Store, type Page, type Snapshot } from "./store.ts";

export interface Env {
  CELL: DurableObjectNamespace;
  CREATE: string;
  OPEN_VAULTS: number | string;
  DEFAULT_VAULT_MIB: number | string;
  BROWSER_ORIGINS: string;
  RELAY: boolean | string;
  /** What apps connect to, if this service cannot tell from the requests. */
  ORIGIN?: string;
  /** A secret. Without it there are no operator's commands. */
  OPERATOR_KEY?: string;
  /** A secret. Creates vaults like a link does, but any number of them. */
  PASSWORD?: string;
}

/** Transitions an administrator hands over at once. */
const MAX_NOTES = 1 << 20;
const MAX_TARGET = 512;
/** Readers of one vault that may wait at the same time. Others get their answer at once. */
const WAITERS = 64;
/** Housekeeping waits this long, so that much of it happens together. */
const REST = 60_000;
/** How often the time of the last request is written down, at most. */
const SEEN = 60_000;

const HANDOFF =
  '<!doctype html><html lang="en"><meta charset="utf-8">' +
  '<meta name="viewport" content="width=device-width"><title>Kybisis</title>' +
  "<p>This link connects a device. Open it with an app that uses Kybisis, or paste it there." +
  "<p>Anyone who has the link can use it, so do not share it.</html>";

export interface Answer {
  body: BodyInit | null;
  type?: string;
  /** Allowance revision, when the answer is about a vault. */
  policy?: string;
}

const DONE: Answer = { body: null };
const cbor = (body: Bytes, policy?: string): Answer => ({ body, ...(policy !== undefined && { policy }) });
const binary = (body: Bytes): Answer => ({ body, type: "application/octet-stream" });

export const random = (length: number): Bytes => crypto.getRandomValues(new Uint8Array(length));

export class Cell extends DurableObject<Env> {
  readonly db: Database;
  readonly store: Store;
  private readonly relay: Relay;
  private readonly replays = new Replays();
  /** Seconds. Nonces from before may be forgotten. */
  private readonly since: number;
  /** Until when requests have been accepted, as far as it is written down. */
  private seen: number;
  private alarmAt = Infinity;
  /** Who waits for news about a vault or an exchange. */
  private readonly waiting = new Map<string, Set<{ wake: () => void; until: number }>>();
  readonly create: "key" | "open" | "closed";

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    const { CREATE } = env;
    if (CREATE !== "key" && CREATE !== "open" && CREATE !== "closed") throw new Error("CREATE is key, open or closed");
    this.create = CREATE;
    this.db = new Database(ctx.storage.sql);
    const settings = {
      defaultMib: Number(env.DEFAULT_VAULT_MIB),
      // A password that nobody needs would only look like protection.
      openVaults: CREATE === "open" && !env.PASSWORD ? Number(env.OPEN_VAULTS) : 0,
    };
    this.store = ctx.storage.transactionSync(() => new Store(this.db, settings, random));
    this.relay = new Relay(this.db);
    // The object forgets the nonces at every quiet moment. What it has written down spares most requests a
    // refusal after that.
    this.seen = this.store.own("seen") ?? 0;
    this.since = Math.floor(Math.min(Date.now(), this.seen + AHEAD_S * 1000) / 1000);
    void ctx.blockConcurrencyWhile(async () => {
      this.alarmAt = (await ctx.storage.getAlarm()) ?? Infinity;
    });
  }

  /** Runs `job` in one transaction. A refusal undoes what it did. */
  write<T>(job: () => T): T {
    return this.ctx.storage.transactionSync(job);
  }

  // Housekeeping -----------------------------------------------------------------------------

  /** Makes sure that `alarm` runs at that time or earlier. */
  private wakeAt(time: number) {
    if (time >= this.alarmAt) return;
    this.alarmAt = time;
    void this.ctx.storage.setAlarm(time);
  }

  /** After writing something that has an end. */
  plan() {
    const next = this.store.nextSweep();
    if (next !== undefined) this.wakeAt(next === 0 ? Date.now() : Math.max(next, Date.now() + REST));
  }

  override async alarm() {
    this.alarmAt = Infinity;
    try {
      for (let n = 0; n < 50 && this.write(() => this.store.sweep(Date.now())); n++);
      this.plan();
    } catch (error) {
      console.error(`housekeeping failed: ${(error as Error).message}`);
      this.wakeAt(Date.now() + 10 * REST);
    }
  }

  // Waiting ----------------------------------------------------------------------------------

  /** Resolves with whether there is news before `until`. */
  private news(about: string, until: number): Promise<boolean> {
    const now = Date.now();
    let all = this.waiting.get(about);
    if (!all) this.waiting.set(about, (all = new Set()));
    // Some may belong to requests that were given up.
    for (const one of all) if (one.until <= now) all.delete(one);
    if (until <= now || all.size >= WAITERS) return Promise.resolve(false);
    const waiters = all;
    return new Promise((resolve) => {
      const end = (isNews: boolean) => {
        clearTimeout(timer);
        waiters.delete(one);
        if (waiters.size === 0 && this.waiting.get(about) === waiters) this.waiting.delete(about);
        resolve(isNews);
      };
      const one = { wake: () => end(true), until };
      const timer = setTimeout(() => end(false), until - now);
      waiters.add(one);
    });
  }

  private wake(about: string) {
    for (const one of [...(this.waiting.get(about) ?? [])]) one.wake();
  }

  wakeVault(id: Bytes) {
    this.wake(toText(id));
  }

  wakeAll() {
    for (const about of [...this.waiting.keys()]) this.wake(about);
  }

  get waiters(): number {
    let n = 0;
    for (const all of this.waiting.values()) n += all.size;
    return n;
  }

  // Requests ---------------------------------------------------------------------------------

  override async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    const origin = request.headers.get("origin");
    const pages = this.env.BROWSER_ORIGINS.split(/\s+/).filter((page) => page !== "");
    const allowed = origin !== null && (pages.includes("*") || pages.includes(origin)) ? origin : undefined;
    const isPreflight = request.method === "OPTIONS" && allowed !== undefined;
    let status = 200;
    let answer = DONE;
    try {
      if (isPreflight) answer = DONE;
      else if (url.pathname.startsWith("/operator/")) answer = await command(this, request, url);
      else answer = await this.answer(request, url);
    } catch (error) {
      const refused = error instanceof Refused ? error : failure(error as Error);
      status = refused.status;
      answer = cbor(refused.encode());
    }
    const headers = new Headers({
      "content-type": answer.type ?? "application/cbor",
      "cache-control": "no-store",
      "x-content-type-options": "nosniff",
      "referrer-policy": "no-referrer",
      "content-security-policy": "default-src 'none'; frame-ancestors 'none'",
      "kybisis-time": String(Date.now()),
      "kybisis-restore-id": toText(this.store.restoreId),
      vary: "Origin",
    });
    if (answer.policy !== undefined) headers.set("kybisis-policy", answer.policy);
    if (status === 429 || status === 503) headers.set("retry-after", "5");
    if (allowed !== undefined) {
      headers.set("access-control-allow-origin", allowed);
      headers.set(
        "access-control-expose-headers",
        "kybisis-time, kybisis-restore-id, kybisis-policy, retry-after",
      );
    }
    if (isPreflight) {
      headers.set("access-control-allow-methods", "GET, POST, PUT, DELETE");
      headers.set(
        "access-control-allow-headers",
        "content-digest, content-type, kybisis-token, signature, signature-input",
      );
      headers.set("access-control-max-age", "7200");
    }
    return new Response(answer.body, { status, headers });
  }

  private async answer(request: Request, url: URL): Promise<Answer> {
    const at = request.url.indexOf("?");
    const found = route(request.method, url.pathname, at < 0 ? undefined : request.url.slice(at + 1));
    const from = request.headers.get("cf-connecting-ip") ?? "";
    switch (found.to) {
      case "health":
        return { body: "ok\n", type: "text/plain" };
      case "handoff":
        return { body: HANDOFF, type: "text/html; charset=utf-8" };
      case "info":
        return this.info();
      case "transitions": {
        const notes = readNotes(await collect(request, MAX_NOTES));
        if (this.write(() => this.store.handOver(notes)) > 0) this.wakeAll();
        this.plan();
        return DONE;
      }
      case "recovery":
        // Not in one transaction: guessing costs, whether or not it hits.
        spend(this.db, "calls", from, Date.now());
        this.plan();
        return binary(this.store.recovery(found.cell, found.lookup));
      case "vault":
        return this.vault(found, request, url, from);
      default:
        return this.passOn(found, request, from);
    }
  }

  private info(): Answer {
    // When it is full, devices know before their users compare anything.
    const create = this.create === "open" && !this.store.hasRoom() ? "key" : this.create;
    return cbor(message({
      versions: [VERSION],
      service: this.store.service,
      cell: 0,
      create,
      default_vault_bytes: String(this.store.defaultBytes),
      max_batch_bytes: LIMITS.fragment,
      max_page_bytes: LIMITS.snapshotPage,
      max_wait_s: MAX_WAIT_S,
    }));
  }

  /** Who can create vaults, for the operator. */
  get creators(): string {
    if (this.create === "closed") return "nobody";
    if (this.env.PASSWORD) return "with the password or a link";
    return this.create === "open" ? "anyone who has the address" : "with a link";
  }

  get operatorKey(): string | undefined {
    return this.env.OPERATOR_KEY;
  }

  /** What signatures name, and links lead to. */
  origin(url: URL): string {
    return this.env.ORIGIN || url.origin;
  }

  // About a vault ----------------------------------------------------------------------------

  /** Checks who sent the request, then reads the body and checks that it is the signed one. */
  private async authenticate(found: Extract<Route, { to: "vault" }>, request: Request, url: URL): Promise<Bytes> {
    const { id, action } = found;
    const { method, headers } = request;
    const target = url.pathname + request.url.slice(url.origin.length + url.pathname.length);
    if (target.length > MAX_TARGET) throw new Refused("bad_request");
    const hasBody = method === "POST" || method === "PUT";
    const digest = hasBody ? headers.get("content-digest") : undefined;
    if (digest === null) throw new Refused("bad_signature");
    const signature: Signature = {
      method,
      uri: this.origin(url) + target,
      digest,
      input: headers.get("signature-input"),
      signature: headers.get("signature"),
    };
    const role = roleOf(action);
    const check = (key: Bytes) => {
      const signed = verify(key, signature);
      if (signed.role !== role) throw new Refused("not_allowed");
      checkTime(signed, Date.now(), this.since);
      return signed;
    };
    const isNew = action === "create" || action === "announce";
    if (!isNew) {
      const signed = check(this.store.keys(id)[role]);
      this.replays.check(toText(id), signed, Date.now());
      this.note();
    }
    if (!hasBody) return new Uint8Array(0);
    const body = await collect(request, largestBody(action));
    if (digest !== `sha-256=:${base64(sha256(body))}:`) throw new Refused("bad_signature");
    // Signed with the key that the vault will belong to. Repeating it changes nothing, so its nonce need not
    // be remembered for strangers.
    if (isNew) check(readCreate(body).adminPub);
    return body;
  }

  /** Writes down that requests are accepted. */
  private note() {
    const now = Date.now();
    if (now <= this.seen) return;
    this.seen = now + SEEN;
    this.store.setOwn("seen", this.seen);
  }

  private async vault(
    found: Extract<Route, { to: "vault" }>, request: Request, url: URL, from: string,
  ): Promise<Answer> {
    const { id, action, target } = found;
    const body = await this.authenticate(found, request, url);
    const { store } = this;
    const now = Date.now();
    /** Changes the vault and tells everyone who waits for that. */
    const change = (job: () => void): Answer => {
      this.write(job);
      this.wakeVault(id);
      this.plan();
      return DONE;
    };
    switch (action) {
      case "create":
      case "announce": {
        if (this.create === "closed") throw new Refused("not_allowed");
        const create = readCreate(body);
        // Repeating a request that had arrived costs nothing. So whoever is told to come back later knows that
        // there is no vault.
        if (!store.exists(id) && !store.hasLink(create, now)) spend(this.db, "vaults", from, now);
        const password = passwordKey(this.origin(url), this.env.PASSWORD ?? "");
        return change(() => store[action](id, create, now, password));
      }
      case "read":
        return this.read(id, found.after, found.waitS);
      case "append": {
        const append = readAppend(body);
        const before = store.usage(id).used;
        const page = this.write(() => store.append(id, append, random(8), now));
        const { used, revision } = store.usage(id);
        if (used > before) {
          this.wakeVault(id);
          this.wakeAt(now + RECEIPT);
        }
        return cbor(encodePage(page), revision);
      }
      case "usage": {
        const { limit, used, inherited, revision } = store.usage(id);
        const usage = message({
          limit_bytes: String(limit),
          used_bytes: String(used),
          remaining_bytes: String(Math.max(0, limit - used)),
          over_quota: used > limit,
          inherited,
          policy_revision: revision,
        });
        return cbor(usage, revision);
      }
      case "confirm":
        return change(() => store.confirm(id));
      case "snapshot":
        return cbor(encodeSnapshot(store.snapshot(id, target)));
      case "pin":
        return cbor(encodeSnapshot(this.write(() => store.pin(id, target, now))));
      case "page":
        return binary(store.page(id, target, found.kind, found.n));
      case "begin":
        return change(() => store.beginUpload(id, readUpload(body), now));
      case "put":
        this.write(() => store.putPage(id, target, found.kind, found.n, body));
        return DONE;
      case "commit":
        return change(() => store.commitUpload(id, target, readCommit(body), now));
      case "discard":
        return change(() => store.discardUpload(id, target));
      case "roster":
        return cbor(message({ ...store.roster(id) }));
      case "setRoster":
        return change(() => store.setRoster(id, readRoster(body)));
      case "prepare":
        return change(() => store.prepareSuccessor(id, readSuccessor(body), now));
      case "replace":
        return change(() => store.replace(id, readReplace(body)));
      case "history": {
        const note = store.history(id, found.n);
        return cbor(encodeNotes(note ? [note] : []));
      }
      case "depart":
        return change(() => store.depart(id, readDeparture(body)));
      case "departing": {
        const { note, roster } = store.departing(id);
        return cbor(message({ note: [note.body, note.signature], roster }));
      }
      case "stay":
        return change(() => store.stay(id, target));
      case "finish":
        return change(() => store.finish(id, target, body.length > 0 ? readNotes(body).pop() : undefined));
      case "arrival":
        return cbor(message({ ...store.arrival(id) }));
      case "activate": {
        const { snapshot, roster } = readActivate(body);
        return change(() => store.activate(id, snapshot, roster));
      }
      case "withdraw":
        return change(() => store.withdraw(id));
    }
  }

  private async read(id: Bytes, after: Bytes | undefined, waitS: number): Promise<Answer> {
    let page = this.store.read(id, after);
    // Nothing can happen between reading and waiting.
    if (waitS > 0 && page.entries.length === 0 && (await this.news(toText(id), Date.now() + waitS * 1000))) {
      page = this.store.read(id, after);
    }
    return cbor(encodePage(page), this.store.usage(id).revision);
  }

  // The relay --------------------------------------------------------------------------------

  private async passOn(
    found: Exclude<Route, { to: "health" | "handoff" | "info" | "transitions" | "recovery" | "vault" }>,
    request: Request,
    from: string,
  ): Promise<Answer> {
    if (String(this.env.RELAY) !== "true") throw new Refused("not_found");
    const { relay } = this;
    if (!("session" in found)) {
      const body = await collect(request, 256);
      const now = Date.now();
      let take: () => Seat;
      if (found.to === "connect") {
        const { join, token, digits } = readOpen(body);
        take = () => relay.open(join, token, digits, random(16), now);
      } else {
        const { join, token } = readJoin(body);
        take = () => relay.join(join, token, now);
      }
      spend(this.db, "calls", from, now);
      const seat = this.write(take);
      this.plan();
      return cbor(encodeSeat(seat));
    }
    const { session, side, n } = found;
    const token = fromText(request.headers.get("kybisis-token") ?? "", 16);
    if (!token) throw new Refused("not_found");
    const check = () => relay.authorize(session, side, token, Date.now());
    // Nobody without a place here gets to send a body.
    check();
    const about = `connect ${toText(session)}`;
    switch (found.to) {
      case "send": {
        const body = await collect(request, MAX_MESSAGE);
        check();
        this.write(() => relay.send(session, side, n, body));
        this.wake(about);
        return DONE;
      }
      case "receive": {
        const until = Date.now() + found.waitS * 1000;
        for (;;) {
          const body = relay.receive(session, side, n);
          if (body) return binary(body);
          if (!(await this.news(about, until))) return { body: null, type: "application/octet-stream" };
          check();
        }
      }
      case "end":
        this.write(() => relay.end(session));
        this.wake(about);
        return DONE;
    }
  }
}

function encodePage(page: Page): Bytes {
  return message({
    entries: page.entries as Value[],
    through: page.through,
    head: page.head,
    snapshot: page.snapshot,
    read_only: page.readOnly,
    moving: page.moving || undefined,
    roster_rev: page.rosterRev,
    receipt: page.receipt,
    tail_count: page.tailCount,
    tail_bytes: String(page.tailBytes),
    snapshot_bytes: String(page.snapshotBytes),
  });
}

function encodeSnapshot(s: Snapshot): Bytes {
  return message({
    through: s.through,
    data_pages: s.dataPages,
    index_pages: s.indexPages,
    bytes: String(s.bytes),
    manifest: s.manifest,
    pinned_until: s.pinnedUntil,
  });
}

const encodeSeat = ({ session, expiresS, locator }: Seat): Bytes =>
  message({ session, expires_s: expiresS, locator });

function failure(error: Error): Refused {
  // Never what the request was about.
  console.error(error.message);
  return new Refused(/SQLITE_FULL|disk is full|storage limit/i.test(error.message) ? "host_disk_full" : "internal");
}

/** Reads a body, up to `max` bytes. */
export async function collect(request: Request, max: number): Promise<Bytes> {
  if (Number(request.headers.get("content-length") ?? 0) > max) throw new Refused("too_large");
  const parts: Bytes[] = [];
  let length = 0;
  if (request.body) {
    const reader = request.body.getReader();
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      length += (value as Bytes).length;
      if (length > max) {
        await reader.cancel();
        throw new Refused("too_large");
      }
      parts.push(value as Bytes);
    }
  }
  const body = new Uint8Array(length);
  let at = 0;
  for (const part of parts) {
    body.set(part, at);
    at += part.length;
  }
  return body;
}
