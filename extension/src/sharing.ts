// Shares the browser's bookmarks, if the user wants that.

import { toHex } from "../../js/src/bytes.ts";
import type { Kybisis } from "../../js/src/kybisis.ts";
import { deviceKey } from "../../js/src/place.ts";
import { api } from "./api.ts";
import { emptyBase, reconcile, type Base, type Edit, type Question } from "./bookmarks.ts";
import { isFirefox } from "./shared.ts";

export const COLLECTION = "bookmarks";

/** What `storage.local` has about it. */
export interface Stored {
  /** Whether the user wants it. */
  shareBookmarks?: boolean;
  /** The state when the browser and the records last agreed, and whose records those were. */
  bookmarkBase?: { of: string; base: Base };
  bookmarkQuestion?: Question;
  bookmarkAnswer?: Question & { remove: boolean };
}

export const stored = async <N extends keyof Stored>(name: N): Promise<Stored[N]> =>
  ((await api.storage.local.get(name)) as Stored)[name];
export const store = (values: Stored) => api.storage.local.set(values as Record<string, unknown>);

/** To be called whenever anything may have changed, here or elsewhere. */
export async function share(sync: Kybisis): Promise<void> {
  try {
    await bring(sync);
  } catch (error) {
    // The list has to go on. The next time finds the same to do.
    console.error(error);
  }
}

async function bring(sync: Kybisis): Promise<void> {
  const { bookmarks } = api;
  const { session, status } = sync;
  if (!bookmarks || !(await stored("shareBookmarks")) || !status.isConnected || session.isFree) {
    // Whatever happens to the bookmarks from now on, it was not meant for the others.
    await api.storage.local.remove(["bookmarkBase", "bookmarkQuestion", "bookmarkAnswer"]);
    return;
  }
  // As long as the first copy is on its way, nothing says that a bookmark was deleted.
  if (status.syncedMs === undefined || status.progress) return;

  const { place, identity } = session.device;
  const of = `${toHex(place.vault)} ${toHex(deviceKey(identity))}`;
  const last = await stored("bookmarkBase");
  // The first comparison needs what the others have now. Otherwise it would add all of it again.
  if (last?.of !== of && status.state !== "current") return;
  const base = last?.of === of ? last.base : emptyBase();
  const save = (now: Base) => store({ bookmarkBase: { of, base: now } });
  const answer = await stored("bookmarkAnswer");
  const records = {
    list: () => sync.collection(COLLECTION).list(),
    write: (edits: readonly Edit[]) =>
      sync.batch((batch) => {
        for (const edit of edits) {
          if (edit.do === "delete") batch.delete(COLLECTION, edit.id);
          else batch[edit.do](COLLECTION, edit.id, edit.fields);
        }
      }),
  };
  const question = await reconcile(base, bookmarks, records, { isFirefox, save, ...(answer && { answer }) });
  await save(base);
  if (question) await store({ bookmarkQuestion: question });
  else await api.storage.local.remove(["bookmarkQuestion", "bookmarkAnswer"]);
}
