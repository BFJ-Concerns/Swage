- **Check any agent you keep from running commands.** `file_list` and
  `file_search` are gone. Agents find files, and text in them, from a shell.
  An agent granted `file_search`, `file_read`, `file_write` or `file_edit`
  and not `shell` now has `shell_read_only`, which runs commands that can
  read the agent's folders and system files (as in `/usr` and `/etc`) but
  can't change anything or reach the network. One granted only `file_list`,
  or denied `file_read` without explicitly allowing `file_search` or
  `shell_read_only` (including under `*`), has `shell_list_only`: it lists
  names in the agent's folders without reading the files there, while still
  being able to read the session's own saved tool output and, where Landlock
  holds a full shell, the machine's programs and system files. Your allow,
  deny and approval rules naming `file_search` go on working and apply to
  `shell_read_only`, and those naming `file_list` to `shell_list_only`. A
  rule denying `shell` alone covers neither, so add both to the same deny
  list to keep an agent from running any command.
