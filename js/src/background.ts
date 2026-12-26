// Synchronizes by itself while the app runs.

import { SyncError } from "./service.ts";
import type { Outcome, Session } from "./session.ts";

/** What the program can tell about where it runs. */
export interface Surroundings {
  /** Whether someone may be looking. Only then a request stays open to wait for news. */
  isVisible(): boolean;
  /** False if there is certainly no network. */
  isOnline(): boolean;
  /** Calls back when one of them may have changed. Gives a function that ends that. */
  watch(changed: () => void): () => void;
}

/** A page or web view. Without a page, such as in a worker, nobody is looking. */
export const page: Surroundings = {
  isVisible: () => typeof document !== "undefined" && document.visibilityState !== "hidden",
  isOnline: () => typeof navigator === "undefined" || navigator.onLine !== false,
  watch(changed) {
    if (typeof document === "undefined") return () => {};
    const targets: [EventTarget, string][] = [
      [document, "visibilitychange"],
      [window, "online"],
      [window, "offline"],
      // A page that comes back from the browser's cache.
      [window, "pageshow"],
    ];
    for (const [target, name] of targets) target.addEventListener(name, changed);
    return () => targets.forEach(([target, name]) => target.removeEventListener(name, changed));
  },
};

export const isTelevision = (): boolean =>
  typeof navigator !== "undefined" && /Web0S|WebOS|Tizen|SmartTV|SMART-TV|BRAVIA|AFT[A-Z]/.test(navigator.userAgent ?? "");

/** The service answers a wait after this many seconds at the latest. */
const WAIT_S = 25;
const FIRST_PAUSE_MS = 1_000;
const LONGEST_PAUSE_MS = 60_000;
/** So many rounds may follow each other without a pause. */
const QUICK_ROUNDS = 10;
/** Between looks while nobody watches, and after refusals that only a person can resolve. */
const REST_MS = 5 * 60_000;

/** Between half and all of `ms`, so that devices do not all come back at the same moment. */
const spread = (ms: number) => ms * (0.5 + Math.random() / 2);

export class Background {
  private readonly session: Session;
  private readonly around: Surroundings;
  private readonly heard: (result: Outcome | Error | "busy") => void;
  private unwatch: () => void = () => {};
  private wake: (() => void) | undefined;
  /** Something happened that was not taken into account yet. */
  private woken = false;
  private stopped = false;
  private ended: Promise<void> = Promise.resolve();

  /** `heard` gets the result of every synchronization, and "busy" before those that may take a while. */
  constructor(session: Session, around: Surroundings, heard: (result: Outcome | Error | "busy") => void) {
    this.session = session;
    this.around = around;
    this.heard = heard;
  }

  start(): void {
    this.unwatch = this.around.watch(() => this.nudge());
    this.ended = this.run();
  }

  /** Something changed: an edit, the connection, or the user wants it now. */
  nudge(): void {
    this.woken = true;
    this.wake?.();
  }

  async stop(): Promise<void> {
    this.stopped = true;
    this.unwatch();
    this.nudge();
    this.session.interrupt();
    await this.ended;
  }

  private async run(): Promise<void> {
    let failures = 0;
    let quick = 0;
    let first = true;
    while (!this.stopped) {
      this.woken = false;
      let pause: number;
      const { session } = this;
      if (session.isFree) {
        // Until it is connected.
        pause = Infinity;
        first = true;
      } else {
        const visible = this.around.isVisible();
        const started = session.host.now();
        try {
          if (first || failures > 0) this.heard("busy");
          const outcome = await session.wait(visible && !first && failures === 0 ? WAIT_S : 0);
          quick = session.host.now() - started < FIRST_PAUSE_MS ? quick + 1 : 0;
          failures = 0;
          first = false;
          if (this.stopped) break;
          this.heard(outcome);
          if (outcome === "removed" || outcome === "unknown") pause = REST_MS;
          else if (!visible) pause = spread(REST_MS);
          else pause = quick > QUICK_ROUNDS ? spread(FIRST_PAUSE_MS) : 0;
        } catch (error) {
          if (this.stopped) break;
          this.heard(error as Error);
          const passes = error instanceof SyncError && error.problem === "offline";
          pause = spread(passes ? Math.min(FIRST_PAUSE_MS * 2 ** failures, LONGEST_PAUSE_MS) : REST_MS);
          failures++;
        }
      }
      if (pause > 0 && !this.woken && !this.stopped) await this.rest(pause);
    }
  }

  private rest(ms: number): Promise<void> {
    return new Promise((resolve) => {
      const timer = ms === Infinity ? undefined : setTimeout(() => this.wake?.(), ms);
      this.wake = () => {
        clearTimeout(timer);
        this.wake = undefined;
        resolve();
      };
    });
  }
}
