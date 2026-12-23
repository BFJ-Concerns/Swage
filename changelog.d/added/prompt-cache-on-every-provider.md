- Requests to Anthropic mark the system prompt and the conversation so far
  as prompt-cache breakpoints, kept for an hour. Requests through
  OpenRouter mark the same breakpoints for every model but Gemini, which
  caches a repeated prefix by itself, an hour for Claude models, and send
  the session's `prompt_cache_key`, as do requests through the Responses
  API and Chat Completions requests to OpenAI's own endpoint. Each call's
  `completion` audit event records the input the provider's cache served
  and wrote, how long the provider kept the writes, and whether a cache
  that could have served the call did; Codex's calls record what its cache
  served.
