// The install's security reading as last saved from this page.
//
// More than one view shows the install's checks — Settings → Security, and
// the notice that offers to run without the sandbox on a machine that
// cannot sandbox — and either may save them. The API layer sets this after
// every install save, and each view that shows the install's checks follows
// it, so a save in one is not contradicted by another until a reload.

import { writable } from "svelte/store";
import type { SecuritySettingsResponse } from "../protocol/SecuritySettingsResponse";

export const savedInstallSecurity = writable<SecuritySettingsResponse | null>(null);
