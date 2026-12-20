- On a direct upgrade from 0.0.2 or 0.0.3, a configured model can keep
  an alias that looks like a listing key for the same provider and model.
  A workflow worker keeps a known key from its run and resolves a directly
  entered alias in its own conversation. The audit records the saved name
  and the resulting key, masking registered secrets. An unreadable listing
  no longer blocks an upgrade that has no saved model choice to resolve.
