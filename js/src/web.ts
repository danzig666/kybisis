// The host in browsers, web views and Node: `fetch` and `crypto`.

import type { Host } from "./service.ts";

export const webHost: Host = {
  async request({ method, url, headers, body, timeoutMs, signal }) {
    const end = new AbortController();
    const abort = () => end.abort();
    const timer = setTimeout(abort, timeoutMs);
    if (signal?.aborted) abort();
    signal?.addEventListener("abort", abort);
    try {
      const response = await fetch(url, {
        method,
        headers,
        ...(body && { body: body as Uint8Array<ArrayBuffer> }),
        signal: end.signal,
        credentials: "omit",
        cache: "no-store",
        redirect: "error",
        referrerPolicy: "no-referrer",
      });
      const content = new Uint8Array(await response.arrayBuffer());
      return { status: response.status, header: (name) => response.headers.get(name), body: content };
    } finally {
      clearTimeout(timer);
      signal?.removeEventListener("abort", abort);
    }
  },
  random: (length) => crypto.getRandomValues(new Uint8Array(length)),
  now: () => Date.now(),
};
