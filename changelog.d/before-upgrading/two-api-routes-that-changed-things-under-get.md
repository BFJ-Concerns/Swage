- Two API routes that changed something under `GET` are gone. A script that
  reads a saved provider's models calls
  `POST /api/settings/providers/{id}/models/refresh` in place of
  `GET /api/settings/providers/{id}/models`. One that exports for recovery
  calls `POST /api/recovery/exports`, then `GET /api/recovery/exports/{id}`
  with the id it answers, in place of `GET /api/recovery/export`.
