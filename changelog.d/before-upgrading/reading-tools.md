- Check plugins, hooks and skills that compare tool names or arguments.
  Agents now call `knowledge_search` for cards as well as evidence, and
  `reference_read` with a `reference` for documents, attached material
  and shortened results. A query alone searches evidence. An empty search
  or `search_in: "cards"` reads cards. Existing calls and permission rules
  still work. Hooks that inspect the call as raised can see either form.
