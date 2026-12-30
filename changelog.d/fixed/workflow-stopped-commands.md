- Workflows can resume after shutdown with a board or a worker still
  queued. Stop prevents queued events from being posted. If a script
  reaches a resource limit, Swage records the reason before stopping its
  children and skips any children still waiting to start.
