// What this browser keeps for the person between visits to the page: the
// messages they are writing, and the ones they sent that the gateway has
// not yet answered for.
//
// It is kept in the browser and nowhere else, so it is there when the
// gateway is not: a page reloaded while the gateway is stopped still has
// what was typed. It is kept for one install and one sign-in. The gateway
// names the two together (`kept_for`, from `/api/access`), and a browser
// that finds another name on what it kept removes all of it before reading
// any: nothing a person wrote is shown to whoever pairs the browser next,
// or by another install reached at the same address. Every write checks
// that ownership inside its transaction too, so a tab left open on an
// earlier install never writes into the new one's storage.
//
// IndexedDB commits some time after it is asked to, so a page reloaded
// straight after Send can cut a write off before it reaches the disk, and a
// browser whose storage is full refuses it altogether. So each write is first
// set down in localStorage, which takes it at once, as a pending change under
// a key of its own, and cleared from there when IndexedDB has it. A pending
// change is read as if it had been written: what is read is IndexedDB with
// the pending changes over it. Opening the page writes the ones it finds
// again, and one that cannot be written stays pending and stays readable.
//
// Every tab writes to the one localStorage, so a pending change carries a
// token of its own, and a tab clears only the change it has itself written.
//
// A saved picture moves by reference, so changing its owner never
// requires space for another copy of the picture.
//
// Only what is handed to `put` is kept. A field that takes a secret hands
// nothing here.

import { writable } from "svelte/store";

import { canHoldPictures, keptPictures, pictureKeys, PICTURE } from "./kept-pictures";
import { randomUuid } from "./random-uuid";

const DATABASE = "swage-kept";
const STORE = "kept";
// The record that says whose the rest are.
const OWNER = "owner";
const CHANNEL = "swage-kept";
const PENDING = "swage-kept-pending:";

type ShelfOp =
  | {
    readonly type: "put";
    readonly key: string;
    readonly value: unknown;
  }
  | { readonly type: "remove"; readonly key: string };

/** The records kept in this browser for the person signed in to it. */
export interface Shelf {
  /** Every record kept, by key. */
  entries(): Promise<Map<string, unknown>>;
  /** The record under `key`, or undefined where none is kept. */
  get(key: string): Promise<unknown>;
  /** Keep `value` under `key`, in place of what was there. */
  put(key: string, value: unknown): void;
  remove(key: string): void;
  /** Clear a plain record only if it still belongs to this operation. */
  removeIf?(key: string, matches: (record: unknown) => boolean): Promise<boolean>;
  /**
   * Make every change `changes` asks for before it returns as one: all of
   * them are kept, or none is. What moves from one record to another is
   * then never in neither, nor in both. If the changes cannot be staged
   * immediately, the promise says whether IndexedDB committed them.
   */
  together?(changes: () => void): void | Promise<boolean>;
  /** Hear of a record another tab of this browser changed. */
  onChangedElsewhere(listener: (key: string) => void): void;
}

/** A change set down in localStorage until IndexedDB has it. */
type PendingChange =
  & { readonly owner: string; readonly token: string }
  & (
    | { readonly op: "remove" }
    | { readonly op: "put"; readonly value: unknown }
  );

function readLocalStorage(): Storage | null {
  try {
    return typeof localStorage === "undefined" ? null : localStorage;
  } catch {
    return null;
  }
}

function pendingUnder(key: string): PendingChange | null {
  try {
    const raw = readLocalStorage()?.getItem(PENDING + key);
    if (!raw) return null;
    const change = JSON.parse(raw) as PendingChange | null;
    return typeof change?.owner === "string" && typeof change.token === "string" ? change : null;
  } catch {
    return null;
  }
}

/** Every key with a pending change under it, whoever it belongs to. */
function pendingKeys(): string[] {
  const storage = readLocalStorage();
  if (!storage) return [];
  try {
    return Array.from({ length: storage.length }, (_, index) => storage.key(index))
      .filter((key): key is string => key !== null && key.startsWith(PENDING))
      .map((key) => key.slice(PENDING.length));
  } catch {
    return [];
  }
}

function dropPending(key: string): void {
  try {
    readLocalStorage()?.removeItem(PENDING + key);
  } catch {
    // It is written again at the next opening, over the same value.
  }
}

/** Set `change` down under `key`. Where there is no room for it, whatever
 *  was pending there still is. */
function setPending(key: string, change: PendingChange): boolean {
  const storage = readLocalStorage();
  if (!storage) return false;
  try {
    storage.setItem(PENDING + key, JSON.stringify(change));
    return true;
  } catch {
    return false;
  }
}

/** A pending change takes precedence over whatever the database holds. */
function changed(stored: unknown, change: PendingChange | null): unknown {
  if (!change) return stored;
  return change.op === "remove" ? undefined : change.value;
}

function settled<T>(request: IDBRequest<T>): Promise<T> {
  return new Promise((resolve, reject) => {
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error ?? new Error("The browser's storage failed."));
  });
}

function done(transaction: IDBTransaction): Promise<void> {
  return new Promise((resolve, reject) => {
    transaction.oncomplete = () => resolve();
    transaction.onabort = () => reject(transaction.error ?? new Error("The browser's storage failed."));
    transaction.onerror = () => reject(transaction.error ?? new Error("The browser's storage failed."));
  });
}

/**
 * Remove everything this browser keeps, as when someone signs in on it
 * afresh: what the person before them wrote is not theirs to find.
 */
export async function forgetWhatIsKept(): Promise<void> {
  for (const key of pendingKeys()) dropPending(key);
  if (typeof indexedDB === "undefined") return;
  try {
    const removing = indexedDB.deleteDatabase(DATABASE);
    await new Promise<void>((resolve, reject) => {
      removing.onsuccess = () => resolve();
      removing.onerror = () => reject(removing.error ?? new Error("The browser's storage failed."));
      // A tab that still holds it open closes it on hearing of the removal.
      removing.onblocked = () => undefined;
    });
  } catch (error) {
    console.warn("Could not remove what this browser kept:", error);
  }
}

/**
 * Open what this browser keeps for `keptFor`, the name the gateway gives
 * its install and sign-in, removing first whatever was kept under another.
 * Null where the browser offers no storage, or refuses it: what the person
 * writes is then kept for as long as the page stays open, and no longer.
 * Storage that is full is still opened, and what it holds is still read.
 */
export async function openShelf(keptFor: string): Promise<Shelf | null> {
  const shelf = await open(keptFor);
  keepsBetweenVisits.set(shelf !== null);
  return shelf;
}

/**
 * Whether this browser is keeping what the person writes and sends: false
 * until its storage has been opened, and where it offers none. The page
 * reads it wherever it would say that something stays saved.
 */
export const keepsBetweenVisits = writable(false);

async function open(keptFor: string): Promise<Shelf | null> {
  if (typeof indexedDB === "undefined") return null;
  try {
    const opening = indexedDB.open(DATABASE, 1);
    opening.onupgradeneeded = () => {
      opening.result.createObjectStore(STORE);
    };
    const database = await settled(opening);
    const pictures = keptPictures();
    let owned = true;
    database.onversionchange = () => {
      // Another tab is removing everything kept here, or its newer page
      // needs another shape of store: nothing more is kept from this one.
      owned = false;
      database.close();
    };

    const channel = typeof BroadcastChannel === "undefined" ? null : new BroadcastChannel(CHANNEL);
    channel?.addEventListener("message", (event: MessageEvent) => {
      const claimedBy = (event.data as { claimedBy?: unknown } | null)?.claimedBy;
      if (typeof claimedBy === "string" && claimedBy !== keptFor) owned = false;
    });

    // Asked without writing, so that storage with no room left still opens.
    const standing = await settled(database.transaction(STORE, "readonly").objectStore(STORE).get(OWNER));
    if (standing !== keptFor) {
      const claim = database.transaction(STORE, "readwrite");
      const records = claim.objectStore(STORE);
      const owner = records.get(OWNER);
      owner.onsuccess = () => {
        // Another tab of the same install may have claimed it meanwhile.
        if (owner.result === keptFor) return;
        records.clear();
        records.put(keptFor, OWNER);
      };
      await done(claim);
      channel?.postMessage({ claimedBy: keptFor });
    }

    /** The change pending under `key` that is this install's and sign-in's. */
    function ownPending(key: string): PendingChange | null {
      const change = pendingUnder(key);
      return change?.owner === keptFor ? change : null;
    }

    function clearPending(key: string, tokens: readonly string[]): void {
      const change = ownPending(key);
      if (change && tokens.includes(change.token)) dropPending(key);
    }

    /** Set `ops` down as pending. Returns, for each key, the tokens of the
     *  changes that are settled once `ops` are written. */
    function setDown(ops: readonly ShelfOp[]) {
      const settles = new Map<string, string[]>();
      const before = new Map<string, PendingChange | null>();
      for (const { key } of ops) {
        const change = pendingUnder(key);
        before.set(key, change);
        settles.set(key, change?.owner === keptFor ? [change.token] : []);
      }
      const set = (op: ShelfOp): boolean => {
        const { key } = op;
        const change = op.type === "put" ? { op: op.type, value: op.value } : { op: op.type };
        const earlier = before.get(key);
        if (earlier && earlier.owner !== keptFor) return false;
        const token = randomUuid();
        if (!setPending(key, { owner: keptFor, token, ...change })) return false;
        settles.get(key)?.push(token);
        return true;
      };
      // Stage a move whole, including anything left in its source.
      // Roll back only this tab's changes if the records do not fit.
      const puts = ops.filter((op) => op.type === "put");
      const removals = ops.filter((op) => op.type === "remove");
      const staged = puts.every(set) && removals.every(set);
      if (!staged) {
        for (const [key, change] of before) {
          if (ownPending(key)?.token !== change?.token) clearPending(key, settles.get(key) ?? []);
        }
        for (const [key, change] of before) {
          if (change?.owner === keptFor && !ownPending(key)) setPending(key, change);
        }
      }
      return { settles, staged };
    }

    // A move can be pending in one tab while another is still writing
    // the old owner. Reclaim bytes only once neither the database nor
    // pending changes refer to them. Read just the small owner records.
    async function releasePictures(): Promise<void> {
      if (!owned) return;
      try {
        const tx = database.transaction(STORE, "readwrite");
        const store = tx.objectStore(STORE);
        const [owner, keys] = await Promise.all([settled(store.get(OWNER)), settled(store.getAllKeys())]);
        if (owner !== keptFor) return;
        const owners = keys.filter((key): key is string => typeof key === "string" && canHoldPictures(key));
        const records = await Promise.all(owners.map((key) => settled(store.get(key))));
        const used = new Set(records.flatMap(pictureKeys));
        const pending = pendingKeys();
        for (const key of pending) {
          if (!canHoldPictures(key)) continue;
          const change = ownPending(key);
          if (change && change.op !== "remove") pictureKeys(change.value).forEach((ref) => used.add(ref));
        }
        for (const key of keys) {
          if (typeof key === "string" && key.startsWith(PICTURE) && !used.has(key)) store.delete(key);
        }
        for (const key of pending) {
          const change = key.startsWith(PICTURE) && ownPending(key);
          if (change && !used.has(key)) clearPending(key, [change.token]);
        }
        await done(tx);
      } catch (error) {
        console.warn("Could not remove unused pictures from this browser:", error);
      }
    }

    // A write that fails, as when the browser's allowance is spent, leaves
    // the record as it was, with what was set down of the write still pending
    // over it. Every write verifies ownership inside its own transaction so a
    // tab left open on an earlier install can never write into another
    // install's storage.
    const write = (asked: readonly ShelfOp[], together = false): void | Promise<boolean> => {
      // The last thing asked of a record is what becomes of it.
      if (!asked.length) return;
      if (!owned) return Promise.resolve(false);
      const final = new Map(asked.map((op) => [op.key, op]));
      const { pack, added, reused, released, undo, replacing } = pictures.change([...final.keys()]);
      const ops = [...final.values()].map((op) =>
        op.type === "put" ? { ...op, value: pack(op.key, op.value) } : op);
      // A picture saved inline by an earlier release has no separate
      // record yet. Stage its bytes with the move or wait for the whole
      // transaction. A standalone first save can still keep just the words.
      const images = Array.from(added, ([ref, value]) => ({ type: "put" as const, key: ref.key, value, ref }));
      const whole = together || replacing;
      const { settles, staged } = setDown(whole ? [...ops, ...images] : ops);
      if (staged && whole) {
        for (const ref of added.keys()) ref.saved = true;
      } else if (staged) {
        for (const image of images) {
          const saved = setDown([image]);
          settles.set(image.key, saved.settles.get(image.key)!);
          image.ref.saved = saved.staged;
        }
      }
      ops.push(...images);
      for (const ref of reused.keys()) {
        const pending = ownPending(ref);
        if (pending) settles.set(ref, [pending.token]);
      }
      const failed = (error: unknown): false => {
        console.warn("Could not keep what was written in this browser:", error);
        if (!staged) {
          undo();
        } else {
          for (const key of final.keys()) if (ownPending(key)) channel?.postMessage({ keptFor, key });
          if (released.size) void releasePictures();
        }
        return false;
      };
      try {
        const transaction = database.transaction(STORE, "readwrite");
        const store = transaction.objectStore(STORE);
        let applied = false;
        const ownerCheck = store.get(OWNER);
        ownerCheck.onsuccess = () => {
          if (ownerCheck.result !== keptFor) {
            owned = false;
            return;
          }
          applied = true;
          // A picture saved in localStorage may still need writing to
          // IndexedDB before we can clear its pending copy.
          for (const [ref, url] of reused) {
            const existing = store.getKey(ref);
            existing.onsuccess = () => {
              if (existing.result === undefined) store.put(url, ref);
            };
          }
          for (const op of ops) {
            if (op.type === "put") store.put(op.value, op.key);
            else store.delete(op.key);
          }
        };
        const committed = done(transaction).then(() => {
          for (const [key, tokens] of settles) clearPending(key, tokens);
          if (!applied) return false;
          for (const ref of added.keys()) ref.saved = true;
          for (const key of final.keys()) channel?.postMessage({ keptFor, key });
          if (released.size) void releasePictures();
          return true;
        }, failed);
        if (!staged) return committed;
      } catch (error) {
        failed(error);
        if (!staged) return Promise.resolve(false);
      }
    };

    // Write what an earlier opening left pending, or remove it where it was
    // left by another install or sign-in. Each in a transaction of its own, so
    // that one there is no room for holds none of the others back, and none of
    // them holds back the page: every one of them is read as pending already.
    const retrying = pendingKeys();
    for (const key of retrying) {
      const change = ownPending(key);
      if (!change) {
        dropPending(key);
        continue;
      }
      const transaction = database.transaction(STORE, "readwrite");
      const store = transaction.objectStore(STORE);
      const ownerCheck = store.get(OWNER);
      ownerCheck.onsuccess = () => {
        if (ownerCheck.result !== keptFor) {
          owned = false;
          return;
        }
        // The tab that set it down may have written it since, or changed it.
        if (ownPending(key)?.token !== change.token) return;
        if (change.op === "remove") store.delete(key);
        else store.put(change.value, key);
      };
      done(transaction).then(
        () => clearPending(key, [change.token]),
        (error: unknown) => console.warn("Could not keep what was written in this browser:", error),
      );
    }

    // A reload can interrupt cleanup after the last owner was removed.
    void releasePictures();

    // The changes asked for inside `together`, until it ends.
    let gathered: ShelfOp[] | null = null;
    const ask = (op: ShelfOp): void => {
      if (gathered) gathered.push(op);
      else write([op]);
    };

    return {
      async entries() {
        if (!owned) return new Map();
        const store = database.transaction(STORE, "readonly").objectStore(STORE);
        const [owner, keys, values] = await Promise.all([
          settled(store.get(OWNER)),
          settled(store.getAllKeys()),
          settled(store.getAll()),
        ]);
        if (owner !== keptFor) {
          owned = false;
          return new Map();
        }
        const kept = new Map<string, unknown>();
        keys.forEach((key, index) => {
          if (typeof key === "string" && key !== OWNER) kept.set(key, values[index]);
        });
        for (const key of pendingKeys()) {
          const change = ownPending(key);
          if (!change) continue;
          const value = changed(kept.get(key), change);
          if (value === undefined) kept.delete(key);
          else kept.set(key, value);
        }
        const visible = new Map<string, unknown>();
        for (const [key, value] of kept) {
          if (!key.startsWith(PICTURE)) visible.set(key, pictures.unpack(key, value, kept));
        }
        return visible;
      },
      async get(key) {
        if (!owned || key.startsWith(PICTURE)) return undefined;
        const store = database.transaction(STORE, "readonly").objectStore(STORE);
        const [owner, value] = await Promise.all([
          settled(store.get(OWNER)),
          settled(store.get(key)),
        ]);
        if (owner !== keptFor) {
          owned = false;
          return undefined;
        }
        const record = changed(value, ownPending(key));
        if (!canHoldPictures(key)) return record;
        const bytes = new Map<string, unknown>();
        await Promise.all(pictureKeys(record).map(async (ref) => {
          const saved = await settled(store.get(ref));
          bytes.set(ref, changed(saved, ownPending(ref)));
        }));
        return pictures.unpack(key, record, bytes);
      },
      put(key, value) {
        ask({ type: "put", key, value });
      },
      remove(key) {
        ask({ type: "remove", key });
      },
      async removeIf(key, matches) {
        if (!owned || canHoldPictures(key) || key.startsWith(PICTURE)) return false;
        // Compare and delete in the same transaction. A newer pending
        // write in another tab must survive even before its notification.
        const tx = database.transaction(STORE, "readwrite");
        const store = tx.objectStore(STORE);
        const [owner, stored] = await Promise.all([settled(store.get(OWNER)), settled(store.get(key))]);
        const pending = ownPending(key);
        if (owner !== keptFor || !matches(changed(stored, pending))) return false;
        store.delete(key);
        await done(tx);
        if (pending) clearPending(key, [pending.token]);
        channel?.postMessage({ keptFor, key });
        return true;
      },
      together(changes) {
        if (gathered) {
          changes();
          return;
        }
        const asked: ShelfOp[] = [];
        gathered = asked;
        try {
          changes();
        } finally {
          gathered = null;
        }
        return write(asked, true);
      },
      onChangedElsewhere(listener) {
        channel?.addEventListener("message", (event: MessageEvent) => {
          const change = event.data as { keptFor?: unknown; key?: unknown } | null;
          if (owned && change?.keptFor === keptFor && typeof change.key === "string") listener(change.key);
        });
      },
    };
  } catch (error) {
    console.warn("This browser keeps nothing between visits to the page:", error);
    return null;
  }
}
