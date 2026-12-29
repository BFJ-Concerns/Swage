- **Check clients that read or save settings.** `GET /api/settings` no
  longer returns `judge`. Omit it from `PUT /api/settings` or the save
  will be refused.
