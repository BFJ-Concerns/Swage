- Programs an agent runs can now fetch a password, token or key you stored for
  use anywhere (`global` scope) by its name. Any agent may use such a login,
  as far as its own permissions let it, until you say otherwise. Under the
  default **Workspace** permissions an agent asks you before it uses one, and
  is refused it in a schedule's run, where nobody can answer. Look through
  Settings → Logins after upgrading, and choose who may use each: an agent you
  choose by name has the login without a question. Passwords kept for one
  website are given to no program, and neither are the keys of providers,
  channels, devices and plugins.
