- Swage no longer reads a llama-swap listing's `meta.llamaswap` block.
  A saved listing keeps its answers until the next successful listing read.
  Before upgrading, check which models rely on `name`, `type`, `context`,
  `output`, `tools` or `input` for their display name, chat availability,
  token limits, tool use or image input. An embedding model identified
  only by `type` may appear in chat, and a model whose output limit came
  only from `output` loses that limit. Check reasoning support, levels,
  default, request fields and replay set by `reasoning`, `reasoning_levels`,
  `reasoning_default`, `reasoning_key`, `reasoning_toggle` and
  `reasoning_replay` too. Where llama-swap's own capabilities leave gaps,
  use the model's row in Settings or a provider wrapper that writes the
  answers under `swage` on each listing entry.
