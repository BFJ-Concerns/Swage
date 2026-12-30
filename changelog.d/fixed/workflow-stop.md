- Cancelling a workflow also stops workers waiting to start and child runs
  that restarted before their parent. If the script had already finished,
  Stop keeps its recorded result.
