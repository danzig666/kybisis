// Synchronizes by itself while the app runs.

import { SyncError } from "./service.ts";
import type { Outcome, Session } from "./session.ts";

/** What the program can tell about where it runs. */
export interface Surroundings {
  /** Whether someone may be looking. Only then a live app keeps a request open to wait for news. */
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
const WAIT_S = 50;
const FIRST_PAUSE_MS = 1_000;
/** After failures, also those that only a person can resolve. */
const LONGEST_PAUSE_MS = 15 * 60_000;
/** So many rounds may follow each other without a pause. */
const QUICK_ROUNDS = 10;
/** Between looks at what others changed, unless the app is live and visible. */
const REST_MS = 60 * 60_000;
/** The same while the vault moves, which takes a moment. */
const MOVE_PAUSE_MS = 60_000;

/** Between half and all of `ms`, so that devices do not all come back at the same moment. */
const spread = (ms: number) => ms * (0.5 + Math.random() / 2);

export class Background {
  private readonly session: Session;
  private readonly around: Surroundings;
  private readonly isLive: boolean;
  private readonly heard: (result: Outcome | Error | "busy") => void;
  private unwatch: () => void = () => {};
  private wake: (() => void) | undefined;
  /** Something happened that was not taken into account yet. */
  private woken = false;
  private stopped = false;
  private ended: Promise<void> = Promise.resolve();

  /** `heard` gets the result of every synchronization, and "busy" before those that may take a while. */
  constructor(
    session: Session, around: Surroundings, isLive: boolean, heard: (result: Outcome | Error | "busy") => void,
  ) {
    this.isLive = isLive;
    this.session = session;
    this.around = around;
    this.heard = heard;
  }

  start(): void {
    let wasVisible = this.around.isVisible();
    this.unwatch = this.around.watch(() => {
      const isVisible = this.around.isVisible();
      const isHiding = wasVisible && !isVisible;
      wasVisible = isVisible;
      // Nobody needs news then.
      if (!isHiding) this.nudge();
    });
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
        const isLive = this.isLive && this.around.isVisible();
        const started = session.host.now();
        try {
          if (first || failures > 0) this.heard("busy");
          const outcome = await session.wait(isLive && !first && failures === 0 ? WAIT_S : 0);
          quick = session.host.now() - started < FIRST_PAUSE_MS ? quick + 1 : 0;
          failures = 0;
          first = false;
          if (this.stopped) break;
          this.heard(outcome);
          if (outcome === "removed" || outcome === "unknown") pause = REST_MS;
          else if (isLive) pause = quick > QUICK_ROUNDS ? spread(FIRST_PAUSE_MS) : 0;
          else pause = spread(outcome === "moving" ? MOVE_PAUSE_MS : REST_MS);
        } catch (error) {
          if (this.stopped) break;
          this.heard(error as Error);
          const passes = error instanceof SyncError && error.problem === "offline";
          pause = spread(passes ? Math.min(FIRST_PAUSE_MS * 2 ** failures, LONGEST_PAUSE_MS) : LONGEST_PAUSE_MS);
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
