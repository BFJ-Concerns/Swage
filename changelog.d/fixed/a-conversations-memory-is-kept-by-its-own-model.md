- What you say in a conversation is read for memory by the model that
  conversation uses. It went to your default model whatever the conversation
  was set to, so a server that holds one model at a time swapped them while
  you were using it, and words from a conversation kept to a local model could
  go to the default's provider. A model named in the memory curator's own
  `config.toml` is still used in its place. A topic's default model no longer
  is, except for a conversation that uses it.
