- A program that changes the turn graph over the API has to say which revision
  its change was made from, in `replaces`, both when it proposes a graph
  (`POST /api/turn-graph/revisions`) and when it puts an earlier revision back
  (`POST /api/turn-graph/revisions/{n}/activate`, which took no body before).
  A request without it is refused.
