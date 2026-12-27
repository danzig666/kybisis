// The operator's commands for a service on Cloudflare. docs/cloudflare.md lists them.

import { spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, renameSync, rmSync, statSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { fileURLToPath } from "node:url";

import { decode, encode, type Value } from "../../js/src/cbor.ts";
import { passwordKey } from "../../js/src/wire.ts";

export interface Access {
  origin: string;
  key: string;
  /** What the first device of an app asks for. */
  password?: string;
}

const FILE = fileURLToPath(new URL("../operator.json", import.meta.url));
const DATABASE = "cell-0.db";
/** The layout of the tables, as in crates/server/src/store.rs. */
const LAYOUT = 3;

const HELP = `node tools/operator.ts <command>

  setup <address>          makes the operator's key and the password for first devices, gives them to Cloudflare
                           and keeps them in operator.json
  password [password]      another password, a new one or this one
  link                     a link that creates one vault
  status                   what each vault uses
  quota set <vault> <MiB>  a larger or smaller allowance for one vault
  quota clear <vault>      back to the default
  backup <directory>       a copy of everything, still encrypted
  restore <backup>         puts a copy in place of everything that is there`;

async function ask(access: Access, method: string, name: string, body?: Uint8Array | string): Promise<Response> {
  const answer = await fetch(`${access.origin}/operator/${name}`, {
    method,
    headers: { authorization: `Bearer ${access.key}` },
    ...(body !== undefined && { body: body as BodyInit }),
    redirect: "error",
  });
  if (answer.status === 404) throw new Error("the service does not know this key");
  if (!answer.ok) {
    const failure = decode(new Uint8Array(await answer.arrayBuffer()));
    throw new Error(`the service refused: ${failure instanceof Map ? String(failure.get("error")) : answer.status}`);
  }
  return answer;
}

async function told<T>(answer: Promise<Response>): Promise<T> {
  const content = (await (await answer).json()) as T & { problem?: string };
  if (content.problem) throw new Error(content.problem);
  return content;
}

interface Status {
  origin: string;
  create: string;
  databaseBytes: number;
  waiting: number;
  vaults: { vault: string; held: boolean; usedBytes: number; limitBytes: number; isDefault: boolean }[];
}

const mib = (bytes: number) => `${(bytes / 1048576).toFixed(1)} MiB`;

/** Runs a command and returns what to print. */
export async function command(access: Access, words: readonly string[]): Promise<string> {
  const [name, ...rest] = words;
  if (name === "link" && rest.length === 0) {
    const { link, minutes } = await told<{ link: string; minutes: number }>(ask(access, "POST", "link"));
    return `${link}\nIt creates one vault and works for ${minutes} minutes.`;
  }
  if (name === "status" && rest.length === 0) {
    const s = await told<Status>(ask(access, "GET", "status"));
    const lines = [`origin       ${s.origin}`, `new vaults   ${s.create}`, `database     ${mib(s.databaseBytes)}`];
    lines.push(`waiting      ${s.waiting}`, `vaults       ${s.vaults.length}`);
    for (const v of s.vaults) {
      const isOver = v.usedBytes > v.limitBytes ? ", over its allowance" : "";
      const held = v.held ? ", waits for an administrator" : "";
      lines.push(`${v.vault}  ${mib(v.usedBytes)} of ${mib(v.limitBytes)}${v.isDefault ? " (default)" : ""}${isOver}${held}`);
    }
    return lines.join("\n");
  }
  if (name === "quota" && ((rest[0] === "set" && rest.length === 3) || (rest[0] === "clear" && rest.length === 2))) {
    const [action, vault, size] = rest;
    const mib = action === "set" ? Number(size) : null;
    // What is no number would become null on the way, and that means the default.
    if (mib !== null && !(/^\d+$/.test(size!) && mib >= 1 && mib <= 1 << 20)) {
      throw new Error(`the allowance must be a whole number of MiB from 1 to 1048576, without a unit, and not ${size}`);
    }
    await told(ask(access, "POST", "quota", JSON.stringify({ vault, mib })));
    return "Done.";
  }
  if (name === "backup" && rest.length === 1) return backup(access, rest[0]!);
  if (name === "restore" && rest.length === 1) return restore(access, rest[0]!);
  throw new Error(HELP);
}

// Copies -------------------------------------------------------------------------------------

const schema = (name: string) => readFileSync(new URL(`../../crates/server/src/${name}`, import.meta.url), "utf8");

/** Writes a copy that both services can restore, and returns where it is. */
async function backup(access: Access, into: string): Promise<string> {
  const answer = await ask(access, "GET", "backup");
  if (answer.headers.get("content-type") === "application/json") await told(Promise.resolve(answer));
  const content = new Uint8Array(await answer.arrayBuffer());
  const stamp = new Date().toISOString().replace(/[-:]/g, "").replace(/\.\d+/, "");
  const done = join(into, `kybisis-${stamp}`);
  if (existsSync(done)) throw new Error(`${done} exists already`);
  // An unfinished copy never has a valid name.
  const partial = join(into, `partial-${stamp}`);
  mkdirSync(partial, { recursive: true, mode: 0o700 });
  try {
    const db = new DatabaseSync(join(partial, DATABASE));
    try {
      db.exec(`${schema("schema.sql")}${schema("moves.sql")}PRAGMA user_version = ${LAYOUT};BEGIN`);
      const view = new DataView(content.buffer);
      for (let at = 0; at < content.length; ) {
        const end = at + 4 + view.getUint32(at);
        const [table, names, values] = decode(content.subarray(at + 4, end)) as [string, string[], Value[]];
        const marks = names.map(() => "?").join(", ");
        const numbers = values.map((v) => (typeof v === "number" ? BigInt(v) : v)) as (null | bigint | string | Uint8Array)[];
        db.prepare(`INSERT INTO ${table} (${names.join(", ")}) VALUES (${marks})`).run(...numbers);
        at = end;
      }
      db.exec("COMMIT");
      const problems = [...db.prepare("PRAGMA foreign_key_check").all(), ...db.prepare("PRAGMA quick_check").all()];
      const counts = schema("audit.sql").split("-- : ").slice(1).flatMap((part) => db.prepare(part.slice(part.indexOf("\n"))).all());
      if (JSON.stringify(problems) !== '[{"quick_check":"ok"}]' || counts.length > 0) throw new Error("the copy is damaged");
    } finally {
      db.close();
    }
    renameSync(partial, done);
  } catch (error) {
    rmSync(partial, { recursive: true, force: true });
    throw error;
  }
  return done;
}

async function restore(access: Access, from: string): Promise<string> {
  const file = statSync(from).isDirectory() ? join(from, DATABASE) : from;
  const db = new DatabaseSync(file, { readOnly: true });
  const pieces: Uint8Array[] = [];
  let bytes = 0;
  try {
    const { user_version: layout } = db.prepare("PRAGMA user_version").get() as { user_version: number };
    if (layout !== LAYOUT) throw new Error(`${from} is not a backup that this version knows`);
    // Written back in this order, no row comes before what it belongs to.
    const tables = [
      "meta", "vaults", "transitions", "recovery", "images", "pages", "log", "receipts", "authorizations", "moves", "arrivals",
    ];
    for (const table of tables) {
      for (const row of db.prepare(`SELECT * FROM ${table}`).iterate()) {
        const piece = encode([table, Object.keys(row), Object.values(row) as Value[]]);
        const length = new Uint8Array(4);
        new DataView(length.buffer).setUint32(0, piece.length);
        pieces.push(length, piece);
        bytes += length.length + piece.length;
      }
    }
  } finally {
    db.close();
  }
  // One by one: there can be more rows than a call may have arguments.
  const content = new Uint8Array(bytes);
  let at = 0;
  for (const piece of pieces) {
    content.set(piece, at);
    at += piece.length;
  }
  const result = await told<{ vaults: number; closed: number; wrong: number }>(ask(access, "POST", "restore", content));
  const lines = [`${result.vaults} vaults are back. Each takes changes again once one of its administrators confirms it.`];
  if (result.closed > 0) lines.push(`${result.closed} had been replaced since the copy, and stay closed.`);
  if (result.wrong > 0) lines.push(`${result.wrong} replacements do not fit the copy.`);
  return lines.join("\n");
}

// Setting up ---------------------------------------------------------------------------------

/** Twelve letters and digits that nobody mixes up, for a remote control as well. */
const newPassword = () => [...randomBytes(12)].map((n) => "abcdefghijkmnpqrstuvwxyz23456789"[n % 32]).join("");

const read = () => JSON.parse(readFileSync(FILE, "utf8")) as Access;

/** Gives Cloudflare a secret. It stays through every later `wrangler deploy`. */
function keep(name: string, value: string) {
  const wrangler = fileURLToPath(new URL("../bin/wrangler.js", import.meta.resolve("wrangler")));
  const { status } = spawnSync(process.execPath, [wrangler, "secret", "put", name], {
    cwd: fileURLToPath(new URL("..", import.meta.url)),
    input: value,
    stdio: ["pipe", "inherit", "inherit"],
  });
  if (status !== 0) throw new Error(`Cloudflare did not take the secret ${name}`);
}

const write = (access: Access) => writeFileSync(FILE, `${JSON.stringify(access, undefined, 2)}\n`, { mode: 0o600 });

const entrance = ({ origin, password }: Access) =>
  `Enter this address in your apps:  ${origin}\nThe first device of each asks for:  ${password}`;

function setup(address: string): string {
  const { origin, protocol } = new URL(address);
  if (protocol !== "https:") throw new Error(`${address} does not start with https://`);
  // The password stays the same, because apps may have it built in.
  const password = (existsSync(FILE) && read().password) || newPassword();
  const access = { origin, key: randomBytes(32).toString("base64url"), password };
  keep("OPERATOR_KEY", access.key);
  write(access);
  keep("PASSWORD", password);
  return `${entrance(access)}\n\nBoth are in ${FILE}, with the operator's key. Whoever has that can make copies, but cannot read any content.`;
}

function change(password = newPassword()): string {
  const access = { ...read(), password: password.trim() };
  if (!passwordKey(access.origin, password)) {
    throw new Error("a password has 8 to 200 letters, digits or signs, without accents");
  }
  keep("PASSWORD", access.password);
  write(access);
  return `${entrance(access)}\n\nDevices that are connected already do not need it.`;
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const words = process.argv.slice(2);
  try {
    if (words[0] === "setup" && words.length === 2) {
      console.log(setup(words[1]!));
    } else if (words.length === 0 || words[0] === "help") {
      console.log(HELP);
    } else {
      if (!existsSync(FILE)) throw new Error("run `setup` with the address of the service first");
      const isPassword = words[0] === "password" && words.length <= 2;
      console.log(isPassword ? change(words[1]) : await command(read(), words));
    }
  } catch (error) {
    console.error((error as Error).message);
    process.exitCode = 1;
  }
}
