- If you moved Claude Code's files with `CLAUDE_CONFIG_DIR` and start Swage
  with it set, your next message in each conversation Claude Code was answering
  sends it the whole conversation again. This happens once, takes more tokens
  than usual, and loses nothing. Swage 0.3.0 and 0.4.0 did not pass the setting on, so
  Claude Code kept its side of those conversations in the usual folder.
