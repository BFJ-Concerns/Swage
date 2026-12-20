- Requests to Anthropic mark the system prompt and the conversation so far
  as prompt-cache breakpoints, kept for an hour, and requests through the
  Responses API share the session's `prompt_cache_key`. Each call's
  `completion` audit event now records the input the provider's cache served
  and wrote, and whether a cache that could have served it did.
