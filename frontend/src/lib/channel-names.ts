// What each messaging integration is called where a person reads it.

export const CHANNEL_NAMES: Record<string, string> = {
  telegram: "Telegram",
  dev_dm: "Development direct messages",
  dev_thread: "Development threads",
};

export function channelName(integration: string): string {
  return Object.hasOwn(CHANNEL_NAMES, integration) ? CHANNEL_NAMES[integration] : integration;
}
