// Builds the packages: dist/chrome and dist/firefox. With --test, dist/test-chrome and
// dist/test-firefox, which wake up more often and let the tests reach the list.

import { cpSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";

const here = (path) => fileURLToPath(new URL(path, import.meta.url));
const isTest = process.argv.includes("--test");

/** The user allows the one server that they enter. Without TLS, only this computer is possible. */
const servers = ["https://*/*", "http://127.0.0.1/*", "http://localhost/*"];

const manifest = (browser) => ({
  manifest_version: 3,
  name: "__MSG_name__",
  description: "__MSG_description__",
  default_locale: "en",
  version: "0.1.0",
  action: { default_popup: "popup.html", default_title: "__MSG_name__" },
  options_ui: { page: "page.html", open_in_tab: true },
  // Nobody can click on the browser's questions in a test.
  permissions: ["activeTab", "alarms", "storage", ...(isTest ? ["bookmarks"] : [])],
  ...(isTest
    ? { host_permissions: ["http://127.0.0.1/*"] }
    : { optional_host_permissions: servers, optional_permissions: ["bookmarks"] }),
  content_security_policy: {
    extension_pages:
      "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data: blob:; " +
      "connect-src https: http://127.0.0.1:* http://localhost:*; base-uri 'none'; form-action 'none'",
  },
  ...(browser === "chrome"
    ? { minimum_chrome_version: "120", background: { service_worker: "worker.js" } }
    : {
        background: { scripts: ["worker.js"] },
        browser_specific_settings: {
          gecko: { id: "list@kybisis.danzig666.github.io", strict_min_version: "128.0" },
        },
      }),
});

for (const browser of ["chrome", "firefox"]) {
  const out = here(`dist/${isTest ? "test-" : ""}${browser}`);
  rmSync(out, { recursive: true, force: true });
  mkdirSync(out, { recursive: true });
  await build({
    entryPoints: { worker: here("src/worker.ts"), page: here("src/page.ts") },
    outdir: out,
    bundle: true,
    minify: !isTest,
    format: "iife",
    target: browser === "chrome" ? "chrome120" : "firefox128",
    charset: "ascii",
    define: {
      TEST: String(isTest),
      // Minutes. Browsers do not keep to less than half a minute outside of tests.
      LOOK_EVERY: isTest ? "0.05" : "60",
      RETRY_AFTER: isTest ? "0.03" : "1",
      // Seconds.
      QUIET_FOR: isTest ? "0.1" : "2",
    },
  });
  cpSync(here("pages"), out, { recursive: true });
  cpSync(here("_locales"), `${out}/_locales`, { recursive: true });
  writeFileSync(`${out}/manifest.json`, JSON.stringify(manifest(browser), null, 2));
}
