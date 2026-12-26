// The hybrid logical clock, spec/PROTOCOL.md section 4.

/** Candidate, like in the specification. */
const MAX_DRIFT_MS = 5 * 60 * 1000;
/** 2026-01-01. No edit is older, so an earlier clock is wrong. */
export const EARLIEST_MS = Date.UTC(2026, 0, 1);
const MAX_COUNTER = 0xffffffff;

export interface Time {
  wallMs: number;
  /** The service's time minus this device's, from a verified answer. */
  offsetMs?: number | undefined;
}

/** Undefined if the clock is clearly wrong. */
export function adjusted(time: Time): number | undefined {
  const ms = Math.max(0, time.wallMs + (time.offsetMs ?? 0));
  return ms >= EARLIEST_MS ? ms : undefined;
}

/** The latest stamp to accept now. */
export function horizon(time: Time): number | undefined {
  const now = adjusted(time);
  return now === undefined ? undefined : now + MAX_DRIFT_MS;
}

/** The largest time and counter used or accepted so far. */
export interface Clock {
  readonly ms: number;
  readonly counter: number;
}

export const isLater = (a: Clock, b: Clock) => a.ms > b.ms || (a.ms === b.ms && a.counter > b.counter);

export const latest = (a: Clock, b: Clock | undefined): Clock =>
  b !== undefined && isLater(b, a) ? { ms: b.ms, counter: b.counter } : a;

export function tick(clock: Clock, now: number): Clock {
  if (now > clock.ms) return { ms: now, counter: 0 };
  if (clock.counter === MAX_COUNTER) return { ms: clock.ms + 1, counter: 0 };
  return { ms: clock.ms, counter: clock.counter + 1 };
}
