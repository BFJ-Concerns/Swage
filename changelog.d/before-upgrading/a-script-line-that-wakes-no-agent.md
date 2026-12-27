- **Check the scripts of your schedules for a last line that says more than
  `{"wakeAgent": false}`.** The line now counts only when it holds nothing
  else. One such as `{"wakeAgent": false, "reason": "no change"}` used to
  stop the agent being woken, and is now output like any other, so the agent
  is woken every time. Each schedule on the **Schedules** page shows its
  script. Take the other fields out of the line, or print them on a line
  before it.
