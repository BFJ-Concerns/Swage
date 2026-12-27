- **Check for schedules whose agent you have deleted.** Such a schedule used
  to go on running, with more than that agent was allowed. Its runs no longer
  start, and the **Schedules** page names it and says why. One kind is not
  named and goes on running: a schedule that ran as a topic's own agent, where
  a global agent has the same id and the deletion was made by an agent in a
  conversation that has since been deleted. To find one, look up the topic and
  the agent each schedule runs as. For a schedule that starts a new session
  each time, the **Schedules** page gives the topic and the agent's name
  beside **Where**. For one that continues a session, follow the link there to
  see which topic the session is in, then find the session in that topic's
  settings under **Sessions**, which gives its agent's id. `GET
  /api/schedules` gives both ids: `session` holds the `topic_id` and
  `agent_id`, or a `session_id` whose `GET /api/conversations/{id}` holds
  them. Then open **Settings → Agents** with that topic chosen under
  **Showing**, and choose the agent to see its id. Where the topic once had an
  agent of its own by that id and the one listed is marked **Every topic**,
  the schedule runs as the global agent, which may be allowed more. Pause or
  delete the schedule, or make the topic's agent again. To have a schedule the
  page names run again, restore the agent where it was deleted, or delete the
  schedule and make one that runs as another agent, once you have checked what
  that agent may do.
