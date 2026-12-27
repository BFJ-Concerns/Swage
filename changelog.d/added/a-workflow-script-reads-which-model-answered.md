- A workflow script can say which models did its work. Give a call `role` in
  place of `model` and `roleWork(role)` returns the models and families that
  answered that role's calls, `familiesDiffer(a, b)` says whether two sides
  are known to have been answered by different families, and an `agentStart()`
  handle, an `identity: true` envelope and a held worker each carry
  `answeredBy` for their own call. A run's record names the family of the
  model that served each call beside the model, as `served_family`.
