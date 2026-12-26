// Builds the library for browsers:
//
//   dist/kybisis.js    one file that defines `Kybisis`, for userscripts and pages without modules
//   dist/modules/      modules that load exporting and the camera only when they are used
//   dist/test/         what the browser tests need

import { rmSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";

const here = (path) => fileURLToPath(new URL(path, import.meta.url));

/** webOS 5.x. Newer syntax is rewritten. `src/old-engines.ts` has the missing library functions. */
const common = { bundle: true, minify: !process.env.KYBISIS_READABLE, target: "chrome68", charset: "ascii", metafile: true };

rmSync(here("dist"), { recursive: true, force: true });
const results = await Promise.all([
  build({
    ...common,
    entryPoints: [here("src/index.ts")],
    inject: [here("src/old-engines.ts")],
    format: "iife",
    globalName: "Kybisis",
    outfile: here("dist/kybisis.js"),
  }),
  build({
    ...common,
    entryPoints: [here("src/index.ts")],
    inject: [here("src/old-engines.ts")],
    format: "esm",
    splitting: true,
    outdir: here("dist/modules"),
  }),
  build({
    ...common,
    entryPoints: [here("browser/page.ts")],
    inject: [here("src/old-engines.ts")],
    format: "esm",
    splitting: true,
    outdir: here("dist/test"),
  }),
]);
for (const { metafile } of results.slice(0, 2)) {
  for (const [name, { bytes }] of Object.entries(metafile.outputs)) {
    console.log(`${(bytes / 1024).toFixed().padStart(5)} KiB  ${name}`);
  }
}
