// Keeps the devices of a replayed exchange the way a store does.

import { toHex, type Bytes } from "../src/bytes.ts";
import { Device } from "../src/device.ts";
import { sameClient, type Storage } from "../src/fixtures.ts";
import { Place, type Identity } from "../src/place.ts";
import type { Client } from "../src/sync.ts";

const identity: Identity = { origin: "https://example.test", app: "test", delivery: new Uint8Array(32).fill(7), chain: [] };
const secret = new Uint8Array(32).fill(9);

/** Loading is slow, because it derives the vault's keys. `every` says how often to do it. */
export function stored(every: number): Storage {
  const devices: { device: Device; entries: Map<string, Bytes>; n: number }[] = [];
  const at = (n: number, client: Client) =>
    (devices[n] ??= { device: new Device(client, { identity, place: Place.found(client.vault, 0, secret) }), entries: new Map(), n: 0 });

  const write = (entries: Map<string, Bytes>, device: Device): number => {
    const changes = device.takeChanges();
    for (const [name, content] of changes) {
      if (content) entries.set(name, content);
      else if (!entries.delete(name)) throw new Error(`${name} was deleted, but never stored`);
    }
    return changes.size;
  };

  const check = (n: number, client: Client): string | undefined => {
    const kept = at(n, client);
    const { device, entries } = kept;
    if (device.client !== client) return "another client than the one that is kept";
    if (toHex(device.place.vault) !== toHex(client.vault)) {
      device.enter(identity, Place.found(client.vault, device.place.generation + 1, secret));
    }
    write(entries, device);
    if (write(entries, device) > 0) return "a second look finds more to store";
    if (kept.n++ % every !== 0) return undefined;
    const again = Device.load(entries)!;
    if (!sameClient(again.client, client)) return "the stored state is another one";
    const more = again.takeChanges();
    if (more.size > 0) return `after loading, ${[...more.keys()].join()} would be stored again`;
    // Nothing may be left over from earlier states.
    const { records, touched } = again.client.replica.state.confirmed;
    for (const key of records.keys()) touched.add(key);
    const count = new Device(again.client, { identity, place: again.place }).takeChanges();
    if (count.size !== entries.size) return `${entries.size} entries, not ${count.size}`;
    return undefined;
  };

  return {
    check,
    reload(n, client) {
      const kept = at(n, client);
      write(kept.entries, kept.device);
      kept.device = Device.load(kept.entries)!;
      return kept.device.client;
    },
  };
}
