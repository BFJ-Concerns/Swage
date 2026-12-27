// What the gateway found of its machine's sandbox, for the controls that say
// how an agent runs: whether it starts, and what it cannot keep commands
// from. Read when the first control needs it and again after each save of
// security settings here, since what is open turns on them.
import { readable } from "svelte/store";
import { hostSandbox } from "../protocol/client";
import type { HostSandboxResponse } from "../protocol/HostSandboxResponse";
import { savedInstallSecurity, topicSecuritySaves } from "./install-security";

export const hostSandboxFound = readable<HostSandboxResponse | null>(null, (set) => {
  let latest = 0;
  async function read(): Promise<void> {
    const asked = ++latest;
    try {
      const found = await hostSandbox();
      if (asked === latest) set(found);
    } catch (error) {
      // What was last known stands until a later reading answers.
      console.warn("Could not read what this machine's sandbox can hold:", error);
    }
  }
  let subscribed = false;
  const reread = () => { if (subscribed) void read(); };
  const unsubscribes = [savedInstallSecurity.subscribe(reread), topicSecuritySaves.subscribe(reread)];
  subscribed = true;
  void read();
  return () => {
    latest++;
    for (const unsubscribe of unsubscribes) unsubscribe();
  };
});
