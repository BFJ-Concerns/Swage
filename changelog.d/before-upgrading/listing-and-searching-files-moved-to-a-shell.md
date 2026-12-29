- **Check any agent you keep from running commands.** `file_list` and
  `file_search` are gone. Agents find files, and text in them, from a shell.
  An agent granted `file_search`, `file_read`, `file_write` or `file_edit`
  and not `shell` now has `shell_read_only`, which runs commands that can
  read the agent's folders but can't change anything or reach the network.
  One granted only `file_list` has `shell_list_only`, which sees what files
  are called and not what is in them. Your allow, deny and approval rules
  naming `file_search` go on working and apply to `shell_read_only`, and
  those naming `file_list` to `shell_list_only`. A rule denying `shell`
  alone covers neither, so add both to the same deny list to keep an agent
  from running any command. Where you grant every tool with `*` and deny
  `file_read`, deny `shell_read_only` too to keep files unread.
