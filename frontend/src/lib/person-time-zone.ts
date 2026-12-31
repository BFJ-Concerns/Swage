import { setTimeZone } from "./api/operator";

/** The time zone this browser's clock goes by, by its IANA name. */
export function browserTimeZone(): string {
  return new Intl.DateTimeFormat().resolvedOptions().timeZone;
}

/** Every zone a schedule can be given: UTC, `also`, and the rest by name. */
export function timeZoneChoices(...also: string[]): string[] {
  return [...new Set(["UTC", ...also, ...Intl.supportedValuesOf("timeZone")])];
}

/** A zone's name as a person reads it: "America/New York". */
export function timeZoneWords(zone: string): string {
  return zone.replaceAll("_", " ");
}

/**
 * Tell the gateway which time zone the person is in, so that a time an agent
 * schedules for them without naming a zone is read by their clock. It is told
 * once now, and again when they come back to the page in another zone.
 * Returns the function that stops telling it.
 */
export function reportTimeZone(page: Document = document): () => void {
  let told: string | null = null;
  const tell = async () => {
    const zone = browserTimeZone();
    if (page.visibilityState !== "visible" || zone === told) return;
    told = zone;
    try {
      await setTimeZone({ time_zone: zone });
    } catch (error) {
      told = null;
      console.warn("The gateway could not be told your time zone; it keeps the one it had.", error);
    }
  };
  page.addEventListener("visibilitychange", tell);
  void tell();
  return () => page.removeEventListener("visibilitychange", tell);
}
