- A provider's failed model listing answers 502 `provider_error`, where it
  answered 422 `validation_error`. If a script of yours reads model listings
  through the API, have it treat 502 as the provider's failure.
