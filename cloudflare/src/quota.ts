// Storage allowance rules, as in crates/core/src/quota.rs.

import { Refused } from "./requests.ts";

export const MIB = 1 << 20;

/** Converts an operator's setting to bytes. */
export function allowance(mib: number): number {
  if (!Number.isInteger(mib) || mib < 1 || mib > 1 << 20) {
    throw new RangeError("the allowance must be a whole number of MiB from 1 to 1048576");
  }
  return mib * MIB;
}

const exceeded = (needed: number, limit: number) =>
  new Refused("vault_quota", { needed_bytes: String(needed), limit_bytes: String(limit) });

export function admitGrowth(used: number, added: number, limit: number): void {
  if (used + added > limit) throw exceeded(used + added, limit);
}

/** A compaction must fit or make the vault smaller, so one over its allowance can work its way back. */
export function admitCompaction(old: number, next: number, limit: number): void {
  if (next > limit && next >= old) throw exceeded(next, limit);
}
