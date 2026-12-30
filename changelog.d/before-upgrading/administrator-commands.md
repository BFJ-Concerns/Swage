- **Check which agents may run administrator commands.** The default
  `*` tool rule includes `administrator_command`. Under **No limits** or with
  questions skipped, an agent can use it without asking, locally or over
  SSH, wherever the account has the necessary `sudo` rights and can supply
  any password needed. This includes unattended work. To keep the tool
  out of every session, add `administrator_command` to **Settings → Tools →
  Tool deny rules** before upgrading.
  Administrator commands now require trusted Python 3.9 or later at
  `/usr/bin/python3` on each target. The account must be able to run
  the Python supervisor with `sudo`. This gives full control of the
  computer. Check that this is appropriate before granting access.
