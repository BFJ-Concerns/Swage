- When saving provider call wrappers, Swage checks `provider-calls.toml`
  before and after writing. It no longer cuts the file to length or
  restores an earlier copy over a later edit. A simultaneous edit can
  still be lost. Avoid editing while saving. If the save is unconfirmed,
  check the saved list before retrying or restarting. You can replace
  an unreadable file after seeing the warning.
