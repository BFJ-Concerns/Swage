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
  "Swage asks before each command, file edit, or other action. If you are not there to answer, it is left undone and the question waits for you.";

export interface WayOfRunning {
  name: string;
  /** What an agent running this way can do, in a sentence. */
  meaning: string;
  /** The same where each change waits for the person's yes, if that makes
   *  the sentence above untrue. */
  meaningWhereChangesWait?: string;
  /** The same where `dangerously_skip_permissions` skips prompts (and
   *  `ask_before_changes` is off). */
  meaningWhenQuestionsSkipped?: string;
  /** Whether it asks before what is on the short list. */
  asksAboutTheShortList: boolean;
}

export const WAYS_OF_RUNNING: Record<PermissionPreset, WayOfRunning> = {
  workspace: {
    name: "Only what you gave it",
    meaning:
      "Asks before using files outside the folders you gave it. Commands can write only in those folders, and can read the rest of this machine except private keys, login store files, and Swage's data.",
    meaningWhenQuestionsSkipped:
      "Questions are skipped in this scope, so it can open files, folders, sites, and ordinary non-denied tools without asking. Commands still run in the sandbox unless it is off. Acting or posting in your place still asks each time (reading for you does not).",
    asksAboutTheShortList: false,
  },
  takes_what_it_needs: {
    name: "Gets what it needs",
    meaning:
      "Has its own folders and can read this machine except private keys, login store files, and Swage's data. It can use other folders, local services, or sites for the current run by naming them, without asking. Asks only about items on the short list, permanent setup changes (such as attaching a topic folder, installing a plugin, or changing the default agent), keeping an agent's model, voice, or provider change, and acting or posting in your place (reading for you asks only if listed for approval).",
    meaningWhereChangesWait:
      "Has its own folders and can read this machine except private keys, login store files, and Swage's data. It can use other folders, local services, or sites for the current run by naming them. Asks before each change, before items on the short list, and before acting or posting in your place (reading for you waits only if listed for approval).",
    meaningWhenQuestionsSkipped:
      "Questions are skipped in this scope, so it can use folders, local services, sites, ordinary non-denied tools, and items on the short list without asking. Acting or posting in your place still asks each time (reading for you does not).",
    asksAboutTheShortList: true,
  },
  unrestricted_but_asks: {
    name: "No limits, but asks about the short list",
    meaning:
      "Can do anything you can do on this machine. Asks only about items on the short list, permanent setup changes (such as attaching a topic folder, installing a plugin, or changing the default agent), keeping an agent's model, voice, or provider change, and acting or posting in your place (reading for you asks only if listed for approval).",
    meaningWhereChangesWait:
      "Can do anything you can do on this machine, asking before each change, before items on the short list, and before acting or posting in your place (reading for you waits only if listed for approval).",
    meaningWhenQuestionsSkipped:
      "Can do anything you can do on this machine. Questions are skipped in this scope, so ordinary tools and items on the short list run without asking. Acting or posting in your place still asks each time (reading for you does not).",
    asksAboutTheShortList: true,
  },
  unrestricted: {
    name: "No limits",
    meaning:
      "Runs as you and can change anything your account can, including Swage's own files, without asking (acting or posting in your place still asks each time, and keeping an agent's model, voice, or provider change still asks unless questions are skipped; reading for you does not). Swage notifies you if it changes permission settings through Swage's tools, but not if it edits config.toml directly.",
    meaningWhereChangesWait:
      "Runs as you and can change anything your account can, including Swage's own files, asking before each change and before acting or posting in your place (reading for you does not).",
    meaningWhenQuestionsSkipped:
      "Runs as you and can change anything your account can, including Swage's own files, without asking (acting or posting in your place still asks each time; reading for you does not). Swage notifies you if it changes permission settings through Swage's tools, but not if it edits config.toml directly.",
    asksAboutTheShortList: false,
  },
};

export const THE_SHORT_LIST =
  "The short list is the \"Actions that always ask\" list in Settings → Security, plus any tools set to require approval. By default it includes administrator commands, running anything outside Swage's limits, and protected files on disk (private keys, login store files, and Swage's data), plus any saved login marked \"Ask me before an agent uses it\". Sessions that review calls also ask before permanent setup changes such as attaching a topic folder, installing a plugin, or changing the default agent.";

/** The ways a control offers, narrowest first. */
export const OFFERED_WAYS: PermissionPreset[] = ["workspace", "takes_what_it_needs", "unrestricted_but_asks", "unrestricted"];

/** What an agent running as chosen can do, in a sentence. */
export function meaningOf(
  { preset, ask_before_changes }: PermissionChoice,
  questionsSkipped = false,
): string {
  const { meaning, meaningWhereChangesWait, meaningWhenQuestionsSkipped } = WAYS_OF_RUNNING[preset];
  if (questionsSkipped && !ask_before_changes && meaningWhenQuestionsSkipped) {
    return meaningWhenQuestionsSkipped;
  }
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
    return "The sandbox is off, so commands run as you without these limits. Turn it on in Settings → Security.";
  }
  if (host?.problem) {
    return host.allow_degraded_execution
      ? "This machine cannot run the sandbox, so Swage cannot fully enforce these limits. Commands fall back to running without the sandbox, without asking."
      : "This machine cannot run the sandbox, so Swage cannot fully enforce these limits. Swage asks before running commands without the sandbox, and unattended work stops.";
  }
  if (host?.limits) {
    return `This machine's kernel cannot enforce all of these limits. ${host.limits.finding}`;
  }
  return null;
}
