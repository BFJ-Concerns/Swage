// Generated from ProviderProtocol in swage-protocol.
import type { ProviderProtocol } from "./ProviderProtocol";
export const providerAddresses = {
  "openai": "https://api.openai.com/v1",
  "openai-responses": "https://api.openai.com/v1",
  "anthropic": "https://api.anthropic.com",
  "google": "https://generativelanguage.googleapis.com",
  "openrouter": "https://openrouter.ai/api/v1",
  "codex": "",
  "antigravity": "",
  "claude-subscription": "",
  "plugin": ""
} as const satisfies Record<ProviderProtocol, string>;
