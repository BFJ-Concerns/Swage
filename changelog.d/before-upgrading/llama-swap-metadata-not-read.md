- Swage no longer reads a llama-swap listing's `meta.llamaswap` block,
  which carries whatever metadata a llama-swap configuration gives a model
  under keys its author chose. A model that took its context size, tools,
  image reading or reasoning settings from `context`, `tools`, `input`,
  `reasoning_levels`, `reasoning_key`, `reasoning_toggle` or
  `reasoning_replay` there takes them from llama-swap's own `capabilities`
  (which Swage reads in OpenRouter's shapes), from the model's row in
  Settings, or from a plugin whose provider wrapper writes them into the
  listing under `swage`. Check each such model's row after upgrading.
