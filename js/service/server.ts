// The real server and the Rust client, for the tests in this directory:
//
//   cargo build -p kybisis-server -p kybisis-client && npm run test:service --prefix js

import { execFile, spawn, type ChildProcess } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import type { Value } from "../src/cbor.ts";
import type { Host } from "../src/service.ts";
import { Session } from "../src/session.ts";
import { MemoryStore } from "../src/store.ts";
import { webHost } from "../src/web.ts";

const exe = process.platform === "win32" ? ".exe" : "";
const bin = process.env.KYBISIS_BIN ?? fileURLToPath(new URL("../../target/debug/", import.meta.url));
const run = promisify(execFile);

const freePort = () =>
  new Promise<number>((resolve, reject) => {
    const probe = createServer();
    probe.on("error", reject);
    probe.listen(0, "127.0.0.1", () => {
      const { port } = probe.address() as { port: number };
      probe.close(() => resolve(port));
    });
  });

export class Server {
  readonly dir: string;
  readonly origin: string;
  private child: ChildProcess | undefined;

  private constructor(port: number) {
    this.dir = mkdtempSync(join(tmpdir(), "kybisis-"));
    this.origin = `http://127.0.0.1:${port}`;
    writeFileSync(
      join(this.dir, "kybisis.toml"),
      `origin = "${this.origin}"\nlisten = "127.0.0.1:${port}"\ndata_dir = "data"\ncreate = "key"\n` +
        `browser_origins = ["*"]\n\n[tls]\nmode = "off"\n\n[storage]\ndefault_vault_mib = 1\n`,
    );
  }

  static async start(): Promise<Server> {
    const server = new Server(await freePort());
    await server.resume();
    return server;
  }

  async resume(): Promise<void> {
    const child = spawn(join(bin, `kybisis${exe}`), ["serve", "--config", join(this.dir, "kybisis.toml")], {
      stdio: ["ignore", "ignore", "inherit"],
    });
    this.child = child;
    for (let i = 0; i < 200; i++) {
      if (child.exitCode !== null) throw new Error("the server ended");
      if (await fetch(`${this.origin}/healthz`).then((r) => r.ok, () => false)) return;
      await new Promise((r) => setTimeout(r, 50));
    }
    throw new Error("the server does not answer");
  }

  async pause(): Promise<void> {
    const child = this.child;
    this.child = undefined;
    if (!child || child.exitCode !== null) return;
    const ended = new Promise((resolve) => child.once("exit", resolve));
    child.kill();
    await ended;
  }

  async stop(): Promise<void> {
    await this.pause();
    rmSync(this.dir, { recursive: true, force: true, maxRetries: 5 });
  }

  /** An operator's command. */
  async command(...args: string[]): Promise<string> {
    const { stdout } = await run(join(bin, `kybisis${exe}`), [...args, "--config", join(this.dir, "kybisis.toml")]);
    return stdout;
  }

  async link(): Promise<string> {
    return (await this.command("link")).split("\n")[0]!.trim();
  }

  /** The Rust client, for the device `name`. */
  async rust(name: string, ...args: string[]): Promise<string> {
    const { stdout } = await run(join(bin, `kybisis-client${exe}`), ["--data", join(this.dir, `${name}.db`), ...args]);
    return stdout;
  }

  rustProcess(name: string, ...args: string[]): ChildProcess {
    return spawn(join(bin, `kybisis-client${exe}`), ["--data", join(this.dir, `${name}.db`), ...args]);
  }

  async create(name: string, store = new MemoryStore(), host: Host = webHost): Promise<Session> {
    return Session.create(host, store, await this.link(), "test", name);
  }
}

export const fields = (values: Record<string, Value>) => new Map(Object.entries(values));

/** The live values of a record as this device sees them. */
export function values(session: Session, collection: string, id: string): Record<string, Value> | undefined {
  const state = session.device.client.replica.get(collection, id);
  if (!state?.fields) return undefined;
  const out: Record<string, Value> = {};
  for (const [name, { op }] of state.fields) if (op !== "clear") out[name] = op.set;
  return out;
}
