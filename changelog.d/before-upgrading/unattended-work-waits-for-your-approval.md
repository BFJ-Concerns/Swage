- **Check unattended work against Settings → Security → Approval prompts.**
  Check topic overrides and any `require_approval` lists in agent
  configuration files too. A schedule, workflow worker or API turn that needs
  approval for a tool leaves the question with you and continues without the
  call. A scheduled script can fail if it lacks permission to run. Check
  **Schedules → Show runs** after upgrading. **No limits** and skipping
  questions bypass the tool list. **Ask me before it changes anything** still
  applies.
