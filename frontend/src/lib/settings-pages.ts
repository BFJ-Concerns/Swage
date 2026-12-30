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
      { tab: "providers", title: "Providers", summary: "Model providers, API keys, and offered models." },
      { tab: "generation", title: "Generation", summary: "Reusable token, temperature, and stop-sequence presets for models." },
      { tab: "voice", title: "Voice", summary: "Speech-to-text and text-to-speech models." },
    ],
  },
  {
    title: "Agents",
    pages: [
      { tab: "agents", title: "Agents", summary: "Available agents, their instructions, and what each may use." },
      { tab: "messages", title: "Messages", summary: "When an agent gets a message you send while it’s working." },
      { tab: "skills", title: "Skills", summary: "Instructions an agent loads when a task calls for them." },
      { tab: "commands", title: "Commands", summary: "Saved prompts started by typing a slash in the composer." },
      { tab: "memory", title: "Memory", summary: "What Swage remembers about you and each topic." },
      { tab: "plugins", title: "Plugins", summary: "Installed plugins, their permissions, and where each is enabled." },
      { tab: "turn-graph", title: "Turn graph", summary: "The steps in each turn and which plugins run in them." },
    ],
  },
  {
    title: "Tools and safety",
    pages: [
      { tab: "tools", title: "Tools", summary: "Web search, available tools, approval timeouts, context limits, and legacy servers." },
      { tab: "security", title: "Security", summary: "The sandbox, and what an agent must ask before doing." },
      { tab: "logins", title: "Logins", summary: "The passwords, codes and keys Swage keeps for you, and which agents may use each." },
      { tab: "recovery", title: "Recovery", summary: "Export installation records for backup or restore." },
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
      { tab: "appearance", title: "Appearance", summary: "Theme, spacing, and reply formatting." },
      { tab: "accessibility", title: "Accessibility", summary: "Motion, contrast, and text." },
    ],
  },
];

export const SETTINGS_PAGES: readonly SettingsPageEntry[] = SETTINGS_GROUPS.flatMap((group) => group.pages);

export function settingsPage(tab: SettingsTab): SettingsPageEntry {
  return SETTINGS_PAGES.find((page) => page.tab === tab)!;
}
