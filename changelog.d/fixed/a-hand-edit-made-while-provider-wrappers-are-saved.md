- An edit you make to `provider-calls.toml` while Settings saves the list
  of provider call wrappers is no longer written over, and a save that your
  editor overtakes is no longer reported as made. Swage looks at the file
  again just before and after it writes, leaves your edit as you made it
  and says what the file now lists. One case remains: an editor that writes
  the file in place in the instant of Swage's own write can still be
  written over. Editing under the file's lock (`flock`) rules that out.
