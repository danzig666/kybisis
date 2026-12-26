// Runs the shared fixtures. Used by the tests and by the probe that runs inside browsers, web
// views, TVs and userscript managers.

import { ed25519 } from "@noble/curves/ed25519.js";
import { sha256 } from "@noble/hashes/sha2.js";

import { fromHex, toHex, type Bytes } from "./bytes.ts";
import { decode, encode, type Value } from "./cbor.ts";
import * as connect from "./connect.ts";
import * as control from "./control.ts";
import * as recovery from "./recovery.ts";
import {
  EditError,
  fromValue as changeFromValue,
  Replica,
  toValue as changeToValue,
  View,
  type Change,
} from "./replica.ts";
import * as spake2 from "./spake2.ts";
import * as sync from "./sync.ts";
import * as env from "./envelope.ts";
import { acceptPsk, openFrom, publicKey, sealTo, startPsk } from "./hpke.ts";
import { signRequest, toText } from "./http.ts";
import { fromValue, merge, toValue, type RecordState } from "./record.ts";

export interface Fixtures {
  cbor: any;
  merge: any;
  crypto: any;
  http: any;
  control: any;
  connect: any;
  recovery: any;
  spake2: any;
  replica: any;
  sync: any;
}

type Typed = [string, any?];

function untyped([type, content]: Typed): Value {
  switch (type) {
    case "null":
      return null;
    case "bool":
    case "text":
      return content;
    case "int":
      return Number(content);
    case "float":
      return new DataView(fromHex(content).buffer as ArrayBuffer).getFloat64(0);
    case "bytes":
      return fromHex(content);
    case "array":
      return content.map(untyped);
    case "map":
      return new Map(content.map(([k, v]: [string, Typed]) => [k, untyped(v)]));
    default:
      throw new Error(`unknown type ${type}`);
  }
}

/** Returns how many checks passed, and a line for each that did not. */
export function runFixtures(fixtures: Fixtures): { passed: number; failed: string[] } {
  let passed = 0;
  const failed: string[] = [];
  const equal = (name: string, got: unknown, want: unknown) => {
    if (got === want) passed++;
    else failed.push(`${name}: got ${got}, want ${want}`);
  };
  const attempt = (name: string, run: () => void) => {
    try {
      run();
    } catch (error) {
      failed.push(`${name}: ${error}`);
    }
  };

  for (const { value, hex } of fixtures.cbor.valid) {
    attempt(`cbor ${hex}`, () => {
      equal(`encode ${hex}`, toHex(encode(untyped(value))), hex);
      equal(`decode ${hex}`, toHex(encode(decode(fromHex(hex)))), hex);
    });
  }
  for (const { why, hex } of fixtures.cbor.invalid) {
    let refused = false;
    try {
      decode(fromHex(hex));
    } catch {
      refused = true;
    }
    equal(`refuses ${why}`, refused, true);
  }

  for (const { name, inputs, result } of fixtures.merge) {
    attempt(name, () => {
      const states: RecordState[] = inputs.map((h: string) => fromValue(decode(fromHex(h))));
      const nothing: RecordState = { vector: new Map(), fields: undefined };
      const run = (list: RecordState[]) => toHex(encode(toValue(list.reduce(merge, nothing))));
      equal(name, run(states), result);
      equal(`${name}, reversed`, run([...states].reverse()), result);
      equal(`${name}, repeated`, run([...states, ...states]), result);
    });
  }

  const { keys, vault, envelopes, padding, pages_root: pages } = fixtures.crypto;
  const adminSecret = fromHex(keys.admin_secret);
  const memberSecret = env.deriveMember(adminSecret);
  const member = env.deriveKeys(memberSecret);
  const admin = env.deriveAdmin(adminSecret);
  equal("member secret", toHex(memberSecret), keys.member_secret);
  equal("member key", toHex(member.memberPub), keys.member_pub);
  equal("admin key", toHex(admin.adminPub), keys.admin_pub);
  equal("data key", toHex(member.dataKey), keys.data_key);

  const snapshot = new Uint8Array(16).fill(0x5a);
  const kinds: Record<string, env.Kind> = {
    batch: { batch: new Uint8Array(16).fill(0x0f) },
    manifest: { manifest: snapshot },
    "data page": { page: snapshot, kind: "data", number: 3 },
    "index page": { page: snapshot, kind: "index", number: 0 },
    roster: { roster: 300 },
  };
  for (const e of envelopes) {
    attempt(e.name, () => {
      const context = env.aad(fromHex(vault.id), 7, kinds[e.name]!);
      equal(`${e.name} context`, toHex(context), e.aad);
      const payload: Bytes = new Uint8Array(e.payload_length).map((_, i) => i % 251);
      const sealed = env.seal(member.dataKey, context, fromHex(e.nonce), payload, 1 << 18);
      equal(`${e.name} length`, sealed.length, e.envelope_length);
      equal(`${e.name} envelope`, toHex(sha256(sealed)), e.envelope_sha256);
      if (e.envelope) equal(`${e.name} bytes`, toHex(sealed), e.envelope);
      equal(`${e.name} opens`, toHex(env.open(member.dataKey, context, sealed)), toHex(payload));
      sealed[30]! ^= 1;
      let refused = false;
      try {
        env.open(member.dataKey, context, sealed);
      } catch {
        refused = true;
      }
      equal(`${e.name} altered`, refused, true);
    });
  }
  for (const [framed, padded] of padding.framed_to_padded) {
    equal(`padding ${framed}`, env.paddedLength(framed, padding.budget), padded);
  }
  equal("pages root", toHex(env.pagesRoot(pages.data.map(fromHex), pages.index.map(fromHex))), pages.root);
  equal("empty pages root", toHex(env.pagesRoot([], [])), pages.root_of_nothing);

  const message = new Uint8Array(100).fill(7);
  const signature = ed25519.sign(message, member.memberSeed);
  equal("signature", ed25519.verify(signature, message, member.memberPub), true);
  message[0] = 8;
  equal("altered signature", ed25519.verify(signature, message, member.memberPub), false);

  for (const r of fixtures.http.requests) {
    attempt(`${r.method} ${r.uri}`, () => {
      const headers = signRequest(r.role === "admin" ? admin.adminSeed : member.memberSeed, {
        method: r.method,
        uri: r.uri,
        ...(r.body === null ? {} : { body: fromHex(r.body) }),
        created: r.created,
        expires: r.expires,
        nonce: fromHex(r.nonce),
        role: r.role,
      });
      equal(`${r.method} digest`, headers["content-digest"] ?? null, r["content-digest"]);
      equal(`${r.method} input`, headers["signature-input"], r["signature-input"]);
      equal(`${r.method} signature`, headers["signature"], r["signature"]);
    });
  }
  for (const { name, value, hex } of fixtures.http.messages) {
    attempt(name, () => equal(name, toHex(encode(untyped(value))), hex));
  }
  attempt("HPKE", () => hpkeExample(equal));
  attempt("replacement", () => replacement(fixtures.control, equal));
  attempt("connecting", () => exchange(fixtures.connect, equal));
  attempt("the examples of RFC 9382", () => spake2Examples(fixtures.spake2, equal));
  attempt("replicas", () => {
    for (const history of fixtures.replica) equal(`history ${history.seed}`, replay(history), undefined);
  });
  attempt("exchanges", () => {
    for (const exchange of fixtures.sync) equal(`exchange ${exchange.seed}`, replayExchange(exchange), undefined);
  });
  attempt("recovery", () => recover(fixtures.recovery, equal));
  return { passed, failed };
}

type Equal = (name: string, got: unknown, want: unknown) => void;

const throws = (run: () => unknown) => {
  try {
    run();
    return false;
  } catch {
    return true;
  }
};

/** RFC 9180, appendix A.2.1, sequence number 0. */
function hpkeExample(equal: Equal) {
  const secret = fromHex("8057991eef8f1f1af18f4a9491d16a1ce333f695d4db8e38da75975c4478e0fb");
  const recipient = "4310ee97d88cc1f088a5576c77ab0cf5c3ac797f3d95139c6c84b5429c59662a";
  const info = fromHex("4f6465206f6e2061204772656369616e2055726e");
  const plaintext = fromHex("4265617574792069732074727574682c20747275746820626561757479");
  const random = fromHex("909a9b35d3dc4713a5e72a4da274b55d3d3821a37e5d099e74a647db583a904b");
  const aad = fromHex("436f756e742d30");
  const expected =
    "1afa08d3dec047a643885163f1180476fa7ddb54c6a8029ea33f95796bf2ac4a" +
    "1c5250d8034ec2b784ba2cfd69dbdb8af406cfe3ff938e131f0def8c8b60b4db21993c62ce81883d2dd1b51a28";
  equal("HPKE recipient", toHex(publicKey(secret)), recipient);
  const sealed = sealTo(fromHex(recipient), info, plaintext, random, aad);
  equal("HPKE sealed", toHex(sealed), expected);
  equal("HPKE opened", toHex(openFrom(secret, info, sealed, aad)), toHex(plaintext));
  equal("HPKE other context", throws(() => openFrom(secret, aad, sealed, aad)), true);
  sealed[40]! ^= 1;
  equal("HPKE altered", throws(() => openFrom(secret, info, sealed, aad)), true);
  for (const weak of [0, 1]) {
    const key = new Uint8Array(32);
    key[0] = weak;
    equal(`HPKE key ${weak}`, throws(() => sealTo(key, info, plaintext, random)), true);
  }
}

/** RFC 9180, appendix A.2.2. */
function pskExample(equal: Equal) {
  const psk = {
    key: fromHex("0247fd33b913760fa1fa51e1892d9f307fbe65eb171e8132c2af18555a738b82"),
    id: fromHex("456e6e796e20447572696e206172616e204d6f726961"),
  };
  const recipient = "13640af826b722fc04feaa4de2f28fbd5ecc03623b317834e7ff4120dbe73062";
  const secret = fromHex("77d114e0212be51cb1d76fa99dd41cfd4d0166b08caa09074430a6c59ef17879");
  const info = fromHex("4f6465206f6e2061204772656369616e2055726e");
  const random = fromHex("35706a0b09fb26fb45c39c2f5079c709c7cf98e43afa973f14d88ece7e29c2e3");
  const enc = "2261299c3f40a9afc133b969a97f05e95be2c514e54f3de26cbe5644ac735b04";
  const exported = "ad40e3ae14f21c99bfdebc20ae14ab86f4ca2dc9a4799d200f43a25f99fa78ae";
  const use = fromHex("54657374436f6e74657874");
  const sender = startPsk(fromHex(recipient), info, psk, random);
  equal("HPKE PSK recipient", toHex(publicKey(secret)), recipient);
  equal("HPKE PSK enc", toHex(sender.enc), enc);
  equal("HPKE PSK sender", toHex(sender.export(use, 32)), exported);
  equal("HPKE PSK recipient's side", toHex(acceptPsk(secret, sender.enc, info, psk)(use, 32)), exported);
}

/** A TV lets a laptop in. Both sides are played, and every message has to come out the same. */
function exchange(f: any, equal: Equal) {
  pskExample(equal);
  const device = (d: any, holds: connect.Holding): connect.Introduction => ({
    app: d.app,
    name: d.name,
    deliveryPub: fromHex(d.delivery_pub),
    holds,
  });
  const vault = fromHex(f.vault);
  const tv = device(f.display, { vault, generation: f.generation, gives: f.gives });
  const laptop = device(f.reader, connect.PERSONAL);
  const shown = connect.display(
    fromHex(f.secret),
    fromHex(f.display_secret_key),
    fromHex(f.display_nonce),
    tv,
  );
  equal("code", toText(shown.code), f.code);
  equal("join", toHex(connect.joinId(shown.code)), f.join);
  const [nonce, random] = [fromHex(f.reader_nonce), fromHex(f.reader_random)];
  const reader = connect.reader(shown.code, nonce, random, laptop);
  equal("hello", toHex(reader.hello), f.from_reader[0]);
  const answered = shown.answer(reader.hello);
  equal("reply", toHex(answered.reply), f.from_display[0]);
  const { meeting: right, open } = reader.meet(answered.reply);
  equal("open", toHex(open), f.from_reader[1]);
  const left = answered.meet(open);
  equal("display's value", left.value, f.value);
  equal("reader's value", right.value, f.value);
  equal("names", `${right.other.name}, ${left.other.name}`, `${tv.name}, ${laptop.name}`);
  equal("plans", JSON.stringify([left.plan(), right.plan()]), '[{"give":false},{"take":false}]');

  const granted: connect.Granted = {
    origin: f.granted.origin,
    vault,
    generation: f.generation,
    adminPub: fromHex(f.granted.admin_pub),
    access: { secret: fromHex(f.granted.secret), isAdmin: f.gives },
  };
  const displayYes = left.confirm();
  equal("display's yes", toHex(displayYes), f.from_display[1]);
  equal("grant before both agreed", throws(() => left.grant(granted)), true);
  const readerYes = right.confirm();
  equal("reader's yes", toHex(readerYes), f.from_reader[2]);
  left.receive(readerYes);
  right.receive(displayYes);
  const grant = left.grant(granted);
  equal("grant", toHex(grant), f.from_display[2]);
  const received = right.receive(grant);
  const secret = received.kind === "grant" ? toHex(received.granted.access.secret) : "";
  equal("granted", secret, f.granted.secret);
  equal("done", toHex(right.done()), f.from_reader[3]);
  equal("repeated message", throws(() => right.receive(grant)), true);

  // The relay knows the public part of the code at most.
  const guess = shown.code.slice();
  guess.fill(0, 0, 32);
  const forged = connect.reader(guess, nonce, random, laptop).hello;
  equal("reader without the secret", throws(() => shown.answer(forged)), true);
  const map = (entries: Record<string, Value>) => toHex(encode(new Map(Object.entries(entries))));
  const token = new Uint8Array(16).fill(0x1a);
  const join = connect.joinId(shown.code);
  equal("open request", map({ join, token, digits: true }), f.open_request);
  equal("join request", map({ join, token }), f.join_request);
  const session = new Uint8Array(16).fill(0x1b);
  equal("join answer", map({ session, expires_s: 600 }), f.join_answer);

  const held = (n: number, gives: boolean | null) => ({ vault: new Uint8Array(16).fill(n), generation: 0, gives });
  const holdings: Record<string, connect.Holding> = {
    nothing: null,
    "could 1": 1,
    "could 2": 2,
    "member of a": held(1, null),
    "administrator of a, gives member": held(1, false),
    "administrator of a, gives administrator": held(1, true),
    "administrator of b, gives member": held(2, false),
  };
  const named = (plan: connect.Plan) => {
    if (typeof plan === "string") return plan;
    if ("give" in plan && plan.makes) return "found";
    const [what, isAdmin] = "give" in plan ? ["give", plan.give] : ["take", plan.take];
    return `${what} ${isAdmin ? "administrator" : "member"}`;
  };
  equal("number of plans", f.plans.length, 49);
  for (const [display, reader, shows, reads] of f.plans) {
    const [a, b] = [device(f.reader, holdings[display]!), device(f.reader, holdings[reader]!)];
    equal(`plan: ${display}, ${reader}`, named(connect.plan(a, b, false)), shows);
    equal(`plan: ${reader}, ${display}`, named(connect.plan(b, a, true)), reads);
  }

  const d = f.digits;
  const nonces = [fromHex(f.reader_nonce), fromHex(f.display_nonce)] as const;
  const typing = (digits: string) => connect.digitReader(digits, fromHex(d.reader_random), nonces[0], laptop);
  const showing = () => connect.digitDisplay(d.shown, fromHex(d.display_random), nonces[1], tv);
  const [types, shows] = [typing(d.shown), showing()];
  equal("reader's point", toHex(types.point), d.from_reader[0]);
  const doubting = shows.answer(types.point);
  equal("display's point", toHex(doubting.point), d.from_display[0]);
  const proving = types.prove(doubting.point);
  equal("reader's proof", toHex(proving.proof), d.from_reader[1]);
  equal("a second reader", throws(() => shows.answer(types.point)), true);
  const proved = doubting.check(proving.proof);
  equal("display's proof", toHex(proved.proof), d.from_display[1]);
  const second = proving.introduce(proved.proof);
  equal("typed hello", toHex(second.hello), d.from_reader[2]);
  const responded = proved.answer(second.hello);
  equal("typed reply", toHex(responded.reply), d.from_display[2]);
  const met = second.meet(responded.reply);
  equal("typed open", toHex(met.open), d.from_reader[3]);
  equal("typed values", `${met.meeting.value}, ${responded.meet(met.open).value}`, `${d.value}, ${d.value}`);
  const other = d.shown.replace(/.$/, (last: string) => (last === "0" ? "1" : "0"));
  const slip = typing(other);
  const doubts = showing().answer(slip.point);
  equal("wrong digits", throws(() => doubts.check(slip.prove(doubts.point).proof)), true);
  equal("a second proof", throws(() => doubts.check(proving.proof)), true);
  const echoed = typing(d.shown).prove(doubting.point);
  equal("a proof sent back", throws(() => echoed.introduce(echoed.proof)), true);
  equal("locator", connect.parseDigits(d.shown)?.locator, d.locator);
  equal("not digits", connect.parseDigits("123-456-78a") ?? connect.parseDigits("12-12345"), undefined);
  equal("typed join request", map({ join: d.locator, token }), d.join_request);
  equal("open answer", map({ session, expires_s: 600, locator: d.locator }), d.open_answer);
}

/** All that a device stores and shows, as the Rust side writes it for the comparison. */
function stateDigest(replica: Replica): string {
  const { id, settled, clock, confirmed, outbox } = replica.state;
  const state = [
    id,
    [settled.ms, settled.counter],
    [clock.ms, clock.counter],
    confirmed.changes().map(changeToValue),
    outbox.map((p): Value => [p.opId, changeToValue(p.change), p.phase]),
    replica.view().map(changeToValue),
  ];
  return toHex(sha256(encode(state)).slice(0, 6));
}

/** Repeats a history that the Rust implementation made up. Returns the first difference. */
export function replay(history: any): string | undefined {
  const devices: Replica[] = history.devices.map((id: string) => new Replica(fromHex(id)));
  for (const [n, step] of history.steps.entries()) {
    const device = devices[step.device]!;
    const result = repeat(device, step);
    const state = stateDigest(device);
    const what = `history ${history.seed}, step ${n} (${step.do})`;
    if (result !== (step.result ?? undefined)) return `${what}: got ${result}, not ${step.result}`;
    if (state !== step.state) return `${what}: another state`;
  }
  return undefined;
}

const timeOf = (pair: any) => pair && { wallMs: pair[0], offsetMs: pair[1] ?? undefined };

function repeat(device: Replica, step: any): unknown {
  const time = timeOf(step.time);
  const changes = () => (decode(fromHex(step.changes)) as Value[]).map(changeFromValue);
  switch (step.do) {
    case "settle":
      return device.settleDrafts(time);
    case "send": {
      device.settleDrafts(time);
      const batch = device.takeBatch(step.max[0], step.max[1]);
      if (step.accepted) for (const p of batch) device.accepted(p.opId);
      return batch.map((p) => toHex(p.opId)).join("");
    }
    case "receive":
      return device.receive(changes(), step.horizon);
    case "advance":
      return device.advanceTime(step.horizon);
    case "replace": {
      const fresh = step.fresh.map(fromHex);
      device.replaceConfirmed(changes(), step.horizon, () => fresh.shift() ?? new Uint8Array(16));
      return fresh.length === 0 ? undefined : "operation IDs left over";
    }
    case "adopt":
      return device.adoptIdentity(fromHex(step.id));
    case "leave":
      return device.leaveHistory(fromHex(step.id));
    case "join":
      return device.joinDrafts();
    case "withdraw":
      return device.withdraw(fromHex(step.op));
  }
  const [collection, id] = step.key;
  const fields = decode(fromHex(step.fields)) as Map<string, Value>;
  const op = fromHex(step.op);
  try {
    if (step.do === "put") device.put(collection, id, fields, op, time);
    else if (step.do === "patch") device.patch(collection, id, fields, op, time);
    else if (step.do === "clear") device.clearField(collection, id, step.field, op, time);
    else if (step.do === "recreate") device.recreate(collection, id, fields, op, time);
    else if (step.do === "delete") device.delete(collection, id, op);
    else return `unknown step ${step.do}`;
    return "done";
  } catch (error) {
    if (error instanceof EditError) return error.problem;
    throw error;
  }
}

/** Copied from the RFC, so neither implementation made them. */
function spake2Examples(f: any, equal: Equal) {
  const ascii = (text: string) => new TextEncoder().encode(text);
  for (const [n, e] of f.examples.entries()) {
    const big = (hex: string) => BigInt("0x" + hex);
    const a = spake2.exchange("a", big(e.w), big(e.x));
    const b = spake2.exchange("b", big(e.w), big(e.y));
    equal(`${n} pA`, toHex(a.point), e.pa);
    equal(`${n} pB`, toHex(b.point), e.pb);
    const names = [ascii(e.a), ascii(e.b)] as const;
    const [left, right] = [a.finish(b.point, ...names), b.finish(a.point, ...names)];
    equal(`${n} transcript`, toHex(left.transcript), e.tt);
    equal(`${n} transcript of B`, toHex(right.transcript), e.tt);
    equal(`${n} key`, toHex(left.key), e.ke);
    equal(`${n} proofs`, toHex(left.proof) + toHex(right.proof), e.confirm_a + e.confirm_b);
    equal(`${n} expected`, toHex(right.expected) + toHex(left.expected), e.confirm_a + e.confirm_b);
    const bad = b.point.slice();
    bad[64]! ^= 1;
    equal(`${n} not on the curve`, throws(() => a.finish(bad, ...names)), true);
  }
}

/** A recovery code, how people type it, and what it opens. */
function recover(f: any, equal: Equal) {
  const code = { secret: fromHex(f.secret), cell: f.cell };
  equal("code", recovery.codeText(code), f.code);
  for (const typed of f.typed) {
    const read = recovery.readCode(typed);
    equal(`typed ${typed}`, `${toHex(read.secret)} ${read.cell}`, `${f.secret} ${f.cell}`);
  }
  for (const wrong of f.mistyped) {
    equal(`mistyped ${wrong}`, throws(() => recovery.readCode(wrong)), true);
  }
  const sheet = recovery.sheetOf(code);
  equal("lookup", toHex(sheet.lookup), f.lookup);
  equal("recipient", toHex(sheet.recipient), f.recipient);
  equal("psk", toHex(sheet.psk), f.psk);
  const entry = {
    app: f.entry.app,
    vault: fromHex(f.entry.vault),
    generation: f.entry.generation,
    secret: fromHex(f.entry.secret),
  };
  const note = recovery.sealEntry(sheet, entry, fromHex(f.random));
  equal("note", toHex(note), f.note);
  const opened = recovery.openEntry(code, note);
  equal("opened", toHex(opened.secret) + opened.app + opened.generation, f.entry.secret + f.entry.app + f.entry.generation);
  // Made by someone who knows where it goes, but not the shared key.
  const forged = recovery.sealEntry({ ...sheet, psk: new Uint8Array(32) }, entry, fromHex(f.random));
  equal("forged note", throws(() => recovery.openEntry(code, forged)), true);
}

/** One replacement of a vault: the administrator's side is repeated, the device's side is read. */
function replacement(f: any, equal: Equal) {
  const [source, successor] = [fromHex(f.source), fromHex(f.successor)];
  const old = env.deriveAdmin(fromHex(f.source_admin_secret));
  const nextSecret = fromHex(f.successor_admin_secret);
  const next = env.deriveAdmin(nextSecret);
  const member = env.deriveKeys(env.deriveMember(nextSecret));
  const move = { source, successor, generation: f.generation };

  const grants = f.devices.map((d: any): [Bytes, Bytes] => {
    const key = publicKey(fromHex(d.delivery_secret));
    equal(`${d.name} key`, toHex(key), d.delivery_pub);
    const access = { secret: fromHex(d.secret), isAdmin: d.is_admin };
    const sealed = control.sealGrant(access, move, key, fromHex(d.random));
    equal(`${d.name} grant`, toHex(sealed), d.grant);
    return [key, sealed];
  });
  const body = control.encodeTransition({
    ...move,
    opId: fromHex(f.op_id),
    adminPub: next.adminPub,
    memberPub: member.memberPub,
    grants,
  });
  equal("transition", toHex(body), f.transition);
  const signature = control.sign(old.adminSeed, "transition", body);
  equal("transition signature", toHex(signature), f.transition_signature);

  const read = control.openTransition(old.adminPub, body, signature);
  for (const d of f.devices) {
    const access = control.openGrant(fromHex(d.delivery_secret), read);
    equal(`${d.name} secret`, access && toHex(access.secret), d.secret);
    equal(`${d.name} role`, access?.isAdmin, d.is_admin);
  }
  equal("removed device", control.openGrant(new Uint8Array(32).fill(9), read), undefined);
  equal("other signer", throws(() => control.openTransition(next.adminPub, body, signature)), true);
  equal("other purpose", control.verify(old.adminPub, "roster", body, signature), false);

  const place = { vault: successor, generation: f.generation, revision: f.roster.revision };
  const devices = f.devices.map((d: any) => ({
    key: fromHex(d.delivery_pub),
    name: d.name,
    isAdmin: d.is_admin,
  }));
  const nonce = fromHex(f.roster.nonce);
  const code = recovery.readCode(f.roster.recovery_code);
  const list = { devices, sheet: recovery.sheetOf(code) };
  const roster = control.sealRoster(list, place, member.dataKey, next.adminSeed, nonce);
  equal("roster", toHex(roster), f.roster.sealed);
  const opened = control.openRoster(roster, place, member.dataKey, next.adminPub);
  equal("roster sheet", opened.sheet && toHex(opened.sheet.psk), toHex(list.sheet.psk));
  equal("roster names", opened.devices.map((d) => d.name).join(), devices.map((d: any) => d.name).join());
  const later = { ...place, revision: place.revision + 1 };
  const openLater = () => control.openRoster(roster, later, member.dataKey, next.adminPub);
  equal("roster of another revision", throws(openLater), true);
  const forged = control.sealRoster(list, place, member.dataKey, member.memberSeed, nonce);
  const openForged = () => control.openRoster(forged, place, member.dataKey, next.adminPub);
  equal("roster by a member", throws(openForged), true);

  const map = (entries: Record<string, Value>) => toHex(encode(new Map(Object.entries(entries))));
  equal("notes", toHex(encode([[body, signature]])), f.notes);
  const entry = {
    app: "org.example.notes",
    vault: successor,
    generation: f.generation,
    secret: nextSecret,
  };
  const kept = recovery.sealEntry(list.sheet, entry, fromHex(f.roster.recovery_random));
  const stored = { revision: place.revision, roster, recovery: [list.sheet.lookup, kept] };
  equal("stored roster", map(stored), f.roster.stored);
  const create = fromHex(
    map({
      admin_pub: next.adminPub,
      member_pub: member.memberPub,
      cursor: new Uint8Array(16).fill(0xc0),
      snapshot: new Uint8Array(16).fill(0x5a),
      manifest: new Uint8Array(40).fill(3),
      roster: new Uint8Array(0),
    }),
  );
  const proof = control.successorProof(next.adminSeed, source, successor, create);
  equal("successor", map({ vault: successor, create, proof }), f.successor_request);
  equal(
    "replace",
    map({
      head: new Uint8Array(16).fill(0xc1),
      roster_rev: place.revision - 1,
      roster,
      snapshot: new Uint8Array(16).fill(0x5a),
      note: [body, signature],
      recovery: [list.sheet.lookup, kept],
    }),
    f.replace_request,
  );
  // To another service.
  const { origin } = f.move;
  const opId = new Uint8Array(16).fill(0x5a);
  const away = control.encodeTransition({ ...read, generation: 0, opId, origin });
  equal("move", toHex(away), f.move.transition);
  const awaySignature = control.sign(old.adminSeed, "transition", away);
  equal("move signature", toHex(awaySignature), f.move.transition_signature);
  const moved = control.openTransition(old.adminPub, away, awaySignature);
  equal("move to", moved.origin, origin);
  equal("move follows", control.follows(moved, source, 7) && !control.follows(moved, successor, 7), true);
  equal("replacement follows", control.follows(read, source, 0) && !control.follows(read, source, 1), true);
  const departure = { note: [away, awaySignature], roster: new Uint8Array(40).fill(4) };
  equal("departure", map({ ...departure, head: new Uint8Array(16).fill(0xc1), roster_rev: 7 }), f.move.request);
  equal("departure read", map(departure), f.move.answer);
  equal("activate", map({ snapshot: opId, roster: departure.roster }), f.move.activate_request);
  equal("waiting", map({ state: "waiting", snapshot: opId }), f.move.arrival.waiting);
  equal("active", map({ state: "active", snapshot: opId }), f.move.arrival.active);
  equal("withdrawn", map({ state: "withdrawn" }), f.move.arrival.withdrawn);

  const failure = decode(fromHex(f.closed_failure));
  const note = failure instanceof Map ? failure.get("note") : undefined;
  equal("closed", toHex(encode(note ?? null)), toHex(encode([body, signature])));
}

const short = (value: Value) => toHex(sha256(encode(value)).slice(0, 6));
const list = (changes: readonly Change[]): Value => changes.map(changeToValue);

/** Everything about a client that its replica does not cover. */
function smallDigest(client: sync.Client): string {
  const copy = client.download;
  const pages = copy?.pages?.map((p) => (p ? list(p) : null)) ?? null;
  return short([client.smallState(), copy ? [copy.snapshot, copy.through ?? null, pages] : null]);
}

function requestValue(request: sync.Request): Value[] {
  const { vault } = request;
  switch (request.do) {
    case "read":
      return ["read", vault, request.after ?? null];
    case "append":
      return ["append", vault, request.after, request.batch.opId, list(request.batch.changes)];
    case "pin":
      return ["pin", vault, request.snapshot];
    case "page":
      return ["page", vault, request.snapshot, request.page];
    case "publish":
      return ["publish", vault, request.previous, request.snapshot, request.through, request.pages.map(list)];
  }
}

function replyOf(value: any): sync.Reply {
  const [is, a, b, c, d, e] = value;
  const changes = (v: any): Change[] => v.map(changeFromValue);
  switch (is) {
    case "changes": {
      const entries = a.map(([cursor, opId, content]: any) => ({ cursor, batch: { opId, changes: changes(content) } }));
      return { is, entries, through: b, head: c, snapshot: d, readOnly: e, receipt: value[6] ?? undefined };
    }
    case "full required":
      return { is, snapshot: a };
    case "manifest":
      return { is, through: a, pages: b };
    case "page":
      return { is, changes: changes(a) };
    case "closed":
      return { is, successor: a ?? undefined };
    default:
      return { is };
  }
}

/** Stores a client and starts again from that, as after the end of the program. */
function reload(client: sync.Client): sync.Client {
  const again = (value: Value) => decode(encode(value));
  const changes = (from: readonly Change[]) => (again(list(from)) as Value[]).map(changeFromValue);
  const { confirmed, outbox } = client.replica.state;
  const view = new View();
  for (const change of changes([...confirmed.records.values()])) view.merge(change);
  view.held = changes(confirmed.held);
  const pending = outbox.map((p) => ({ ...p, change: changes([p.change])[0]! }));
  const copy = client.download;
  const download = copy && { ...copy, pages: copy.pages?.map((p) => p && changes(p)) };
  return sync.Client.fromStored(again(client.smallState()), view, pending, download);
}

/** A place where the devices of an exchange are kept. */
export interface Storage {
  /** What the device would be after a restart. */
  reload(device: number, client: sync.Client): sync.Client;
  /** Called after every step. Returns what is wrong with the stored state. */
  check(device: number, client: sync.Client): string | undefined;
}

/** Whether two clients are the same, as far as anyone could tell. */
export const sameClient = (a: sync.Client, b: sync.Client): boolean =>
  stateDigest(a.replica) === stateDigest(b.replica) && smallDigest(a) === smallDigest(b);

/** Repeats an exchange that the Rust implementation had. Returns the first difference. */
export function replayExchange(exchange: any, storage?: Storage): string | undefined {
  const vault = fromHex(exchange.vault);
  const devices: sync.Client[] = exchange.devices.map((id: string) => new sync.Client(new Replica(fromHex(id)), vault));
  const asked: (sync.Request | undefined)[] = [];
  for (const [n, step] of exchange.steps.entries()) {
    const what = `exchange ${exchange.seed}, step ${n} (${step.do})`;
    let client = devices[step.device]!;
    const unused: Bytes[] = (step.ids ?? []).map(fromHex);
    let missing = false;
    const ids = () => {
      const id = unused.shift();
      missing ||= id === undefined;
      return id ?? new Uint8Array(16);
    };
    const time = timeOf(step.time);
    let result: unknown;
    switch (step.do) {
      case "ask":
      case "compact": {
        const request =
          step.do === "ask" ?
            client.nextRequest(timeOf(step.with), ids)
          : client.compaction({ changes: step.with[0] ?? Infinity, bytes: step.with[1] ?? Infinity }, ids);
        asked[step.device] = request;
        const value = request && requestValue(request);
        result = value && `${value[0]},${short(value)}`;
        break;
      }
      case "answer": {
        const reply = replyOf(decode(fromHex(step.reply)));
        client.handle(asked[step.device]!, { restoreId: fromHex(step.restore_id), reply }, time, ids);
        break;
      }
      case "many":
        for (let i = 0; i < step.with[0]; i++) {
          const fields = new Map([["a", "x".repeat(step.with[1])]]);
          client.replica.put("many", String(i), fields, ids(), time);
        }
        break;
      case "reload":
        client = devices[step.device] = storage ? storage.reload(step.device, client) : reload(client);
        break;
      case "retry":
        client.retrySpace();
        break;
      case "clone":
        client.restoredLocally(fromHex(step.id));
        break;
      case "follow":
        client.follow(fromHex(step.vault));
        break;
      case "adopt": {
        const content = (decode(fromHex(step.changes)) as Value[]).map(changeFromValue);
        client.adopt(fromHex(step.vault), content, fromHex(step.cursor), fromHex(step.snapshot), time, ids);
        break;
      }
      default:
        result = repeat(client.replica, step);
    }
    const expected = Array.isArray(step.result) ? step.result.join() : (step.result ?? undefined);
    if (result !== expected) return `${what}: got ${result}, not ${expected}`;
    if (missing || unused.length > 0) return `${what}: another number of identifiers`;
    if (stateDigest(client.replica) !== step.state[0]) return `${what}: other records`;
    if (smallDigest(client) !== step.state[1]) return `${what}: another state of the exchange`;
    const wrong = storage?.check(step.device, client);
    if (wrong) return `${what}: ${wrong}`;
  }
  return undefined;
}
