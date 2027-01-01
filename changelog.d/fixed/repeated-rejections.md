- Unattended work stops when a tool keeps rejecting the same call.
  Swage counts failures in the order the agent asked for the calls, and a
  call that is still running does not hold off the limit. Saying no to a
  tool or an installed program does not count as an agent failure, even
  when the tool asks after starting work. A successful action by the program
  clears earlier failures. An action Swage itself refuses Antigravity
  counts, and is recorded as not run. What Codex reports as its reply ends
  is all recorded, even when one of its failures ends the turn. A command
  Codex would not confirm it had stopped is no longer recorded as failed.
  When a conversation stalls, the diagnosis counts the same calls and
  tells those that failed from those stopped before they ran. It starts
  afresh after a success in a turn you stopped, and makes clear that the
  same call may have succeeded before the failures began.
