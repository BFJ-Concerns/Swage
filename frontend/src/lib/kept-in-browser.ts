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
// Because IndexedDB commits asynchronously, a page reloaded immediately
// after Send can abort an in-flight delete or put before it reaches disk.
// A small synchronous write-ahead journal in localStorage records pending
// changes until their IndexedDB transaction commits, and replays them on
// the next open, so a cleared draft never reappears after an immediate
// reload and a sent message is never lost between Send and reload.
//
// Only what is handed to `put` is kept. A field that takes a secret hands
// nothing here.

const DATABASE = "swage-kept";
const STORE = "kept";
// The record that says whose the rest are.
const OWNER = "owner";
const CHANNEL = "swage-kept";
const JOURNAL_KEY = "swage-kept-pending";
// Upper bound on a single value serialised into the synchronous journal.
// Large images already sit in IndexedDB under their draft key and are
// resolved from there if needed during replay.
const JOURNAL_VALUE_LIMIT = 256_000;

export type ShelfOp =
  | { readonly type: "put"; readonly key: string; readonly value: unknown }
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
  /** Remove several keys in one transaction. */
  removeMany?(keys: readonly string[]): void;
  /** Hear of a record another tab of this browser changed. */
  onChangedElsewhere(listener: (key: string) => void): void;
  /** Broadcast a lightweight coordination notice to other tabs of the same install. */
  notify?(topic: string, payload: unknown): void;
  /** Listen for coordination notices from other tabs of the same install. */
  onNotice?(topic: string, listener: (payload: unknown) => void): () => void;
}

type JournalEntry =
  | { readonly seq: number; readonly op: "remove" }
  | { readonly seq: number; readonly op: "put"; readonly value: unknown }
  | {
    readonly seq: number;
    readonly op: "put_with_draft_pictures";
    readonly value: Record<string, unknown>;
    readonly picturesKey: string;
  };

interface PendingJournal {
  owner: string;
  seq: number;
  entries: Record<string, JournalEntry>;
}

function readLocalStorage(): Storage | null {
  try {
    return typeof localStorage === "undefined" ? null : localStorage;
  } catch {
    return null;
  }
}

function loadJournal(): PendingJournal | null {
  const storage = readLocalStorage();
  if (!storage) return null;
  try {
    const raw = storage.getItem(JOURNAL_KEY);
    if (!raw) return null;
    const parsed = JSON.parse(raw) as PendingJournal | null;
    if (!parsed || typeof parsed.owner !== "string" || typeof parsed.seq !== "number" ||
        typeof parsed.entries !== "object" || parsed.entries === null) {
      return null;
    }
    return parsed;
  } catch {
    return null;
  }
}

function saveJournal(journal: PendingJournal | null): void {
  const storage = readLocalStorage();
  if (!storage) return;
  try {
    if (!journal || Object.keys(journal.entries).length === 0) {
      storage.removeItem(JOURNAL_KEY);
    } else {
      storage.setItem(JOURNAL_KEY, JSON.stringify(journal));
    }
  } catch {
    // Quota or private-mode failure: IndexedDB still carries the write.
  }
}

function makeJournalEntry(seq: number, op: ShelfOp): JournalEntry | null {
  if (op.type === "remove") return { seq, op: "remove" };
  try {
    const serialised = JSON.stringify(op.value);
    if (serialised !== undefined && serialised.length <= JOURNAL_VALUE_LIMIT) {
      return { seq, op: "put", value: op.value };
    }
    // Large kept send with picture attachments: the pictures already live in
    // IndexedDB under `draft-pictures:<conversation_id>`, so store the send
    // without inline data URLs and resolve them from IndexedDB on replay.
    if (op.key.startsWith("sent:") && typeof op.value === "object" && op.value !== null) {
      const record = op.value as Record<string, unknown>;
      if (typeof record.conversation_id === "string" && Array.isArray(record.attachments)) {
        const { attachments: _attachments, ...withoutAttachments } = record;
        const compact = JSON.stringify(withoutAttachments);
        if (compact !== undefined && compact.length <= JOURNAL_VALUE_LIMIT) {
          return {
            seq,
            op: "put_with_draft_pictures",
            value: withoutAttachments,
            picturesKey: `draft-pictures:${record.conversation_id}`,
          };
        }
      }
    }
  } catch {
    // Unserialisable values skip the synchronous journal.
  }
  return null;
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
  saveJournal(null);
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
 */
export async function openShelf(keptFor: string): Promise<Shelf | null> {
  if (typeof indexedDB === "undefined") return null;
  try {
    const opening = indexedDB.open(DATABASE, 1);
    opening.onupgradeneeded = () => {
      opening.result.createObjectStore(STORE);
    };
    const database = await settled(opening);
    // Another tab's newer page may need to change the store's shape.
    database.onversionchange = () => database.close();

    const channel = typeof BroadcastChannel === "undefined" ? null : new BroadcastChannel(CHANNEL);
    let owned = true;
    const noticeListeners = new Map<string, Set<(payload: unknown) => void>>();

    channel?.addEventListener("message", (event: MessageEvent) => {
      const data = event.data as {
        claimedBy?: unknown;
        keptFor?: unknown;
        topic?: unknown;
        payload?: unknown;
      } | null;
      if (typeof data?.claimedBy === "string" && data.claimedBy !== keptFor) {
        owned = false;
        return;
      }
      if (data?.keptFor === keptFor && typeof data.topic === "string") {
        for (const listener of noticeListeners.get(data.topic) ?? []) listener(data.payload);
      }
    });

    const claim = database.transaction(STORE, "readwrite");
    const records = claim.objectStore(STORE);
    const previousOwner = await settled(records.get(OWNER));
    const claimed = previousOwner !== keptFor;
    if (claimed) {
      records.clear();
      records.put(keptFor, OWNER);
      // Drop any pending journal written by an earlier install/sign-in.
      const priorJournal = loadJournal();
      if (priorJournal && priorJournal.owner !== keptFor) saveJournal(null);
    }
    await done(claim);
    if (claimed) {
      channel?.postMessage({ claimedBy: keptFor });
    } else {
      // Replay any synchronous journal entries whose IndexedDB transactions
      // were cut off by an immediate reload.
      const pending = loadJournal();
      if (pending && pending.owner === keptFor) {
        const entries = Object.entries(pending.entries);
        // Resolve any referenced draft pictures before writing, so the write
        // transaction issues all puts and deletes without awaiting mid-tx.
        const resolvedPictures = new Map<string, unknown>();
        const pictureKeys = entries.flatMap(([, entry]) =>
          entry.op === "put_with_draft_pictures" ? [entry.picturesKey] : []);
        if (pictureKeys.length > 0) {
          const readTx = database.transaction(STORE, "readonly").objectStore(STORE);
          await Promise.all(pictureKeys.map(async (picturesKey) => {
            resolvedPictures.set(picturesKey, await settled(readTx.get(picturesKey)));
          }));
        }
        const replay = database.transaction(STORE, "readwrite");
        const replayStore = replay.objectStore(STORE);
        for (const [key, entry] of entries) {
          if (entry.op === "put") {
            replayStore.put(entry.value, key);
          } else if (entry.op === "put_with_draft_pictures") {
            const pictures = resolvedPictures.get(entry.picturesKey);
            const attachments = Array.isArray(pictures)
              ? pictures.flatMap((picture) =>
                typeof picture === "object" && picture !== null &&
                  typeof (picture as { url?: unknown }).url === "string"
                  ? [{ kind: "image_url", url: (picture as { url: string }).url }]
                  : [])
              : [];
            replayStore.put(
              attachments.length ? { ...entry.value, attachments } : entry.value,
              key,
            );
          }
        }
        for (const [key, entry] of entries) {
          if (entry.op === "remove") replayStore.delete(key);
        }
        await done(replay);
        saveJournal(null);
      } else if (pending && pending.owner !== keptFor) {
        saveJournal(null);
      }
    }

    function recordInJournal(ops: readonly ShelfOp[]): Map<string, number> {
      const recorded = new Map<string, number>();
      const existing = loadJournal();
      if (existing && existing.owner !== keptFor) return recorded;
      const journal: PendingJournal = existing ?? { owner: keptFor, seq: 0, entries: {} };
      for (const op of ops) {
        const seq = ++journal.seq;
        const entry = makeJournalEntry(seq, op);
        if (entry) {
          journal.entries[op.key] = entry;
          recorded.set(op.key, seq);
        } else {
          delete journal.entries[op.key];
        }
      }
      saveJournal(journal);
      return recorded;
    }

    function clearFromJournal(recorded: ReadonlyMap<string, number>): void {
      if (recorded.size === 0) return;
      const journal = loadJournal();
      if (!journal || journal.owner !== keptFor) return;
      let changed = false;
      for (const [key, seq] of recorded) {
        if (journal.entries[key]?.seq === seq) {
          delete journal.entries[key];
          changed = true;
        }
      }
      if (changed) saveJournal(journal);
    }

    // A write that fails, as when the browser's allowance is spent, leaves
    // the record as it was: what was written is still on the page. Every
    // write verifies ownership inside its own transaction so a tab left open
    // on an earlier install can never write into another install's storage.
    const write = (ops: readonly ShelfOp[]): void => {
      if (!owned || ops.length === 0) return;
      const journaled = recordInJournal(ops);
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
          for (const op of ops) {
            if (op.type === "put") store.put(op.value, op.key);
            else store.delete(op.key);
          }
        };
        done(transaction).then(
          () => {
            clearFromJournal(journaled);
            if (!applied) return;
            for (const op of ops) channel?.postMessage({ keptFor, key: op.key });
          },
          (error: unknown) => console.warn("Could not keep what was written in this browser:", error),
        );
      } catch (error) {
        console.warn("Could not keep what was written in this browser:", error);
      }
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
        return kept;
      },
      async get(key) {
        if (!owned) return undefined;
        const store = database.transaction(STORE, "readonly").objectStore(STORE);
        const [owner, value] = await Promise.all([
          settled(store.get(OWNER)),
          settled(store.get(key)),
        ]);
        if (owner !== keptFor) {
          owned = false;
          return undefined;
        }
        return value;
      },
      put(key, value) {
        write([{ type: "put", key, value }]);
      },
      remove(key) {
        write([{ type: "remove", key }]);
      },
      removeMany(keys) {
        write(keys.map((key) => ({ type: "remove", key })));
      },
      onChangedElsewhere(listener) {
        channel?.addEventListener("message", (event: MessageEvent) => {
          const change = event.data as { keptFor?: unknown; key?: unknown } | null;
          if (owned && change?.keptFor === keptFor && typeof change.key === "string") listener(change.key);
        });
      },
      notify(topic, payload) {
        if (owned) channel?.postMessage({ keptFor, topic, payload });
      },
      onNotice(topic, listener) {
        let listeners = noticeListeners.get(topic);
        if (!listeners) {
          listeners = new Set();
          noticeListeners.set(topic, listeners);
        }
        listeners.add(listener);
        return () => {
          listeners?.delete(listener);
        };
      },
    };
  } catch (error) {
    console.warn("This browser keeps nothing between visits to the page:", error);
    return null;
  }
}
