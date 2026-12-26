// The service on this computer, in the program that Cloudflare runs it with. For tests and for a trial:
//
//   node tools/local.ts [port] [directory]

import { randomBytes } from "node:crypto";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

import { build } from "esbuild";
import { convertV4MiniflareOptions, Miniflare } from "miniflare";

const path = (name: string) => fileURLToPath(new URL(`../${name}`, import.meta.url));

/** The settings that are deployed. Whole-line comments are all that sets the file apart from JSON. */
export const settings = JSON.parse(readFileSync(path("wrangler.jsonc"), "utf8").replace(/^\s*\/\/.*$/gm, "")) as {
  compatibility_date: string;
  vars: Record<string, string | number | boolean>;
};

let script: Promise<string> | undefined;

/** One file, as `wrangler deploy` makes it. */
async function bundle(): Promise<string> {
  const { outputFiles } = await build({
    entryPoints: [path("src/index.ts")],
    bundle: true,
    write: false,
    format: "esm",
    target: "es2022",
    loader: { ".sql": "text" },
    external: ["cloudflare:workers"],
  });
  return outputFiles[0]!.text;
}

export interface Options {
  port?: number;
  /** Where the data is kept. Without it, the data is gone in the end. */
  dir?: string;
  key?: string;
  vars?: Record<string, string | number | boolean>;
}

export interface Local {
  origin: string;
  key: string;
  stop(): Promise<void>;
}

export async function start({ port = 0, dir, key = randomBytes(24).toString("base64url"), vars }: Options = {}): Promise<Local> {
  script ??= bundle();
  const service = new Miniflare(convertV4MiniflareOptions({
    modules: true,
    script: await script,
    compatibilityDate: settings.compatibility_date,
    host: "127.0.0.1",
    port,
    durableObjects: { CELL: { className: "Cell", useSQLite: true } },
    ...(dir !== undefined && { resourcePersistencePath: dir }),
    // Neither asks Cloudflare for anything.
    cf: false,
    telemetry: { enabled: false },
    bindings: { ...settings.vars, ...vars, OPERATOR_KEY: key },
  }));
  const { origin } = await service.ready;
  return { origin, key, stop: () => service.dispose() };
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const [port, dir] = process.argv.slice(2);
  const { command } = await import("./operator.ts");
  const local = await start({ port: Number(port ?? 8787), dir: dir ?? path(".wrangler/local") });
  console.log(`The service is at ${local.origin}. Ctrl+C ends it.`);
  console.log(await command(local, ["link"]));
}
