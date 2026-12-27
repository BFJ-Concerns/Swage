- Checking a workflow run used to put every worker’s instructions and output
  into the conversation. An agent now sees how many workers are active
  and the five most recent calls. It can page through older calls and ask
  for one worker’s full record with `run_id` and `worker_id`. Pending events come
  five at a time. A single event’s contents are available by sequence
  number, so a status check no longer repeats every worker report.
