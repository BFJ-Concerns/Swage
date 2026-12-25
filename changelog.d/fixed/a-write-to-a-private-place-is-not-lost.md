- A command that wrote into a private place it was not given, such as
  `~/.ssh`, could be told it had succeeded while the file was thrown away. The
  write now fails, and the agent is told what it lacked.
