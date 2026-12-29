- **Check clients that change the turn graph.** Read `active` from `GET
  /api/turn-graph`. Both requests to change the active revision now need that
  number as `replaces`. Include it alongside `graph` in `POST
  /api/turn-graph/revisions`. To restore an earlier revision when revision 7
  is active, send `{"replaces": 7}` to `POST
  /api/turn-graph/revisions/{revision}/activate`. On 409 read the graph again
  before deciding whether to repeat the change.
