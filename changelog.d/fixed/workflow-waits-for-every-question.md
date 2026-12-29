- A workflow that asks a question and starts a worker together lets the
  worker go ahead while you decide. You can answer either of two questions
  asked together. A run no longer sleeps past a result it already has, and
  an event you send wakes the run even if Swage restarts just afterwards.
