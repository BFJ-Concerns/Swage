// The ways an agent can run, in the words every control shows: the
// Permissions menu of a session, the security settings of the install and
// of a topic, and the question a new install asks. The names are the ones
// the audit trail uses (`PermissionPreset::describe` in `swage-protocol`).
import type { HostSandboxResponse } from "./protocol/HostSandboxResponse";
import type { PermissionPreset } from "./protocol/PermissionPreset";
import type { SelfConfiningProgram } from "./protocol/SelfConfiningProgram";

/** How an agent runs, as the person chose it: one of the ways, and whether
 *  what it would change waits for their yes first. */
export interface PermissionChoice {
  preset: PermissionPreset;
  ask_before_changes: boolean;
}

/** The checkbox that stands beside the ways, and what it does. */
export const ASK_BEFORE_CHANGES = "Ask me before it changes anything";
export const ASK_BEFORE_CHANGES_MEANING =
  "Each command, file change or other act waits for your yes to that one. With nobody there to say it, it is left undone and the question waits for you.";

export interface WayOfRunning {
  name: string;
  /** What an agent running this way can do, in a sentence. */
  meaning: string;
  /** The same where each change waits for the person's yes, if that makes
   *  the sentence above untrue. */
  meaningWhereChangesWait?: string;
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
    meaningWhereChangesWait:
      "It has its own folders and can read this machine except its private places; any other folder, local service or site it gets by naming it, for that run only. Each change waits for your yes, and so does what is on the short list.",
    asksAboutTheShortList: true,
  },
  unrestricted_but_asks: {
    name: "No limits, but asks about the short list",
    meaning: "It can do anything you can do on this machine, and asks you only about what is on the short list.",
    meaningWhereChangesWait:
      "It can do anything you can do on this machine, once you say yes to each change. It asks you about what is on the short list too.",
    asksAboutTheShortList: true,
  },
  unrestricted: {
    name: "No limits",
    meaning: "It runs as you and can change anything you can, including Swage's own files, without asking. Swage tells you when it uses Swage's own tools to change how freely agents run or what waits for your yes, but not when it edits a file such as config.toml to do it.",
    meaningWhereChangesWait: "It runs as you and can change anything you can, Swage's own files included, once you say yes to that change.",
    asksAboutTheShortList: false,
  },
};

export const THE_SHORT_LIST =
  "The short list is what you have wait for your yes, in Settings under Security, and the tools you marked to ask first. It starts as administrator rights, running anything outside Swage's limits, and private keys, stored logins and Swage's own data.";

/** The ways a control offers, narrowest first. */
export const OFFERED_WAYS: PermissionPreset[] = ["workspace", "takes_what_it_needs", "unrestricted_but_asks", "unrestricted"];

/** What an agent running as chosen can do, in a sentence. */
export function meaningOf({ preset, ask_before_changes }: PermissionChoice): string {
  const { meaning, meaningWhereChangesWait } = WAYS_OF_RUNNING[preset];
  return (ask_before_changes ? meaningWhereChangesWait : null) ?? meaning;
}

/** What a program that runs commands of its own holds them to, and whether
 *  that is all the way holds them to. */
export const HELD_BY_PROGRAM: Record<SelfConfiningProgram, { says: string; inFull: boolean }> = {
  codex: {
    says: "Codex holds its own commands to these limits, and they have no network unless you allow one of them out of its sandbox. A private folder you allow opens to them from your next message.",
    inFull: true,
  },
  antigravity: {
    says: "Swage tells Antigravity which folders its own commands can change. Antigravity's own sandbox, not Swage, decides whether they can read your private files or use the network.",
    inFull: false,
  },
};

/** What `program` holds its own commands to under `way`; null where there is
 *  no such program, or no limit for it to hold. */
export function heldByProgram(way: PermissionPreset, program: SelfConfiningProgram | null) {
  return program === null || way === "unrestricted" ? null : HELD_BY_PROGRAM[program];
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
  // It says a command is held to nothing.
  if (way === "unrestricted") return null;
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
