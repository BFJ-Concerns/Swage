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
// or by another install reached at the same address.
//
// Only what is handed to `put` is kept. A field that takes a secret hands
// nothing here.

const DATABASE = "swage-kept";
const STORE = "kept";
// The record that says whose the rest are.
const OWNER = "owner";
const CHANNEL = "swage-kept";

/** The records kept in this browser for the person signed in to it. */
export interface Shelf {
  /** Every record kept, by key. */
  entries(): Promise<Map<string, unknown>>;
  /** The record under `key`, or undefined where none is kept. */
  get(key: string): Promise<unknown>;
  /** Keep `value` under `key`, in place of what was there. */
  put(key: string, value: unknown): void;
  remove(key: string): void;
  /** Hear of a record another tab of this browser changed. */
  onChangedElsewhere(listener: (key: string) => void): void;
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

    const claim = database.transaction(STORE, "readwrite");
    const records = claim.objectStore(STORE);
    if (await settled(records.get(OWNER)) !== keptFor) {
      records.clear();
      records.put(keptFor, OWNER);
    }
    await done(claim);

    const channel = typeof BroadcastChannel === "undefined" ? null : new BroadcastChannel(CHANNEL);
    // A write that fails, as when the browser's allowance is spent, leaves
    // the record as it was: what was written is still on the page.
    const write = (key: string, change: (records: IDBObjectStore) => void): void => {
      try {
        const transaction = database.transaction(STORE, "readwrite");
        change(transaction.objectStore(STORE));
        done(transaction).then(
          () => channel?.postMessage({ keptFor, key }),
          (error: unknown) => console.warn("Could not keep what was written in this browser:", error),
        );
      } catch (error) {
        console.warn("Could not keep what was written in this browser:", error);
      }
    };

    return {
      async entries() {
        const store = database.transaction(STORE, "readonly").objectStore(STORE);
        const [keys, values] = await Promise.all([settled(store.getAllKeys()), settled(store.getAll())]);
        const kept = new Map<string, unknown>();
        keys.forEach((key, index) => {
          if (typeof key === "string" && key !== OWNER) kept.set(key, values[index]);
        });
        return kept;
      },
      get(key) {
        return settled(database.transaction(STORE, "readonly").objectStore(STORE).get(key));
      },
      put(key, value) {
        write(key, (store) => store.put(value, key));
      },
      remove(key) {
        write(key, (store) => store.delete(key));
      },
      onChangedElsewhere(listener) {
        channel?.addEventListener("message", (event: MessageEvent) => {
          const change = event.data as { keptFor?: unknown; key?: unknown } | null;
          if (change?.keptFor === keptFor && typeof change.key === "string") listener(change.key);
        });
      },
    };
  } catch (error) {
    console.warn("This browser keeps nothing between visits to the page:", error);
    return null;
  }
}
