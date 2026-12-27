// A device at work: edits, encryption and the exchange with the service.
// The rules are in spec/PROTOCOL.md sections 7 to 9.

import { compareBytes, concat, type Bytes } from "./bytes.ts";
import { encode } from "./cbor.ts";
import { follows, openGrant, openTransition, type Access, type Device as Member, type Transition } from "./control.ts";
import type { Granted, Introduction } from "./connect.ts";
import { Device } from "./device.ts";
import { pagesRoot } from "./envelope.ts";
import { fromText, toText } from "./http.ts";
import { compare, remember, visible, type HistoryChange, type HistoryEntry } from "./history.ts";
import { Keeper } from "./keeper.ts";
import { makeRoom } from "./members.ts";
import { deviceKey, firstCursor, pageDigest, Place, vaultId, type Identity, type Members } from "./place.ts";
import type { Replica } from "./replica.ts";
import type { Time } from "./clock.ts";
import {
  checked,
  checkOrigin,
  damaged,
  invalid,
  isRefusal,
  refusal,
  Service,
  SyncError,
  type Answer,
  type Host,
  type Refused,
} from "./service.ts";
import type { Store } from "./store.ts";
import { PAGE, type Batch, type Reply, type Request } from "./sync.ts";
import {
  decodeChanges,
  decodeCreate,
  decodeManifest,
  decodeNotes,
  decodePage,
  decodeRoster,
  decodeSnapshot,
  decodeUsage,
  encodeAppend,
  encodeChanges,
  encodeCreate,
  encodeRoster,
  type Note,
  type Usage,
} from "./wire.ts";

/** Pins last ten minutes. */
const RENEW_PIN_MS = 5 * 60 * 1000;
/** Compaction starts here for small vaults, and later for larger ones. */
const TAIL_ENTRIES = 128;
const TAIL_BYTES = 64 * 1024;

/** What a synchronization achieved. */
export type Outcome =
  /** Everything was sent and everything was read. */
  | "current"
  /** Everything was read. Edits are kept here because the vault is full. */
  | "full"
  /** Everything was read. The service was restored, and an administrator has to confirm it. */
  | "read only"
  /**
   * Everything was read. The vault is on its way to another service, and takes edits again when it is
   * there or the move was given up.
   */
  | "moving"
  /** The service does not know this vault. The local copy stays as it is. */
  | "unknown"
  /** This device was removed. The local copy stays as it is. */
  | "removed";

const same = (a: Bytes, b: Bytes) => compareBytes(a, b) === 0;

/** A question to the service, with what it takes to use the answer. */
interface Question {
  request: Request;
  epoch: number;
  place: Place;
  app: string;
  /** The sealed batch, for an append. */
  envelope: Bytes | undefined;
}

interface Heard {
  answer: Pick<Answer, "restoreId">;
  /** Called with the device as it is when the answer is used. */
  reply: (device: Device) => Reply;
}

export class Session {
  readonly host: Host;
  readonly keeper: Keeper;
  private present: Service | undefined;
  /** Sizes of the log and the snapshot in the last answer. */
  private tail = { entries: 0, bytes: 0, snapshot: 0 };
  /** The revision of the device list that the service named last. */
  private roster: { vault: Bytes; revision: number } | undefined;
  /** Whether the vault takes no writes because it is moving to another service. */
  private isMoving = false;
  private pinned: { snapshot: Bytes; at: number } | undefined;
  /**
   * Allowance revision and snapshot when the vault was found full. A change of either is a reason to
   * try again.
   */
  fullUnder: string | undefined;
  /** The last situation in which this administrator tried to make room. */
  triedRoom: string | undefined;
  private chainAsked = false;
  private busy: Promise<unknown> = Promise.resolve();
  private waiting: AbortController | undefined;
  /** How often something ended a wait, and how often it had when the present wait was asked for. */
  private interruptions = 0;
  private waitingSince = 0;

  /** The app that the content belongs to. */
  readonly app: string;

  private constructor(host: Host, keeper: Keeper, app: string) {
    this.host = host;
    this.keeper = keeper;
    this.app = app;
  }

  /** Works without a network and before the app is connected. */
  static async open(host: Host, store: Store, app: string): Promise<Session> {
    const keeper = new Keeper(store, () => host.now());
    await keeper.begin(host.random(16));
    const session = new Session(host, keeper, app);
    const { client, isConnected } = session.device;
    if (isConnected && session.device.identity.app !== app) throw invalid("the store belongs to another app");
    // The allowance may have changed since. Asking once more costs one request.
    if (client.isOutOfSpace) await keeper.update((d) => d.client.retrySpace());
    return session;
  }

  get isConnected(): boolean {
    return this.device.isConnected;
  }

  /** The service that has the vault. */
  get service(): Service {
    const { origin } = this.device.identity;
    if (this.present?.origin !== origin) this.present = new Service(origin, this.host);
    return this.present;
  }

  /**
   * Creates a vault with a setup link from the operator, and puts what is here into it. `name` is
   * what the other devices call this one.
   */
  async create(link: string, name: string): Promise<void> {
    const [origin, code] = link.trim().split("/c#setup=");
    const authorization = fromText(code ?? "", 16);
    if (!origin || !authorization) throw invalid("this is not a setup link", "not a code");
    await this.found(origin, name, this.random(32), authorization);
  }

  /**
   * Creates a vault at a service that lets anyone do so, or with the `authorization` of a setup link.
   * `delivery` is the secret key that this device will be known by.
   */
  found(origin: string, name: string, delivery: Bytes, authorization?: Bytes): Promise<void> {
    return this.exclusive(async () => {
      this.requireFree();
      const info = await new Service(origin, this.host).info();
      if (info.create === "closed" || (!authorization && info.create !== "open")) throw refusal("not_allowed");
      const { random } = this;
      const identity: Identity = { origin, app: this.app, delivery, chain: [] };
      const place = Place.found(vaultId(info.cell, random), 0, random(32));
      const own: Member = { key: deviceKey(identity), name, isAdmin: true };
      const members: Members = { revision: 1, devices: [own], sheet: null };
      const create = {
        ...place.creation(this.app, firstCursor(random), random),
        roster: place.sealRoster(members, random),
        authorization,
      };
      // Stored before it is sent, so an answer that gets lost does not lose the vault.
      await this.enter((device) => {
        device.connect(identity, place, this.id());
        keepMembers(device, members, random);
        device.extras.set("create", encodeCreate(create));
      });
      await this.finishCreation();
    });
  }

  /**
   * Connects this device to an existing vault. `delivery` is the secret key whose public half was
   * given to the administrator. With `merge`, what is here becomes part of the vault. Otherwise it
   * is replaced by what the vault has.
   */
  join(delivery: Bytes, granted: Granted, merge: boolean): Promise<void> {
    return this.exclusive(async () => {
      this.requireFree();
      const { origin, vault, generation, adminPub, access } = granted;
      checkOrigin(origin);
      const place = new Place(vault, generation, adminPub, access);
      const identity = { origin, app: this.app, delivery, chain: [] };
      await this.enter((device) => device.connect(identity, place, this.id(), !merge));
    });
  }

  /** Forgets the vault and its keys, and keeps the content. The vault still lists this device. */
  leave(): Promise<void> {
    return this.exclusive(() => this.keeper.update((device) => device.disconnect()));
  }

  /** What this device tells another one that wants to connect. `asAdmin` is the role it offers. */
  introduce(asAdmin: boolean): Introduction {
    const { place, identity, members } = this.device;
    const deliveryPub = deviceKey(identity);
    const name = members.devices.find((d) => same(d.key, deliveryPub))?.name ?? "";
    const { vault, generation, isAdmin } = place;
    return { app: this.app, name, deliveryPub, holds: { vault, generation, gives: isAdmin ? asAdmin : null } };
  }

  /** Whether this device can connect: it has no vault, or was removed from the one it had. */
  get isFree(): boolean {
    const { isConnected, client } = this.device;
    return !isConnected || client.status === "disconnected";
  }

  requireFree(): void {
    if (!this.isFree) throw invalid("this app is connected already");
  }

  private enter(step: (device: Device) => void): Promise<void> {
    return this.keeper.update((device) => {
      // Another tab may have been faster.
      this.requireFree();
      step(device);
    });
  }

  /** As of the last step. */
  get device(): Device {
    const { device } = this.keeper;
    if (!device) throw new SyncError("storage", "this app is not connected");
    return device;
  }

  /** This device's clock, and how wrong it is as far as a service has told. */
  time(): Time {
    return this.isConnected ? this.service.time() : { wallMs: this.host.now(), offsetMs: undefined };
  }

  readonly random = (length: number): Bytes => this.host.random(length);
  readonly id = (): Bytes => this.host.random(16);

  /** Ends a wait for news early. */
  interrupt(): void {
    this.interruptions++;
    this.waiting?.abort();
  }

  async close(): Promise<void> {
    this.interrupt();
    await this.busy;
    await this.keeper.close();
  }

  /** Makes an edit, or several that belong together. It is stored when this resolves. */
  async edit(edit: (replica: Replica, time: Time, opId: () => Bytes, device: Device) => void): Promise<void> {
    const id = this.id();
    await this.keeper.update((device) => {
      const { replica } = device.client;
      const { outbox } = replica.state;
      edit(replica, this.time(), this.id, device);
      // Edits are only added at the end.
      const edits = replica.state.outbox.slice(outbox.length);
      const before = visible({ ...replica.state, outbox }, edits);
      const changes = compare(edits, before, visible(replica.state, edits), "edited");
      this.tell(device, id, "edited", changes);
      replica.joinDrafts();
    });
    // It should not have to wait for news from others.
    this.interrupt();
  }

  private tell(device: Device, id: Bytes, why: HistoryEntry["why"], changes: HistoryChange[]) {
    if (changes.length === 0) return;
    const { history } = device;
    const order = (history[history.length - 1]?.order ?? 0) + 1;
    device.toldMs = this.host.now();
    device.history = remember(history, [{ id, order, atMs: device.toldMs, why, changes }]);
  }

  /** Sends and reads until there is nothing left to do. */
  sync(): Promise<Outcome> {
    return this.exclusive(() => this.exchange(0));
  }

  /**
   * Like `sync`, but first waits up to `seconds` for news from other devices, unless there is
   * something to send. An edit ends the wait.
   */
  wait(seconds: number): Promise<Outcome> {
    const result = this.exclusive(() => {
      this.waitingSince = since;
      return this.exchange(seconds);
    });
    // It may be a while until the request is sent. What happens before that ends the wait too.
    const since = this.interruptions;
    return result;
  }

  async usage(): Promise<Usage> {
    const { content } = await this.device.place.member(this.service, "GET", "/usage");
    return checked("invalid", () => decodeUsage(content));
  }

  /** Runs something that uses the exchange with the service, after what is running already. */
  exclusive<T>(run: () => Promise<T>): Promise<T> {
    this.interrupt();
    const result = this.busy.then(run);
    this.busy = result.catch(() => {});
    return result;
  }

  // The exchange. Everything from here on has to be called within `exclusive`. -----------------

  async exchange(waitS: number): Promise<Outcome> {
    await this.finishCreation();
    let outcome = await this.converge(waitS);
    if (outcome === "full" && (await makeRoom(this))) outcome = await this.converge(0);
    while (outcome !== "removed" && outcome !== "unknown" && this.missesRoster()) {
      try {
        await this.fetchRoster();
        break;
      } catch (error) {
        if (!isRefusal(error, "closed")) throw error;
        // Replaced just now.
        outcome = await this.converge(0);
      }
    }
    if (outcome === "current") await this.completeChain();
    return outcome;
  }

  /** Asks for the transitions from before this administrator joined. */
  private async completeChain(): Promise<void> {
    const { place, identity } = this.device;
    const known = identity.chain.length;
    if (!place.isAdmin || known >= place.generation || this.chainAsked) return;
    this.chainAsked = true;
    const earlier: Note[] = [];
    for (let back = known; back < place.generation; back++) {
      let answer: Answer;
      try {
        answer = await place.member(this.service, "GET", `/history/${back}`);
      } catch (error) {
        // Replaced just now. The next start asks again.
        if (error instanceof SyncError && error.problem === "refused") return;
        throw error;
      }
      // Whether they are right is for the service to check, if it ever needs them.
      const [note] = checked("invalid", () => decodeNotes(answer.content)).slice(-1);
      if (!note) break;
      earlier.unshift(note);
    }
    await this.keeper.update((device) => {
      const { chain } = device.identity;
      if (!same(device.place.vault, place.vault) || chain.length !== known) return;
      device.identity = { ...device.identity, chain: [...earlier, ...chain] };
    });
  }

  private missesRoster(): boolean {
    const { place, members } = this.device;
    return this.roster !== undefined && same(this.roster.vault, place.vault) && this.roster.revision > members.revision;
  }

  private async finishCreation(): Promise<void> {
    const { extras, place } = this.device;
    const body = extras.get("create");
    if (!body) return;
    try {
      await place.admin(this.service, "POST", "", body);
    } catch (error) {
      // The service does not want it, and there is no such vault: repeating a request that had arrived
      // succeeds. After any other refusal there may be one. Then the keys must not get lost.
      if (isRefusal(error, "not_allowed", "rate_limited")) {
        await this.keeper.update((device) => {
          // Another tab may have used the link, and this one may be in that vault by now.
          if (device.isConnected && same(device.place.vault, place.vault)) device.disconnect();
        });
      }
      throw error;
    }
    const { cursor, snapshot } = decodeCreate(body);
    await this.keeper.update((device) => {
      if (!device.isConnected || !same(device.place.vault, place.vault)) return;
      if (!device.extras.delete("create")) return;
      device.client.adopt(place.vault, [], cursor, snapshot, this.time(), this.id);
      device.epoch++;
    });
  }

  private async converge(waitS: number): Promise<Outcome> {
    let compacted = false;
    for (;;) {
      const question = await this.ask();
      if (!question) return "removed";
      const makesRoom = this.device.client.canMakeRoom;
      let caughtUp = false;
      try {
        caughtUp = await this.perform(question, question.request.do === "read" ? waitS : 0);
      } catch (error) {
        if (!(error instanceof Interrupted)) throw error;
      }
      waitS = 0;
      const { client } = this.device;
      if (client.status === "needs admin") return "unknown";
      if (client.isOutOfSpace) {
        const now = `${this.service.policy} ${client.snapshot && toText(client.snapshot)}`;
        const before = this.fullUnder;
        this.fullUnder = now;
        if (before !== undefined && before !== now) {
          await this.keeper.update((device) => device.client.retrySpace());
          continue;
        }
      }
      // What was deleted takes up space until the next snapshot.
      if (makesRoom && !client.needsSuccessor) compacted = false;
      // Someone has to make room. The log may hold much that newer writes replaced.
      const { entries, bytes, snapshot } = this.tail;
      const stuck = client.compactionRequired || (client.isOutOfSpace && !client.canMakeRoom && entries > 0);
      if (!caughtUp && !stuck) continue;
      const large =
        bytes >= Math.max(TAIL_BYTES, snapshot / 4) || (entries >= TAIL_ENTRIES && bytes >= snapshot / 16);
      if (!compacted && (stuck || large) && !client.isReadOnly) {
        // A snapshot covers what this device has read, so it reads everything first.
        if (!caughtUp) await this.readToHead();
        compacted = true;
        await this.compact();
        continue;
      }
      if (client.isReadOnly) return this.isMoving ? "moving" : "read only";
      return client.isOutOfSpace || client.compactionRequired ? "full" : "current";
    }
  }

  private async readToHead(): Promise<void> {
    while (this.device.client.download === undefined && this.device.client.status === "connected") {
      const { client, place, epoch, identity } = this.device;
      const request: Request = { do: "read", vault: client.vault, after: client.cursor };
      if (await this.perform({ request, epoch, place, app: identity.app, envelope: undefined }, 0)) return;
    }
  }

  /**
   * Replaces snapshot and log with one new snapshot of what this device has confirmed. False if
   * another device was faster or there is nothing to publish.
   */
  async compact(): Promise<boolean> {
    const { client, epoch, place, identity } = this.device;
    const request = client.compaction(PAGE, this.id);
    if (!request) return false;
    const before = client.snapshot;
    await this.perform({ request, epoch, place, app: identity.app, envelope: undefined }, 0);
    const after = this.device.client.snapshot;
    return before !== undefined && after !== undefined && !same(before, after);
  }

  private ask(): Promise<Question | undefined> {
    return this.keeper.update((device) => {
      const request = device.client.nextRequest(this.time(), this.id);
      if (!request) return undefined;
      const envelope = request.do === "append" ? this.sealed(device, request.batch) : undefined;
      return { request, epoch: device.epoch, place: device.place, app: device.identity.app, envelope };
    });
  }

  /**
   * The batch in its envelope. A repeated batch has to be the same to the byte, so the envelope is
   * stored before it is sent for the first time.
   */
  private sealed(device: Device, batch: Batch): Bytes {
    const stored = device.extras.get("batch");
    if (stored && same(stored.subarray(0, 16), batch.opId)) return stored.slice(16);
    const envelope = device.place.seal({ batch: batch.opId }, encodeChanges(batch.changes), this.random);
    device.extras.set("batch", concat(batch.opId, envelope));
    device.epoch++;
    return envelope;
  }

  /**
   * Sends one request, applies the answer and stores the result. Returns whether this device is now
   * at the head with nothing left to send that the service would take.
   */
  private async perform(question: Question, waitS: number): Promise<boolean> {
    let heard: Heard;
    try {
      heard = await this.send(question, waitS);
    } catch (error) {
      const reply = refusedReply(error);
      if (!reply) throw error;
      heard = { answer: { restoreId: (error as Refused).restoreId }, reply };
    }
    const { restoreId } = heard.answer;
    if (!restoreId) throw invalid("the answer names no restore ID");
    return this.keeper.update((device) => {
      // Somebody else went on meanwhile. This counts as an answer that got lost.
      if (device.epoch !== question.epoch) return false;
      const { client } = device;
      const { outbox } = client.replica.state;
      const before = visible(client.replica.state, outbox);
      const position = client.smallState();
      const reply = heard.reply(device);
      client.handle(question.request, { restoreId, reply }, this.time(), this.id);
      if (!same(client.vault, device.place.vault)) {
        // The service was restored since the last answer, and the client did not look at this one.
        client.follow(device.place.vault);
      }
      // The first answer from another service that the vault moved to.
      if (reply.is !== "closed" && device.extras.delete("moved")) device.epoch++;
      const changes = compare(outbox, before, visible(client.replica.state, outbox), "replaced");
      this.tell(device, this.id(), "replaced", changes);
      // Most waits end without news. Then there is nothing to store, and an earlier answer would do
      // no harm.
      const news = reply.is !== "changes" || reply.entries.length > 0 || reply.receipt !== undefined;
      if (news || compareBytes(encode(position), encode(client.smallState())) !== 0) device.epoch++;
      if (client.sending === undefined) device.extras.delete("batch");
      const atHead = reply.is === "changes" && same(reply.through, reply.head);
      const blocked = client.isReadOnly || client.isOutOfSpace || client.compactionRequired;
      // An answer from a restored service makes the client forget its position and start again.
      const settled = client.cursor !== undefined && client.download === undefined;
      const caughtUp = atHead && settled && !client.canMakeRoom && (blocked || !client.replica.hasUnsent());
      // Only together with something else that is stored.
      if (caughtUp && !blocked && device.epoch !== question.epoch) device.extras.set("synced", encode(this.host.now()));
      return caughtUp;
    });
  }

  private async send(question: Question, waitS: number): Promise<Heard> {
    const { request, place, app, envelope } = question;
    switch (request.do) {
      case "read": {
        const after = request.after ? `&after=${toText(request.after)}` : "";
        const answer = await this.interruptible(waitS, (signal) =>
          place.member(this.service, "GET", `?wait=${waitS}${after}`, undefined, signal),
        );
        return this.changes(place, answer);
      }
      case "append": {
        const body = encodeAppend(request.after, request.batch.opId, envelope!);
        return this.changes(place, await place.member(this.service, "POST", "/log", body));
      }
      case "pin":
        return this.pin(question, request.snapshot);
      case "page":
        return this.page(question, request.snapshot, request.page);
      case "publish": {
        const { bytes, answer } = await place.publish(this.service, app, request);
        this.tail = { entries: 0, bytes: 0, snapshot: bytes };
        return { answer, reply: () => ({ is: "published" }) };
      }
    }
  }

  /** An edit, or something that has to use the exchange, ends the wait. Then it asks again at once. */
  private async interruptible(waitS: number, run: (signal?: AbortSignal) => Promise<Answer>): Promise<Answer> {
    if (waitS === 0) return run();
    if (this.interruptions !== this.waitingSince) throw new Interrupted();
    const waiting = new AbortController();
    this.waiting = waiting;
    try {
      return await run(waiting.signal);
    } catch (error) {
      if (!waiting.signal.aborted) throw error;
      throw new Interrupted();
    } finally {
      this.waiting = undefined;
    }
  }

  private changes(place: Place, answer: Answer): Heard {
    const page = checked("invalid", () => decodePage(answer.content));
    this.tail = { entries: page.tailCount, bytes: page.tailBytes, snapshot: page.snapshotBytes };
    this.roster = { vault: place.vault, revision: page.rosterRev };
    this.isMoving = page.moving;
    const entries = page.entries.map(({ cursor, opId, batch }) => {
      const payload = place.open({ batch: opId }, batch);
      return { cursor, batch: { opId, changes: checked("invalid", () => decodeChanges(payload)) } };
    });
    const { through, head, snapshot, readOnly, receipt } = page;
    return { answer, reply: () => ({ is: "changes", entries, through, head, snapshot, readOnly, receipt }) };
  }

  private async pin({ place, app }: Question, snapshot: Bytes): Promise<Heard> {
    const answer = await place.member(this.service, "POST", `/snapshots/${toText(snapshot)}/pin`, new Uint8Array(0));
    const pinned = checked("invalid", () => decodeSnapshot(answer.content));
    const payload = place.open({ manifest: snapshot }, pinned.manifest);
    const manifest = checked("invalid", () => decodeManifest(payload));
    if (manifest.app !== app) throw invalid(`the vault belongs to ${manifest.app}`);
    // The service's word counts only where the manifest confirms it.
    if (!same(manifest.through, pinned.through) || manifest.dataPages !== pinned.dataPages) {
      throw damaged("the snapshot");
    }
    if (manifest.indexPages !== 0) throw invalid("the snapshot needs a newer version of this program");
    this.pinned = { snapshot, at: this.host.now() };
    return {
      answer,
      reply: (device) => {
        device.extras.set("pages_root", manifest.pagesRoot);
        return { is: "manifest", through: manifest.through, pages: manifest.dataPages };
      },
    };
  }

  private async page(question: Question, snapshot: Bytes, number: number): Promise<Heard> {
    const { pinned } = this;
    if (!pinned || !same(pinned.snapshot, snapshot) || Math.abs(this.host.now() - pinned.at) > RENEW_PIN_MS) {
      await this.pin(question, snapshot);
    }
    const { place } = question;
    const answer = await place.member(this.service, "GET", `/snapshots/${toText(snapshot)}/pages/data/${number}`);
    const payload = place.open({ page: snapshot, kind: "data", number }, answer.content);
    const changes = checked("invalid", () => decodeChanges(payload));
    const digest = pageDigest(answer.content);
    return {
      answer,
      reply: ({ digests, client, extras }) => {
        digests.set(number, digest);
        // With the last page, the whole can be compared with what the manifest promised.
        const count = client.download?.pages?.length ?? 0;
        if (digests.size === count) {
          const all = Array.from({ length: count }, (_, n) => digests.get(n) ?? new Uint8Array(0));
          const promised = extras.get("pages_root");
          if (!promised || !same(promised, pagesRoot(all, []))) throw damaged("the snapshot");
        }
        return { is: "page", changes };
      },
    };
  }

  // The device list ----------------------------------------------------------------------------

  /**
   * Reads the device list. What this device knows already is only replaced by something newer: a
   * restored service may have an old one. Returns the revision the service has.
   */
  async fetchRoster(): Promise<number> {
    const { place } = this.device;
    const { content } = await place.member(this.service, "GET", "/roster");
    const stored = checked("invalid", () => decodeRoster(content));
    await this.keeper.update((device) => {
      if (!same(device.place.vault, place.vault) || stored.revision <= device.members.revision) return;
      device.members = place.openRoster(stored);
      device.extras.set("roster", encodeRoster(stored));
    });
    return stored.revision;
  }

  async writeRoster(members: Members): Promise<void> {
    const { place, identity } = this.device;
    const stored = place.storeRoster(identity.app, members, this.random);
    await place.admin(this.service, "PUT", "/roster", encodeRoster(stored));
    await this.keeper.update((device) => {
      if (!same(device.place.vault, place.vault) || members.revision < device.members.revision) return;
      device.members = members;
      device.extras.set("roster", encodeRoster({ ...stored, recovery: undefined }));
    });
  }
}

/** A wait that ended because there is something else to do. */
class Interrupted extends Error {}

export function keepMembers(device: Device, members: Members, random: (length: number) => Bytes): void {
  const { revision } = members;
  device.members = members;
  device.extras.set("roster", encodeRoster({ revision, roster: device.place.sealRoster(members, random) }));
}

/** What a refusal means for the exchange, or undefined if it has to be reported. */
function refusedReply(error: unknown): ((device: Device) => Reply) | undefined {
  if (!(error instanceof SyncError) || !error.failure) return undefined;
  const { code, snapshot, note } = error.failure;
  switch (code) {
    case "full_required":
      if (!snapshot) return undefined;
      return () => ({ is: "full required", snapshot });
    case "conflict":
      return () => ({ is: "conflict" });
    case "compaction_required":
      return () => ({ is: "compaction required" });
    case "snapshot_gone":
      return () => ({ is: "snapshot gone" });
    case "read_only":
      return () => ({ is: "read only" });
    case "unknown_vault":
      return () => ({ is: "unknown" });
    case "vault_quota":
      return () => ({ is: "no space" });
    case "closed":
      return (device) => moveOn(device, note);
    default:
      return undefined;
  }
}

const FORGED = "the note about the closed vault";

/** Finds out from a closed vault's note where this device belongs now, and goes there. */
function moveOn(device: Device, note: Note | undefined): Reply {
  if (!note) throw damaged(FORGED);
  const { place, identity } = device;
  let transition: Transition;
  try {
    transition = openTransition(place.adminPub, note.body, note.signature);
  } catch {
    throw damaged(FORGED);
  }
  if (!follows(transition, place.vault, place.generation)) throw damaged(FORGED);
  let access: Access | undefined;
  try {
    access = openGrant(identity.delivery, transition);
  } catch {
    throw damaged("the access to the new vault");
  }
  if (!access) return { is: "closed" };
  enter(device, transition, access, note);
  return { is: "closed", successor: transition.successor };
}

/** Takes the keys to the successor. The caller moves the exchange. */
export function enter(device: Device, transition: Transition, access: Access, note: Note): void {
  const { successor, generation, adminPub, memberPub } = transition;
  const place = new Place(successor, generation, adminPub, access);
  if (!same(place.memberPub, memberPub)) throw damaged("the access to the new vault");
  const { identity } = device;
  const { origin } = transition;
  if (origin !== undefined) {
    // Another service begins to count anew, and needs none of the notes from before.
    device.enter({ ...identity, origin: checkOrigin(origin), chain: [] }, place);
    device.extras.set("moved", encode(true));
    return;
  }
  const chain = place.isAdmin ? [...identity.chain, note] : identity.chain;
  device.enter({ ...identity, chain }, place);
}
