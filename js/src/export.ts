// Exporting content to an encrypted file, and importing such a file, spec/PROTOCOL.md section 16.
//
// The file is in the age format. Its library is only loaded by apps that import this module.

import { Decrypter, Encrypter } from "age-encryption";

import { readArchive, writeArchive } from "./archive.ts";
import { compareBytes, type Bytes } from "./bytes.ts";
import { encode, type Value } from "./cbor.ts";
import { EditError, sizeOf, type Change, type Replica } from "./replica.ts";
import type { RecordState } from "./record.ts";
import { damaged, invalid } from "./service.ts";
import type { Session } from "./session.ts";

/**
 * The passphrase has 140 random bits, so making each guess slow adds nothing. This takes a fraction
 * of a second and 32 MiB, also on a small device.
 */
const WORK = 15;
const LENGTH = 28;
/** Crockford's base 32. */
const ALPHABET = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const PAGE_BYTES = 240 * 1024;

const grouped = (text: string) => text.replace(/(.{4})(?=.)/g, "$1-");

/** The passphrase someone meant when typing. What does not look like one of ours stays as it is. */
export function typedPassphrase(text: string): string {
  const tidy = text.replace(/[ -]/g, "").toUpperCase().replace(/O/g, "0").replace(/[IL]/g, "1");
  return tidy.length === LENGTH && /^[0-9A-HJKMNP-TV-Z]+$/.test(tidy) ? grouped(tidy) : text;
}

export interface Archive {
  app: string;
  createdMs: number;
  records: Change[];
}

/** Everything the app sees, also what was not sent yet. The passphrase is kept nowhere. */
export async function exportContent(session: Session): Promise<{ file: Bytes; passphrase: string }> {
  const { device, app } = session;
  // What a clock far ahead wrote is not visible yet. In a file without a clock it would replace what
  // the user sees now.
  const content = device.client.replica.view();
  const pages: Change[][] = [];
  let used = PAGE_BYTES;
  for (const change of content) {
    const size = sizeOf(change);
    if (used + size > PAGE_BYTES) {
      pages.push([]);
      used = 0;
    }
    pages[pages.length - 1]!.push(change);
    used += size;
  }
  const header = {
    app,
    vault: device.isConnected ? device.place.vault : new Uint8Array(16),
    generation: device.isConnected ? device.place.generation : 0,
    createdMs: session.host.now(),
  };
  const passphrase = grouped(Array.from(session.random(LENGTH), (b) => ALPHABET[b & 31]!).join(""));
  const encrypter = new Encrypter();
  encrypter.setPassphrase(passphrase);
  encrypter.setScryptWorkFactor(WORK);
  const file = await encrypter.encrypt(writeArchive(header, pages));
  // Read back before anyone relies on it.
  const again = await openExport(file, passphrase);
  if (again.records.length !== content.length) throw damaged("the export");
  return { file, passphrase };
}

/** Nothing of the file is used if any part of it is damaged. */
export async function openExport(file: Bytes, passphrase: string): Promise<Archive> {
  const decrypter = new Decrypter();
  decrypter.addPassphrase(typedPassphrase(passphrase));
  let content: Bytes;
  try {
    content = await decrypter.decrypt(file);
  } catch (error) {
    throw invalid(`the passphrase does not open this file: ${(error as Error).message}`);
  }
  try {
    const { header, records } = readArchive(content);
    return { app: header.app, createdMs: header.createdMs, records: [...records.values()] };
  } catch {
    throw damaged("the export");
  }
}

/** What an import would do, or did. */
export interface Import {
  /** Records that are not here. */
  added: Change[];
  /** Records that are here with other values. */
  different: Change[];
  /** Records that were deleted here. */
  deletedHere: Change[];
  /** How many are the same in both. */
  same: number;
  /** How many the archive only knows as deleted. An import never deletes anything. */
  deletedThere: number;
  /** About how much the added records take. */
  addedBytes: number;
}

function valuesOf(state: RecordState): Map<string, Value> | undefined {
  if (!state.fields) return undefined;
  const values = new Map<string, Value>();
  for (const [name, { op }] of state.fields) if (op !== "clear") values.set(name, op.set);
  return values;
}

/** Compares an archive with what is here. */
export function previewImport(replica: Replica, app: string, archive: Archive): Import {
  if (archive.app !== app) throw invalid(`the export is from ${archive.app}, and this is ${app}`);
  const result: Import = { added: [], different: [], deletedHere: [], same: 0, deletedThere: 0, addedBytes: 0 };
  for (const change of archive.records) {
    const there = valuesOf(change.state);
    if (!there) {
      result.deletedThere++;
      continue;
    }
    const state = replica.get(change.collection, change.id);
    const here = state && valuesOf(state);
    if (!state) {
      result.added.push(change);
      result.addedBytes += sizeOf(change);
    } else if (!here) {
      result.deletedHere.push(change);
    } else if (compareBytes(encode(here), encode(there)) === 0) {
      result.same++;
    } else {
      result.different.push(change);
    }
  }
  return result;
}

/**
 * Adds the records that are missing here, as new edits by this device. With `overwrite`, those that
 * differ or were deleted here also get the archive's values. All of it is saved, or nothing. Doing
 * it again changes nothing.
 */
export async function importContent(session: Session, archive: Archive, overwrite: boolean): Promise<Import> {
  let result: Import | undefined;
  await session.edit((replica, time, opId) => {
    result = previewImport(replica, session.app, archive);
    const changes = overwrite ? [...result.added, ...result.different, ...result.deletedHere] : result.added;
    for (const { collection, id, state } of changes) {
      const there = valuesOf(state)!;
      const before = replica.get(collection, id);
      for (const name of (before && valuesOf(before)?.keys()) ?? []) {
        if (!there.has(name)) replica.clearField(collection, id, name, opId(), time);
      }
      try {
        replica.put(collection, id, there, opId(), time);
      } catch (error) {
        if (!(error instanceof EditError && error.problem === "too large" && there.size > 1)) throw error;
        // A record can be larger than one edit may be.
        for (const field of there) replica.put(collection, id, new Map([field]), opId(), time);
      }
    }
  });
  return result!;
}

