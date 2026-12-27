// What only this service has. Everything else is tested with the devices in js/service.

import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";

import { ed25519 } from "@noble/curves/ed25519.js";

import type { Bytes } from "../../js/src/bytes.ts";
import { decode } from "../../js/src/cbor.ts";
import { signRequest, toText } from "../../js/src/http.ts";
import { encodeCreate } from "../../js/src/wire.ts";
import { start, type Local } from "../tools/local.ts";
import { command } from "../tools/operator.ts";

const dir = mkdtempSync(join(tmpdir(), "kybisis-"));
const options = { dir, vars: { CREATE: "open", BROWSER_ORIGINS: "https://app.example" } };
let service: Local;
before(async () => void (service = await start(options)));
after(async () => {
  await service.stop();
  rmSync(dir, { recursive: true, force: true, maxRetries: 5 });
});

const random = (n: number): Bytes => crypto.getRandomValues(new Uint8Array(n));
const problem = async (answer: Response) => (decode(new Uint8Array(await answer.arrayBuffer())) as Map<string, unknown>).get("error");

function signed(vault: Bytes, key: Bytes, role: "member" | "admin", method: string, rest: string, body?: Bytes) {
  const uri = `${service.origin}/v1/vaults/${toText(vault)}${rest}`;
  const created = Math.floor(Date.now() / 1000);
  const headers = signRequest(key, {
    method, uri, created, expires: created + 60, nonce: random(16), role, ...(body && { body }),
  });
  return () => fetch(uri, { method, headers, ...(body && { body: body as BodyInit }) });
}

test("addresses that mean nothing never reach the object", async () => {
  for (const path of ["/", "/v1", "/v2/info", "/index.html", "/c/", "/healthz/", "/.env", "//v1/info"]) {
    const answer = await fetch(service.origin + path);
    assert.deepEqual([answer.status, answer.headers.get("kybisis-time")], [404, null], path);
  }
  assert.equal(await (await fetch(`${service.origin}/healthz`)).text(), "ok\n");
});

test("the operator's commands need the key", async () => {
  for (const authorization of ["", "Bearer ", "Bearer wrong", service.key, `bearer ${service.key}`]) {
    for (const [method, name] of [["GET", "status"], ["GET", "backup"], ["POST", "link"], ["POST", "restore"], ["GET", "none"]]) {
      const answer = await fetch(`${service.origin}/operator/${name}`, { method, headers: { authorization } });
      assert.deepEqual([answer.status, await problem(answer)], [404, "not_found"]);
    }
  }
  await assert.rejects(command({ ...service, key: "wrong" }, ["status"]), /does not know this key/);
  const answer = await fetch(`${service.origin}/operator/restore`, {
    method: "POST", headers: { authorization: `Bearer ${service.key}` }, body: random(500) as BodyInit,
  });
  assert.match(((await answer.json()) as { problem: string }).problem, /nothing was changed/);
  assert.match(await command(service, ["status"]), /vaults {7}0/);
  // Without a key, there are no such commands.
  const other = await start({ key: "" });
  try {
    for (const authorization of ["Bearer ", "Bearer"]) {
      assert.equal((await fetch(`${other.origin}/operator/status`, { headers: { authorization } })).status, 404);
    }
  } finally {
    await other.stop();
  }
});

test("pages of other sites may not use it", async () => {
  const from = async (origin: string, method = "GET") => {
    const answer = await fetch(`${service.origin}/v1/info`, { method, headers: { origin } });
    return [answer.status, answer.headers.get("access-control-allow-origin")];
  };
  assert.deepEqual(await from("https://app.example"), [200, "https://app.example"]);
  assert.deepEqual(await from("https://app.example", "OPTIONS"), [200, "https://app.example"]);
  assert.deepEqual(await from("https://other.example"), [200, null]);
  assert.equal((await from("https://other.example", "OPTIONS"))[1], null);
});

test("a recorded request does nothing, also after the object lost its memory", async () => {
  const [vault, member, admin] = [new Uint8Array([0, 0, 0, 0, ...random(12)]), random(32), random(32)];
  const create = encodeCreate({
    adminPub: ed25519.getPublicKey(admin),
    memberPub: ed25519.getPublicKey(member),
    cursor: new Uint8Array([...new Uint8Array(8), ...random(8)]),
    snapshot: random(16),
    manifest: random(50),
    roster: random(50),
  });
  assert.equal((await signed(vault, admin, "admin", "POST", "", create)()).status, 200);
  const usage = signed(vault, member, "member", "GET", "/usage");
  assert.equal((await usage()).status, 200);
  assert.equal(await problem(await usage()), "replayed");
  await service.stop();
  // Requests name whole seconds.
  await new Promise((r) => setTimeout(r, 1000));
  service = await start({ ...options, key: service.key, port: Number(new URL(service.origin).port) });
  assert.notEqual((await usage()).status, 200);
  await new Promise((r) => setTimeout(r, 1000));
  assert.equal((await signed(vault, member, "member", "GET", "/usage")()).status, 200);
  assert.match(await command(service, ["status"]), new RegExp(`${toText(vault)}  0.0 MiB of 1.0 MiB \\(default\\)`));
  await command(service, ["quota", "set", toText(vault), "5"]);
  assert.match(await command(service, ["status"]), /of 5.0 MiB\n?$/);
  for (const wrong of ["5MiB", "", " 6", "6.5", "-1", "0", "1e3", "NaN", "9".repeat(400)]) {
    await assert.rejects(command(service, ["quota", "set", toText(vault), wrong]), /whole number/, wrong);
  }
  for (const mib of ["6", undefined]) {
    const answer = await fetch(`${service.origin}/operator/quota`, {
      method: "POST", headers: { authorization: `Bearer ${service.key}` }, body: JSON.stringify({ vault: toText(vault), mib }),
    });
    assert.match(((await answer.json()) as { problem: string }).problem, /not a number/);
  }
  assert.match(await command(service, ["status"]), /of 5.0 MiB\n?$/);
  await command(service, ["quota", "clear", toText(vault)]);
  assert.match(await command(service, ["status"]), /of 1.0 MiB \(default\)$/);
});
