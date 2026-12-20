- Requests to Anthropic, and to Claude models through OpenRouter, mark the
  system prompt and the conversation so far as prompt-cache breakpoints,
  kept for an hour. Requests through the Responses API, and Chat
  Completions requests to OpenAI's own endpoint, share the session's
  `prompt_cache_key`. Each call's `completion` audit event records the
  input the provider's cache served and wrote, and whether a cache that
  could have served it did; Codex's calls record what its cache served.
