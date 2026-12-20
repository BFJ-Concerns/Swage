- An agent granted `turn_graph` can read the turn graph, compare two
  revisions, propose a revision and put an earlier one back into service,
  as Settings → Turn graph does. Its changes are recorded against the
  session that made them. A wildcard grant does not include it, since a
  revision can remove a plugin's veto or replace the step that judges a
  request a session's grants do not cover.
