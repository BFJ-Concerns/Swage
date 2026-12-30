- **Check agents you keep from running commands.** Denying `shell` alone
  doesn’t block `shell_read_only` or `shell_list_only`. On Linux with
  Landlock, both can run installed programs and read system files such
  as those in `/usr` and `/etc`. To withhold both tools, add them to
  the deny list before upgrading.
  These replace `file_search` and `file_list` respectively. Allow, deny
  and approval rules using the old names still apply. Granting
  `file_read`, `file_write` or `file_edit` also grants the new shells,
  subject to your deny rules. Even with `*`, denying `file_read` or
  `file_list` withholds `shell_read_only` unless you explicitly allow
  `file_search` or `shell_read_only`.
