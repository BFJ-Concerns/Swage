- **Check which agents can still read or list files.** To keep an agent
  from reading files, deny `shell`, `python_execute` and any other tools
  that can read them too, even if you granted them through `*`.
  If you deny `file_read` and it was the only grant, neither new shell
  remains. An agent with another grant such as `file_write`, `file_edit`,
  `*` or `file_list` keeps `shell_list_only` unless you deny it too.
  It can list file names and read saved output from any tool call in the
  same session. To withhold it, deny `shell_list_only` or its former
  name `file_list`.
