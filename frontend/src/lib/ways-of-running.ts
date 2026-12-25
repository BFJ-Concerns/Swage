// The ways an agent can run, in the words every control shows: the
// Permissions menu of a session, the security settings of the install and
// of a topic, and the question a new install asks. The names are the ones
// the audit trail uses (`PermissionPreset::describe` in `swage-protocol`).
import type { HostSandboxResponse } from "./protocol/HostSandboxResponse";
import type { PermissionPreset } from "./protocol/PermissionPreset";

export interface WayOfRunning {
  name: string;
  /** What an agent running this way can do, in a sentence. */
  meaning: string;
  /** Whether it asks before what is on the short list. */
  asksAboutTheShortList: boolean;
}

export const WAYS_OF_RUNNING: Record<PermissionPreset, WayOfRunning> = {
  workspace: {
    name: "Only what you gave it",
    meaning:
      "It asks before it uses a file outside the folders you gave it; a command can write only in those folders, and can read the rest of this machine except private places: keys, stored logins and Swage's own data.",
    asksAboutTheShortList: false,
  },
  takes_what_it_needs: {
    name: "Gets what it needs",
    meaning:
      "It has its own folders and can read this machine except its private places; any other folder, local service or site it gets by naming it, for that run only, without asking you. It asks only about what is on the short list.",
    asksAboutTheShortList: true,
  },
  unrestricted_but_asks: {
    name: "No limits, but asks about the short list",
    meaning: "It can do anything you can do on this machine, and asks you only about what is on the short list.",
    asksAboutTheShortList: true,
  },
  unrestricted: {
    name: "No limits",
    meaning: "It never asks. It runs as you and can change anything you can, Swage's own files included.",
    asksAboutTheShortList: false,
  },
  read_only: {
    name: "Read-only",
    meaning: "It reads, searches and browses, and refuses anything that would change something, commands included.",
    asksAboutTheShortList: false,
  },
};

export const THE_SHORT_LIST =
  "The short list is administrator rights, running anything outside Swage's limits, private keys and Swage's own data, and the tools you marked to ask first.";

const OFFERED: PermissionPreset[] = ["workspace", "takes_what_it_needs", "unrestricted_but_asks", "unrestricted"];

/**
 * The ways a control offers, narrowest first. `current` is what is in force
 * where the control stands: one that is no longer offered is still listed
 * there, so the control says what is true until something else is chosen.
 */
export function offeredWays(current: PermissionPreset | null = null): PermissionPreset[] {
  return current === null || OFFERED.includes(current) ? OFFERED : [current, ...OFFERED];
}

/** Whether moving from `current` to `next` is confirmed by the person first. */
export function needsConfirming(current: PermissionPreset | null, next: PermissionPreset): boolean {
  return next === "unrestricted" && current !== next;
}

/**
 * What keeps Swage from holding an agent's commands to `way` here, or null
 * where nothing does. `sandboxEnabled` is the setting where the control
 * stands; `host` is what the gateway found of its machine, null until known.
 */
export function limitWarning(
  way: PermissionPreset,
  sandboxEnabled: boolean,
  host: HostSandboxResponse | null,
): string | null {
  // Neither says a command is held to anything: one has no limits, and the
  // other runs no command.
  if (way === "unrestricted" || way === "read_only") return null;
  if (!sandboxEnabled) {
    return "The sandbox is off here, so Swage does not hold commands to this: they run as you. Turn it on in Settings, under Security.";
  }
  if (host?.problem) {
    return host.allow_degraded_execution
      ? "This machine cannot run the sandbox, so Swage cannot fully hold commands to this. They run without it, and you are not asked."
      : "This machine cannot run the sandbox, so Swage cannot fully hold commands to this. You are asked before anything runs without it, and work done while you are away stops.";
  }
  if (host?.limits) {
    return `This machine cannot fully hold commands to this. ${host.limits.finding}`;
  }
  return null;
}
