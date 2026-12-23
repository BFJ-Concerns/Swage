- An agent you grant `workflow_question` by name can answer a question a
  workflow run is waiting on in any topic: a decision hold, or an event the
  script waits for. It cannot answer a run its own work started, which
  includes one from a conversation it opened, and each answer is recorded as
  the agent's. `POST /api/workflow-runs/{id}/holds`
  answers a decision hold from any client.
