// The pages of Settings: what each is called, what it is for, and how the
// navigation groups them. One list, so the navigation, each page's heading
// and anything that links to a page agree.

import type { SettingsTab } from "./router";

export interface SettingsPageEntry {
  tab: SettingsTab;
  title: string;
  /** One line under the page's title: what is set here. */
  summary: string;
}

export interface SettingsGroup {
  title: string;
  pages: readonly SettingsPageEntry[];
}

export const SETTINGS_GROUPS: readonly SettingsGroup[] = [
  {
    title: "Models",
    pages: [
      { tab: "providers", title: "Providers", summary: "The services that run models, their keys, and the models each one offers." },
      { tab: "generation", title: "Generation", summary: "Named sets of generation limits, and which models use them." },
      { tab: "voice", title: "Voice", summary: "The models that turn speech into text and text into speech." },
    ],
  },
  {
    title: "Agents",
    pages: [
      { tab: "agents", title: "Agents", summary: "The agents a session can run as, and what each may use." },
      { tab: "skills", title: "Skills", summary: "Instructions an agent loads when a task calls for them." },
      { tab: "commands", title: "Commands", summary: "Saved prompts started by typing a slash in the composer." },
      { tab: "memory", title: "Memory", summary: "What Swage remembers about you and each topic." },
      { tab: "plugins", title: "Plugins", summary: "Installed plugins, what each is granted, and where it is switched on." },
      { tab: "turn-graph", title: "Turn graph", summary: "The steps a turn runs through, and which plugin serves each." },
    ],
  },
  {
    title: "Tools and safety",
    pages: [
      { tab: "tools", title: "Tools", summary: "Web search, the tools agents are offered, how long a question waits, what a turn is given, and old servers Swage may connect to." },
      { tab: "security", title: "Security", summary: "The sandbox, and what an agent must ask before doing." },
      { tab: "logins", title: "Logins", summary: "The passwords, codes and keys Swage keeps for you, and which agents may use each." },
      { tab: "recovery", title: "Recovery", summary: "Exports of this install's records, for restoring it elsewhere." },
    ],
  },
  {
    title: "Connections",
    pages: [
      { tab: "channels", title: "Channels", summary: "Messaging services that can reach an agent, such as Telegram." },
      { tab: "devices", title: "Devices", summary: "Other machines an agent can work on." },
    ],
  },
  {
    title: "Display",
    pages: [
      { tab: "appearance", title: "Appearance", summary: "Theme, spacing and how conversations are drawn." },
      { tab: "accessibility", title: "Accessibility", summary: "Movement, contrast and text." },
    ],
  },
];

export const SETTINGS_PAGES: readonly SettingsPageEntry[] = SETTINGS_GROUPS.flatMap((group) => group.pages);

export function settingsPage(tab: SettingsTab): SettingsPageEntry {
  return SETTINGS_PAGES.find((page) => page.tab === tab)!;
}
