// The install's security reading as last saved from this page.
//
// More than one view shows the install's checks — Settings → Security, and
// the notice that offers to run without the sandbox on a machine that
// cannot sandbox — and either may save them. The API layer publishes every
// install save here, and each view that shows the install's checks follows
// it, so a save in one is not contradicted by another until a reload.
//
// Every read or save of the checks takes its place in one order when it is
// sent (`securityRequestOrder`). A view shows an answer only when it was
// asked for after the one it shows now, so an older reading or save that
// answers late never undoes a newer one, wherever on the page each was made.

import { writable } from "svelte/store";
import type { SecuritySettingsResponse } from "../protocol/SecuritySettingsResponse";

export interface SavedInstallSecurity {
  /** The save's place in the page's order of security requests. */
  asked: number;
  value: SecuritySettingsResponse;
}

let lastAsked = 0;

/** The place of a read or save of the security checks sent now. */
export function securityRequestOrder(): number {
  lastAsked += 1;
  return lastAsked;
}

export const savedInstallSecurity = writable<SavedInstallSecurity | null>(null);
