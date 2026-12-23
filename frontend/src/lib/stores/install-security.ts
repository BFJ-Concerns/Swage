// The install's security reading as last saved from this page.
//
// More than one view shows the install's checks — Settings → Security, and
// the notice that offers to run without the sandbox on a machine that
// cannot sandbox — and either may save them. The API layer publishes every
// install save here, and each view that shows the install's checks follows
// it, so a save in one is not contradicted by another until a reload.
//
// Every reading of the checks takes its place in one order when it is
// sent, and every save when its answer arrives (`securityRequestOrder`): a
// save's answer is the state once it applied, newer than any reading sent
// before then. A view shows an answer only when its place is after the one
// it shows now, so an older reading or save that answers late never undoes
// a newer one, wherever on the page each was made. A reading that fails
// takes its place too: the failure is the newest thing known until a later
// reading or save answers. A save that overlapped any other security request
// is settled by reading again once it has answered (`latestSecurityRequest`).

import { writable } from "svelte/store";
import type { SecuritySettingsResponse } from "../protocol/SecuritySettingsResponse";

export interface SavedInstallSecurity {
  /** The save's place in the page's order of security requests. */
  asked: number;
  value: SecuritySettingsResponse;
}

let lastAsked = 0;

/** The next place in the page's order: a reading sent now, or a save answered now. */
export function securityRequestOrder(): number {
  lastAsked += 1;
  return lastAsked;
}

/**
 * The latest place taken in the page's order. A save that compares it before
 * sending and after its answer learns whether any other reading or save took
 * a place meanwhile; if one did, the save's answer may predate a change that
 * request saw, so the save is settled by reading again.
 */
export function latestSecurityRequest(): number {
  return lastAsked;
}

export const savedInstallSecurity = writable<SavedInstallSecurity | null>(null);

/**
 * How many times a topic's own checks have been saved from this page. A view
 * of what holds across every scope reads again when it moves.
 */
export const topicSecuritySaves = writable(0);
