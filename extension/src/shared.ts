// What the worker and the pages have in common.

import type { Options } from "../../js/src/kybisis.ts";
import { api } from "./api.ts";

declare global {
  /** Set by `build.mjs`. */
  const TEST: boolean;
  const LOOK_EVERY: number;
  const RETRY_AFTER: number;
  const QUIET_FOR: number;
}

/** Asks the worker to synchronize. It wakes up for that. */
export const WAKE = "wake";

export const isFirefox = api.runtime.getURL("").startsWith("moz");

export async function serverOf(): Promise<string | undefined> {
  const { server } = await api.storage.local.get("server");
  return typeof server === "string" ? server : undefined;
}

/** Everybody who opens the list uses the same database, which belongs to the extension alone. */
export async function options(): Promise<Options> {
  const { os } = await api.runtime.getPlatformInfo();
  const system = { win: "Windows", mac: "macOS", linux: "Linux", android: "Android", cros: "ChromeOS" }[os] ?? os;
  const relay = await serverOf();
  return {
    app: "io.github.danzig666.kybisis-list",
    deviceName: `${isFirefox ? "Firefox" : "Chrome"}, ${system}`,
    ...(relay && { relay }),
  };
}
