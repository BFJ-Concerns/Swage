- Cancelling a workflow also stops workers waiting to start and child runs
  that restarted before their parent. If the script had already finished,
  Stop keeps its recorded result.
- Stopping a workflow during checkout interrupts Git and its checkout hook.
  A run that hits a script limit stops its outstanding work and reports the
  limit even when a child run is waiting for an answer.
