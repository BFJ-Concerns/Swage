- Replies and reasoning now appear in the conversation as the model writes
  them. Text is no longer held back to mask a registered secret, or until the
  turn ends where a hook or an output schema is in force. An open conversation
  shows a secret the model repeats; the saved reply still has it masked, and
  replaces the text on screen when the turn ends. `swage run` output stays masked.
