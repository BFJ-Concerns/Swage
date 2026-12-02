// Labels displayed by Settings and configuration history.
import { runtimeControls } from "./runtime-settings";

const API_KEY_LABEL = "API key";

export const SETTINGS_LABELS: Readonly<Record<string, string>> = {
  ...Object.fromEntries(runtimeControls.map(({ path, schema }) => [path, schema.title])),
  "attachments.accepted_schemes": "Image reference schemes",
  "default_model": "Default model",
  "sessions.archive_after_days": "Session archiving",
  "tool_runtime.search": "Web search",
  "tool_runtime.search.provider_type": "Provider type (required)",
  "tool_runtime.search.base_url": "Base URL (required)",
  "sandbox.enabled": "Sandbox",
  "sandbox.network": "Sandbox network",
  "judge.model": "Judge model",
  "hitl": "Approval defaults",
  "context": "Context assembly",
  "tool_permissions.allow": "Tool allow rules",
  "tool_permissions.deny": "Tool deny rules",
  "tool_permissions.bundles": "Tool bundles",
  "tool_permissions.require_approval": "Approval-gated tools",
  "voice.transcription_model": "Transcription model",
  "voice.speech_model": "Speech model",
  "providers.*.base_url": "Base URL",
  "providers.*.adapter": "Adapter",
  "providers.*.api_key": API_KEY_LABEL,
  "providers.*.api_key_env": "API key environment variable",
  "providers.*.api_key_secret_ref": "Stored credential",
  "providers.*.has_credential": "Credential",
  "providers.*.plaintext_credentials": "Plaintext credentials",
  "models.*.default_effort": "Default effort",
  "models.*.generation_preset": "Model compatibility",
  "generation_presets.*.max_tokens": "Max tokens",
  "generation_presets.*.temperature": "Temperature",
  "generation_presets.*.stop_sequences": "Stop sequences",
};
