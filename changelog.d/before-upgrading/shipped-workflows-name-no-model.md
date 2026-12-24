- If you gave a model an alias such as `openai:gpt-6.1-sol` or
  `anthropic:claude-opus-5-5` so that a shipped workflow would start, that
  alias no longer chooses its models. The shipped workflows run on the model
  of the conversation that starts them, or on the topic's default model where
  none does, unless the run names others in its arguments, usually under
  `models`. `teardown-audit` no longer reads `auditFamily`, and
  `judgement-wave` reads `driverFamily` only to say whether its judges were of
  another family. Workflows you wrote yourself keep the `defaultModel` they
  name.
