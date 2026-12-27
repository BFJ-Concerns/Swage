- A program an agent runs can fetch a stored login by its name while it runs,
  with `swage-login "work mail"`, so a mail program, a backup script or a
  command-line tool needs no copy of its own. It works in the sandbox and in
  scheduled runs, and gives a login only where the agent may use it.
