// Choices made in the form and choices already sent have different lifetimes.
// A lost reply leaves the latter outstanding until a successful retry.
import type { UpdateLibraryEntryRequest } from "../protocol/UpdateLibraryEntryRequest";
import { tagAsKept } from "../tag-lists";
import type { Saved } from "./surface-drafts";

type Row = { name: string; description: string; tags: readonly string[]; updated_at: string };
type Choices = ReadonlyMap<string, boolean>;

export interface EntryEdit extends Saved {
  from: Row;
  name: string;
  description: string;
  newTag: string;
  choices: Choices;
  unanswered: { tags: Choices; name: boolean; description: boolean };
}

export function editEntry(row: Row): EntryEdit {
  const { name, description, tags, updated_at } = row;
  return {
    from: { name, description, tags: [...tags], updated_at }, name, description, newTag: "",
    choices: new Map(), unanswered: { tags: new Map(), name: false, description: false },
    saving: false, error: null,
  };
}

// Gateway timestamps are UTC and can differ within one millisecond.
export function newest(row: Row, listed?: Row): Row {
  return listed && listed.updated_at.replace(/Z$/, "") >= row.updated_at.replace(/Z$/, "") ? listed : row;
}

export function shownTags(edit: EntryEdit, listed?: Row): string[] {
  const tags = new Set(newest(edit.from, listed).tags);
  for (const choices of [edit.unanswered.tags, edit.choices]) {
    for (const [tag, keep] of choices) {
      if (keep) tags.add(tag);
      else tags.delete(tag);
    }
  }
  return [...tags];
}

// Putting a tag back as it stands cancels an edit, unless a write still
// outstanding could have changed it.
function needsWrite(tag: string, keep: boolean, sent: Choices, row: Row): boolean {
  return sent.has(tag) || row.tags.includes(tag) !== keep;
}

function outstanding(choices: Choices, sent: Choices, row: Row): Choices {
  return new Map([...choices].filter(([tag, keep]) => needsWrite(tag, keep, sent, row)));
}

export function chooseTag(edit: EntryEdit, row: Row, tag: string, keep: boolean): EntryEdit {
  const choices = new Map(edit.choices);
  if (needsWrite(tag, keep, edit.unanswered.tags, row)) choices.set(tag, keep);
  else choices.delete(tag);
  return { ...edit, choices, newTag: keep ? "" : edit.newTag };
}

export function prepareSave(edit: EntryEdit, row: Row) {
  const typed = tagAsKept(edit.newTag);
  const draft = typed ? chooseTag(edit, row, typed, true) : edit;
  const tags = outstanding(new Map([...edit.unanswered.tags, ...draft.choices]), edit.unanswered.tags, row);
  const name = edit.name.trim();
  const description = edit.description.trim();
  const unanswered = {
    tags,
    name: edit.unanswered.name || (name !== edit.from.name && name !== row.name),
    description: edit.unanswered.description || (description !== edit.from.description && description !== row.description),
  };
  const request: UpdateLibraryEntryRequest = {};
  if (unanswered.name) request.name = name;
  if (unanswered.description) request.description = description;
  for (const [tag, keep] of tags) {
    const field = keep ? "add_tags" : "remove_tags";
    (request[field] ??= []).push(tag);
  }
  return { request, draft: { ...edit, choices: new Map<string, boolean>(), unanswered, newTag: "" } };
}

export function refusedSave(before: EntryEdit, held: EntryEdit, row: Row): EntryEdit {
  const choices = new Map([...held.unanswered.tags, ...held.choices]);
  return { ...held, unanswered: before.unanswered, choices: outstanding(choices, before.unanswered.tags, row) };
}

export function acceptedSave(before: EntryEdit, held: EntryEdit, latest: Row): EntryEdit | null {
  const next = editEntry(latest);
  const choices = outstanding(held.choices, next.unanswered.tags, latest);
  const name = held.name === before.name ? latest.name : held.name;
  const description = held.description === before.description ? latest.description : held.description;
  if (!choices.size && !held.newTag && name === latest.name && description === latest.description) return null;
  return { ...next, choices, name, description, newTag: held.newTag };
}
