// Who this device is, and which vault it is connected to.

import { sha256 } from "@noble/hashes/sha2.js";

import { compareBytes, concat, toHex, type Bytes } from "./bytes.ts";
import { decode, encode, type Value } from "./cbor.ts";
import { openRoster, sealRoster, type Access, type Roster } from "./control.ts";
import { aad, deriveAdmin, deriveKeys, deriveMember, open, pagesRoot, seal, type Kind } from "./envelope.ts";
import { publicKey } from "./hpke.ts";
import { toText } from "./http.ts";
import { sealEntry } from "./recovery.ts";
import type { Change } from "./replica.ts";
import { checked, damaged, invalid, refusal, type Answer, type Seeds, type Service } from "./service.ts";
import {
  encodeChanges,
  encodeCommit,
  encodeManifest,
  encodeUpload,
  noteOf,
  noteValue,
  type Create,
  type Note,
  type StoredRoster,
} from "./wire.ts";

/** Every service accepts envelopes of this size. */
const MAX_ENVELOPE = 256 * 1024;

export type Random = (length: number) => Bytes;

/** The device list as this device last saw it. Revision 0 means never. */
export interface Members extends Roster {
  revision: number;
}

export const NOBODY: Members = { revision: 0, devices: [], sheet: null };

export const pageDigest = (envelope: Bytes): Bytes => sha256(envelope);

/** The first cursor of a new vault. */
export const firstCursor = (random: Random): Bytes => concat(new Uint8Array(8), random(8));

/** A random ID in the same cell. The first 20 bits are the cell. */
export function vaultId(cell: number, random: Random): Bytes {
  if (cell < 0 || cell >= 1 << 20) throw invalid("the service names an impossible cell");
  const rest = random(12);
  return concat(Uint8Array.of(0, cell >> 16, (cell >> 8) & 255, cell & 255), rest);
}

export const cellOf = (vault: Bytes): number => (vault[1]! << 16) | (vault[2]! << 8) | vault[3]!;

/** One generation of the vault, with what it takes to use it. */
export class Place {
  readonly vault: Bytes;
  /** Counts replacements of the vault, which come with removing devices. */
  readonly generation: number;
  /** Decides whose word counts about membership. Kept from the moment of joining. */
  readonly adminPub: Bytes;
  readonly memberPub: Bytes;
  readonly access: Access;
  private readonly seeds: Seeds;
  private readonly memberSecret: Bytes;
  private readonly dataKey: Bytes;

  /** Throws if an administrator secret does not belong to `adminPub`. */
  constructor(vault: Bytes, generation: number, adminPub: Bytes, access: Access) {
    let adminSeed: Bytes | undefined;
    if (access.isAdmin) {
      const admin = deriveAdmin(access.secret);
      if (compareBytes(admin.adminPub, adminPub) !== 0) throw damaged("the access to the vault");
      adminSeed = admin.adminSeed;
    }
    this.vault = vault;
    this.generation = generation;
    this.adminPub = adminPub;
    this.access = access;
    this.memberSecret = access.isAdmin ? deriveMember(access.secret) : access.secret;
    const keys = deriveKeys(this.memberSecret);
    this.memberPub = keys.memberPub;
    this.dataKey = keys.dataKey;
    this.seeds = { member: keys.memberSeed, admin: adminSeed };
  }

  /** A new vault, with this device as its administrator. */
  static found(vault: Bytes, generation: number, secret: Bytes): Place {
    return new Place(vault, generation, deriveAdmin(secret).adminPub, { secret, isAdmin: true });
  }

  get isAdmin(): boolean {
    return this.access.isAdmin;
  }

  /** The key for what only administrators sign. */
  get adminSeed(): Bytes {
    if (!this.seeds.admin) throw refusal("not_allowed");
    return this.seeds.admin;
  }

  /** Access for a device with the given role. Only an administrator can make another one. */
  accessFor(isAdmin: boolean): Access {
    if (!isAdmin) return { secret: this.memberSecret, isAdmin };
    if (!this.access.isAdmin) throw refusal("not_allowed");
    return this.access;
  }

  member(service: Service, method: string, rest: string, body?: Bytes, signal?: AbortSignal): Promise<Answer> {
    return service.call(this.seeds, "member", method, this.vault, rest, body, signal);
  }

  admin(service: Service, method: string, rest: string, body?: Bytes): Promise<Answer> {
    return service.call(this.seeds, "admin", method, this.vault, rest, body);
  }

  seal(kind: Kind, payload: Bytes, random: Random): Bytes {
    return seal(this.dataKey, aad(this.vault, this.generation, kind), random(24), payload, MAX_ENVELOPE);
  }

  open(kind: Kind, envelope: Bytes): Bytes {
    try {
      return open(this.dataKey, aad(this.vault, this.generation, kind), envelope);
    } catch {
      throw damaged("encrypted content");
    }
  }

  private at(revision: number) {
    return { vault: this.vault, generation: this.generation, revision };
  }

  sealRoster(members: Members, random: Random): Bytes {
    return sealRoster(members, this.at(members.revision), this.dataKey, this.adminSeed, random(24));
  }

  /**
   * Everything the service stores about the list. That includes access for the recovery sheet the
   * list names, so the two can never disagree.
   */
  storeRoster(app: string, members: Members, random: Random): StoredRoster {
    const { sheet, revision } = members;
    let recovery: StoredRoster["recovery"];
    if (sheet) {
      const { secret } = this.accessFor(true);
      const entry = { app, vault: this.vault, generation: this.generation, secret };
      recovery = { lookup: sheet.lookup, note: sealEntry(sheet, entry, random(32)) };
    }
    return { revision, roster: this.sealRoster(members, random), recovery };
  }

  openRoster({ revision, roster }: StoredRoster): Members {
    try {
      return { revision, ...openRoster(roster, this.at(revision), this.dataKey, this.adminPub) };
    } catch {
      throw damaged("the device list");
    }
  }

  private manifest(app: string, snapshot: Bytes, through: Bytes, digests: Bytes[], random: Random): Bytes {
    const payload = encodeManifest({
      app,
      through,
      dataPages: digests.length,
      indexPages: 0,
      pagesRoot: pagesRoot(digests, []),
    });
    return this.seal({ manifest: snapshot }, payload, random);
  }

  /** The request that creates this vault, empty, at `cursor`. */
  creation(app: string, cursor: Bytes, random: Random): Create {
    const snapshot = random(16);
    return {
      adminPub: this.adminPub,
      memberPub: this.memberPub,
      cursor,
      snapshot,
      manifest: this.manifest(app, snapshot, cursor, [], random),
      roster: new Uint8Array(0),
    };
  }

  /** Uploads a snapshot and makes it the active one in place of `previous`. Returns its size. */
  async publish(
    service: Service,
    app: string,
    { previous, snapshot, through, pages }: {
      previous: Bytes;
      snapshot: Bytes;
      through: Bytes;
      pages: readonly (readonly Change[])[];
    },
  ): Promise<{ bytes: number; answer: Answer }> {
    const { random } = service.host;
    const sealed = pages
      .filter((page) => page.length > 0)
      .map((page, number) => this.seal({ page: snapshot, kind: "data", number }, encodeChanges(page), random));
    const digests = sealed.map(pageDigest);
    const manifest = this.manifest(app, snapshot, through, digests, random);
    const bytes = sealed.reduce((sum, page) => sum + page.length, manifest.length);
    const upload = encodeUpload({ snapshot, previous, through, bytes });
    await this.member(service, "POST", "/uploads", upload);
    const id = `/uploads/${toText(snapshot)}`;
    for (let n = 0; n < sealed.length; n++) await this.member(service, "PUT", `${id}/pages/data/${n}`, sealed[n]!);
    const commit = encodeCommit(digests.length, pagesRoot(digests, []), manifest);
    return { bytes, answer: await this.member(service, "POST", `${id}/commit`, commit) };
  }
}

/** What stays the same when the vault is replaced. */
export interface Identity {
  origin: string;
  app: string;
  /** Secret key that opens what is meant for this device alone. */
  delivery: Bytes;
  /**
   * For an administrator, the transitions that led here, the oldest first. After a restore, it hands
   * them to a service that has forgotten them.
   */
  chain: readonly Note[];
}

/** The key that stands for this device in the list. */
export const deviceKey = (identity: Identity): Bytes => publicKey(identity.delivery);

export const sameKey = (a: Bytes, b: Bytes) => toHex(a) === toHex(b);

export const encodeIdentity = (identity: Identity, place: Place): Bytes =>
  encode([
    identity.origin,
    identity.app,
    identity.delivery,
    place.vault,
    place.generation,
    place.adminPub,
    place.access.secret,
    place.access.isAdmin,
    identity.chain.map(noteValue),
  ]);

export function decodeIdentity(content: Bytes): { identity: Identity; place: Place } {
  return checked("invalid", () => {
    const value = decode(content);
    if (!Array.isArray(value) || value.length !== 9) throw invalid("this is not access to a vault");
    const [origin, app, delivery, vault, generation, adminPub, secret, isAdmin, chain] = value;
    if (
      typeof origin !== "string" || typeof app !== "string" || typeof generation !== "number" ||
      typeof isAdmin !== "boolean" || !Array.isArray(chain)
    ) {
      throw invalid("this is not access to a vault");
    }
    const place = new Place(key(vault, 16), generation, key(adminPub, 32), { secret: key(secret, 32), isAdmin });
    return { identity: { origin, app, delivery: key(delivery, 32), chain: chain.map(noteOf) }, place };
  });
}

function key(value: Value | undefined, length: number): Bytes {
  if (!(value instanceof Uint8Array) || value.length !== length) throw invalid("this is not access to a vault");
  return value;
}
