- **Activity → Record → Model calls** lists every call to a model that a
  session caused, its own and those of the agents it delegated to, the
  workflow runs it started and the memory passes that read it, each with
  whose work it was, what it was for, its model, tokens, prompt-cache use,
  cost and how it ended, and with everything it was sent one press away.
  **Model calls** in a session's actions menu opens it for that session,
  and an empty session field lists the calls that belong to no session.
  Each `completion` audit event now names its `purpose`, and a schedule's
  or workflow run's check is recorded under the session that caused it.
  `GET /api/operator/model-calls` reads the same list. A turn that ran in
  an installed program (Codex, Antigravity, Claude Code) made calls Swage
  never saw, because the program sends its own requests: the list says how
  many such turns are among what it covers and what the program reported
  of their calls, and a session's events record each such turn. The list
  opens without reading what any call was sent, so a long session's opens
  as quickly as a short one's.
