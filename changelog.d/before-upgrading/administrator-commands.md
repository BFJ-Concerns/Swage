- **Check which agents may run administrator commands.** The default
  `*` tool rule includes `administrator_command`. Under **No limits** or
  with questions skipped, an agent can use it without asking, even on
  unattended work. To keep it out of every session, add
  `administrator_command` to **Settings → Tools → Tool deny rules**
  before upgrading.
  Each computer that runs a command, including one reached over SSH,
  must run Linux or macOS and have a trusted Python 3.9 or later at
  `/usr/bin/python3`. The account must be able to run Python with `sudo`
  and supply any password needed. Granting that right gives the account
  full control of the computer.
