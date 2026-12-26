// Connecting this device to another one through a relay, spec/PROTOCOL.md section 14.

import type { Bytes } from "./bytes.ts";
import {
  digitDisplay,
  digitReader,
  display,
  joinId,
  parseDigits,
  reader,
  type Introduction,
  type Meeting,
  type Message,
  type Plan,
  PERSONAL,
} from "./connect.ts";
import { fromText, toText } from "./http.ts";
import { publicKey } from "./hpke.ts";
import { admit } from "./members.ts";
import { Cancelled, checked, invalid, isRefusal, Service, SyncError, type Host } from "./service.ts";
import type { Session } from "./session.ts";
import { POINT } from "./spake2.ts";
import { decodeExchange, encodeJoin, encodeOpen } from "./wire.ts";

/** The relay answers a waiting request at the latest after this many seconds. */
const WAIT_S = 20;
const PAUSE_MS = 500;
/** For the first calls. Nobody has anything to look at before they succeed. */
const PATIENCE_MS = 20_000;
/** Longer than the relay takes to allow an address one more attempt. */
const LONG_PAUSE_MS = 5000;

const expired = () => invalid("the code has expired, or the other device stopped; show a new one", "expired");
const unexpected = () => invalid("the other device answered in an unknown way");

function pause(ms: number, signal: AbortSignal | undefined): Promise<void> {
  return new Promise((resolve, reject) => {
    const end = () => {
      clearTimeout(timer);
      reject(new Cancelled());
    };
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", end);
      resolve();
    }, ms);
    signal?.addEventListener("abort", end);
  });
}

/** Repeats what fails because of the connection, until `until`. */
async function persist<T>(host: Host, until: number, signal: AbortSignal | undefined, run: () => Promise<T>) {
  for (;;) {
    if (signal?.aborted) throw new Cancelled();
    try {
      return await run();
    } catch (error) {
      if (signal?.aborted) throw new Cancelled();
      const offline = error instanceof SyncError && error.problem === "offline";
      const wait = offline ? PAUSE_MS : isRefusal(error, "rate_limited") ? LONG_PAUSE_MS : undefined;
      if (wait === undefined || host.now() + wait >= until) throw error;
      await pause(wait, signal);
    }
  }
}

/** One side of an exchange at the relay. The relay forgets it after ten minutes. */
class Talk {
  readonly until: number;
  readonly relay: Service;
  private readonly path: string;
  private readonly token: Bytes;
  private readonly signal: AbortSignal | undefined;
  private sent = 0;
  private received = 0;

  constructor(relay: Service, path: string, token: Bytes, until: number, signal: AbortSignal | undefined) {
    this.relay = relay;
    this.path = path;
    this.token = token;
    this.until = until;
    this.signal = signal;
  }

  /** Gets a place at the relay, and on the display's side a locator for its digits. */
  static async enter(
    host: Host,
    origin: string,
    side: "display" | "reader",
    join: Bytes | string,
    signal: AbortSignal | undefined,
  ): Promise<{ talk: Talk; locator: string | undefined }> {
    const relay = new Service(origin, host);
    const token = host.random(16);
    const [path, body] =
      side === "display" ? ["", encodeOpen(join as Bytes, token, true)] : ["/join", encodeJoin(join, token)];
    let answer: Bytes;
    try {
      answer = await persist(host, host.now() + PATIENCE_MS, signal, () =>
        relay.plain("POST", `/v1/connect${path}`, body, undefined, signal),
      );
    } catch (error) {
      if (isRefusal(error, "not_found")) throw expired();
      if (isRefusal(error, "conflict")) throw invalid("another device has used this code; show a new one", "used");
      throw error;
    }
    const { session, expiresS, locator } = checked("invalid", () => decodeExchange(answer));
    const until = host.now() + expiresS * 1000;
    return { talk: new Talk(relay, `/v1/connect/${toText(session)}/${side}`, token, until, signal), locator };
  }

  /** Repeats what fails because of the connection, for as long as the relay knows this exchange. */
  persist<T>(run: () => Promise<T>): Promise<T> {
    return persist(this.relay.host, this.until, this.signal, run);
  }

  private async call(method: string, rest: string, body?: Bytes): Promise<Bytes> {
    try {
      return await this.persist(() =>
        this.relay.plain(method, this.path + rest, body, this.token, this.signal),
      );
    } catch (error) {
      // The other side ended it, or the time is up.
      if (isRefusal(error, "not_found")) throw expired();
      throw error;
    }
  }

  async send(message: Bytes): Promise<void> {
    await this.call("POST", `/${this.sent}`, message);
    this.sent++;
  }

  async receive(): Promise<Bytes> {
    while (this.relay.host.now() < this.until) {
      const message = await this.call("GET", `/${this.received}?wait=${WAIT_S}`);
      if (message.length > 0) {
        this.received++;
        return message;
      }
    }
    throw expired();
  }

  /** Lets the other side know at once that nothing more will come. */
  async end(): Promise<void> {
    await this.relay.plain("DELETE", this.path, undefined, this.token).catch(() => {});
  }

  /** Runs a part of the exchange, and ends all of it if that fails. */
  async during<T>(run: () => Promise<T>): Promise<T> {
    try {
      return await run();
    } catch (error) {
      await this.end();
      throw error instanceof SyncError || error instanceof Cancelled ? error : invalid((error as Error).message);
    }
  }
}

const CONNECT = "/c#connect=";

/** A code on this device's screen. */
export interface Display {
  relay: string;
  /** The content of the QR code. */
  link: string;
  /**
   * For someone who cannot scan the code: digits to type on the other device, in groups. It also has
   * to know the relay.
   */
  digits: string | undefined;
  /** When the code stops working, in this device's time. */
  until: number;
  /** Waits for a device that has read the code. */
  wait(): Promise<Met>;
}

/** What `own` can really offer at this relay. The vault would be made there. */
async function at(host: Host, relay: string, own: Introduction, signal: AbortSignal | undefined): Promise<Introduction> {
  if (typeof own.holds !== "number") return own;
  const service = new Service(relay, host);
  const { create } = await persist(host, host.now() + PATIENCE_MS, signal, () => service.info());
  return create === "open" ? own : { ...own, holds: null };
}

/** Gets a place at the relay for a new code. */
export async function show(host: Host, relay: string, self: Introduction, signal?: AbortSignal): Promise<Display> {
  const own = await at(host, relay, self, signal);
  const random = () => host.random(32);
  const shown = display(random(), random(), random(), own);
  const { talk, locator } = await Talk.enter(host, relay, "display", joinId(shown.code), signal);
  const typed = locator && locator + secretDigits(host);
  return {
    relay,
    link: `${relay}${CONNECT}${toText(shown.code)}`,
    digits: typed && grouped(typed),
    until: talk.until,
    // This is the only attempt, so if it fails, the other side need not wait either.
    wait: () =>
      talk.during(async () => {
        const first = await talk.receive();
        let answer: ReturnType<typeof shown.answer>;
        // Every other first message is longer.
        if (typed && first.length === POINT) {
          const exchange = digitDisplay(typed, host.random(48), random(), own).answer(first);
          await talk.send(exchange.point);
          const proven = exchange.check(await talk.receive());
          await talk.send(proven.proof);
          answer = proven.answer(await talk.receive());
        } else {
          answer = shown.answer(first);
        }
        await talk.send(answer.reply);
        return new Met(talk, answer.meet(await talk.receive()));
      }),
  };
}

/** Five digits, all equally likely. */
function secretDigits(host: Host): string {
  for (;;) {
    const [a, b, c] = host.random(3);
    const value = ((a! << 16) | (b! << 8) | c!) >>> 0;
    // The largest multiple of 100,000 below 2^24.
    if (value < 16_700_000) return ("0000" + (value % 100_000)).slice(-5);
  }
}

/** As screens show them. */
const grouped = (digits: string) => digits.replace(/(...)(?=.)/g, "$1-");

/** Connects to the device that shows `code`: the content of its QR code, or its digits. */
export function read(host: Host, code: string, relay: string | undefined, own: Introduction, signal?: AbortSignal) {
  const at = code.indexOf(CONNECT);
  return at < 0 ? readDigits(host, code, relay, own, signal) : readLink(host, code.trim(), own, signal);
}

async function readLink(host: Host, link: string, self: Introduction, signal?: AbortSignal): Promise<Met> {
  const [relay, text] = link.split(CONNECT);
  const code = fromText(text ?? "", 64);
  if (!relay || !code) throw invalid("this is not a link to connect a device", "not a code");
  const own = await at(host, relay, self, signal);
  const started = checked("invalid", () => reader(code, host.random(32), host.random(32), own));
  const { talk } = await Talk.enter(host, relay, "reader", joinId(code), signal);
  return talk.during(() => greet(talk, started));
}

async function readDigits(host: Host, code: string, relay: string | undefined, self: Introduction, signal?: AbortSignal) {
  const digits = parseDigits(code);
  if (!digits) throw invalid("these are not digits to connect a device", "not a code");
  if (!relay) throw invalid("without a relay, digits do not lead anywhere; use the link", "no relay");
  const own = await at(host, relay, self, signal);
  const started = digitReader(digits.locator + digits.secret, host.random(48), host.random(32), own);
  const { talk } = await Talk.enter(host, relay, "reader", digits.locator, signal);
  return talk.during(async () => {
    await talk.send(started.point);
    const proving = started.prove(await talk.receive());
    await talk.send(proving.proof);
    let proof: Bytes;
    try {
      proof = await talk.receive();
    } catch (error) {
      // The display ends the exchange if the proof is wrong.
      if (error instanceof SyncError && error.problem === "invalid") {
        throw invalid("the digits were not the same; show new ones", "wrong digits");
      }
      throw error;
    }
    return greet(talk, proving.introduce(proof));
  });
}

async function greet(talk: Talk, started: ReturnType<typeof reader>): Promise<Met> {
  await talk.send(started.hello);
  const { meeting, open } = started.meet(await talk.receive());
  await talk.send(open);
  return new Met(talk, meeting);
}

/**
 * The other device has answered. Show both users `value` and what `plan` says, and go on only if they
 * say that the values are the same.
 */
export class Met {
  private readonly talk: Talk;
  private readonly meeting: Meeting;

  constructor(talk: Talk, meeting: Meeting) {
    this.talk = talk;
    this.meeting = meeting;
  }

  get value(): string {
    return this.meeting.value;
  }

  get other(): Introduction {
    return this.meeting.other;
  }

  get plan(): Plan {
    return this.meeting.plan();
  }

  async decline(): Promise<void> {
    await this.talk.send(this.meeting.decline()).catch(() => {});
  }

  private async receive(): Promise<Message> {
    const message = await this.talk.receive();
    return this.meeting.receive(message);
  }

  private async confirm(): Promise<void> {
    await this.talk.send(this.meeting.confirm());
    if ((await this.receive()).kind !== "yes") throw unexpected();
  }

  /**
   * The user agrees: adds the other device to this one's vault. Gives false if it is on the list and
   * did not say in time that it has stored its access. If the plan is to make a vault, this makes it
   * where the devices met, with the key from `newDevice`.
   */
  async give(session: Session, delivery?: Bytes): Promise<boolean> {
    const { plan, other } = this;
    if (typeof plan === "string" || !("give" in plan)) throw invalid("there is nothing to give");
    const grant = await this.talk.during(async () => {
      await this.confirm();
      if (plan.makes) {
        try {
          const { relay } = this.talk;
          // If only the answer got lost, there is a vault, and the exchange with it completes this.
          const refused = await this.talk.persist(async () => {
            try {
              await (session.isFree ? session.found(relay.origin, this.meeting.own.name, delivery!) : session.sync());
            } catch (error) {
              // The next turn can be ten minutes away. Nobody waits that long.
              if (isRefusal(error, "rate_limited")) return error;
              throw error;
            }
          });
          if (refused) throw refused;
        } catch (error) {
          // The other side need not wait for something that will not come.
          await this.decline();
          throw error;
        }
      }
      const admitted = await this.talk.persist(() => admit(session, other.name, other.deliveryPub, plan.give));
      return this.meeting.grant(admitted);
    });
    // It is on the list now, whatever happens from here on.
    let done = false;
    try {
      await this.talk.send(grant);
      done = (await this.receive()).kind === "done";
    } catch {
      // The list shows it.
    }
    // Nobody needs the relay any longer. It would forget this by itself, only later.
    await this.talk.end();
    return done;
  }

  /** The user agrees: connects this device to the other one's vault. See `Session.join`. */
  async take(session: Session, delivery: Bytes, merge: boolean): Promise<void> {
    const { plan } = this;
    if (typeof plan === "string" || !("take" in plan)) throw invalid("there is nothing to receive");
    await this.talk.during(async () => {
      await this.confirm();
      const message = await this.receive();
      if (message.kind !== "grant") throw unexpected();
      await session.join(delivery, message.granted, merge);
    });
    // It is connected either way. The other side can see that in its list.
    await this.talk.send(this.meeting.done()).catch(() => {});
  }
}

/** What a device without a vault tells another one, and the key it will be known by. */
export function newDevice(session: Session, name: string, suited = PERSONAL): { delivery: Bytes; own: Introduction } {
  const delivery = session.random(32);
  return { delivery, own: { app: session.app, name, deliveryPub: publicKey(delivery), holds: suited } };
}

