- **Stop** withdraws an unsent Codex request or asks Codex to stop as soon as
  it identifies the turn. Swage sends requests to stop its agents and
  background commands in parallel and retries if Codex refuses. A finished
  turn no longer stays open for an agent still waiting for approval.
