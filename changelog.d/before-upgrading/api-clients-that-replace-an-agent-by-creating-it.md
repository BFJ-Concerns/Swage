- **Check clients that call `POST /api/operator/agent-definitions`.**
  Creating an agent with an id already in use in the same scope now returns
  409. To replace one, send the whole definition to `PUT
  /api/operator/agent-definitions/{agent_id}`. Include `topic_id` in the body
  for a topic’s agent. Omitted optional fields are cleared.
