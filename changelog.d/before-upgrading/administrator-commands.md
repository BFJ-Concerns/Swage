- **Check which agents may run administrator commands.** The default
  `*` tool rule includes `administrator_command`. Under **No limits** or
  with questions skipped, an agent can use it without asking, even on
  unattended work. To keep it out of every session, add
  `administrator_command` to **Settings → Tools → Tool deny rules**
  before upgrading.
  The tool needs a trusted Python 3.9 or later at `/usr/bin/python3`
  on each computer, including over SSH. The account must be able to run
  Python with `sudo` and supply any password needed. Granting that right
  gives the account full control of the computer.
