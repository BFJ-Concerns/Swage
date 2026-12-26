- A save in **Settings** writes to `config.toml` only the settings it
  changes. An edit made in that file by hand and not yet loaded stays
  there until a restart takes it up, where saving any setting of the same
  group used to write the running values of the whole group over it.
  Providers, models and presets are still written as they run.
