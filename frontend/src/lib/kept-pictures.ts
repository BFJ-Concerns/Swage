// Picture bytes live under an immutable key. A draft, a queued message
// and a refusal can pass that key on even when there is no room to copy
// the picture. Only the browser shelf sees the references.

import { randomUuid } from "./random-uuid";

export const PICTURE = "picture:";
export function canHoldPictures(key: string): boolean {
  return key.startsWith("draft-pictures:") || key.startsWith("sent:");
}

function isObject(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object";
}

function pictures(value: unknown): unknown[] {
  if (Array.isArray(value)) return value;
  return isObject(value) && Array.isArray(value.attachments) ? value.attachments : [];
}

function reference(item: unknown): string | undefined {
  return isObject(item) && typeof item.picture === "string" && item.picture.startsWith(PICTURE)
    ? item.picture : undefined;
}

export function pictureKeys(value: unknown): string[] {
  return pictures(value).flatMap((item) => reference(item) ?? []);
}

// A following change can see a new key before its bytes reach either
// store. Until then every move must include the bytes as well.
interface PictureRef {
  readonly key: string;
  saved: boolean;
}

function newReference(): PictureRef {
  return { key: PICTURE + randomUuid(), saved: false };
}

/** Only reuse pictures belonging to the records in this change. In
 *  particular, sending the same file twice can give it two owners. */
export function keptPictures() {
  const byRecord = new Map<string, Map<string, PictureRef>>();

  function remember(key: string, refs: Map<string, PictureRef>): void {
    if (refs.size) byRecord.set(key, refs);
    else byRecord.delete(key);
  }

  return {
    change(keys: string[]) {
      const before = new Map(keys.map((key) => [key, byRecord.get(key)]));
      const packedRefs = new Map<string, Map<string, PictureRef>>();
      const available = new Map<string, PictureRef>();
      const released = new Set<string>();
      for (const key of keys) {
        byRecord.get(key)?.forEach((ref, url) => {
          available.set(url, ref);
          released.add(ref.key);
        });
        byRecord.delete(key);
      }
      const reused = new Map<string, string>();
      const added = new Map<PictureRef, string>();
      function pack(key: string, value: unknown): unknown {
        if (!canHoldPictures(key) || !pictures(value).length) return value;
        const refs = new Map<string, PictureRef>();
        const packed = pictures(value).map((item) => {
          if (!isObject(item) || typeof item.url !== "string") return item;
          const { url, ...fields } = item;
          let ref = available.get(url);
          if (!ref) {
            ref = newReference();
            available.set(url, ref);
          }
          if (ref.saved) reused.set(ref.key, url);
          else added.set(ref, url);
          released.delete(ref.key);
          refs.set(url, ref);
          return { ...fields, picture: ref.key };
        });
        remember(key, refs);
        if (refs.size) packedRefs.set(key, refs);
        return Array.isArray(value) ? packed : { ...value as object, attachments: packed };
      }
      // When neither store accepted a transfer, a retry must still find
      // the original picture. Leave later edits and reads alone.
      function undo(): void {
        for (const [key, refs] of before) {
          if (byRecord.get(key) === packedRefs.get(key)) remember(key, refs ?? new Map());
        }
      }
      return { pack, added, reused, released, undo, replacing: available.size > 0 };
    },

    unpack(key: string, value: unknown, bytes: Map<string, unknown>): unknown {
      if (!canHoldPictures(key)) return value;
      const refs = new Map<string, PictureRef>();
      let missing = false;
      const unpacked = pictures(value).flatMap((item) => {
        const ref = reference(item);
        if (!isObject(item)) return [item];
        if (!ref) {
          // An inline picture is already kept, but only on this owner.
          if (typeof item.url === "string") refs.set(item.url, newReference());
          return [item];
        }
        const url = bytes.get(ref);
        if (typeof url !== "string") {
          missing = true;
          return [];
        }
        refs.set(url, { key: ref, saved: true });
        const { picture: _ref, ...fields } = item;
        return [{ ...fields, url }];
      });
      remember(key, refs);
      if (Array.isArray(value)) return unpacked;
      if (!isObject(value) || !Array.isArray(value.attachments)) return value;
      const { attachments: _images, ...message } = value;
      return {
        ...message,
        ...(unpacked.length || !missing ? { attachments: unpacked } : {}),
        ...(missing ? { left_out: ["attachments"] } : {}),
      };
    },
  };
}
