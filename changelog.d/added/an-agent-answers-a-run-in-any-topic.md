- An agent you grant `workflow_question` by name can answer a question a
  workflow run is waiting on in any topic: a decision hold, or an event the
  script waits for. It cannot answer a run its own work started, which
  includes one from a conversation it opened, and each answer is recorded as
  the agent's. A run a conversation started on 0.0.8 or earlier has no
  record of whose work it was, so no agent can answer it.
  `POST /api/workflow-runs/{id}/holds` answers a decision hold from any
  client.
