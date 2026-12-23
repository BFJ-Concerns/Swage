- Codex is a provider again: Swage runs the Codex program installed on its
  computer, on a ChatGPT sign-in made in Settings → Providers. Codex runs
  commands and changes files only as the session's `shell`, `file_edit` and
  `file_write` grants allow, and only where the session's own commands may. A
  command Codex wants to run outside its sandbox raises an approval card, and
  so does every command and file change that `require_approval` covers; the
  turn goes on by your answer. A command you allow may run outside Codex's
  sandbox. A scheduled turn, with nobody to ask, keeps Codex's commands inside
  its sandbox unless the session is unrestricted, skips its questions or has
  its sandbox turned off. An unrestricted session, or one that skips its
  questions, raises no cards.
