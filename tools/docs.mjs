// Checks that every test named in docs/tests.md exists, and every place that a document links to.
import { execFileSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";

const all = execFileSync("git", ["ls-files"], { encoding: "utf8" }).split("\n");
const files = all.filter((file) => /^(crates|sim|js|extension|android|cloudflare)\/.*\.(rs|ts|kt)$/.test(file));
const tests = new Set();
for (const file of files) {
  const text = readFileSync(file, "utf8");
  for (const [, name] of text.matchAll(/#\[(?:tokio::)?test[^\]]*\]\s*(?:#\[[^\]]*\]\s*)*(?:async )?fn (\w+)/g)) tests.add(name);
  for (const [, name] of text.matchAll(/^\s*test\(\s*"([^"]+)"/gm)) tests.add(name);
  for (const [, name] of text.matchAll(/@Test\s+fun `([^`]+)`/g)) tests.add(name);
}
const rows = readFileSync("docs/tests.md", "utf8").split("\n").filter((line) => /^\| [A-Z]\d\d/.test(line));
const named = rows.flatMap((row) => [...row.matchAll(/`([^`]+)`/g)].map(([, name]) => name));
const missing = named.filter((name) => !tests.has(name));
const problems = named.filter((name) => !tests.has(name)).map((name) => `docs/tests.md: no test ${name}`);

// As GitHub makes them from headings.
const anchors = (file) =>
  [...readFileSync(file, "utf8").matchAll(/^#+ (.*)$/gm)].map(([, heading]) =>
    heading
      .replace(/\[([^\]]*)\]\([^)]*\)/g, "$1")
      .trim()
      .toLowerCase()
      .replace(/[^\p{L}\p{N} _-]/gu, "")
      .replace(/ /g, "-"),
  );
let links = 0;
for (const file of all.filter((file) => file.endsWith(".md") && file !== "docs/implementation-plan.md")) {
  for (const [, link] of readFileSync(file, "utf8").matchAll(/\]\(([^)\s]+)\)/g)) {
    if (/^[a-z]+:/.test(link)) continue;
    links++;
    const [path, anchor] = link.split("#");
    const target = path ? join(dirname(file), path) : file;
    const isThere = existsSync(target) && (!anchor || !target.endsWith(".md") || anchors(target).includes(anchor));
    if (!isThere) problems.push(`${file}: ${link}`);
  }
}

console.log(`${rows.length} situations, ${named.length} names, ${tests.size} tests, ${links} links`);
if (rows.length < 20) problems.push("docs/tests.md: the table was not understood");
if (problems.length > 0) {
  console.error(problems.join("\n"));
  process.exit(1);
}
