// The service in `crates/server` and the one in `cloudflare` get the same requests, right and wrong ones in
// random order, and have to give the same answers. New ones on every run; KYBISIS_SEED repeats one.

import assert from "node:assert/strict";
import { cpSync } from "node:fs";
import { createServer, request as ask } from "node:http";
import type { AddressInfo } from "node:net";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import test from "node:test";

import { ed25519 } from "@noble/curves/ed25519.js";
import { sha256 } from "@noble/hashes/sha2.js";

import { compareBytes, concat, toHex, type Bytes } from "../src/bytes.ts";
import { decode, encode, type Value } from "../src/cbor.ts";
import { encodeTransition, sign, successorProof } from "../src/control.ts";
import { pagesRoot } from "../src/envelope.ts";
import { signRequest, toText } from "../src/http.ts";
import {
  encodeAppend, encodeCommit, encodeCreate, encodeNotes, encodeReplace, encodeRoster, encodeSuccessor, encodeUpload,
  type Note,
} from "../src/wire.ts";
import { confirm, newRecovery, readSheet, recover } from "../src/members.ts";
import { Session } from "../src/session.ts";
import { webHost } from "../src/web.ts";
import { cloudflare, put, Server, storage, text } from "./server.ts";

const STEPS = Number(process.env.KYBISIS_STEPS ?? 1500);

/** Cursors contain what each service has chosen at random. */
type Cursor = [Bytes, Bytes];
type Body = Bytes | ((side: 0 | 1) => Bytes);

interface Pages {
  id: Bytes;
  previous: Bytes;
  through: Cursor;
  pages: Map<string, Bytes>;
  reserved: number;
}

interface Vault {
  id: Bytes;
  member: Bytes;
  admin: Bytes;
  create: Bytes;
  cursors: Cursor[];
  snapshots: Bytes[];
  uploads: Pages[];
  ops: { opId: Bytes; after: Cursor; batch: Bytes }[];
  rosterRev: number;
  generation: number;
  source: Vault | undefined;
  note: Note | undefined;
  attempt: Bytes | undefined;
  /** It is cleaned up in the background. Until then a service may still know its keys. */
  isDropped: boolean;
}

function generator(seed: number) {
  let state = seed >>> 0;
  const next = () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let t = Math.imul(state ^ (state >>> 15), state | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 0x100000000;
  };
  const below = (n: number) => Math.floor(next() * n);
  return {
    below,
    chance: (p: number) => next() < p,
    bytes: (n: number) => Uint8Array.from({ length: n }, () => below(256)),
    pick: <T>(list: readonly T[]): T => list[below(list.length)]!,
    /** The last one, mostly. */
    late: <T>(list: readonly T[]): T => list[next() < 0.85 ? list.length - 1 : below(list.length)]!,
  };
}

const message = (fields: Record<string, Value>) => encode(new Map(Object.entries(fields)));

test("both services answer alike", { skip: !cloudflare }, async (t) => {
  const seed = Number(process.env.KYBISIS_SEED ?? Math.floor(Math.random() * 2 ** 31));
  const rand = generator(seed);
  const { bytes, chance, late, pick, below } = rand;
  const servers = await Promise.all([
    Server.start('create = "open"', "", ["*"], undefined, undefined, true),
    Server.start('create = "open"'),
  ]);
  t.after(() => Promise.all(servers.map((s) => s.stop())));
  const origins = servers.map((s) => s.origin);
  const vaults: Vault[] = [];
  const seen = new Map<string, number>();
  let trail: string[] = [];

  /** Signs and sends to both, and returns the answer they agree on. */
  async function call(
    vault: Vault, role: "member" | "admin", method: string, rest: string | ((side: 0 | 1) => string), body?: Body,
  ): Promise<{ status: number; content: Map<string, Value> | undefined; raw: [Bytes, Bytes] }> {
    const hasBody = method === "POST" || method === "PUT";
    // Now and then something about the request itself is wrong, in the same way for both.
    const wrong = chance(0.03) ? pick(["key", "role", "digest", "path", "old", "long", "field", "cut"]) : undefined;
    const nonce = bytes(16);
    const ask = async (side: 0 | 1) => {
      const path = `/v1/vaults/${toText(vault.id)}${typeof rest === "string" ? rest : rest(side)}`;
      let content = hasBody ? (typeof body === "function" ? body(side) : (body ?? new Uint8Array(0))) : undefined;
      // Pages are no maps.
      if (wrong === "field" && content?.length && !path.includes("/pages/")) {
        const map = decode(content);
        if (map instanceof Map) content = encode(map.set("more", 1));
      }
      if (wrong === "cut" && content?.length) content = content.slice(0, -1);
      const now = Math.floor(Date.now() / 1000) - (wrong === "old" ? 500 : 0);
      const headers = signRequest((role === "admin") === (wrong !== "key") ? vault.admin : vault.member, {
        method,
        uri: origins[side] + path + (wrong === "path" ? "x" : ""),
        created: now,
        expires: now + (wrong === "long" ? 301 : 60),
        nonce,
        role: wrong === "role" ? (role === "admin" ? "member" : "admin") : role,
        ...(content && { body: content }),
      });
      if (wrong === "digest" && content) content = concat(content, new Uint8Array(1));
      const send = () => fetch(origins[side] + path, { method, headers, ...(content && { body: content as BodyInit }) });
      // A service that refuses a large body may close the connection before all of it was sent. A small request
      // that comes next on that connection was not read, and goes out again.
      const answer = await send().catch(() => (content && content.length > 65_536 ? undefined : send()));
      if (!answer) return undefined;
      return {
        status: answer.status,
        raw: new Uint8Array(await answer.arrayBuffer()),
        policy: answer.headers.get("kybisis-policy"),
      };
    };
    const answers = await Promise.all([ask(0), ask(1)]);
    const [a, b] = answers;
    if (!a || !b) {
      const status = (a ?? b)?.status ?? 413;
      assert.ok(status >= 400, `seed ${seed}: only one service refused a large ${method}`);
      return { status, content: undefined, raw: [new Uint8Array(0), new Uint8Array(0)] };
    }
    let content: Map<string, Value> | undefined;
    const shape = (raw: Bytes, isFirst: boolean): string => {
      if (raw.length === 0) return "";
      let value: Value;
      try {
        value = decode(raw);
      } catch {
        return toHex(sha256(raw));
      }
      if (isFirst && value instanceof Map) content = value;
      return JSON.stringify(value, (key, v: unknown) => {
        if (key === "pinned_until") return "later";
        if (v instanceof Uint8Array) {
          // The random half of a cursor.
          return CURSORS.has(key) ? toHex(v.subarray(0, 8)) : toHex(v.length > 64 ? sha256(v) : v);
        }
        if (v instanceof Map) return Object.fromEntries([...v].sort(([x], [y]) => (x < y ? -1 : 1)));
        if (key === "entries") {
          return (v as Bytes[][]).map(([at, op, batch]) => [toHex(at!.subarray(0, 8)), toHex(op!), toHex(sha256(batch!))]);
        }
        return v;
      });
    };
    const said = `${method} ${(typeof rest === "string" ? rest : rest(0)).replace(/[\w-]{22}/g, "…")}`;
    const line = `${said} ${role}${wrong ? ` (wrong ${wrong})` : ""} → ${a.status} ${b.status}`;
    trail.push(line);
    trail = trail.slice(-15);
    if (vault.isDropped) {
      assert.ok(a.status === b.status || (a.status >= 400 && b.status >= 400), `seed ${seed}\n${trail.join("\n")}`);
      return { status: a.status, content: undefined, raw: [a.raw, b.raw] };
    }
    const [left, right] = [shape(a.raw, true), shape(b.raw, false)];
    assert.deepEqual([b.status, right, b.policy], [a.status, left, a.policy], `seed ${seed}\n${trail.join("\n")}`);
    const outcome = `${said.replace(/\d+/g, "0").replace(/\?.*/, "?")} ${a.status} ${String(content?.get("error") ?? "")}`;
    seen.set(outcome, (seen.get(outcome) ?? 0) + 1);
    return { status: a.status, content, raw: [a.raw, b.raw] };
  }
  const CURSORS = new Set(["through", "head"]);

  function fresh(source?: Vault): Vault {
    const [member, admin, first] = [bytes(32), bytes(32), concat(new Uint8Array(8), bytes(8))];
    const snapshot = bytes(16);
    const create = encodeCreate({
      adminPub: ed25519.getPublicKey(admin),
      memberPub: ed25519.getPublicKey(member),
      cursor: first,
      snapshot,
      manifest: bytes(40 + below(100)),
      roster: source ? new Uint8Array(0) : bytes(50),
    });
    return {
      id: concat(new Uint8Array(4), bytes(12)), member, admin, create,
      cursors: [[first, first]], snapshots: [snapshot], uploads: [], ops: [],
      rosterRev: source ? 0 : 1, generation: source ? source.generation + 1 : 0, source, note: undefined, attempt: undefined, isDropped: false,
    };
  }

  function learn(vault: Vault, raw: [Bytes, Bytes]) {
    const [a, b] = raw.map((r) => (decode(r) as Map<string, Value>).get("entries") as Bytes[][]) as [Bytes[][], Bytes[][]];
    a.forEach(([at], i) => {
      if (!vault.cursors.some(([known]) => compareBytes(known, at!) === 0)) vault.cursors.push([at!, b[i]![0]!]);
    });
  }

  function noteFrom(source: Vault, successor: Vault, opId: Bytes, origin?: string): Note {
    const body = encodeTransition({
      source: source.id,
      successor: successor.id,
      generation: origin ? 0 : chance(0.05) ? source.generation : source.generation + 1,
      opId,
      adminPub: ed25519.getPublicKey(successor.admin),
      memberPub: ed25519.getPublicKey(successor.member),
      grants: [[bytes(32), bytes(60)]],
      ...(origin && { origin }),
    });
    return { body, signature: sign(chance(0.05) ? source.member : source.admin, "transition", body) };
  }

  function dropOthers(source: Vault, next?: Vault) {
    for (const w of vaults) if (w.source === source && w !== next) w.isDropped = true;
  }

  const recovery = () => (chance(0.5) ? { lookup: bytes(16), note: bytes(chance(0.1) ? 1025 : 80) } : undefined);

  /** Everything that can be asked about a vault. */
  const actions: ((v: Vault) => Promise<unknown>)[] = [
    async (v) => {
      const at = late(v.cursors);
      const { status, raw } = await call(v, "member", "GET", (side) => `?after=${toText(at[side])}`);
      if (status === 200) learn(v, raw);
    },
    (v) => call(v, "member", "GET", ""),
    ...Array.from({ length: 5 }, () => async (v: Vault) => {
      const old = v.ops.length > 0 && chance(0.15) ? pick(v.ops) : undefined;
      const size = chance(0.02) ? 262_145 : chance(0.2) ? 100_000 + below(162_000) : 1 + below(300);
      const batch = old && chance(0.7) ? old.batch : chance(0.02) ? new Uint8Array(0) : new Uint8Array(size).fill(below(256));
      const op = { opId: old?.opId ?? bytes(16), after: old?.after ?? late(v.cursors), batch };
      const { status, raw } = await call(v, "member", "POST", "/log", (side) => encodeAppend(op.after[side], op.opId, batch));
      if (status !== 200) return;
      learn(v, raw);
      if (!old) v.ops.push(op);
    }),
    (v) => call(v, "member", "GET", "/usage"),
    (v) => call(v, "admin", "POST", "/confirm"),
    (v) => call(v, "member", "GET", `/snapshots/${toText(late(v.snapshots))}`),
    (v) => call(v, "member", "POST", `/snapshots/${toText(late(v.snapshots))}/pin`),
    (v) => call(v, "member", "GET", `/snapshots/${toText(late(v.snapshots))}/pages/${pick(["data", "index", "other"])}/${below(3)}`),
    ...Array.from({ length: 2 }, () => async (v: Vault) => {
      const again = v.uploads.length > 0 && chance(0.2) ? pick(v.uploads) : undefined;
      const upload = again ?? {
        id: bytes(16), previous: late(v.snapshots), through: late(v.cursors), pages: new Map<string, Bytes>(),
        reserved: chance(0.05) ? 2_000_000 : 2000 + below(400_000),
      };
      const { status } = await call(v, "member", "POST", "/uploads", (side) =>
        encodeUpload({ snapshot: upload.id, previous: upload.previous, through: upload.through[side], bytes: upload.reserved }),
      );
      if (status === 200 && !again) v.uploads.push(upload);
    }),
    ...Array.from({ length: 4 }, () => async (v: Vault) => {
      if (v.uploads.length === 0) return;
      const upload = late(v.uploads);
      const [kind, n] = [chance(0.9) ? "data" : "index", chance(0.9) ? upload.pages.size : below(4)];
      const page = new Uint8Array(chance(0.03) ? 262_145 : 1 + below(500)).fill(below(256));
      const { status } = await call(v, "member", "PUT", `/uploads/${toText(upload.id)}/pages/${kind}/${n}`, page);
      if (status === 200) upload.pages.set(`${kind} ${n}`, page);
    }),
    ...Array.from({ length: 3 }, () => async (v: Vault) => {
      if (v.uploads.length === 0) return;
      const upload = late(v.uploads);
      const digests: Bytes[] = [];
      for (let n = 0; upload.pages.has(`data ${n}`); n++) digests.push(sha256(upload.pages.get(`data ${n}`)!));
      const root = chance(0.05) ? bytes(32) : pagesRoot(digests, []);
      const { status } = await call(
        v, "member", "POST", `/uploads/${toText(upload.id)}/commit`, encodeCommit(digests.length, root, bytes(100)),
      );
      if (status !== 200) return;
      v.uploads = v.uploads.filter((u) => u !== upload);
      v.snapshots.push(upload.id);
    }),
    async (v) => {
      if (v.uploads.length === 0) return;
      const upload = pick(v.uploads);
      const { status } = await call(v, "member", "DELETE", `/uploads/${toText(upload.id)}`);
      if (status === 200) v.uploads = v.uploads.filter((u) => u !== upload);
    },
    (v) => call(v, "member", "GET", "/roster"),
    async (v) => {
      const revision = v.rosterRev + (chance(0.9) ? 1 : below(3));
      const roster = chance(0.03) ? new Uint8Array(65_537) : bytes(60);
      const { status } = await call(v, "admin", "PUT", "/roster", encodeRoster({ revision, roster, recovery: recovery() }));
      if (status === 200) v.rosterRev = revision;
    },
    (v) => call(v, "member", "GET", `/history/${below(3)}`),
    async (v) => {
      const next = fresh(v);
      const proof = successorProof(chance(0.05) ? next.member : next.admin, v.id, next.id, next.create);
      const body = encodeSuccessor(next.id, next.create, proof);
      const { status } = await call(v, "admin", "POST", "/successors", body);
      if (status !== 200) return;
      vaults.push(next);
      if (chance(0.3)) await call(v, "admin", "POST", "/successors", body);
    },
    async (v) => {
      const next = vaults.find((w) => w.source === v && !w.rosterRev);
      if (!next) return;
      const note = noteFrom(v, next, bytes(16));
      const [head, rosterRev, snapshot] = [late(v.cursors), chance(0.95) ? v.rosterRev : 99, late(next.snapshots)];
      const [roster, sheet] = [{ revision: 0, roster: bytes(60), recovery: recovery() }, chance(0.03)];
      const body = (side: 0 | 1) => encodeReplace({ head: sheet ? undefined : head[side], rosterRev, roster, snapshot, note });
      const { status } = await call(v, "admin", "POST", "/replace", body);
      if (status !== 200) return;
      dropOthers(v, next);
      next.rosterRev = rosterRev + 1;
      await call(v, "admin", "POST", "/replace", body);
    },
    async (v) => {
      const to = fresh();
      v.attempt = v.note && chance(0.5) ? v.attempt! : bytes(16);
      v.note = noteFrom(v, to, v.attempt, "https://other.example");
      const [note, head, roster] = [v.note, late(v.cursors), bytes(60)];
      await call(v, "admin", "POST", "/move", (side) =>
        message({ head: head[side], roster_rev: v.rosterRev, note: [note.body, note.signature], roster }),
      );
    },
    (v) => call(v, "admin", "GET", "/move"),
    async (v) => v.attempt && call(v, "admin", "DELETE", `/move/${toText(v.attempt)}`),
    async (v) => {
      if (!v.attempt || !v.note || chance(0.6)) return;
      const notes = chance(0.5) ? encodeNotes([v.note]) : undefined;
      if ((await call(v, "admin", "POST", `/move/${toText(v.attempt)}/finish`, notes)).status === 200) dropOthers(v);
    },
    (v) => call(v, "admin", "GET", "/arrival"),
    async (v) => {
      const body = message({ snapshot: late(v.snapshots), roster: bytes(60) });
      // Uploads that were under way are dropped, and cleaned up at a time of each service's own.
      if ((await call(v, "admin", "POST", "/arrival/activate", body)).status === 200) v.uploads = [];
    },
    async (v) => {
      if (chance(0.3)) v.isDropped ||= (await call(v, "admin", "DELETE", "/arrival")).status === 200;
    },
    async (v) => {
      if (v.note && chance(0.2) && (await both("POST", "/v1/transitions", encodeNotes([v.note]))) === 200) dropOthers(v);
    },
    async (v) => !v.isDropped && !v.source && call(v, "admin", "POST", "", chance(0.8) ? v.create : fresh().create),
  ];

  /** Without a signature. */
  async function both(method: string, path: string, body?: Bytes) {
    const [a, b] = await Promise.all(origins.map(async (origin) => {
      const answer = await fetch(origin + path, { method, ...(body && { body: body as BodyInit }) });
      return [answer.status, toHex(new Uint8Array(await answer.arrayBuffer()))];
    }));
    assert.deepEqual(b, a, `seed ${seed}: ${method} ${path}`);
    return a![0];
  }

  // One address may make ten vaults at once. Trying an eleventh is part of the test.
  const announced = 3;
  const starts = Array.from({ length: 11 }, () => fresh());
  for (const [n, vault] of starts.entries()) {
    const isArrival = n < announced;
    if (isArrival) {
      const map = decode(vault.create) as Map<string, Value>;
      vault.create = encode(map.set("roster", new Uint8Array(0)));
      vault.rosterRev = 0;
    }
    const { status } = await call(vault, "admin", "POST", isArrival ? "/arrival" : "", vault.create);
    if (status === 200) vaults.push(vault);
  }
  for (const path of ["/", "/v1", "/v1/vaults", "/v1/vaults/x", "/v1/recovery/0/x", "/v1/recovery/0/AAAAAAAAAAAAAAAAAAAAAA", "/c", "/healthz"]) {
    if (path !== "/" && path !== "/v1") await both("GET", path);
  }
  const begun = Date.now();
  for (let n = 0; n < STEPS && Date.now() - begun < 60_000; n++) await pick(actions)(chance(0.6) ? late(vaults) : pick(vaults));
  if (process.env.KYBISIS_SEED) console.log([...seen].sort().map(([k, v]) => `${v} ${k}`).join("\n"));
  const kinds = new Set([...seen.keys()].map((k) => k.split(" ").at(-1)));
  t.diagnostic(`seed ${seed}: ${[...seen.values()].reduce((a, b) => a + b, 0)} answers of ${seen.size} kinds, errors: ${[...kinds].join(" ")}`);
  assert.ok(seen.size > 60, `only ${seen.size} kinds of answers`);
});

test("a copy of one service brings its vaults to the other", { skip: !cloudflare }, async (t) => {
  // The address stays, as with a domain of one's own.
  const ports: number[] = [];
  let current = 0;
  const way = createServer((request, answer) => {
    const { method, headers, url: path } = request;
    const there = ask({ host: "127.0.0.1", port: ports[current]!, method, headers, path }, (response) => {
      answer.writeHead(response.statusCode!, response.headers);
      response.pipe(answer);
    });
    there.on("error", () => request.socket.destroy());
    request.pipe(there);
  });
  await new Promise<void>((resolve) => way.listen(0, "127.0.0.1", resolve));
  const origin = `http://127.0.0.1:${(way.address() as AddressInfo).port}`;
  const servers: Server[] = [];
  t.after(async () => {
    way.closeAllConnections();
    way.close();
    await Promise.all(servers.map((s) => s.stop()));
  });
  for (const isOwn of [false, true]) {
    current = servers.length;
    servers.push(await Server.start('create = "key"', "", ["*"], origin, (port) => ports.push(port), isOwn));
  }
  current = 0;
  const a = await servers[0]!.create("a");
  const b = await servers[0]!.add(a, "b");
  // Large enough to end up in a snapshot, too.
  for (let n = 0; n < 12; n++) await put(a, `long ${n}`, "x".repeat(30_000));
  await put(a, "1", "on Cloudflare");
  await a.sync();
  await b.sync();
  const { link } = await newRecovery(a);

  for (const [n, where] of ["on an own server", "back again"].entries()) {
    const made = (await servers[current]!.command("backup", join(servers[current]!.dir, `copy ${n}`))).trim();
    await put(b, "2", `after the copy, ${where}`);
    assert.equal(await b.sync(), "current");
    current = 1 - current;
    await servers[current]!.pause();
    await servers[current]!.command("restore", "--from", made);
    await servers[current]!.resume();
    assert.equal(await b.sync(), "read only");
    assert.equal(await confirm(a), "current");
    for (const session of [b, a]) assert.equal(await session.sync(), "current");
    assert.equal(text(a, "1"), "on Cloudflare");
    assert.equal(text(a, "2"), `after the copy, ${where}`);
    assert.equal(text(a, "long 11"), "x".repeat(30_000));
  }
  const c = await Session.open(webHost, storage()(), "test");
  await recover(c, readSheet(link), "c");
  assert.equal(await c.sync(), "current");
  assert.equal(text(c, "2"), "after the copy, back again");
});

test("both services refuse the same damaged copies, and lose nothing by that", { skip: !cloudflare }, async (t) => {
  const own = await Server.start('create = "key"', "", ["*"], undefined, undefined, true);
  const local = await Server.start('create = "key"', "", ["*"]);
  t.after(() => Promise.all([own.stop(), local.stop()]));
  const a = await local.create("a");
  await a.sync();
  // Enough for a snapshot and something after it.
  for (let n = 0; n < 12; n++) await put(a, `long ${n}`, "x".repeat(30_000));
  await a.sync();
  for (let n = 0; n < 3; n++) {
    await put(a, `short ${n}`, "x");
    await a.sync();
  }
  const good = (await local.command("backup", join(local.dir, "good"))).trim();
  const damages: Record<string, string> = {
    "no log entry": "DELETE FROM log WHERE n = (SELECT max(n) FROM log)",
    "a shorter log entry": "UPDATE log SET body = substr(body, 2) WHERE n = (SELECT max(n) FROM log)",
    "no page": "DELETE FROM pages WHERE pid = (SELECT max(p.pid) FROM pages p JOIN images i USING (iid) WHERE i.phase = 'active')",
    "no active snapshot": "UPDATE images SET phase = 'dropped' WHERE phase = 'active'",
    "a wrong position": "UPDATE vaults SET seq = seq + 1",
    "a wrong count": "UPDATE vaults SET tail_count = tail_count + 1",
    "closed by nothing": "UPDATE vaults SET state = 'closed'",
    "rows without a vault": "DELETE FROM vaults",
  };
  const states = async () => [await local.command("status"), await own.command("status")];
  // What would be lost.
  await (await local.create("b")).sync();
  await (await own.create("c")).sync();
  const before = await states();
  const restore = async (from: string) => {
    const results = [];
    results.push(await local.command("restore", "--from", from).then(() => "", String));
    await own.pause();
    results.push(await own.command("restore", "--from", from).then(() => "", String));
    await own.resume();
    return results;
  };
  for (const [what, damage] of Object.entries(damages)) {
    const copy = join(local.dir, what.replaceAll(" ", "-"));
    cpSync(good, copy, { recursive: true });
    const db = new DatabaseSync(join(copy, "cell-0.db"), { enableForeignKeyConstraints: false });
    assert.ok(Number(db.prepare(damage).run().changes) > 0, what);
    db.close();
    const [here, there] = await restore(copy);
    assert.match(here!, /no usable copy: (vault \S+: |.*FOREIGN KEY)/, what);
    assert.match(there!, /the backup is damaged: /, what);
    assert.deepEqual((await states()).map((s) => s.match(/^.*vaults.*$/gm)), before.map((s) => s.match(/^.*vaults.*$/gm)), what);
  }

  // Many rows are no damage.
  const many = join(local.dir, "many");
  cpSync(good, many, { recursive: true });
  const db = new DatabaseSync(join(many, "cell-0.db"));
  db.exec(`WITH RECURSIVE n(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM n WHERE n < 70000)
    INSERT INTO receipts SELECT (SELECT min(vid) FROM vaults), randomblob(16), randomblob(32), 4102444800000 FROM n`);
  db.close();
  assert.deepEqual(await restore(many), ["", ""]);
  for (const status of await states()) assert.match(status, /^vaults +1$/m);
});
