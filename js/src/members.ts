// Managing the devices of a vault: adding, removing, and repairing after a restore.
// spec/PROTOCOL.md sections 8, 9 and 15.
//
// Removing a device replaces the vault. The administrator copies the content into a new one with new
// keys, and signs a note that sends every remaining device there. The note is the only thing that
// counts: whatever gets lost on the way, a device that asks for the old vault receives it.

import { compareBytes, toHex, type Bytes } from "./bytes.ts";
import { decode, encode } from "./cbor.ts";
import type { Granted } from "./connect.ts";
import {
  encodeTransition,
  openGrant,
  sealGrant,
  sign,
  successorProof,
  type Device as Member,
  type Transition,
} from "./control.ts";
import { toText } from "./http.ts";
import { cellOf, deviceKey, firstCursor, Place, vaultId } from "./place.ts";
import { codeText, openEntry, readCode, sheetOf, type RecoveryCode, type Sheet } from "./recovery.ts";
import { checked, damaged, invalid, isRefusal, refusal, Service, SyncError, type Host } from "./service.ts";
import { sizeOf, type View } from "./replica.ts";
import { enter, keepMembers, Session, type Outcome } from "./session.ts";
import { MemoryStore } from "./store.ts";
import { PAGE, paginate } from "./sync.ts";
import {
  decodeCreate,
  decodePage,
  encodeCreate,
  encodeNotes,
  encodeReplace,
  encodeSuccessor,
  type Note,
} from "./wire.ts";

/** Attempts at a change while other devices keep changing things too. */
const ATTEMPTS = 10;

const same = (a: Bytes, b: Bytes) => compareBytes(a, b) === 0;
const tooBusy = () => new SyncError("offline", "other devices keep changing the vault; try again");

/** Synchronizes, and throws if the vault cannot be managed now. */
async function ready(session: Session): Promise<void> {
  const outcome = await session.exchange(0);
  if (outcome === "current" || outcome === "full") return;
  const codes = { "read only": "read_only", moving: "read_only", unknown: "unknown_vault", removed: "not_allowed" } as const;
  throw refusal(codes[outcome]);
}

function requireAdmin(session: Session): void {
  if (!session.device.place.isAdmin) throw refusal("not_allowed");
}

/**
 * Adds a device to the list and gives what it needs to connect. Repeating it for the same key
 * changes nothing.
 */
export function admit(session: Session, name: string, key: Bytes, isAdmin: boolean): Promise<Granted> {
  return session.exclusive(async () => {
    requireAdmin(session);
    for (let attempt = 0; attempt < ATTEMPTS; attempt++) {
      await ready(session);
      const { members } = session.device;
      const known = members.devices.find((d) => same(d.key, key));
      if (known && known.isAdmin !== isAdmin) throw invalid("the device is connected already, in another role");
      if (!known) {
        const devices: Member[] = [...members.devices, { key, name, isAdmin }];
        try {
          await session.writeRoster({ ...members, revision: members.revision + 1, devices });
        } catch (error) {
          // Another administrator was faster, or an answer got lost.
          if (isRefusal(error, "conflict", "closed")) continue;
          throw error;
        }
      }
      const { identity, place } = session.device;
      const { vault, generation, adminPub } = place;
      return { origin: identity.origin, vault, generation, adminPub, access: place.accessFor(isAdmin) };
    }
    throw tooBusy();
  });
}

/** Removes a device. It keeps what it has, and gets nothing that is written from now on. */
export function remove(session: Session, key: Bytes): Promise<void> {
  return session.exclusive(async () => {
    requireAdmin(session);
    if (same(key, deviceKey(session.device.identity))) {
      throw invalid("a device cannot remove itself; use another administrator");
    }
    for (let attempt = 0; attempt < ATTEMPTS; attempt++) {
      // Also finds out whether an earlier attempt succeeded.
      await ready(session);
      if (!session.device.members.devices.some((d) => same(d.key, key))) return;
      // This may complete an earlier removal instead. Then the next round does this one.
      await replace(session, [key], false);
    }
    throw tooBusy();
  });
}

/**
 * Accepts a restored service: confirms that its copy of the vault is the right one, or puts a new
 * one in its place if the copy is gone.
 */
export function confirm(session: Session): Promise<Outcome> {
  return session.exclusive(async () => {
    requireAdmin(session);
    for (let attempt = 0; attempt < ATTEMPTS; attempt++) {
      const outcome = await session.exchange(0);
      const { place, members, identity } = session.device;
      if (outcome === "read only") {
        // Devices were added after the backup.
        if ((await session.fetchRoster()) < members.revision) await session.writeRoster(members);
        await place.admin(session.service, "POST", "/confirm", new Uint8Array(0));
      } else if (outcome === "unknown") {
        if (identity.chain.length > 0) {
          await session.service.plain("POST", "/v1/transitions", encodeNotes(identity.chain));
        }
        await replace(session, [], true);
      } else {
        return outcome;
      }
    }
    throw tooBusy();
  });
}

/**
 * Makes room in a vault so full that not even a deletion fits: puts a successor in its place that is
 * made without what this administrator has deleted. Gives whether anything changed.
 */
export async function makeRoom(session: Session): Promise<boolean> {
  const { client, place } = session.device;
  if (!place.isAdmin || !client.needsSuccessor) return false;
  const size = (view: View) => view.changes().reduce((sum, change) => sum + sizeOf(change), 0);
  const after = size(client.replica.confirmedAfterDeletions());
  // One attempt for each situation, because it sends the whole content.
  const now = `${session.fullUnder} ${after}`;
  if (after >= size(client.replica.state.confirmed) || session.triedRoom === now) return false;
  session.triedRoom = now;
  try {
    await replace(session, [], false);
    return true;
  } catch (error) {
    // It would not have become smaller, or the service has no room to prepare it.
    if (!isRefusal(error, "vault_quota", "staging_capacity", "host_disk_full")) throw error;
    return !same(session.device.place.vault, place.vault);
  }
}

/**
 * What this administrator decided about one generation, kept until that generation is replaced.
 *
 * The successor's identity and secrets belong to the decision and not to one attempt at it. An
 * attempt may have been committed and then lost with the service's disk. If the next one led to
 * another vault, devices that had already moved would be stranded.
 */
interface Decision {
  source: Bytes;
  place: Place;
  /** The request that creates the successor. Repeated, it has to be the same. */
  create: Bytes;
  /** Keys of the devices to leave behind. */
  remove: Bytes[];
}

const encodeDecision = ({ source, place, create, remove }: Decision): Bytes =>
  encode([source, place.vault, place.generation, place.accessFor(true).secret, create, remove]);

function decodeDecision(content: Bytes): Decision {
  const [source, vault, generation, secret, create, remove] = decode(content) as any[];
  return { source, place: Place.found(vault, generation, secret), create, remove };
}

function decide(session: Session, remove: Bytes[]): Decision {
  const { place: source, identity } = session.device;
  const { random } = session;
  const place = Place.found(vaultId(cellOf(source.vault), random), source.generation + 1, random(32));
  const create = encodeCreate(place.creation(identity.app, firstCursor(random), random));
  return { source: source.vault, place, create, remove };
}

/**
 * One attempt to replace the vault by one without `keys`. `lost` says that the service does not have
 * the vault any longer.
 *
 * An unfinished decision is carried out as it is. An earlier attempt may have reached the other
 * devices before a restore, so every device it kept may already have the successor's keys. Leaving
 * one more device out of the same successor would not keep it out.
 *
 * If something changed in the meantime, nothing happens, and the caller looks again.
 */
async function replace(session: Session, keys: Bytes[], lost: boolean): Promise<void> {
  const wanted = decide(session, keys);
  const decision = await session.keeper.update((device) => {
    if (!same(device.place.vault, wanted.source)) return undefined;
    const stored = device.extras.get("decision");
    const earlier = stored && decodeDecision(stored);
    if (earlier && same(earlier.source, wanted.source)) return earlier;
    device.extras.set("decision", encodeDecision(wanted));
    return wanted;
  });
  const head = session.device.client.cursor;
  if (!decision || (!lost && !head)) return;
  try {
    await attempt(session, decision, lost ? undefined : head);
  } catch (error) {
    // The last means that the prepared successor is gone: another administrator was faster, or
    // preparing it took more than a day.
    if (!isRefusal(error, "conflict", "closed", "unknown_vault")) throw error;
  }
}

async function attempt(session: Session, decision: Decision, head: Bytes | undefined): Promise<void> {
  const { service, random } = session;
  const { place: own, identity, members, client } = session.device;
  // Taken together, before anything else can change them.
  const { replica } = client;
  const confirmed = client.needsSuccessor ? replica.confirmedAfterDeletions() : replica.state.confirmed;
  const content = confirmed.changes();
  const pages = paginate(confirmed.changes(), PAGE);

  const { source, place: next, create } = decision;
  const proof = successorProof(next.adminSeed, source, next.vault, create);
  await own.admin(service, "POST", "/successors", encodeSuccessor(next.vault, create, proof));

  const { cursor: start } = decodeCreate(create);
  const answer = await next.member(service, "GET", `?after=${toText(start)}`);
  // An earlier attempt may have left its snapshot.
  const { snapshot: previous } = checked("invalid", () => decodePage(answer.content));
  const snapshot = random(16);
  await next.publish(service, identity.app, { previous, snapshot, through: start, pages });

  const left = new Set(decision.remove.map(toHex));
  const devices = members.devices.filter((d) => !left.has(toHex(d.key)));
  const move = { source, successor: next.vault, generation: next.generation };
  const transition: Transition = {
    ...move,
    opId: random(16),
    adminPub: next.adminPub,
    memberPub: next.memberPub,
    grants: devices.map((d) => [d.key, sealGrant(next.accessFor(d.isAdmin), move, d.key, random(32))]),
  };
  const body = encodeTransition(transition);
  const note: Note = { body, signature: sign(own.adminSeed, "transition", body) };
  const after = { ...members, revision: members.revision + 1, devices };
  const roster = next.storeRoster(identity.app, after, random);
  const request = encodeReplace({ head, rosterRev: members.revision, roster, snapshot, note });
  await own.admin(service, "POST", "/replace", request);

  // From here on this is the same as for every other device, except that the content is here
  // already.
  await session.keeper.update((device) => {
    // Another tab may have read the note before this one got here.
    if (!same(device.place.vault, source)) return;
    const access = openGrant(device.identity.delivery, transition);
    if (!access) throw damaged("the access to the new vault");
    enter(device, transition, access, note);
    keepMembers(device, after, random);
    device.client.adopt(next.vault, content, start, snapshot, session.time(), session.id);
    device.epoch++;
  });
}

// The recovery sheet ---------------------------------------------------------------------------

const MARK = "/c#recover=";

/** What to show or print. */
export interface NewSheet {
  /** 32 characters in groups of four. */
  code: string;
  /** The content of the QR code. */
  link: string;
  /**
   * There was a sheet before, and the vault's keys could not be changed. The service forgot what
   * that sheet opened, but someone who used it earlier, or an operator with a backup, could still
   * get in with it until a device is removed or another sheet is made.
   */
  earlierLingers?: Error;
}

function sheetFor(session: Session, code: RecoveryCode): NewSheet {
  const text = codeText(code);
  return { code: text.replace(/(.{4})(?=.)/g, "$1-"), link: `${session.device.identity.origin}${MARK}${text}` };
}

/**
 * The code of the present sheet, if this device has it. Another administrator may have replaced it, and
 * a code that opens nothing must not be shown.
 */
function heldCode({ extras, members, place }: Session["device"]): RecoveryCode | undefined {
  const [stored, sheet] = [extras.get("sheet"), members.sheet];
  if (!stored || !sheet || !place.isAdmin) return undefined;
  return (decode(stored) as string[]).map(readCode).find((code) => same(sheetOf(code).lookup, sheet.lookup));
}

/** The present sheet, if this device made it or was connected with it. */
export function heldRecovery(session: Session): NewSheet | undefined {
  const code = heldCode(session.device);
  return code && sheetFor(session, code);
}

/** Keeps the code where the administrator secret is. The present one stays beside it, because replacing it can fail. */
const hold = (session: Session, code: RecoveryCode) =>
  session.keeper.update((device) => {
    const codes = new Set([codeText(code)]);
    const present = heldCode(device);
    if (present) codes.add(codeText(present));
    device.extras.set("sheet", encode([...codes]));
  });

/** Makes a recovery sheet. An earlier one stops working. */
export function newRecovery(session: Session): Promise<NewSheet> {
  return session.exclusive(async () => {
    const code: RecoveryCode = { secret: session.random(16), cell: cellOf(session.device.place.vault) };
    await hold(session, code);
    const replaced = await setSheet(session, sheetOf(code));
    await hold(session, code);
    // Before anyone relies on it.
    const entry = openEntry(code, await kept(session.service, code));
    const { place } = session.device;
    if (!same(entry.vault, place.vault) || !same(entry.secret, place.accessFor(true).secret)) {
      throw damaged("the recovery note");
    }
    const sheet = sheetFor(session, code);
    if (replaced) {
      try {
        await renew(session);
      } catch (error) {
        sheet.earlierLingers = error as Error;
      }
    }
    return sheet;
  });
}

/** Makes the recovery sheet useless. Gives whether there was one. */
export function removeRecovery(session: Session): Promise<boolean> {
  return session.exclusive(async () => {
    const removed = await setSheet(session, null);
    await session.keeper.update((device) => void device.extras.delete("sheet"));
    if (removed) await renew(session);
    return removed;
  });
}

/** Gives whether there was one before. */
async function setSheet(session: Session, sheet: Sheet | null): Promise<boolean> {
  requireAdmin(session);
  let had = false;
  for (let attempt = 0; attempt < ATTEMPTS; attempt++) {
    await ready(session);
    const { members } = session.device;
    const present = members.sheet;
    if (sheet === null ? present === null : present !== null && same(present.lookup, sheet.lookup)) return had;
    had ||= present !== null;
    try {
      await session.writeRoster({ ...members, revision: members.revision + 1, sheet });
      return had;
    } catch (error) {
      if (!isRefusal(error, "conflict", "closed")) throw error;
    }
  }
  throw tooBusy();
}

/** Gives the vault new keys and keeps every device. */
async function renew(session: Session): Promise<void> {
  const before = session.device.place.generation;
  for (let attempt = 0; attempt < ATTEMPTS; attempt++) {
    await ready(session);
    if (session.device.place.generation > before) return;
    await replace(session, [], false);
  }
  throw tooBusy();
}

const kept = (service: Service, code: RecoveryCode) =>
  service.plain("GET", `/v1/recovery/${code.cell}/${toText(sheetOf(code).lookup)}`);

/** Reads a sheet: its link, or the code as someone typed it together with the service's address. */
export function readSheet(text: string, origin?: string): { origin: string; code: RecoveryCode } {
  const at = text.indexOf(MARK);
  if (at < 0 && !origin) throw invalid("the address of the service is missing; it was shown with the code", "no relay");
  let code: RecoveryCode;
  try {
    code = readCode((at < 0 ? text : text.slice(at + MARK.length)).trim());
  } catch (error) {
    throw invalid((error as Error).message, "not a code");
  }
  return { origin: at < 0 ? origin!.replace(/\/+$/, "") : text.slice(0, at).trim(), code };
}

/**
 * Connects this device with a recovery sheet. It becomes an administrator. `acceptRestored` is the
 * user's word that a service that was restored from a backup has the right copy. Without it, such a
 * service gives the error code `read_only`. `merge` is as for `Session.join`.
 */
export async function recover(
  session: Session,
  sheet: { origin: string; code: RecoveryCode },
  name: string,
  { acceptRestored = false, merge = true } = {},
): Promise<void> {
  session.requireFree();
  const { host, app } = session;
  const { origin, code } = sheet;
  for (let attempt = 0; attempt < ATTEMPTS; attempt++) {
    let note: Bytes;
    try {
      note = await kept(new Service(origin, host), code);
    } catch (error) {
      if (!isRefusal(error, "not_found")) throw error;
      throw invalid("the service does not know this access code; it may have been replaced by a newer one", "old sheet");
    }
    const entry = checked("damaged", () => openEntry(code, note));
    if (entry.app !== app) throw invalid(`the sheet belongs to ${entry.app}`, "other app");
    // Until the device is on the list, its access lives in memory only. Whoever stops here starts
    // over.
    const delivery = host.random(32);
    const { vault, generation, secret } = entry;
    const { adminPub } = Place.found(vault, generation, secret);
    const access = { secret, isAdmin: true };
    const draft = await Session.open(host, new MemoryStore(), app);
    await draft.join(delivery, { origin, vault, generation, adminPub, access }, true);
    const outcome = await draft.sync();
    // Replaced between the two calls. The service has another note now.
    if (outcome === "removed") continue;
    if (outcome === "unknown") throw refusal("unknown_vault");
    if (outcome === "moving") throw refusal("read_only");
    if (outcome === "read only") {
      if (!acceptRestored) throw refusal("read_only");
      await confirm(draft);
    }
    const granted = await admit(draft, name, deviceKey(draft.device.identity), true);
    await session.join(delivery, granted, merge);
    return session.exclusive(() => hold(session, code));
  }
  throw tooBusy();
}
