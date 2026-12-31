- Telegram `/link` and `/start` commands are now saved together with the poll
  cursor, keeping only a SHA-384 digest of the code while pending. If Swage
  stops before redeeming or replying to a link command, the next start finishes
  or accounts for it once without exposing the code or repeating messages.
