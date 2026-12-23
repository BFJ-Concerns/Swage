- A gateway that starts over many old conversations no longer runs a memory
  pass over all of them at once, each on whichever model was the default when
  it was first read. It begins at most three passes at a time, all on the
  model the curator is configured to use now, waits longer after each failed
  pass, and leaves an archived conversation unread until a new turn brings
  it back.
