- **If you chose a Judge model, check which files and sites your agents need.**
  Swage no longer sends permission requests to a model. Your existing
  `[judge]` setting still loads and has no effect. When your rules require
  approval for a file, Swage asks you. Unattended work leaves the question
  in Activity and continues without the call. The network proxy refuses
  connections outside the run's permissions. An agent can request a site
  by name before running the command. To delegate these decisions, enable
  a plugin that offers `judge` and choose it in **Settings → Turn graph**.
  Only you can approve things on your list.
