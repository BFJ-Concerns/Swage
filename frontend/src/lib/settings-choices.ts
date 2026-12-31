// What the installation offers for the settings that name one of its own
// things, as the pickers read it. Every picker takes its choices, and what
// each is called, from here.

import type { SettingsCatalogue } from "./protocol/SettingsCatalogue";
import type { SettingsChoice } from "./protocol/SettingsChoice";
import type { SettingsChoicesResponse } from "./protocol/SettingsChoicesResponse";

export type { SettingsCatalogue, SettingsChoice, SettingsChoicesResponse };

/** Distinguish a catalogue still to arrive from one known to be empty. */
function catalogueChoices(
  offered: SettingsChoicesResponse | null | undefined,
  catalogue: SettingsCatalogue,
): SettingsChoice[] | undefined {
  return offered?.catalogues.find((entry) => entry.catalogue === catalogue)?.choices;
}

/** Rules can name individual grants as well as callable tools. */
export function toolRuleChoices(
  offered: SettingsChoicesResponse | null | undefined,
): SettingsChoice[] | undefined {
  const tools = catalogueChoices(offered, "tool");
  return tools && [...tools, ...(offered?.tool_grants ?? [])];
}

export function choiceValues(
  offered: SettingsChoicesResponse | null | undefined,
  catalogue: SettingsCatalogue,
): string[] | undefined {
  return catalogueChoices(offered, catalogue)?.map(choice => choice.value);
}

/** What `catalogue` offers; nothing until the catalogues have been read. */
export function choicesOf(
  offered: SettingsChoicesResponse | null | undefined,
  catalogue: SettingsCatalogue,
): SettingsChoice[] {
  return catalogueChoices(offered, catalogue) ?? [];
}

/** What a choice is called on the page. */
export function choiceLabel(choice: SettingsChoice): string {
  return choice.label || choice.value;
}

/** The choice that holds `value`, where one is offered. */
export function offeredChoice(choices: readonly SettingsChoice[], value: string): SettingsChoice | undefined {
  return choices.find((choice) => choice.value === value);
}

/**
 * The choices that hold every word of `typed`, in what they are called, what
 * they hold, what they do or the heading they are under. A choice whose name
 * or value starts with what was typed comes before one that only mentions it.
 */
export function matchingChoices(choices: readonly SettingsChoice[], typed: string): SettingsChoice[] {
  const words = typed.toLowerCase().split(/\s+/).filter(Boolean);
  if (words.length === 0) return [...choices];
  const whole = words.join(" ");
  const named = (choice: SettingsChoice) => [choiceLabel(choice), choice.value].map((text) => text.toLowerCase());
  const matches = choices.filter((choice) => {
    const text = [...named(choice), choice.description ?? "", choice.group ?? ""].join("\n").toLowerCase();
    return words.every((word) => text.includes(word));
  });
  const rank = (choice: SettingsChoice) => {
    const names = named(choice);
    if (names.includes(whole)) return 0;
    if (names.some((name) => name.startsWith(whole))) return 1;
    return names.some((name) => name.includes(whole)) ? 2 : 3;
  };
  // A stable sort keeps the catalogue's own order within a rank.
  return matches.map((choice) => ({ choice, rank: rank(choice) })).sort((a, b) => a.rank - b.rank).map(({ choice }) => choice);
}

/** The choice `typed` names outright: by what it holds, or by what it is called. */
export function namedChoice(choices: readonly SettingsChoice[], typed: string): SettingsChoice | undefined {
  const text = typed.trim();
  return offeredChoice(choices, text)
    ?? choices.find((choice) => choiceLabel(choice).toLowerCase() === text.toLowerCase());
}
