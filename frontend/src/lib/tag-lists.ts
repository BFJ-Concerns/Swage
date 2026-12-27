// Tags as a person adds them to a list: one at a time, each whole.

/**
 * `tags` with what was typed added as one more tag. It is added as it was
 * typed, a comma in it included, without the space around it. Nothing typed,
 * or a tag the list already has, leaves the list as it is: the same list,
 * so a caller can tell that nothing was added.
 */
export function withTag(tags: readonly string[], typed: string): readonly string[] {
  const tag = typed.trim();
  return !tag || tags.includes(tag) ? tags : [...tags, tag];
}
