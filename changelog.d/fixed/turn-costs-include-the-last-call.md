- A turn's cost now takes in every model call known to have been made for it,
  whether the turn finished, failed, was stopped or was refused before it ran.
  What a stopped or failed turn had cost could be lost, as could the cost of a
  helper whose parent was stopped, of what a plugin asks a model as a turn
  ends, of what an installed program had reported before it failed, and of what
  Codex reports of the agents it starts for a turn. An open turn context shows
  the cost once it is final. Where a call was cut short or its cost is unknown,
  as when Codex does not say which model an agent ran on, it says what the turn
  cost at least, never rounded up.
