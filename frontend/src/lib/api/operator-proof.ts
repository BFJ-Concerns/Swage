const HEADER = "X-Swage-Operator";
const DATABASE = "swage-operator";
const STORE = "pairing";
const KEY = "credential";

let saved: Promise<string | null> | undefined;

function openPairing(): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    const request = indexedDB.open(DATABASE, 1);
    request.onupgradeneeded = () => { request.result.createObjectStore(STORE); };
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
    request.onblocked = () => reject(new Error("The operator pairing store is in use."));
  });
}

async function pairingValue(
  mode: IDBTransactionMode,
  operation: (store: IDBObjectStore) => IDBRequest,
): Promise<unknown> {
  const database = await openPairing();
  try {
    return await new Promise((resolve, reject) => {
      const transaction = database.transaction(STORE, mode);
      const request = operation(transaction.objectStore(STORE));
      transaction.oncomplete = () => resolve(request.result as unknown);
      transaction.onabort = () => reject(transaction.error ?? new Error("Could not save operator pairing."));
    });
  } finally {
    database.close();
  }
}

function credentialFormat(value: unknown): value is string {
  return typeof value === "string" && /^[0-9a-f]{64}$/.test(value);
}

/** Persist the proof returned by the gateway running at this origin. */
export async function rememberOperatorProof(credential: string): Promise<void> {
  if (!credentialFormat(credential)) throw new Error("The gateway returned invalid operator proof.");
  const desktop = window.swageDesktop;
  if (desktop) {
    if (!desktop.rememberOperatorPairing) throw new Error("The desktop cannot remember operator pairing.");
    await desktop.rememberOperatorPairing(credential);
    return;
  }
  await pairingValue("readwrite", (store) => store.put(credential, KEY));
  saved = Promise.resolve(credential);
}

export function operatorProof(): Promise<string | null> {
  if (typeof window === "undefined" || typeof indexedDB === "undefined" || window.swageDesktop) return Promise.resolve(null);
  return saved ??= pairingValue("readonly", (store) => store.get(KEY)).then(
    (value) => credentialFormat(value) ? value : null,
    () => null,
  );
}

export async function gatewayFetch(url: string, init: RequestInit): Promise<Response> {
  if (typeof window === "undefined" || new URL(url, window.location.href).origin !== window.location.origin) {
    return fetch(url, init);
  }
  const proof = await operatorProof();
  if (!proof) return fetch(url, init);
  const headers = new Headers(init.headers);
  headers.set(HEADER, proof);
  return fetch(url, { ...init, headers, redirect: "error" });
}
