- **Check which agents may run administrator commands.** The default
  `*` tool rule includes `administrator_command`. Under **No limits** or with
  questions skipped, an agent can use it without asking, locally or over
  SSH, wherever the account has the necessary `sudo` rights and can supply
  any password needed. This includes unattended work. To keep the tool
  out of every session, add `administrator_command` to **Settings → Tools →
  Tool deny rules** before upgrading.
