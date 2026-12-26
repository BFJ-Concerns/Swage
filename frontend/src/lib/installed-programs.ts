import type { ProviderAccount } from "./protocol/ProviderAccount";
import type { ProviderProtocol } from "./protocol/ProviderProtocol";

/**
 * A maker's program a provider runs its turns in. It is installed on the
 * computer Swage runs on and holds its own sign-in, so such a provider has
 * no address and no key.
 */
export interface InstalledProgram {
  name: string;
  /** What the program is started as where the provider names nothing else. */
  command: string;
  /** The account a person signs in to it with. */
  account: string;
  /** The plan that account has, as its maker names it. */
  plan: string;
  /** Whether the person may have it work on whatever it is set up with, and not only on their plan. */
  mayUseOwnSetup?: boolean;
  /**
   * What the person runs to sign in, after the program's command. A program
   * without it is signed in to from the Providers page.
   */
  signInArguments?: string;
}

const INSTALLED_PROGRAMS: Partial<Record<ProviderProtocol, InstalledProgram>> = {
  codex: { name: "Codex", command: "codex", account: "ChatGPT account", plan: "ChatGPT" },
  antigravity: { name: "Antigravity", command: "agy", account: "Google account", plan: "Google", signInArguments: "login" },
  "claude-subscription": { name: "Claude Code", command: "claude", account: "Claude account", plan: "Claude", mayUseOwnSetup: true, signInArguments: "auth login" },
};

export function installedProgram(protocol: ProviderProtocol): InstalledProgram | undefined {
  return INSTALLED_PROGRAMS[protocol];
}

/** What a program's turns are billed to, from the account it says it works on. */
export function turnsBilledTo(program: InstalledProgram, account: ProviderAccount): string {
  switch (account.kind) {
    case "subscription": {
      const tier = account.plan && account.plan !== "unknown" ? ` (${account.plan})` : "";
      return `Turns are billed to your ${program.plan} plan${tier}${account.named ? `, in the workspace ${account.named}` : ""}.`;
    }
    case "account":
      return `Turns are billed to the ${program.account} ${program.name} is signed in with: to its plan where it has one, and otherwise by what they use.`;
    case "api_key":
      return `Turns are billed to the API key ${program.name} is signed in with, by what they use, and not to a ${program.plan} plan.`;
    case "amazon_bedrock":
      return `Turns are billed to the Amazon Web Services account ${program.name} is set up with, and not to a ${program.plan} plan.`;
    case "google_cloud":
      return `Turns are billed to the Google Cloud account ${program.name} is set up with, and not to a ${program.plan} plan.`;
    case "own_setup":
      return `Turns are billed to what ${program.name} is set up with${account.named ? `: ${account.named}` : ""}.`;
  }
}
