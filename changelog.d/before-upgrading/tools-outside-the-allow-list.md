- **Check agents with a limited set of tools.** In **Settings → Agents**,
  read **Tool permissions** for each agent. An `allow` list, even an empty
  one, sets the starting tools. **Only what you gave it** asks before adding
  another. Under the other three choices, or with questions skipped, an agent
  can get another tool without asking. A call can still need approval. Before
  upgrading, put any tool the agent must never use in its definition’s
  `tool_permissions.deny`, or in **Settings → Tools → Tool deny rules** for
  everyone.
