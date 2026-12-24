/**
 * The site a typed address is on, as the gateway keeps a password for one:
 * scheme, host and port, without the page. An address with no scheme is
 * taken as https. `null` where it names no website.
 */
export function websiteOf(address: string): string | null {
  const typed = address.trim();
  if (!typed) return null;
  try {
    const url = new URL(/^[a-z][a-z\d+.-]*:\/\//i.test(typed) ? typed : `https://${typed}`);
    return ["http:", "https:"].includes(url.protocol) && !url.username && !url.password ? url.origin : null;
  } catch {
    return null;
  }
}
