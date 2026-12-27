- A turn's cost now includes every model call made for it, however the turn
  ends. The cost of a stopped, failed or interrupted turn, of a helper whose
  parent was stopped, and of what a plugin asks a model as a turn ends could
  be lost. An open turn context shows the cost once it is final. Where the
  cost of some calls is unknown it says what the turn cost at least.
