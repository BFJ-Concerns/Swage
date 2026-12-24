- If a script of yours changes stored secrets through the API, check what it
  sends. `POST /api/secrets/{id}/rotate` refuses a managed secret with no
  `value`, or with one its kind cannot take, and refuses a `value` for a
  secret read from an environment variable or a file, which was stored and
  never used. Creating a secret with the `owner_kind` `agent` is refused,
  since it marks what an agent stored; a secret you had given that owner now
  has the owner `operator`, and an agent can no longer grant it to a plugin.
