// What a model is called wherever one is chosen or named.
//
// A model has a catalogue key, such as `openrouter:anthropic/claude-opus-4.5`,
// and the key is rarely what a person would call it. A person can give a
// model a name of their own, and a provider's listing often gives one too.
// Every picker and label takes a model's name from here, so that the same
// model is called the same thing everywhere and its key can still be found.
//
// The name a person gives is the first of the names the model answers to
// (`aliases` in its settings): what a model is shown as, it answers to where
// a name is typed. The gateway states the same rule for the names it serves
// with a conversation's model choices (`ModelEndpointConfig::shown_name` in
// `swage-config`).

/** As much of a model's settings as its name is read from. */
export interface NamedModel {
  aliases?: readonly string[] | null;
  listed?: { name?: string | null } | null;
}

/** The name the person gave the model, or null where they gave none. */
export function ownName(model: NamedModel): string | null {
  return model.aliases?.[0] || null;
}

/** What the model is called in place of its key: the person's name for it, else its listing's; null where it has neither. */
export function shownName(model: NamedModel): string | null {
  return ownName(model) ?? (model.listed?.name || null);
}

/** The name of each of `models` that has one, by catalogue key. */
export function modelNames(models: Readonly<Record<string, NamedModel>>): Record<string, string> {
  return Object.fromEntries(Object.entries(models).flatMap(([key, model]) => {
    const name = shownName(model);
    return name ? [[key, name]] : [];
  }));
}

/**
 * What to show for each of `keys`: its name where `names` holds one, with
 * the key beside a name that two of them share, and otherwise the key.
 */
export function modelLabels(keys: readonly string[], names: Readonly<Record<string, string>>): Record<string, string> {
  const counts = new Map<string, number>();
  for (const key of keys) {
    const name = names[key];
    if (name) counts.set(name, (counts.get(name) ?? 0) + 1);
  }
  return Object.fromEntries(keys.map((key) => {
    const name = names[key];
    if (!name || name === key) return [key, key];
    return [key, (counts.get(name) ?? 0) > 1 ? `${name} (${key})` : name];
  }));
}

/** What to call one model where there is room for one thing: its name, or its key where it has none. */
export function nameOrKey(key: string, names: Readonly<Record<string, string>>): string {
  return names[key] || key;
}

/** What to show for one model wherever its key should stay in view beside its name. */
export function nameWithKey(key: string, names: Readonly<Record<string, string>>): string {
  const name = names[key];
  return name && name !== key ? `${name} (${key})` : key;
}

/** A name a model was given that it cannot have, and why. */
export interface RefusedName {
  name: string;
  reason: string;
}

/**
 * The models, by key, given a name since `saved` that another model has,
 * each with that name and why it is refused. A model so refused is saved
 * with the names it had at `saved`, so every other model's new names are
 * weighed against those and not against the names it was refused: a name
 * that is free only because its holder was typed over is refused too. What
 * is left, the models as edited with each refused one's names as they were
 * saved, is a catalogue in which no newly given name is shared. A shared
 * name a model already had when last saved is left to its owner to mend and
 * is not counted.
 */
export function refusedNames(models: Readonly<Record<string, NamedModel>>, saved: Readonly<Record<string, NamedModel>>): Record<string, RefusedName> {
  const refused: Record<string, RefusedName> = {};
  // The models as a save would take them, which each refusal changes.
  const taken: Record<string, NamedModel> = { ...models };
  for (let found = true; found;) {
    found = false;
    for (const [key, model] of Object.entries(models)) {
      if (key in refused) continue;
      // Most models have no name of their own, so only those that do are weighed.
      for (const name of model.aliases ?? []) {
        if (saved[key]?.aliases?.includes(name)) continue;
        const reason = nameRefusal(taken, key, name);
        if (!reason) continue;
        refused[key] = { name, reason };
        taken[key] = { ...model, aliases: saved[key]?.aliases ?? [] };
        found = true;
        break;
      }
    }
  }
  return refused;
}

/** The models, by key, that a save takes with the names they had at `saved` ([`refusedNames`]). */
export function modelsWithRefusedNames(models: Readonly<Record<string, NamedModel>>, saved: Readonly<Record<string, NamedModel>>): string[] {
  return Object.keys(refusedNames(models, saved));
}

/**
 * Why `name` cannot be a name of the model at `key`, or null where it can:
 * a name is refused where another model has it, as its key or as a name it
 * answers to, since it would no longer say which model is meant.
 */
export function nameRefusal(models: Readonly<Record<string, NamedModel>>, key: string, name: string): string | null {
  for (const [other, model] of Object.entries(models)) {
    if (other === key) continue;
    if (other === name) return `“${name}” is the key of another model. Two models cannot share a name.`;
    if (model.aliases?.includes(name)) return `“${name}” is already a name of ${other}. Two models cannot share a name.`;
  }
  return null;
}
