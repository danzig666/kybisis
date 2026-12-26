// Talking to one service: signed requests, its clock, and its refusals. spec/PROTOCOL.md sections
// 11 and 12.

import type { Bytes } from "./bytes.ts";
import type { Time } from "./clock.ts";
import { fromText, signRequest, toText } from "./http.ts";
import { decodeFailure, decodeInfo, VERSION, type Failure } from "./wire.ts";

export interface HostRequest {
  method: string;
  url: string;
  headers: Record<string, string>;
  body: Bytes | undefined;
  timeoutMs: number;
  /** Ends the request early. */
  signal: AbortSignal | undefined;
}

export interface HostAnswer {
  status: number;
  /** The value of a header, by its name in lower case. */
  header(name: string): string | null | undefined;
  body: Bytes;
}

/** What the platform has to provide besides storage. */
export interface Host {
  /**
   * Sends a request with a check of the certificate and without following redirects or sending
   * cookies. Rejects if there is no answer.
   */
  request(request: HostRequest): Promise<HostAnswer>;
  /** Bytes from a generator for cryptography. */
  random(length: number): Bytes;
  /** Milliseconds since 1970, right or wrong. */
  now(): number;
}

export type Problem =
  /** That takes a vault, and this app is not connected to one. */
  | "not connected"
  /** The service cannot be reached. Nothing is lost; try again later. */
  | "offline"
  /** The service refused in a way that synchronizing does not resolve by itself. See `code`. */
  | "refused"
  /** Something breaks the protocol, or is not what it should be. */
  | "invalid"
  /** Content that does not decrypt, or that the administrator did not sign. */
  | "damaged"
  /** The local copy cannot be read or written. */
  | "storage";

/** Why devices could not be connected, as far as there is something to tell the user. */
export type Reason =
  /** Nothing that leads to a device, a service or a recovery sheet. */
  | "not a code"
  | "expired"
  | "used"
  | "wrong digits"
  | "declined"
  /** Digits need to be looked up somewhere, and this app has no relay. */
  | "no relay"
  /** The code or sheet is for another app. */
  | "other app"
  | "old sheet";

export class SyncError extends Error {
  readonly problem: Problem;
  readonly failure: Failure | undefined;
  readonly reason: Reason | undefined;
  constructor(problem: Problem, message: string, failure?: Failure, reason?: Reason) {
    super(message);
    this.problem = problem;
    this.failure = failure;
    this.reason = reason;
  }

  /** The service's reason, such as `vault_quota`. */
  get code(): string | undefined {
    return this.failure?.code;
  }
}

export const refusal = (code: string): SyncError =>
  new SyncError("refused", `the service refused: ${code}`, {
    code,
    snapshot: undefined,
    neededBytes: undefined,
    limitBytes: undefined,
    note: undefined,
  });

export const invalid = (message: string, reason?: Reason) => new SyncError("invalid", message, undefined, reason);
export const damaged = (what: string) => new SyncError("damaged", `${what} cannot be trusted`);

/** Someone ended it on purpose. */
export class Cancelled extends Error {
  constructor() {
    super("cancelled");
  }
}

/** Whether the service refused with one of these codes. */
export const isRefusal = (error: unknown, ...codes: string[]): error is SyncError =>
  error instanceof SyncError && error.code !== undefined && codes.indexOf(error.code) >= 0;

/** Turns what goes wrong with content from elsewhere into a typed error. */
export function checked<T>(problem: "invalid" | "damaged", read: () => T): T {
  try {
    return read();
  } catch (error) {
    throw error instanceof SyncError ? error : new SyncError(problem, (error as Error).message);
  }
}

export interface Answer {
  content: Bytes;
  /** Changes when the service was restored from a backup. */
  restoreId: Bytes | undefined;
}

/** A refusal also carries the restore ID. */
export type Refused = SyncError & { restoreId?: Bytes | undefined };

/** The keys a device signs with. */
export interface Seeds {
  member: Bytes;
  admin: Bytes | undefined;
}

const LIFETIME_S = 60;
const TIMEOUT_MS = 90_000;

/** Throws unless certificates protect the way to `origin`. The service's time depends on it. */
export function checkOrigin(origin: string): string {
  const found = /^(https?):\/\/([^/?#@\s]+?)(?::[0-9]{1,5})?$/.exec(origin);
  if (!found) throw invalid(`${origin} is not the address of a service`);
  const local = /^(127\.0\.0\.1|\[::1\]|localhost)$/.test(found[2]!);
  if (found[1] !== "https" && !local) throw invalid(`${origin} does not use https`);
  return origin;
}

export class Service {
  readonly origin: string;
  readonly host: Host;
  /** The service's clock minus this device's, once an answer has told. */
  private offsetMs: number | undefined;
  /** Revision of the vault's allowance in the last answer that had one. */
  policy: string | undefined;

  constructor(origin: string, host: Host) {
    this.origin = checkOrigin(origin);
    this.host = host;
  }

  time(): Time {
    return { wallMs: this.host.now(), offsetMs: this.offsetMs };
  }

  async info(): Promise<{ cell: number; create: string }> {
    const { content } = await this.send("GET", "/v1/info", {}, undefined);
    const info = checked("invalid", () => decodeInfo(content));
    if (info.versions.indexOf(VERSION) < 0) throw invalid("the service speaks another version of the protocol");
    return info;
  }

  /** Sends one signed request below `/v1/vaults/{vault}`. */
  async call(
    seeds: Seeds,
    role: "member" | "admin",
    method: string,
    vault: Bytes,
    rest: string,
    body?: Bytes,
    signal?: AbortSignal,
  ): Promise<Answer> {
    const seed = role === "admin" ? seeds.admin : seeds.member;
    if (!seed) throw refusal("not_allowed");
    const path = `/v1/vaults/${toText(vault)}${rest}`;
    const attempt = () => {
      const { wallMs, offsetMs } = this.time();
      const created = Math.max(0, Math.floor((wallMs + (offsetMs ?? 0)) / 1000));
      const nonce = this.host.random(16);
      const uri = this.origin + path;
      const expires = created + LIFETIME_S;
      const headers = signRequest(seed, { method, uri, created, expires, nonce, role, ...(body && { body }) });
      if (body) headers["content-type"] = "application/cbor";
      return this.send(method, path, headers, body, signal);
    };
    try {
      return await attempt();
    } catch (error) {
      // That answer carried the right time, so one more try can succeed. A request that was used
      // before was delivered twice by something on the way, and the first answer is lost. Every
      // request can be repeated.
      if (isRefusal(error, "clock_skew", "replayed")) return attempt();
      throw error;
    }
  }

  /** Sends a request without a signature. */
  async plain(method: string, path: string, body?: Bytes, token?: Bytes, signal?: AbortSignal): Promise<Bytes> {
    const headers: Record<string, string> = {};
    if (body) headers["content-type"] = "application/cbor";
    if (token) headers["kybisis-token"] = toText(token);
    return (await this.send(method, path, headers, body, signal)).content;
  }

  private async send(
    method: string,
    path: string,
    headers: Record<string, string>,
    body: Bytes | undefined,
    signal?: AbortSignal,
  ): Promise<Answer> {
    const sent = this.host.now();
    let answer: HostAnswer;
    try {
      answer = await this.host.request({
        method,
        url: this.origin + path,
        headers,
        body,
        timeoutMs: TIMEOUT_MS,
        signal,
      });
    } catch (error) {
      throw new SyncError("offline", `the service cannot be reached: ${(error as Error)?.message ?? error}`);
    }
    this.noteTime(answer.header("kybisis-time"), sent);
    this.policy = answer.header("kybisis-policy") ?? this.policy;
    const restoreId = fromText(answer.header("kybisis-restore-id") ?? "", 8);
    if (answer.status >= 200 && answer.status < 300) return { content: answer.body, restoreId };
    let failure: Failure;
    try {
      failure = decodeFailure(answer.body);
    } catch {
      // A proxy, a captive portal or something else that is not the service.
      throw new SyncError("offline", `unexpected answer ${answer.status}`);
    }
    // Being busy is no different from being away.
    if (failure.code === "busy" || failure.code === "internal") throw new SyncError("offline", failure.code);
    const message =
      failure.neededBytes !== undefined ?
        `the vault is full: ${failure.neededBytes} bytes needed, ${failure.limitBytes} allowed`
      : `the service refused: ${failure.code}`;
    const refused: Refused = new SyncError("refused", message, failure);
    refused.restoreId = restoreId;
    throw refused;
  }

  private noteTime(header: string | null | undefined, sent: number) {
    if (!header || !/^[0-9]{1,15}$/.test(header)) return;
    // The answer was written somewhere between sending and now. Long waits end at once when it is
    // written, so the present moment is the better guess for them.
    const now = this.host.now();
    const guess = now - sent > 2000 ? now : Math.floor((sent + now) / 2);
    this.offsetMs = Number(header) - guess;
  }
}
