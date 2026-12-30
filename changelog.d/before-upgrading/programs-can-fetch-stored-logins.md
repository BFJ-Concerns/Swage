- **Check who can use stored logins.** Before upgrading, use **Pause**
  in **Schedules** for jobs that shouldn’t have access to your logins.
  Programs an agent runs can now fetch a password, token, SSH key or
  current one-time code by name for a login with global scope. This
  excludes website-only logins and Swage’s own provider, channel,
  device and plugin credentials.
  Logins from 0.4.0 have no agent list. **Only what you gave it** requires
  permission. **No limits** and skipping questions bypass even **Ask me
  before an agent uses it**. After upgrading, open **Settings → Logins**.
  For each private login choose **Change → Only these agents**, select
  who may use it and choose **Save**. Rename any duplicates.
  Resume recurring jobs and any one-off jobs still to come. Swage skips
  runs due during the pause. To run a missed job yourself, choose
  **Run now** for a recurring job or **Run again** for a one-off job.
