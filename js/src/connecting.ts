// The steps of connecting a device, without any drawing. `panel.ts` draws them, and an app can do
// that by itself instead.

import encodeQR from "qr";

import { parseDigits, PERSONAL, SHARED } from "./connect.ts";
import type { Kybisis, State } from "./kybisis.ts";
import { readSheet, recover } from "./members.ts";
import { newDevice, read, show, type Met } from "./relay.ts";
import { Cancelled, isRefusal, SyncError, type Reason } from "./service.ts";
import { passwordKey } from "./wire.ts";

/** What went wrong, for the user. */
export type Trouble =
  | Reason
  /** The service or the relay cannot be reached. */
  | "offline"
  /** This device was not allowed to connect others. */
  | "not admin"
  /** Neither device is connected yet. One of them has to be the first, see `create`. */
  | "no vault"
  | "two vaults"
  | "same vault"
  /**
   * The service makes a vault only for whoever has its password or a setup link. Or there is no service yet, and it
   * takes a link. Either can be entered now.
   */
  | "needs link"
  /** The service has another password, or none. The right one can be entered now. */
  | "wrong password"
  /** The setup link was used already or is too old. */
  | "setup refused"
  /** The service lets this address make no more vaults for now. */
  | "too many"
  | "failed";

export type Step =
  | { is: "opening" }
  /** Show the code, and take one from another device. */
  | {
      is: "code";
      /** Absent if this app has no relay. Then the user can only enter something. */
      code: Code | undefined;
      /** Why the last attempt ended. */
      trouble: Trouble | undefined;
      /** This is another code than before, and nobody asked for that. */
      isRenewed: boolean;
      /** A vault was just made with a setup link. */
      isCreated: boolean;
    }
  | { is: "checking" }
  /** Both users have to see the same `value`, and say so. */
  | {
      is: "confirm";
      value: string;
      /** What the other device calls itself. */
      other: string;
      /** Whether this device lets the other one in, or is let in by it. */
      direction: "give" | "take";
      /** Neither has a vault. This device makes one, and manages the other. */
      makes: boolean;
      /** Whether the new device will manage devices too. */
      asAdmin: boolean;
      /** Records on this device. */
      count: number;
    }
  | { is: "waiting"; value: string; other: string }
  /** The first copy is on its way. `Kybisis.status` has the progress. */
  | { is: "copying" }
  | { is: "done"; count: number; state: State }
  /** The sheet leads to a service that was restored from a backup. Is its copy the right one? */
  | { is: "restored" }
  | { is: "failed"; trouble: Trouble; error: Error | undefined };

export interface Code {
  /** The content of the QR code. */
  link: string;
  /** The QR code with its margin, as rows of dark and light. */
  matrix: boolean[][];
  /** To be typed on a device that uses the same relay. */
  digits: string | undefined;
  untilMs: number;
}

const troubleOf = (error: unknown): Trouble =>
  error instanceof SyncError ? (error.reason ?? (error.problem === "offline" ? "offline" : "failed")) : "failed";

/** Whether the first device is asked for a password or a link. */
export const isAsking = (step: Step): boolean =>
  step.is === "code" && (step.trouble === "needs link" || step.trouble === "wrong password");

/** The promises of its methods end when the next step is there. What went wrong is in that step. */
export class Connecting {
  private readonly sync: Kybisis;
  private readonly changed: (step: Step) => void;
  private readonly name: string;
  private present: Step = { is: "opening" };
  /** What is going on now. Whatever belongs to an earlier one must not change anything any more. */
  private run = new AbortController();
  private met: { met: Met; delivery: Uint8Array | undefined } | undefined;
  private sheet: { text: string; merge: boolean } | undefined;
  private asAdmin = false;

  constructor(sync: Kybisis, changed: (step: Step) => void) {
    this.sync = sync;
    this.changed = changed;
    this.name = sync.deviceName;
  }

  get step(): Step {
    return this.present;
  }

  private get relay(): string | undefined {
    const { session, relay } = this.sync;
    return relay ?? (session.isFree ? undefined : session.device.identity.origin);
  }

  /** Whether this device lets others in, because it is connected already. */
  get lets(): boolean {
    return !this.sync.session.isFree;
  }

  /** Shows a code. `asAdmin`: a device that uses it will manage devices too. */
  start(asAdmin = false): void {
    this.asAdmin = asAdmin;
    void this.begin({});
  }

  /** Ends everything. The other device learns that it need not wait. */
  close(): void {
    this.end();
    this.run = new AbortController();
  }

  /**
   * Makes a vault at the server that the options name, for the first device. Ask the user before whether there is
   * another one: two vaults do not become one by themselves. It ends with the step `done`, or with `code` and
   * `needs link`. If there is a vault already, that stays.
   */
  async create(): Promise<void> {
    const signal = this.next({ is: "checking" });
    try {
      const { session } = this.sync;
      const { relay } = this;
      // An earlier attempt may have made it, or will once the service can be reached.
      if (session.isFree) {
        if (!relay) return this.ask(signal, "needs link");
        // The password only goes to a service that wants one.
        if (!(await this.found(relay))) {
          const key = passwordKey(relay, this.sync.password ?? "");
          if (!key || !(await this.found(relay, key))) return this.ask(signal, "needs link");
        }
      }
      await this.finish(signal);
    } catch (error) {
      await this.fail(signal, error);
    }
  }

  /** Whether the service has made a vault. It refuses if it wants something else than `authorization`. */
  private async found(origin: string, authorization?: Uint8Array): Promise<boolean> {
    const { session } = this.sync;
    try {
      await session.found(origin, this.name, session.host.random(32), authorization);
      return true;
    } catch (error) {
      if (isRefusal(error, "not_allowed")) return false;
      throw error;
    }
  }

  /** Has the user enter a password or a link. A code would not help the first device. */
  private ask(signal: AbortSignal, trouble: Trouble): void {
    this.set(signal, { is: "code", code: undefined, trouble, isRenewed: false, isCreated: false });
  }

  /**
   * Something the user typed, pasted or scanned: digits, or any link that this library makes. After `needs link` and
   * `wrong password`, a password or a setup link.
   */
  async enter(text: string): Promise<void> {
    const isFirst = isAsking(this.present);
    const signal = this.next({ is: "checking" });
    try {
      const { session } = this.sync;
      if (isFirst && text.indexOf("/c#") < 0) {
        const { relay } = this;
        if (!relay) return this.ask(signal, "needs link");
        const key = passwordKey(relay, text);
        if (!key || !(await this.found(relay, key))) return this.ask(signal, "wrong password");
        return await this.finish(signal);
      }
      if (text.indexOf("/c#setup=") >= 0) {
        try {
          await session.create(text, this.name);
        } catch (error) {
          if (!isRefusal(error, "not_allowed")) throw error;
          return await this.retry(signal, { trouble: "setup refused" });
        }
        if (isFirst) return await this.finish(signal);
        void this.sync.connected();
        await this.retry(signal, { isCreated: true });
      } else if (text.indexOf("/c#recover=") >= 0 || isSheetCode(text)) {
        this.sheet = { text, merge: true };
        await this.useSheet(signal, false);
      } else {
        const { own, delivery } = this.introduce();
        const met = await read(session.host, text, this.relay, own, signal);
        this.meet(signal, met, delivery);
      }
    } catch (error) {
      await this.fail(signal, error);
    }
  }

  /**
   * The user has compared the values. If this device is let in, `merge` tells whether its records
   * are added to the vault. Otherwise the vault's replace them.
   */
  async confirm(merge = true): Promise<void> {
    const { met: meeting, present } = this;
    if (!meeting || present.is !== "confirm") return;
    const { met, delivery } = meeting;
    const signal = this.next({ is: "waiting", value: present.value, other: present.other }, true);
    try {
      const { session } = this.sync;
      const { plan } = met;
      if (typeof plan !== "string" && "take" in plan) await met.take(session, delivery!, merge);
      else await met.give(session, delivery);
      this.met = undefined;
      await this.finish(signal);
    } catch (error) {
      this.met = undefined;
      await this.fail(signal, error);
    }
  }

  /** The user does not want this, or the values are different. */
  decline(): void {
    this.start(this.asAdmin);
  }

  /** The user's answer to the step `restored`. */
  async acceptRestored(): Promise<void> {
    const signal = this.next({ is: "checking" });
    try {
      await this.useSheet(signal, true);
    } catch (error) {
      await this.fail(signal, error);
    }
  }

  private introduce() {
    const { session } = this.sync;
    if (session.isFree) return newDevice(session, this.name, this.sync.isShared ? SHARED : PERSONAL);
    return { own: session.introduce(this.asAdmin), delivery: undefined };
  }

  private async begin({ trouble, isRenewed = false, isCreated = false }: { trouble?: Trouble; isRenewed?: boolean; isCreated?: boolean }) {
    const before = this.present;
    const signal = this.next(before.is === "code" ? before : { is: "opening" });
    const { session } = this.sync;
    if (!session.isFree && !session.device.place.isAdmin) {
      return this.set(signal, { is: "failed", trouble: "not admin", error: undefined });
    }
    const about = { trouble, isRenewed, isCreated };
    const { relay } = this;
    if (!relay) return this.set(signal, { is: "code", code: undefined, ...about });
    try {
      const { own, delivery } = this.introduce();
      const display = await show(session.host, relay, own, signal);
      const { link, digits, until } = display;
      const matrix = encodeQR(link, "raw", { ecc: "low", border: 2 });
      this.set(signal, { is: "code", code: { link, digits, untilMs: until, matrix }, ...about });
      // This takes as long as the user does.
      void display.wait().then(
        (met) => this.meet(signal, met, delivery),
        (error) => this.fail(signal, error),
      );
    } catch (error) {
      await this.fail(signal, error);
    }
  }

  private meet(signal: AbortSignal, met: Met, delivery: Uint8Array | undefined) {
    if (!this.isPresent(signal)) return void met.decline();
    const { plan, value } = met;
    if (typeof plan === "string") {
      void met.decline();
      const trouble: Trouble =
        plan === "different apps" ? "other app"
        : plan === "no administrator" ? "not admin"
        : plan;
      return this.set(signal, { is: "failed", trouble, error: undefined });
    }
    this.met = { met, delivery };
    const give = "give" in plan;
    this.set(signal, {
      is: "confirm",
      value,
      other: met.other.name,
      direction: give ? "give" : "take",
      makes: give && !!plan.makes,
      asAdmin: give ? plan.give : plan.take,
      count: this.sync.count,
    });
  }

  private async useSheet(signal: AbortSignal, acceptRestored: boolean): Promise<void> {
    const { sheet, sync } = this;
    if (!sheet) return;
    try {
      const { merge } = sheet;
      await recover(sync.session, readSheet(sheet.text, this.relay), this.name, { acceptRestored, merge });
    } catch (error) {
      if (!acceptRestored && isRefusal(error, "read_only")) return this.set(signal, { is: "restored" });
      throw error;
    }
    this.sheet = undefined;
    await this.finish(signal);
  }

  private async finish(signal: AbortSignal): Promise<void> {
    this.set(signal, { is: "copying" });
    const { state } = await this.sync.connected();
    this.set(signal, { is: "done", count: this.sync.count, state });
  }

  private async fail(signal: AbortSignal, error: unknown): Promise<void> {
    if (error instanceof Cancelled) return;
    // The service lets nobody make a vault any more, or not from here. Nothing else is refused so.
    if (this.sync.session.isFree && isRefusal(error, "not_allowed", "rate_limited")) {
      const trouble = isRefusal(error, "not_allowed") ? "no vault" : "too many";
      return this.set(signal, { is: "failed", trouble, error });
    }
    const trouble = troubleOf(error);
    // A code that nobody has used in time is no trouble.
    if (trouble === "expired" && this.present.is === "code") return this.retry(signal, { isRenewed: true });
    if (trouble === "failed" || trouble === "offline") {
      return this.set(signal, { is: "failed", trouble, error: error as Error });
    }
    // The user can try again at once, with a new code.
    return this.retry(signal, { trouble });
  }

  /** Shows a new code, unless the user went on to something else. */
  private async retry(signal: AbortSignal, about: Parameters<Connecting["begin"]>[0]): Promise<void> {
    if (this.isPresent(signal)) await this.begin(about);
  }

  private isPresent(signal: AbortSignal): boolean {
    return signal === this.run.signal;
  }

  private set(signal: AbortSignal, step: Step) {
    if (!this.isPresent(signal)) return;
    this.present = step;
    this.changed(step);
  }

  /** Ends what went on before. With `keep`, that is only the last step of it. */
  private next(step: Step, keep = false): AbortSignal {
    if (!keep) {
      this.end();
      this.run = new AbortController();
    }
    const { signal } = this.run;
    this.set(signal, step);
    return signal;
  }

  private end() {
    const { met } = this;
    this.met = undefined;
    // This has to get through before everything else is stopped.
    const run = this.run;
    if (met) void met.met.decline().then(() => run.abort());
    else run.abort();
  }
}

/** Recovery codes have 32 characters, and digits to connect devices only digits. */
const isSheetCode = (text: string) => !parseDigits(text) && text.replace(/[\s-]/g, "").length === 32;
