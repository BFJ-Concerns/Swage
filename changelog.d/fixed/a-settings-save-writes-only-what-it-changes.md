- A save in **Settings** writes to `config.toml` only the settings it changes.
  Other edits made by hand stay there until a restart takes them up, though a
  save still drops the comments and layout of the file. Settings checks
  provider, model and generation preset changes against what runs now and what
  the file will load at restart. If the change would stop a topic or agent
  loading or give two models the same name, Settings tells you what needs
  attention and leaves the file alone.
