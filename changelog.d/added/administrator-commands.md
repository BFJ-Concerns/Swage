- An agent can run a command with `sudo` on the gateway or over SSH,
  outside Swage’s sandbox. You can allow one call, let Swage remember
  an exact command or script version, or allow any command for the
  computer and login shown. Swage runs the copy of the script it checked.
  A schedule can ask about several computers together. If Swage hides
  part of a command to protect a stored secret, you can allow it only
  once and a schedule can’t request it in advance.
  There’s no default time limit. **Stop** during preparation prevents
  the command from starting. Once running, it can take up to 15 minutes
  after **Stop**, a timeout or loss of contact before Swage starts
  forcing it to stop. The result says whether the command ended, was
  still stopping or lost contact, and flags incomplete output. Check the
  computer before trying again. Services started separately can keep running.
