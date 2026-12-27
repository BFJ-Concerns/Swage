// Tags as a person adds them to a list: one at a time, each whole.

/**
 * What was typed as the tag the gateway keeps for it: without the space
 * around it and in lower case, so that the form shows the tag that will be
 * stored and takes two spellings of one tag for the same. Empty where
 * nothing was typed.
 */
export function tagAsKept(typed: string): string {
  return typed.trim().toLowerCase();
}

/**
 * `tags` with what was typed added as one more tag, a comma in it included.
 * Nothing typed, or a tag the list already has, leaves the list as it is:
 * the same list, so a caller can tell that nothing was added.
 */
export function withTag(tags: readonly string[], typed: string): readonly string[] {
  const tag = tagAsKept(typed);
  return !tag || tags.includes(tag) ? tags : [...tags, tag];
}
