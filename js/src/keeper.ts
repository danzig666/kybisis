// Changes a device in memory and in its store as one step.

import type { Bytes } from "./bytes.ts";
import { Device } from "./device.ts";
import { POINT_BYTES } from "./points.ts";
import { EditError } from "./replica.ts";
import { SyncError } from "./service.ts";
import type { Store } from "./store.ts";

const failed = (error: unknown) =>
  error instanceof SyncError ? error : (
    new SyncError("storage", `the local copy cannot be used: ${(error as Error)?.message ?? error}`)
  );

/**
 * Steps run one after the other, and none of them may wait for the network. If somebody else used
 * the store in the meantime, a step is repeated on what is there now. So it must not change
 * anything but the device.
 */
export class Keeper {
  private readonly store: Store;
  private readonly now: () => number;
  private current: Device | undefined;
  private revision = 0;
  /** Whether `current` is known to differ from the store. */
  private stale = true;
  private last: Promise<unknown> = Promise.resolve();
  /** After every change of what the app can see or of the exchange. */
  onChange: () => void = () => {};

  /** `now` is this device's clock, right or wrong. */
  constructor(store: Store, now: () => number = Date.now) {
    this.store = store;
    this.now = now;
    store.watch?.(() => {
      this.stale = true;
      // Nothing depends on this. It shows what others did.
      this.refresh().catch(() => {});
    });
  }

  /** As of the last step. */
  get device(): Device | undefined {
    return this.current;
  }

  /** About how many bytes restore points may take. */
  get pointBytes(): number {
    return this.store.pointBytes ?? POINT_BYTES;
  }

  /** Reads what others wrote. Undefined if the store has no device. */
  refresh(): Promise<Device | undefined> {
    return this.queue(async () => {
      await this.reload();
      return this.current;
    });
  }

  /** Makes sure there is a device. If somebody else was faster, it is theirs. */
  begin(replicaId: Bytes): Promise<void> {
    return this.queue(async () => {
      await this.reload();
      while (!this.current) {
        await this.save(Device.fresh(replicaId));
        await this.reload();
      }
    });
  }

  /** Runs a step. It is stored when this resolves, and undone if this rejects. */
  update<T>(step: (device: Device) => T): Promise<T> {
    return this.queue(async () => {
      for (;;) {
        await this.reload();
        const device = this.current;
        if (!device) throw new SyncError("storage", "the local copy was deleted");
        // From a step that was refused.
        device.marked = undefined;
        let result: T;
        try {
          result = step(device);
        } catch (error) {
          // A refused edit has changed nothing. Anything else may have stopped halfway.
          if (!(error instanceof EditError) || device.takeChanges().size > 0) await this.undo();
          throw error;
        }
        if (await this.save(device)) return result;
      }
    });
  }

  /** Forgets the device, for good. */
  clear(): Promise<void> {
    return this.queue(async () => {
      try {
        await this.store.clear();
      } catch (error) {
        // Some of it may be gone.
        await this.undo();
        throw failed(error);
      }
      this.current = undefined;
      this.stale = true;
      this.onChange();
    });
  }

  close(): Promise<void> {
    return this.queue(async () => this.store.close());
  }

  private queue<T>(run: () => Promise<T>): Promise<T> {
    const result = this.last.then(run);
    this.last = result.catch(() => {});
    return result;
  }

  private async save(device: Device): Promise<boolean> {
    const changes = device.takeChanges(this.now(), this.pointBytes);
    if (changes.size === 0) return true;
    // Shown at once. If it cannot be stored, it disappears again.
    this.current = device;
    let stored: boolean;
    try {
      stored = await this.store.commit(this.revision, changes);
    } catch (error) {
      await this.undo();
      throw failed(error);
    }
    if (stored) {
      this.revision++;
      this.onChange();
    } else {
      this.stale = true;
    }
    return stored;
  }

  private async undo() {
    this.stale = true;
    try {
      await this.reload();
    } catch {
      // The next step tries again.
    }
  }

  /** Whichever step gets here first has to say what is new. The others find nothing to load. */
  private async reload(): Promise<void> {
    if (!this.stale) return;
    // First, because somebody may write again while this reads.
    this.stale = false;
    try {
      const { revision, entries } = await this.store.load();
      this.current = Device.load(entries);
      this.revision = revision;
    } catch (error) {
      this.stale = true;
      throw failed(error);
    }
    this.onChange();
  }
}
