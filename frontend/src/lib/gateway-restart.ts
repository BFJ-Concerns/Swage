// Restarting the gateway from the page: the request, and the wait until the
// gateway serves again. Its process keeps its address, so the page stays
// where it is and its sockets reconnect on their own.
import { fetchSettings, restartGateway } from "./api/settings";
import type { SettingsResponse } from "./types";

const POLL_MS = 500;
// Long enough for running turns and background work to be settled first.
const WAIT_MS = 120_000;

/** Restart the gateway and resolve with its settings once a new run serves. */
export async function restartAndWait(): Promise<SettingsResponse> {
  const before = (await fetchSettings()).revision.gateway_run;
  await restartGateway();
  const deadline = Date.now() + WAIT_MS;
  while (Date.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, POLL_MS));
    // Until the new run serves, requests fail or the old run answers them.
    const settings = await fetchSettings().catch(() => null);
    if (settings && settings.revision.gateway_run !== before) return settings;
  }
  throw new Error("Swage was asked to restart and has not started again yet. Reload this page in a while; if it still does not answer, its log says why.");
}
