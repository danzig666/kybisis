// The addresses, spec/PROTOCOL.md sections 12 and 14. Every one has a single spelling.

import type { Bytes } from "../../js/src/bytes.ts";
import { fromText } from "../../js/src/http.ts";
import type { Role } from "./auth.ts";
import type { Side } from "./relay.ts";
import { MAX_ESCROW, MAX_NOTE, MAX_ROSTER, Refused } from "./requests.ts";
import { LIMITS } from "./store.ts";

export const MAX_WAIT_S = 50;

/** Encoding adds identifiers and field names to what is limited. */
const ROOM = 1024;
const MAX_CREATE = 64 * 1024 + MAX_ROSTER;

/** What can be done with a vault, by whom, and how large the body may be. */
const ACTIONS = {
  create: ["POST", "", "admin", MAX_CREATE],
  read: ["GET", "", "member", 0],
  append: ["POST", "/log", "member", LIMITS.fragment + ROOM],
  usage: ["GET", "/usage", "member", 0],
  confirm: ["POST", "/confirm", "admin", ROOM],
  snapshot: ["GET", "/snapshots/{id}", "member", 0],
  pin: ["POST", "/snapshots/{id}/pin", "member", ROOM],
  page: ["GET", "/snapshots/{id}/pages/{kind}/{n}", "member", 0],
  begin: ["POST", "/uploads", "member", ROOM],
  put: ["PUT", "/uploads/{id}/pages/{kind}/{n}", "member", LIMITS.snapshotPage],
  commit: ["POST", "/uploads/{id}/commit", "member", LIMITS.fragment + ROOM],
  discard: ["DELETE", "/uploads/{id}", "member", 0],
  roster: ["GET", "/roster", "member", 0],
  setRoster: ["PUT", "/roster", "admin", MAX_ROSTER + MAX_ESCROW + ROOM],
  prepare: ["POST", "/successors", "admin", MAX_CREATE + ROOM],
  replace: ["POST", "/replace", "admin", MAX_NOTE + MAX_ROSTER + MAX_ESCROW + ROOM],
  history: ["GET", "/history/{n}", "member", 0],
  depart: ["POST", "/move", "admin", MAX_NOTE + MAX_ROSTER + ROOM],
  departing: ["GET", "/move", "admin", 0],
  stay: ["DELETE", "/move/{id}", "admin", 0],
  finish: ["POST", "/move/{id}/finish", "admin", MAX_NOTE + ROOM],
  announce: ["POST", "/arrival", "admin", MAX_CREATE],
  arrival: ["GET", "/arrival", "admin", 0],
  activate: ["POST", "/arrival/activate", "admin", MAX_ROSTER + ROOM],
  withdraw: ["DELETE", "/arrival", "admin", 0],
} as const satisfies Record<string, readonly [string, string, Role, number]>;
export type Action = keyof typeof ACTIONS;

export const roleOf = (action: Action): Role => ACTIONS[action][2];
export const largestBody = (action: Action): number => ACTIONS[action][3];

export type Route =
  | { to: "health" | "handoff" | "info" | "transitions" }
  | { to: "connect" | "join" }
  | { to: "recovery"; cell: number; lookup: Bytes }
  | { to: "send" | "end"; session: Bytes; side: Side; n: number }
  | { to: "receive"; session: Bytes; side: Side; n: number; waitS: number }
  | {
      to: "vault";
      id: Bytes;
      action: Action;
      /** A snapshot, or an attempt to move. */
      target: Bytes;
      kind: 0 | 1;
      n: number;
      after: Bytes | undefined;
      waitS: number;
    };

const NONE = new Uint8Array(16);

function number(text: string): number {
  const n = Number(text);
  if (!/^(0|[1-9][0-9]{0,9})$/.test(text) || n > 0xffffffff) throw new Refused("bad_request");
  return n;
}

function id(text: string): Bytes {
  const bytes = fromText(text, 16);
  if (!bytes) throw new Refused("not_found");
  return bytes;
}

const wait = (text: string) => Math.min(number(text), MAX_WAIT_S);

/** `query` is what follows the question mark, or undefined if there is none. */
export function route(method: string, path: string, query: string | undefined): Route {
  const parts = path.split("/").slice(1);
  const call = `${method} ${path}`;
  if (call === "GET /healthz") return { to: "health" };
  if (call === "GET /c") return { to: "handoff" };
  if (call === "GET /v1/info") return { to: "info" };
  if (call === "POST /v1/transitions") return { to: "transitions" };
  if (call === "POST /v1/connect") return { to: "connect" };
  if (call === "POST /v1/connect/join") return { to: "join" };
  const [version, area, first, ...rest] = parts;
  if (version !== "v1" || first === undefined) throw new Refused("not_found");
  if (area === "recovery" && method === "GET" && rest.length === 1) {
    return { to: "recovery", cell: number(first), lookup: id(rest[0]!) };
  }
  if (area === "connect") return relayRoute(method, id(first), rest, query);
  if (area === "vaults") return vaultRoute(method, id(first), rest, query);
  throw new Refused("not_found");
}

function relayRoute(method: string, session: Bytes, rest: string[], query: string | undefined): Route {
  const [side, n, ...more] = rest;
  if ((side !== "display" && side !== "reader") || more.length > 0) throw new Refused("not_found");
  if (method === "GET" && n !== undefined) {
    if (query !== undefined && !query.startsWith("wait=")) throw new Refused("bad_request");
    return { to: "receive", session, side, n: number(n), waitS: query === undefined ? 0 : wait(query.slice(5)) };
  }
  if (query === undefined && method === "POST" && n !== undefined) return { to: "send", session, side, n: number(n) };
  if (query === undefined && method === "DELETE" && n === undefined) return { to: "end", session, side, n: 0 };
  throw new Refused("not_found");
}

function vaultRoute(method: string, vault: Bytes, rest: string[], query: string | undefined): Route {
  const route: Extract<Route, { to: "vault" }> = {
    to: "vault", id: vault, action: "read", target: NONE, kind: 0, n: 0, after: undefined, waitS: 0,
  };
  const names = Object.keys(ACTIONS) as Action[];
  const action = names.find((name) => {
    const [itsMethod, pattern] = ACTIONS[name];
    const parts = pattern.split("/").slice(1);
    return itsMethod === method && parts.length === rest.length && parts.every((p, i) => p[0] === "{" || p === rest[i]);
  });
  if (!action) throw new Refused("not_found");
  route.action = action;
  ACTIONS[action][1].split("/").slice(1).forEach((part, i) => {
    const text = rest[i]!;
    if (part === "{id}") route.target = id(text);
    if (part === "{n}") route.n = number(text);
    if (part === "{kind}") {
      if (text !== "data" && text !== "index") throw new Refused("not_found");
      route.kind = text === "data" ? 0 : 1;
    }
  });
  if (query === undefined) return route;
  if (action !== "read") throw new Refused("bad_request");
  for (const pair of query.split("&").filter((p) => p !== "")) {
    const [, name, value] = /^(after|wait)=(.*)$/.exec(pair) ?? [];
    if (name === "wait") route.waitS = wait(value!);
    else route.after = name === "after" ? fromText(value!, 16) : undefined;
    if (name !== "wait" && !route.after) throw new Refused("bad_request");
  }
  return route;
}
