import type { ExternalChannelIntegration } from "./protocol/ExternalChannelIntegration";

// What each messaging integration is called where a person reads it.
export const CHANNEL_NAMES: Record<string, string> = {
  telegram: "Telegram",
  dev_dm: "Development direct messages",
  dev_thread: "Development threads",
};

// The integrations a chat is linked to by a code the person sends it.
export const LINKED_BY_CODE: ExternalChannelIntegration[] = ["telegram"];

export function channelName(integration: string): string {
  return Object.hasOwn(CHANNEL_NAMES, integration) ? CHANNEL_NAMES[integration] : integration;
}
