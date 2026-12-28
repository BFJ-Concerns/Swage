- A change saved in **Settings → Security** is no longer reported as refused
  if `config.toml` stops being readable just after it takes effect. A hand
  edit to that file that a security save replaces is now recorded in the
  audit trail even when the save changes something else as well.
