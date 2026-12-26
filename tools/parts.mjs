// Lists the parts of a released file as CycloneDX (SBOM). The same sources always give the same list.
//
//   node tools/parts.mjs cargo <package> <target>   a program
//   node tools/parts.mjs npm <folder>               the web files

import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";

const [kind, name, target] = process.argv.slice(2);
const byText = (a, b) => (a < b ? -1 : a > b ? 1 : 0);

/** A component. Without a checksum it is a part of this repository. */
function part(ecosystem, name, version, license, hash) {
  const purl = `pkg:${ecosystem}/${name.replace("@", "%40")}@${version}`;
  return {
    type: "library",
    ...(hash && { "bom-ref": purl }),
    name,
    version,
    ...(hash && { hashes: [hash] }),
    // Old packages write a slash.
    ...(license && { licenses: [{ expression: license.replaceAll(/\s*\/\s*/g, " OR ") }] }),
    ...(hash && { purl }),
  };
}

function cargo(name, target) {
  const sums = new Map();
  for (const block of readFileSync("Cargo.lock", "utf8").split("[[package]]")) {
    const value = (key) => block.match(new RegExp(`^${key} = "(.*)"`, "m"))?.[1];
    if (value("checksum")) sums.set(`${value("name")} ${value("version")}`, value("checksum"));
  }
  // What only runs while building, such as macros, is not in the file.
  const args = ["tree", "--locked", "-p", name, "--target", target, "-e", "normal,no-proc-macro"];
  const tree = execFileSync("cargo", [...args, "--prefix", "none", "--no-dedupe", "-f", "{p}|{l}"], { encoding: "utf8" });
  const parts = [...new Set(tree.trim().split(/\r?\n/))].map((line) => {
    const [, crate, version, license] = line.match(/^(\S+) v(\S+)[^|]*\|(.*)$/) ?? [];
    if (!crate) throw new Error(`cargo says: ${line}`);
    const content = sums.get(`${crate} ${version}`);
    return part("cargo", crate, version, license, content && { alg: "SHA-256", content });
  });
  return parts;
}

function npm(folder) {
  const { packages } = JSON.parse(readFileSync("package-lock.json", "utf8"));
  const found = new Map();
  const visit = (from) => {
    for (const name of Object.keys(packages[from].dependencies ?? {})) {
      // As Node looks for it: next to the one that needs it, then further up.
      let base = from;
      let at = `${base}/node_modules/${name}`;
      while (!packages[at] && base) {
        base = base.includes("/") ? base.slice(0, base.lastIndexOf("/")) : "";
        at = base ? `${base}/node_modules/${name}` : `node_modules/${name}`;
      }
      if (!packages[at]) throw new Error(`${from} needs ${name}, which the lock file does not have`);
      if (found.has(at)) continue;
      const { version, license, integrity } = packages[at];
      if (!integrity?.startsWith("sha512-")) throw new Error(`${name} has no checksum`);
      const content = Buffer.from(integrity.slice(7), "base64").toString("hex");
      found.set(at, part("npm", name, version, license, { alg: "SHA-512", content }));
      visit(at);
    }
  };
  visit(folder);
  const { name, version, license } = packages[folder];
  return [part("npm", name, version, license), ...found.values()];
}

const parts = kind === "cargo" && target ? cargo(name, target) : kind === "npm" && name ? npm(name) : undefined;
if (!parts) throw new Error("usage: parts.mjs cargo <package> <target> | npm <folder>");
const [whole, ...rest] = parts;
rest.sort((a, b) => byText(`${a.name} ${a.version}`, `${b.name} ${b.version}`));
const list = {
  bomFormat: "CycloneDX",
  specVersion: "1.6",
  version: 1,
  metadata: { component: { ...whole, type: "application" } },
  components: rest,
};
console.log(JSON.stringify(list, null, 1));
