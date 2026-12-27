// The operator's commands. tools/operator.ts sends them. Whoever has the key can do all of it, but the
// service has no key to any content.

import { sha256 } from "@noble/hashes/sha2.js";

import { concat, type Bytes } from "../../js/src/bytes.ts";
import { decode, encode, type Value } from "../../js/src/cbor.ts";
import { fromText, toText } from "../../js/src/http.ts";
import { collect, random, type Answer, type Cell } from "./cell.ts";
import { Refused, same } from "./requests.ts";
import { TABLES } from "./store.ts";

const LINK = 15 * 60_000;
/** The object has 128 MiB of memory for everything. */
const MAX_COPY = 48 * 1024 * 1024;

const json = (value: unknown): Answer => ({ body: JSON.stringify(value), type: "application/json" });
const text = (value: string) => new TextEncoder().encode(value);

export async function command(cell: Cell, request: Request, url: URL): Promise<Answer> {
  const key = cell.operatorKey;
  const given = request.headers.get("authorization");
  // Comparing digests takes a time that tells nothing about the key.
  if (!key || !given || !same(sha256(text(`Bearer ${key}`)), sha256(text(given)))) throw new Refused("not_found");
  const { store } = cell;
  switch (`${request.method} ${url.pathname.slice("/operator/".length)}`) {
    case "GET status": {
      const vaults = store.vaults().map(({ id, held, usage }) => ({
        vault: toText(id), held, usedBytes: usage.used, limitBytes: usage.limit, isDefault: usage.inherited,
      }));
      return json({
        origin: cell.origin(url), create: cell.creators, defaultBytes: store.defaultBytes, databaseBytes: cell.db.size,
        waiting: cell.waiters, vaults,
      });
    }
    case "POST link": {
      if (cell.create === "closed") return problem("CREATE is closed, so no vault can be created");
      const token = random(16);
      cell.write(() => store.authorize(token, Date.now() + LINK));
      cell.plan();
      return json({ link: `${cell.origin(url)}/c#setup=${toText(token)}`, minutes: LINK / 60_000 });
    }
    case "POST quota": {
      const { vault, mib } = JSON.parse(new TextDecoder().decode(await collect(request, 1024))) as {
        vault: string;
        mib: number | null;
      };
      const id = fromText(vault, 16);
      if (!id) return problem("that is not the ID of a vault");
      if (mib !== null && typeof mib !== "number") return problem("the allowance is not a number");
      try {
        cell.write(() => store.setQuota(id, mib ?? undefined));
      } catch (error) {
        if (error instanceof RangeError) return problem(error.message);
        throw error;
      }
      cell.wakeVault(id);
      return json({});
    }
    case "GET backup":
      if (cell.db.size > MAX_COPY) return problem("the database is too large for a copy");
      return { body: copy(cell), type: "application/octet-stream" };
    case "POST restore": {
      const content = await collect(request, MAX_COPY);
      let result;
      try {
        result = cell.write(() => store.restore(pieces(content), random(8)));
      } catch (error) {
        return problem(`nothing was changed, because this is no usable copy: ${(error as Error).message}`);
      }
      cell.wakeAll();
      cell.plan();
      return json({ vaults: store.vaults().length, ...result });
    }
    default:
      throw new Refused("not_found");
  }
}

/** For people. */
const problem = (message: string): Answer => json({ problem: message });

/** Each piece is its length in four bytes and an array: table, names of the columns, and the values. */
function copy(cell: Cell): ReadableStream<Uint8Array> {
  // Read at once, so that everything belongs to the same moment.
  const rows: [string, Record<string, SqlStorageValue>][] = [];
  for (const table of TABLES) for (const row of cell.db.run(`SELECT * FROM ${table}`)) rows.push([table, row]);
  let at = 0;
  return new ReadableStream({
    pull(controller) {
      const next = rows[at];
      if (!next) return controller.close();
      rows[at++] = ["", {}];
      const [table, row] = next;
      const values = Object.values(row).map((v) => (v instanceof ArrayBuffer ? new Uint8Array(v) : v));
      const piece = encode([table, Object.keys(row), values as Value[]]);
      const length = new Uint8Array(4);
      new DataView(length.buffer).setUint32(0, piece.length);
      controller.enqueue(concat(length, piece));
    },
  });
}

function* pieces(content: Bytes): Generator<{ table: string; names: string[]; values: (null | number | string | Bytes)[] }> {
  const view = new DataView(content.buffer, content.byteOffset, content.byteLength);
  for (let at = 0; at < content.length; ) {
    const end = at + 4 + view.getUint32(at);
    const [table, names, values] = decode(content.subarray(at + 4, end)) as [string, string[], never[]];
    yield { table, names, values };
    at = end;
  }
}
