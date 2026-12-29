- When saving the list of provider call wrappers, Swage checks
  `provider-calls.toml` again before writing and after the save. A
  simultaneous edit in place can still be overwritten or cut short. Avoid
  saving in Settings while editing the file. If a save fails, check the file
  before restarting. You can replace an unreadable file after seeing the
  warning.
