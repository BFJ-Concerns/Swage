- Check plugins, hooks and skills that compare tool names or arguments.
  Agents now call `knowledge_search` for cards as well as evidence, and
  `reference_read` with a `reference` for documents, attached material
  and shortened results. A query alone searches evidence. An empty search
  or `search_in: "cards"` reads cards. Old names and permission rules
  still work. Card searches now take ordinary words, including in calls to
  `knowledge_orient`. Replace SQLite search expressions such as `rain OR sun`
  with separate searches for each alternative. Hooks that inspect the call
  as raised can see either form.
