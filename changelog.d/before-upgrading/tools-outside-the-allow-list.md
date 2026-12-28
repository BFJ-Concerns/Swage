- **Check which tools your agents must never use.** In 0.3.0 and 0.4.0,
  omitting a tool from an agent's allow list kept it out of reach even
  under **No limits** or with questions skipped. The list now sets which
  tools the agent starts with. Under either of those settings it can use
  other tools without asking, even with `allow: []`. Put tools you want
  to withhold in the agent's `deny` list or, for everyone, in **Settings →
  Tools → Tool deny rules** before upgrading.
