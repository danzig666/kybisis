// Synchronizes while no page of the extension is open.
//
// The browser ends this program whenever it likes, also in the middle of a request. So nothing here
// is remembered in variables: the list, the edits that wait and the progress are in the database,
// and alarms say when to go on.

import { Kybisis } from "../../js/src/kybisis.ts";
import { api } from "./api.ts";
import { options, WAKE } from "./shared.ts";
import { share } from "./sharing.ts";

/** About once an hour, for what others changed. */
const LOOK = "look";
/** Goes off if this program ended before it was done. */
const RETRY = "retry";

let running: Promise<void> | undefined;
let again = false;

function run(): Promise<void> {
  again = true;
  running ??= (async () => {
    try {
      while (again) {
        again = false;
        await once();
      }
    } finally {
      running = undefined;
    }
  })();
  return running;
}

async function once(): Promise<void> {
  await api.alarms.create(RETRY, { delayInMinutes: RETRY_AFTER });
  try {
    const { isConnected, state } = await Kybisis.once(await options(), share);
    await plan(isConnected && state !== "removed");
  } catch (error) {
    // Such as a full disk. Trying at once would not help.
    console.error(error);
    await plan(true);
  }
  await api.alarms.clear(RETRY);
}

/** Browsers may lose alarms, so this makes sure every time. */
async function plan(isNeeded: boolean): Promise<void> {
  if (!isNeeded) await api.alarms.clear(LOOK);
  else if (!(await api.alarms.get(LOOK))) {
    // Not every device at the same moment.
    const delayInMinutes = LOOK_EVERY * (0.5 + Math.random() / 2);
    await api.alarms.create(LOOK, { delayInMinutes, periodInMinutes: LOOK_EVERY });
  }
}

let quiet: ReturnType<typeof setTimeout> | undefined;

/** Somebody who changes one bookmark often changes several. What this program does counts too. */
function bookmarked(): void {
  // In case the browser ends this program before the time is over.
  void api.alarms.create(RETRY, { delayInMinutes: RETRY_AFTER });
  clearTimeout(quiet);
  quiet = setTimeout(() => void run(), QUIET_FOR * 1000);
}

let isListening = false;
function listen(): void {
  const { bookmarks } = api;
  if (!bookmarks || isListening) return;
  isListening = true;
  for (const event of ["onCreated", "onRemoved", "onChanged", "onMoved"] as const) bookmarks[event].addListener(bookmarked);
}

// Browsers wake this program only for what it asks for at once.
listen();
api.permissions.onAdded.addListener(() => {
  listen();
  void run();
});
api.runtime.onStartup.addListener(() => void run());
api.runtime.onInstalled.addListener(() => void run());
api.alarms.onAlarm.addListener(() => void run());
api.runtime.onMessage.addListener((message, sender, respond) => {
  if (message !== WAKE || sender.id !== api.runtime.id) return undefined;
  void run().then(() => respond(true));
  // The answer comes later. Until then the browser has a reason to let this run.
  return true;
});
