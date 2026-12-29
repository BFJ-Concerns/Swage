- A program running in Swage’s local shell can fetch a login with
  `swage-login "work mail"`, including during a scheduled run. The login must
  be available to that agent and usable beyond a single website. A command
  that needs permission for it can name it in `needs`. Python can do this too
  with `swage.shell(command, needs=["login:work mail"])`. Commands on other
  devices and commands Codex runs itself have no such connection.
