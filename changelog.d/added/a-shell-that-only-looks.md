- Agents can search file contents with `shell_read_only` or list names
  with `shell_list_only`. The latter can’t read files in the agent’s
  folders. Both can read the conversation’s saved tool results. Neither
  can change files or reach the network. You can require approval for
  ordinary commands and still let the agent look without asking.
  Where Linux’s Landlock can’t enforce those limits or isn’t available,
  Swage handles listings (`ls`, `rg --files`), searches (`rg` in
  `shell_read_only`) and reading saved results itself. In that case
  neither tool can read system files.
