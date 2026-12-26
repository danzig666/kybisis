// The Kybisis service for Cloudflare. docs/cloudflare.md says how to use it.

import type { Env } from "./cell.ts";

export { Cell } from "./cell.ts";

export default {
  async fetch(request, env): Promise<Response> {
    // Whatever looks around on the internet need not wake the object.
    const { pathname } = new URL(request.url);
    if (!/^\/(v1\/.*|operator\/.*|c|healthz)$/.test(pathname)) return new Response(null, { status: 404 });
    return env.CELL.get(env.CELL.idFromName("0")).fetch(request);
  },
} satisfies ExportedHandler<Env>;
