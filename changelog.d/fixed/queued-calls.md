- A queued tool call stays stopped when you press Stop or the provider
  refuses or cuts short a reply, even if you then allow something the call
  was waiting for. So does a call whose arguments turn out unreadable:
  from that moment no other call in the reply starts. The conversation
  keeps the reason the turn ended and the results of calls that had already
  run. If a tool was waiting for permission to continue, or for its turn to
  ask, its record keeps what it reported doing before then, such as clicking
  a link. A call or an action that had still to start is shown as not run,
  including one a Python program makes.
