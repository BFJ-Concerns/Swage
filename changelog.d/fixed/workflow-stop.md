- Cancelling a workflow also stops workers waiting to start and child runs
  that restarted before their parent. If the script had already finished,
  Stop keeps its recorded result.
- Stopping a workflow during checkout interrupts Git and its checkout hook.
  A run that hits a script limit stops its outstanding work and reports the
  limit even when a child run is waiting for an answer.
- If a waiting run has lost its script, its questions close and its parent
  can finish. The run page distinguishes interrupted workers from calls that
  never started, and offers Resume again after a later wake fails.
- Workflow questions appear in the order the script asked them. If the
  first answer counted despite a lost reply, the page also shows which
  later answer did not count.
