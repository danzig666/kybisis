// The two durable stores a browser-side client can get.

declare const GM: any;

export interface Store {
  name: string;
  /** Whether `set` with several keys is all or nothing. */
  atomic: boolean;
  get(key: string): Promise<string | undefined>;
  set(values: Record<string, string>): Promise<void>;
}

export function indexedDbStore(): Promise<Store> {
  return new Promise((resolve, reject) => {
    const request = indexedDB.open("kybisis-probe", 1);
    request.onupgradeneeded = () => request.result.createObjectStore("kv");
    request.onerror = () => reject(request.error);
    request.onsuccess = () => {
      const db = request.result;
      resolve({
        name: "IndexedDB",
        atomic: true,
        get: (key) =>
          new Promise((done, fail) => {
            const get = db.transaction("kv").objectStore("kv").get(key);
            get.onsuccess = () => done(get.result);
            get.onerror = () => fail(get.error);
          }),
        set: (values) =>
          new Promise((done, fail) => {
            // Ignored by engines that predate it; those always flush.
            const tx = db.transaction("kv", "readwrite", { durability: "strict" });
            for (const key of Object.keys(values)) tx.objectStore("kv").put(values[key], key);
            tx.oncomplete = () => done();
            tx.onabort = () => fail(tx.error);
          }),
      });
    };
  });
}

/** Shared by every tab the script runs in, on every site, without transactions. */
export function userscriptStore(): Store {
  return {
    name: "GM storage",
    atomic: false,
    get: (key) => GM.getValue(key),
    set: async (values) => {
      for (const key of Object.keys(values)) await GM.setValue(key, values[key]);
    },
  };
}
