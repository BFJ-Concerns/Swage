- **Check who can use stored logins.** Before upgrading, use **Pause** in
  **Schedules** for jobs that should have no access to your logins. Programs
  can now fetch a password, token, SSH key or current one-time code by name
  for a login with global scope. This excludes website-only passwords and
  Swage’s own provider, channel, device and plugin credentials. Logins from
  0.4.0 have no agent list. **Only what you gave it** asks first. **No
  limits** and skipping questions bypass even **Ask me before an agent uses
  it**. After upgrading, open **Settings → Logins**. For each private login
  choose **Change → Only these agents**, select who may use it and choose
  **Save**. Rename any duplicates before you resume the jobs.
