- An agent left to work on its own is reported to the conversation that
  started it as soon as it ends. Where a plugin's `turn_end` hook took its
  time, a conversation that had already replied heard nothing until the
  hook had finished.
