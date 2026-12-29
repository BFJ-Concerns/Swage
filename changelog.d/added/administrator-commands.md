- An agent can run a command with `sudo` on the gateway or over SSH,
  outside Swage’s sandbox. Allow one call, remember an exact command or
  script version, or allow any command for the computer and login shown.
  Forget also cancels unused approvals for that permission after you rename
  the login. If Swage hides part of a command to protect a stored secret,
  you can allow it once. A schedule cannot request it in advance.
  A schedule can ask about several computers together. There’s no default
  time limit. After **Stop**, a timeout or loss of contact, the command
  can have up to 15 minutes to finish before forced shutdown begins.
  Check the call and the computer before trying again. Tested on Linux
  only. macOS is untried.
  Swage keeps a checked copy of the script you approved through launch.
  Stopping during preparation leaves the command unrun. The call shows
  whether it finished, was still ending or lost contact and identifies
  incomplete output. Separately started services can keep running.
