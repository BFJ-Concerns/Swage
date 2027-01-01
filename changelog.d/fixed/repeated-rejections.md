- Unattended work stops when a tool keeps rejecting the same call.
  Swage counts failures in the order the agent asked for the calls.
  Saying no to a tool or an installed program does not count as an
  agent failure, even when the tool asks after starting work. A successful
  action by the program clears earlier failures, and a command it leaves
  running does not hold off the limit. An action Swage itself refuses
  Antigravity counts, and is recorded as not run.
  When a conversation stalls, the diagnosis counts the same calls and
  tells those that failed from those stopped before they ran. It starts
  afresh after a success in a turn you stopped, and makes clear that the
  same call may have succeeded before the failures began.
