- When upgrading directly from 0.0.2 or 0.0.3, keep the configuration and
  saved model listings beside the store. Swage converts a queued request's
  unique model alias to the key it names in the conversation's own catalogue.
  A request with no matching key or unique alias keeps its explicit choice
  and is refused if that key is unavailable when the queue drains. Requests
  already carried through an intermediate release have no record of whether
  a name was an alias or a key. Those requests still require an exact key.
  If a request is refused, choose an offered model and send it again.
