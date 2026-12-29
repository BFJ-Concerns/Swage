- **Check any agent you keep from running commands.** `file_list` and
  `file_search` are gone. Agents find files, and text in them, from a shell.
  One granted `file_list`, `file_search`, `file_read`, `file_write` or
  `file_edit` and not `shell` now has `shell_read_only`, which runs commands
  that can read the agent's folders but can't change anything or reach the
  network. Your allow, deny and approval rules naming `file_list` or
  `file_search` go on working and apply to `shell_read_only`. A rule
  denying `shell` alone doesn't cover it, so add `shell_read_only` to the
  same deny list to keep an agent from running any command. A rule that
  denies `file_read`, or asks you about it, covers `shell_read_only` too.
