- A message sent while the gateway is shutting down or while another turn
  is replaying is no longer lost or marked interrupted before a reply: one
  ledger decides when a kept send may be forgotten, the gateway refuses new
  sends once shutdown has begun, notices show per message and per branch
  clear of the message box, slow kept-send checks no longer hold startup,
  resent retries keep `retry_of`, immediate reloads do not leave sent text
  in the box, deleted drafts do not return across tabs or leak across
  installs, and messages sent behind queued follow-ups stay in order.
