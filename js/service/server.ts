// The real server and the Rust client, for the tests in this directory:
//
//   cargo build -p kybisis-server -p kybisis-client && npm run test:service --prefix js
//
// With KYBISIS_SERVICE=cloudflare it is the service in `cloudflare` instead, on this computer.

import { execFile, spawn, type ChildProcess } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import type { Value } from "../src/cbor.ts";
import { publicKey } from "../src/hpke.ts";
import { admit } from "../src/members.ts";
import { SyncError, type Host } from "../src/service.ts";
import { Session } from "../src/session.ts";
import { MemoryStore, type Store } from "../src/store.ts";
import { UserscriptStore } from "../src/userscript.ts";
import { Storage } from "../test/manager.ts";
import { webHost } from "../src/web.ts";

const exe = process.platform === "win32" ? ".exe" : "";
const bin = process.env.KYBISIS_BIN ?? fileURLToPath(new URL("../../target/debug/", import.meta.url));
const run = promisify(execFile);

interface Local {
  key: string;
  origin: string;
  stop(): Promise<void>;
}

/** The parts of `cloudflare/tools` that are used here. It is not a part of this package. */
export const cloudflare = process.env.KYBISIS_SERVICE === "cloudflare" && {
  ...((await import(new URL("../../cloudflare/tools/local.ts", import.meta.url).href)) as {
    start(options: object): Promise<Local>;
  }),
  ...((await import(new URL("../../cloudflare/tools/operator.ts", import.meta.url).href)) as {
    command(access: { origin: string; key: string }, words: string[]): Promise<string>;
  }),
};

/** Whether the tests run with the storage of a userscript manager. */
export const inUserscript = process.env.KYBISIS_STORE === "userscript";

/** One device's storage. Every call gives it to another user, such as a tab. */
export function storage(): () => Store {
  if (inUserscript) {
    let n = 0;
    const shared = new Storage(() => n++ % 4);
    return () => new UserscriptStore(shared.tab(), "test", webHost);
  }
  const shared = new MemoryStore();
  return () => new MemoryStore(shared);
}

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
  private local: Local | undefined;
  private readonly settings: object;
  /** Whether it is the service in `cloudflare`. */
  private readonly isLocal: boolean;

  private constructor(port: number, top: string, storage: string, pages: string[], origin?: string, isOwn = false) {
    this.isLocal = cloudflare !== false && !isOwn;
    this.dir = mkdtempSync(join(tmpdir(), "kybisis-"));
    this.origin = origin ?? `http://127.0.0.1:${port}`;
    this.settings = {
      port,
      dir: join(this.dir, "data"),
      vars: {
        CREATE: /create = "(\w+)"/.exec(top)?.[1] ?? "key",
        PASSWORD: /password = "(.*)"/.exec(top)?.[1] ?? "",
        OPEN_VAULTS: /open_vaults = (\d+)/.exec(storage)?.[1] ?? 100,
        BROWSER_ORIGINS: pages.join(" "),
        ORIGIN: this.origin,
      },
    };
    writeFileSync(
      join(this.dir, "kybisis.toml"),
      `origin = "${this.origin}"\nlisten = "127.0.0.1:${port}"\ndata_dir = "data"\n${top}\n` +
        `browser_origins = ${JSON.stringify(pages)}\n\n[tls]\nmode = "off"\n\n[storage]\ndefault_vault_mib = 1\n${storage}\n`,
    );
  }

  /**
   * `pages`: the web pages that may use it. `origin`: a way to it that hears the port first. `isOwn`: never the
   * one in `cloudflare`.
   */
  static async start(
    top = 'create = "key"', storage = "", pages = ["*"], origin?: string, hear?: (port: number) => void, isOwn = false,
  ): Promise<Server> {
    const port = await freePort();
    hear?.(port);
    const server = new Server(port, top, storage, pages, origin, isOwn);
    await server.resume();
    return server;
  }

  async resume(): Promise<void> {
    if (cloudflare && this.isLocal) return void (this.local = await cloudflare.start(this.settings));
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
    await this.local?.stop();
    this.local = undefined;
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
    if (cloudflare && this.isLocal) {
      // The other one restores while it is stopped.
      const isPaused = !this.local;
      if (isPaused) await this.resume();
      const { key } = this.local!;
      const origin = `http://127.0.0.1:${(this.settings as { port: number }).port}`;
      const words = args.map((word) => word.replace(/^--(vault|mib)=/, "")).filter((word) => word !== "--from");
      const said = await cloudflare.command({ origin, key }, words);
      if (isPaused) await this.pause();
      return said;
    }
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

  async create(name: string, store = storage()(), host: Host = webHost): Promise<Session> {
    const session = await Session.open(host, store, "test");
    await session.create(await this.link(), name);
    return session;
  }

  /** Adds a device without the relay. */
  async add(admin: Session, name: string, options: { store?: Store; host?: Host; isAdmin?: boolean } = {}) {
    const session = await Session.open(options.host ?? webHost, options.store ?? storage()(), "test");
    const delivery = webHost.random(32);
    const granted = await admit(admin, name, publicKey(delivery), options.isAdmin ?? false);
    await session.join(delivery, granted, true);
    return session;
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

export const put = (session: Session, id: string, text: string) =>
  session.edit((replica, time, opId) => replica.put("notes", id, fields({ text }), opId(), time));

export const text = (session: Session, id: string) => values(session, "notes", id)?.text;

/** Everything in the collection `notes`, for comparing devices. */
export function notes(session: Session): string {
  const view = session.device.client.replica.view().filter((c) => c.collection === "notes" && c.state.fields);
  return JSON.stringify(view.map((c) => [c.id, text(session, c.id)]));
}

export const names = (session: Session) => session.device.members.devices.map((d) => d.name).sort();

/** A connection that loses requests and answers. */
export class Flaky implements Host {
  /** Every request, and whether it was lost. */
  readonly log: { method: string; path: string; body: Uint8Array | undefined }[] = [];
  /** Decides what happens to a request: `before` it arrives, or its answer `after` it did. */
  lose: (n: number, method: string, path: string) => "before" | "after" | undefined = () => undefined;
  lost = 0;

  readonly request: Host["request"] = async (request) => {
    const path = new URL(request.url).pathname;
    const loss = this.lose(this.log.push({ method: request.method, path, body: request.body }), request.method, path);
    if (loss) this.lost++;
    if (loss === "before") throw new Error("the connection failed");
    const answer = await webHost.request(request);
    if (loss === "after") throw new Error("the connection broke");
    return answer;
  };

  readonly random = webHost.random;
  readonly now = webHost.now;
}

/** Repeats something until the connection holds. Everything else that goes wrong counts. */
export async function insist<T>(run: () => Promise<T>, attempts = 60): Promise<T> {
  for (let n = 1; ; n++) {
    try {
      return await run();
    } catch (error) {
      if (!(error instanceof SyncError && error.problem === "offline") || n === attempts) throw error;
    }
  }
}
