- When a provider refuses a key, the rest of the turn, including workflows
  it starts, stops sending that key. A workflow worker running on its own
  also skips a fallback that would send the same key to the same provider.
