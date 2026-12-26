// Builds one bundle in two forms: a page for browsers, web views and TV web apps, and a userscript.
import { mkdirSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";

const here = (path) => fileURLToPath(new URL(path, import.meta.url));

const { outputFiles } = await build({
  entryPoints: [here("src/probe.ts")],
  bundle: true,
  write: false,
  minify: true,
  format: "iife",
  // webOS 5.x. Newer syntax is rewritten; missing library functions are in src/old-engines.ts.
  target: "chrome68",
  legalComments: "inline",
  charset: "ascii",
});
const script = outputFiles[0].text;

mkdirSync(here("dist"), { recursive: true });
writeFileSync(here("dist/probe.js"), script);
writeFileSync(
  here("dist/index.html"),
  `<!doctype html>
<html lang="en">
<meta charset="utf-8">
<meta name="viewport" content="width=device-width">
<title>Kybisis probe</title>
<style>body{margin:2em;background:#111;color:#eee}</style>
<body><script>${script.replaceAll("</script", "<\\/script")}</script></body>
</html>
`,
);
writeFileSync(
  here("dist/kybisis-probe.user.js"),
  `// ==UserScript==
// @name         Kybisis probe
// @namespace    kybisis
// @version      0.1.0
// @description  Checks whether a Kybisis client could run in this userscript manager.
// @match        https://example.org/*
// @grant        GM.getValue
// @grant        GM.setValue
// @grant        GM.xmlHttpRequest
// @noframes
// ==/UserScript==
${script}`,
);
console.log(`bundle: ${(script.length / 1024).toFixed(0)} KiB`);
