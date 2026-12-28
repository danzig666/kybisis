// Connecting two devices through a relay nobody has to trust: spec/PROTOCOL.md section 14.
// Not reviewed independently.

import { chacha20poly1305 } from "@noble/ciphers/chacha.js";
import { hkdf } from "@noble/hashes/hkdf.js";
import { sha256 } from "@noble/hashes/sha2.js";

import { compareBytes, concat, type Bytes } from "./bytes.ts";
import { decode, encode, type Value } from "./cbor.ts";
import type { Access } from "./control.ts";
import { acceptPsk, publicKey, startPsk, type Export } from "./hpke.ts";
import { invalid } from "./service.ts";
import { exchange, scalar, type Keys } from "./spake2.ts";

const ascii = (text: string) => new TextEncoder().encode(text);
const MAX_MESSAGE = 4096;

export interface Held {
  vault: Bytes;
  generation: number;
  /** The role an administrator offers, true for administrator. Null for a member. */
  gives: boolean | null;
}

/**
 * What a device brings along: a vault, nothing, or a number if it could make a vault. If both could,
 * the one with the higher number does, because that device manages the others from then on.
 */
export type Holding = Held | number | null;

/** A television or another device that anyone in the room can use. */
export const SHARED = 1;
/** A phone or a computer. */
export const PERSONAL = 2;

export interface Introduction {
  app: string;
  name: string;
  deliveryPub: Bytes;
  holds: Holding;
}

export interface Granted {
  origin: string;
  vault: Bytes;
  generation: number;
  adminPub: Bytes;
  access: Access;
}

/** The booleans tell whether the new device will be an administrator. */
export type Plan =
  /** `makes`: neither device has a vault, and this one makes it first. */
  | { give: boolean; makes?: true }
  | { take: boolean }
  | "different apps"
  | "no vault"
  | "two vaults"
  | "same vault"
  | "no administrator";

/** The app of a device that manages others, whatever their app is. */
export const ANY = "*";

const vaultOf = ({ holds }: Introduction) => (typeof holds === "number" ? null : holds);

/**
 * `reads` tells whether this device is the reader. Of two that are equally suited, that one makes the
 * vault: someone is using it right now.
 */
export function plan(own: Introduction, other: Introduction, reads: boolean): Plan {
  const [ours, theirs] = [vaultOf(own), vaultOf(other)];
  if (own.app !== other.app) {
    if (own.app !== ANY && other.app !== ANY) return "different apps";
    // One that manages joins as an administrator, and only a vault that is there already.
    const held = own.app === ANY ? theirs : ours;
    if (!held) return "no vault";
    if (held.gives === null) return "no administrator";
    return own.app === ANY ? { take: true } : { give: true };
  }
  if (ours && theirs) return compareBytes(ours.vault, theirs.vault) === 0 ? "same vault" : "two vaults";
  const held = ours ?? theirs;
  if (held) {
    if (held.gives === null) return "no administrator";
    return ours ? { give: held.gives } : { take: held.gives };
  }
  if (own.holds === null && other.holds === null) return "no vault";
  // Any number is more than none.
  const lead = ((own.holds as number | null) ?? -1) - ((other.holds as number | null) ?? -1);
  return lead > 0 || (lead === 0 && reads) ? { give: false, makes: true } : { take: false };
}

const toValue = (d: Introduction): Value => [
  d.app,
  d.name,
  d.deliveryPub,
  typeof d.holds === "number" ? d.holds : d.holds && [d.holds.vault, d.holds.generation, d.holds.gives],
];

const unexpected = () => new Error("the other device answered in an unknown way");

function fixed(value: Value | undefined, length: number): Bytes {
  if (!(value instanceof Uint8Array) || value.length !== length) throw unexpected();
  return value;
}

function text(value: Value | undefined): string {
  if (typeof value !== "string") throw unexpected();
  return value;
}

function uint(value: Value | undefined): number {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) throw unexpected();
  return value;
}

function parts(value: Value | undefined, length: number): Value[] {
  if (!Array.isArray(value) || value.length !== length) throw unexpected();
  return value;
}

function fromValue(value: Value | undefined): Introduction {
  const [app, name, key, vault] = parts(value, 4);
  let holds: Holding = null;
  if (typeof vault === "number") {
    holds = uint(vault);
  } else if (vault !== null) {
    const [id, generation, gives] = parts(vault, 3);
    if (gives !== null && typeof gives !== "boolean") throw unexpected();
    holds = { vault: fixed(id, 16), generation: uint(generation), gives };
  }
  return { app: text(app), name: text(name), deliveryPub: fixed(key, 32), holds };
}

/** The 64 bytes in the QR code: a secret, and the display's public key. */
export const joinId = (code: Bytes): Bytes =>
  hkdf(sha256, code.subarray(0, 32), undefined, ascii("ky1/connect-join"), 16);

const context = (code: Bytes) => ({
  info: encode(["ky1", "connect", code.slice(32)]),
  psk: { key: code.slice(0, 32), id: ascii("ky1/connect") },
});

/** One direction of the channel. */
class Line {
  private count = 0;
  private readonly key: Bytes;

  constructor(key: Bytes) {
    this.key = key;
  }

  private cipher() {
    const nonce = new Uint8Array(12);
    new DataView(nonce.buffer).setUint32(8, this.count++);
    return chacha20poly1305(this.key, nonce);
  }

  seal(message: Value[]): Bytes {
    const plaintext = encode(message);
    if (plaintext.length + 48 > MAX_MESSAGE) throw new Error("the message is too long");
    return this.cipher().encrypt(plaintext);
  }

  /** Throws for anything that is not the next message of the other side, unchanged. */
  open(sealed: Bytes, name: string, length: number): Value[] {
    const message = parts(this.next(sealed), length + 1);
    if (message[0] !== name) throw unexpected();
    return message.slice(1);
  }

  next(sealed: Bytes): Value {
    return decode(this.cipher().decrypt(sealed));
  }
}

const lines = (exported: Export) => ({
  reader: new Line(exported(ascii("ky1 reader"), 32)),
  display: new Line(exported(ascii("ky1 display"), 32)),
  compare: exported(ascii("ky1 compare"), 32),
});

/** What someone types: a locator of three to five digits for the relay, and five secret ones. */
export function parseDigits(text: string): { locator: string; secret: string } | undefined {
  const found = /^([0-9]{3,5})([0-9]{5})$/.exec(text.replace(/[ -]/g, ""));
  return found ? { locator: found[1]!, secret: found[2]! } : undefined;
}

/** `random` is 48 fresh bytes. The reader is A of RFC 9382, the display B. */
function typed(role: "a" | "b", shown: string, random: Bytes) {
  const digits = parseDigits(shown);
  if (!digits) throw new Error("these are not digits to connect a device");
  const info = encode(["ky1", "connect-digits", digits.locator]);
  const w = scalar(hkdf(sha256, ascii(digits.secret), undefined, info, 48));
  const own = exchange(role, w, scalar(random));
  return { point: own.point, finish: (p: Bytes) => own.finish(p, ascii("reader"), ascii("display")) };
}

function channel(keys: Keys, proof: Bytes) {
  // Every byte is looked at, so the time does not tell where a wrong one is.
  const wrong = keys.expected.reduce((sum, byte, n) => sum | (byte ^ (proof[n] ?? 256)), 0);
  if (proof.length !== 32 || wrong !== 0) throw invalid("the digits were not the same; show new ones", "wrong digits");
  return lines((context, length) => hkdf(sha256, keys.key, undefined, context, length));
}

/** Someone who guesses gets one attempt, so no step can be repeated with the same digits. */
function once<A, R>(step: (input: A) => R): (input: A) => R {
  let used = false;
  return (input) => {
    if (used) throw new Error("these digits have been used; show new ones");
    used = true;
    return step(input);
  };
}

/** The reader's side for someone who types. Each step takes the display's next message. */
export function digitReader(shown: string, random: Bytes, nonce: Bytes, own: Introduction) {
  const { point, finish } = typed("a", shown, random);
  return {
    point,
    prove: once((theirs: Bytes) => {
      const keys = finish(theirs);
      return {
        proof: keys.proof,
        introduce: once((proof: Bytes) => introduce(channel(keys, proof), new Uint8Array(0), nonce, own)),
      };
    }),
  };
}

/** The display's side. It shows its own proof only to someone who has the digits. */
export function digitDisplay(shown: string, random: Bytes, nonce: Bytes, own: Introduction) {
  const { point, finish } = typed("b", shown, random);
  return {
    answer: once((theirs: Bytes) => {
      const keys = finish(theirs);
      return {
        point,
        check: once((proof: Bytes) => {
          const open = channel(keys, proof);
          return { proof: keys.proof, answer: once((hello: Bytes) => respond(open, hello, 0, nonce, own)) };
        }),
      };
    }),
  };
}

function digits(compare: Bytes, reader: Bytes, display: Bytes, hello: Bytes, reply: Bytes): string {
  const ikm = concat(compare, reader, display);
  const bytes = hkdf(sha256, ikm, sha256(concat(hello, reply)), ascii("ky1/connect-value"), 8);
  // The remainder byte by byte, because 64 bits do not fit into a number.
  const value = bytes.reduce((rest, byte) => (rest * 256 + byte) % 1000000, 0);
  const padded = ("00000" + value).slice(-6);
  return `${padded.slice(0, 3)} ${padded.slice(3)}`;
}

function readHello(line: Line, sealed: Bytes): [Bytes, Introduction] {
  const [version, nonce, device] = line.open(sealed, "hello", 3);
  if (version !== 1) throw unexpected();
  return [fixed(nonce, 32), fromValue(device)];
}

/** All arguments but `own` are 32 fresh bytes from `crypto.getRandomValues`. */
export function display(secret: Bytes, key: Bytes, nonce: Bytes, own: Introduction) {
  const code = concat(secret, publicKey(key));
  return {
    code,
    /** Takes the reader's first message. Send `reply`, then give the next message to `meet`. */
    answer(hello: Bytes) {
      const { info, psk } = context(code);
      return respond(lines(acceptPsk(key, hello.slice(0, 32), info, psk)), hello, 32, nonce, own);
    },
  };
}

/** The reader's *hello* starts at `at` in its message. */
function respond(open: ReturnType<typeof lines>, hello: Bytes, at: number, nonce: Bytes, own: Introduction) {
  const { reader, display, compare } = open;
  const [commitment, other] = readHello(reader, hello.slice(at));
  const reply = display.seal(["hello", 1, nonce, toValue(own)]);
  return {
    reply,
    meet(open: Bytes): Meeting {
      const theirs = fixed(reader.open(open, "open", 1)[0], 32);
      if (compareBytes(sha256(theirs), commitment) !== 0) {
        throw new Error("the connection to the other device cannot be trusted");
      }
      const value = digits(compare, theirs, nonce, hello, reply);
      return new Meeting(own, other, false, value, display, reader);
    },
  };
}

/** `nonce` and `random` are 32 fresh bytes each. Send `hello`, then give the answer to `meet`. */
export function reader(code: Bytes, nonce: Bytes, random: Bytes, own: Introduction) {
  if (code.length !== 64) throw new Error("this is not a code to connect a device");
  const { info, psk } = context(code);
  const start = startPsk(code.slice(32), info, psk, random);
  return introduce(lines(start.export), start.enc, nonce, own);
}

/** `before` goes in front of the *hello*. */
function introduce(open: ReturnType<typeof lines>, before: Bytes, nonce: Bytes, own: Introduction) {
  const { reader, display, compare } = open;
  const hello = concat(before, reader.seal(["hello", 1, sha256(nonce), toValue(own)]));
  return {
    hello,
    /** `open` has to be sent before anything else. */
    meet(reply: Bytes): { meeting: Meeting; open: Bytes } {
      const [theirs, other] = readHello(display, reply);
      const open = reader.seal(["open", nonce]);
      const value = digits(compare, nonce, theirs, hello, reply);
      return { meeting: new Meeting(own, other, true, value, reader, display), open };
    },
  };
}

export type Message = { kind: "yes" } | { kind: "done" } | { kind: "grant"; granted: Granted };

/** Two devices that can talk. Access passes only after both users have confirmed. */
export class Meeting {
  readonly own: Introduction;
  readonly other: Introduction;
  /** Six digits. The user has to see that both devices show the same. */
  readonly value: string;
  private readonly reads: boolean;
  private readonly outgoing: Line;
  private readonly incoming: Line;
  private confirmed = false;
  private otherConfirmed = false;

  constructor(own: Introduction, other: Introduction, reads: boolean, value: string, outgoing: Line, incoming: Line) {
    this.own = own;
    this.other = other;
    this.reads = reads;
    this.value = value;
    this.outgoing = outgoing;
    this.incoming = incoming;
  }

  plan(): Plan {
    return plan(this.own, this.other, this.reads);
  }

  /** The user has compared the values and agrees with the plan. */
  confirm(): Bytes {
    this.confirmed = true;
    return this.outgoing.seal(["yes"]);
  }

  decline(): Bytes {
    return this.outgoing.seal(["no"]);
  }

  done(): Bytes {
    return this.outgoing.seal(["done"]);
  }

  grant(g: Granted): Bytes {
    this.requireBoth();
    const agreed = this.plan();
    if (typeof agreed === "string" || !("give" in agreed) || agreed.give !== g.access.isAdmin) {
      throw new Error("this is not what was agreed");
    }
    const { origin, vault, generation, adminPub, access } = g;
    return this.outgoing.seal([
      "grant", origin, vault, generation, adminPub, access.secret, access.isAdmin,
    ]);
  }

  receive(sealed: Bytes): Message {
    const message = this.incoming.next(sealed);
    if (!Array.isArray(message)) throw unexpected();
    const [name, ...rest] = message;
    if (name === "grant") {
      this.requireBoth();
      const [origin, vault, generation, adminPub, secret, isAdmin] = parts(rest, 6);
      const agreed = this.plan();
      if (typeof isAdmin !== "boolean") throw unexpected();
      if (typeof agreed === "string" || !("take" in agreed) || agreed.take !== isAdmin) {
        throw new Error("this is not what was agreed");
      }
      const granted: Granted = {
        origin: text(origin),
        vault: fixed(vault, 16),
        generation: uint(generation),
        adminPub: fixed(adminPub, 32),
        access: { secret: fixed(secret, 32), isAdmin },
      };
      return { kind: "grant", granted };
    }
    if (rest.length !== 0) throw unexpected();
    if (name === "no") throw invalid("the other device declined", "declined");
    if (name === "yes") {
      this.otherConfirmed = true;
      return { kind: "yes" };
    }
    if (name === "done") return { kind: "done" };
    throw unexpected();
  }

  private requireBoth() {
    if (!this.confirmed || !this.otherConfirmed) throw new Error("both devices have to confirm first");
  }
}
