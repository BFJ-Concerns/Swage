- **Check for schedules whose agent you have deleted.** Until now such a
  schedule went on running, with more than that agent was allowed. Its runs
  no longer start. After the upgrade the **Schedules** page names every
  schedule left with no agent of that id to run as, and every schedule that
  ran as a topic's own agent whose deletion is still on record. A deletion
  that an agent made is on record only while the conversation it was made
  in exists. If that conversation has been deleted too and a global agent
  has the same id, the schedule is not named and goes on running, as the
  global agent. To find one, read on the **Schedules** page which topic and
  agent each schedule runs as, and look under **Agents** in that topic's
  settings: where the topic no longer has an agent of its own by that id,
  the schedule runs as the global one. Pause or delete it, or make the
  topic's agent again. To have a schedule the page names run again, restore
  the agent where it was deleted, or delete the schedule and make one that
  runs as another agent.
