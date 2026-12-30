- Delegated helpers now run in the background by default and can work
  alongside one another and alongside the agent that started them. A helper's
  result reaches the agent before its next request while a turn is running,
  or starts a follow-up turn automatically once the conversation is idle.
  Agents can wait for or stop their running helpers, and conversations show
  active helpers with links and Stop controls.
