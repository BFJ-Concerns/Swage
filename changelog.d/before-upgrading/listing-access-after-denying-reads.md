- **Check which agents can still list files.** If you deny `file_read`
  and it was the agent’s only grant, neither of the new shells remains.
  An agent with another grant such as `file_write`, `file_edit`, `*`
  or `file_list` keeps `shell_list_only` unless you deny it too. This
  shell can read the session’s saved tool output, including results of
  other calls in the same session. To withhold it, deny `shell_list_only`
  or its former name `file_list`.
