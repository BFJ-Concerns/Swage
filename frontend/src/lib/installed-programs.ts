import type { ProviderProtocol } from "./protocol/ProviderProtocol";

/**
 * A maker's program a provider runs its turns in. It is installed on the
 * computer Swage runs on and holds its own sign-in, so such a provider has
 * no address and no key.
 */
export interface InstalledProgram {
  /** What the program is started as where the provider names nothing else. */
  command: string;
  /** The account a person signs in to it with. */
  account: string;
  /**
   * What the person runs to sign in, after the program's command. A program
   * without it is signed in to from the Providers page.
   */
  signInArguments?: string;
}

const INSTALLED_PROGRAMS: Partial<Record<ProviderProtocol, InstalledProgram>> = {
  codex: { command: "codex", account: "ChatGPT account" },
  antigravity: { command: "agy", account: "Google account", signInArguments: "login" },
  "claude-subscription": { command: "claude", account: "Claude account", signInArguments: "auth login" },
};

export function installedProgram(protocol: ProviderProtocol): InstalledProgram | undefined {
  return INSTALLED_PROGRAMS[protocol];
}
