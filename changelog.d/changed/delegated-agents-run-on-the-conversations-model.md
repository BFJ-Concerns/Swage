- An agent a conversation delegates to runs on the conversation's model, at
  the effort the conversation chose, unless its own definition, its own
  agent configuration or the task names a model. It used to run on the
  Default. The workers of a workflow the conversation starts run on its
  model too, though not at its effort, and so do that workflow's wake checks
  where no Light work model is chosen. Where the conversation's model has since been switched off or
  removed, that work is refused, naming the model, rather than moved to
  another one. A model a workflow names, for a role, a worker or a wake
  check, is the one the starting conversation's own model list offers
  under that name. The Default now decides what a new conversation opens
  on, and what work that belongs to no conversation runs on.
