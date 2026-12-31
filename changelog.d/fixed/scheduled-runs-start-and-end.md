- A schedule deleted while its check is being asked no longer starts its
  agent, and nothing due starts once Swage is shutting down: it stays due for
  the next start, and a run already begun says that Swage stopped. A run whose
  ending could not be saved is ended once saving works again, without being
  carried out twice, so the schedule's later runs are no longer skipped until
  a restart. One schedule with a time Swage cannot read no longer holds up the
  others.
