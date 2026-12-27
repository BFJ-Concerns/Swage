import type { ProviderSettings } from "../../types";

export type KeyReviewReason = "address" | "key" | "unknown-version";

export function providerKeyChoice(provider?: Pick<ProviderSettings, "api_key_secret_ref" | "api_key_env">) {
  return {
    api_key_secret_ref: provider?.api_key_secret_ref,
    api_key_env: provider?.api_key_env,
  };
}

export function providerBaseUrlError(value: string): string | null {
  return /^https?:\/\//i.test(value.trim())
    ? null
    : "Base URL must start with http:// or https://";
}
