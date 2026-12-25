- A sandboxed command can create a local socket or a named pipe in its
  workspace, so `tmux`, a test database and `mkfifo` work there. A socket you
  list by a path through a linked folder, such as one under `/tmp`, can be
  reached.
