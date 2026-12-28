- **Update API clients that change an agent by creating it again.**
  `POST /api/operator/agent-definitions` now answers 409 where the topic, or
  the global scope, already has an agent of that id. Replace an agent with
  `PUT /api/operator/agent-definitions/{agent_id}`.
