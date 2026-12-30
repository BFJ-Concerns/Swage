import { toolRuleChoices, type SettingsChoicesResponse } from "./settings-choices";
import type { SettingsResponse } from "./types";

type Tools = SettingsResponse["tools"];
type Bundles = Tools["bundles"];

const LISTS = ["allow", "deny"] as const;
type List = (typeof LISTS)[number];

// One bundle, whatever it is called.
type Bundle = symbol;
type Names = Map<string, Bundle>;

// A rule as it was written, and the bundle its name stood for then.
interface Rule {
  name: string;
  bundle?: Bundle;
}
type Rules = Record<List, Rule[]>;

export function keepsOwnRule(name: string, toolNames: ReadonlySet<string>): boolean {
  return /[*?[]/.test(name) || toolNames.has(name);
}

// An unavailable plugin still owns its tool name in existing rules.
export function bundleToolNames(choices: SettingsChoicesResponse | null): ReadonlySet<string> {
  return new Set([...(toolRuleChoices(choices)?.map(choice => choice.value) ?? []), ...(choices?.unavailable_tool_names ?? [])]);
}

function nameIn(names: Names, bundle: Bundle | undefined): string | undefined {
  return [...names].find(([, held]) => held === bundle)?.[0];
}

/**
 * Which bundle each tool rule was written for. A rule holds its bundle and
 * not the bundle's name, so whatever becomes of the name in this draft, in
 * a save under way or in another window, the rule goes on meaning the same
 * tools. The settings hold only names: `lists` writes the rules out under
 * the names their bundles have now.
 */
export class BundleRules {
  // The bundles of the draft, and those of the last reading.
  #drafts: Names = new Map();
  #saved: Names = new Map();
  // What a bundle was last called here, for a rule left without it.
  #last = new Map<Bundle, string>();
  #rules: Rules = { allow: [], deny: [] };
  #read: Rules = { allow: [], deny: [] };
  readonly #toolNames: () => ReadonlySet<string>;

  constructor(toolNames: () => ReadonlySet<string>, tools?: Tools) {
    this.#toolNames = toolNames;
    if (tools) this.adopt(tools, Object.keys(tools.bundles));
  }

  clone(): BundleRules {
    const copy = new BundleRules(this.#toolNames);
    copy.#drafts = new Map(this.#drafts);
    copy.#saved = new Map(this.#saved);
    copy.#last = new Map(this.#last);
    copy.#rules = { ...this.#rules };
    copy.#read = { ...this.#read };
    return copy;
  }

  /** The rules as the draft shows and saves them. */
  lists(): Pick<Tools, List> {
    const written = (rules: Rule[]) => [...new Set(rules.flatMap(rule => this.#labels(rule)))];
    return { allow: written(this.#rules.allow), deny: written(this.#rules.deny) };
  }

  /** What the last reading, or the save `sent`, calls the draft's bundle. */
  savedName(name: string, sent?: BundleRules): string | undefined {
    const bundle = this.#drafts.get(name);
    return bundle && nameIn(sent ? sent.#drafts : this.#saved, bundle);
  }

  /** The saved bundles the draft gives another name, old name to new. */
  renames(): Record<string, string> {
    return Object.fromEntries([...this.#drafts.keys()].flatMap(name => {
      const saved = this.savedName(name);
      return saved !== undefined && saved !== name ? [[saved, name]] : [];
    }));
  }

  /** Follow a change the person made to the bundles. */
  change(before: Bundles, after: Bundles, renamed?: { from: string; to: string }): void {
    const moving = renamed && this.#drafts.get(renamed.from);
    if (renamed && moving) {
      this.#drafts.delete(renamed.from);
      this.#drafts.set(renamed.to, moving);
    }
    for (const name of Object.keys(before)) if (!Object.hasOwn(after, name)) this.#forget(name);
    for (const name of Object.keys(after)) {
      if (this.#drafts.has(name)) continue;
      const saved = this.#saved.get(name);
      this.#drafts.set(name, saved && !this.#drafted(saved) ? saved : Symbol(name));
    }
    this.#claim();
  }

  /** Follow a change the person made to one of the lists. */
  edit(list: List, entries: string[]): void {
    const kept = this.#rules[list].filter(rule => this.#labels(rule).every(label => entries.includes(label)));
    const shown = new Set(kept.flatMap(rule => this.#labels(rule)));
    const added = entries.filter(entry => !shown.has(entry)).map(entry => ({ name: entry, bundle: this.#drafts.get(entry) }));
    this.#rules = { ...this.#rules, [list]: [...kept, ...added] };
  }

  /**
   * Take a reading of the settings: `drafts` are the bundles the draft holds
   * beside it, and `held` those of them that wait for the person to choose
   * between them and what the reading has. `sent` is what a save sent, where
   * the reading is its answer.
   */
  adopt(live: Tools, drafts: string[], held: ReadonlySet<string> = new Set(), sent?: BundleRules): void {
    const known = sent ? sent.#drafts : this.#saved;
    const before = sent ? sent.#rules : this.#read;
    this.#saved = new Map(Object.keys(live.bundles).map(name => [name, known.get(name) ?? Symbol(name)]));
    const read = (entries: string[]) => entries.map(name => ({ name, bundle: this.#saved.get(name) }));
    this.#read = { allow: read(live.allow), deny: read(live.deny) };
    for (const name of [...this.#drafts.keys()]) if (!drafts.includes(name)) this.#forget(name);
    this.#eachList((rules, list) => this.#merged(rules, before[list], this.#read[list]));
    for (const name of drafts) {
      const saved = this.#saved.get(name);
      if (!this.#drafts.has(name)) this.#drafts.set(name, saved && !this.#drafted(saved) ? saved : Symbol(name));
      else if (!held.has(name)) this.keep(name);
    }
    this.#claim();
  }

  /** The draft's bundle is now an edit of the saved one of the same name. */
  keep(name: string): void {
    const saved = this.#saved.get(name);
    const draft = this.#drafts.get(name);
    if (!saved || !draft || this.#drafted(saved)) return;
    this.#drafts.set(name, saved);
    this.#eachList(rules => rules.map(rule => rule.bundle === draft ? { ...rule, bundle: saved } : rule));
  }

  /** Give up the draft's bundle and its rules for what was saved under the name. */
  discard(name: string): void {
    const draft = this.#drafts.get(name);
    const saved = this.#saved.get(name);
    this.#drafts.delete(name);
    if (saved && !this.#drafted(saved)) this.#drafts.set(name, saved);
    this.#eachList((rules, list) => {
      const kept = rules.filter(rule => !rule.bundle || rule.bundle !== draft || draft === saved);
      const held = new Set(kept.flatMap(rule => [...this.#meanings(rule).keys()]));
      for (const [index, rule] of this.#read[list].entries()) {
        if (rule.name === name && ![...this.#meanings(rule).keys()].every(meaning => held.has(meaning))) kept.splice(index, 0, rule);
      }
      return kept;
    });
  }

  #eachList(change: (rules: Rule[], list: List) => Rule[]): void {
    this.#rules = { allow: change(this.#rules.allow, "allow"), deny: change(this.#rules.deny, "deny") };
  }

  #drafted(bundle: Bundle): boolean {
    return nameIn(this.#drafts, bundle) !== undefined;
  }

  #forget(name: string): void {
    const bundle = this.#drafts.get(name);
    if (bundle) this.#last.set(bundle, name);
    this.#drafts.delete(name);
  }

  // A rule can also mean a tool of that name, or be a pattern.
  #coversMore(name: string): boolean {
    return keepsOwnRule(name, this.#toolNames());
  }

  #labels(rule: Rule): string[] {
    const called = rule.bundle && (nameIn(this.#drafts, rule.bundle) ?? nameIn(this.#saved, rule.bundle) ?? this.#last.get(rule.bundle));
    if (!called || called === rule.name) return [rule.name];
    return this.#coversMore(rule.name) ? [rule.name, called] : [called];
  }

  // What a rule covers: its bundle, whatever else has its name, or both.
  #meanings(rule: Rule): Map<string | Bundle, Rule> {
    const meanings = new Map<string | Bundle, Rule>();
    if (!rule.bundle || this.#coversMore(rule.name)) meanings.set(rule.name, { name: rule.name });
    if (rule.bundle) meanings.set(rule.bundle, rule);
    return meanings;
  }

  // Keep the rules added and removed here over those added and removed
  // elsewhere since `before`.
  #merged(draft: Rule[], before: Rule[], live: Rule[]): Rule[] {
    const [ours, read, theirs] = [draft, before, live].map(rules => new Map(rules.flatMap(rule => [...this.#meanings(rule)])));
    const same = (a: Map<string | Bundle, Rule>, b: Map<string | Bundle, Rule>) => a.size === b.size && [...a.keys()].every(meaning => b.has(meaning));
    // A bundle the draft keeps after its removal elsewhere keeps its rules.
    const kept = [...ours].filter(([meaning]) => typeof meaning === "symbol" && read.has(meaning) && !theirs.has(meaning)
      && this.#drafted(meaning) && nameIn(this.#saved, meaning) === undefined).map(([, rule]) => rule);
    if (same(ours, read)) return [...live, ...kept];
    if (same(theirs, read)) return draft;
    return [
      ...[...theirs].filter(([meaning]) => !read.has(meaning) || ours.has(meaning)).map(([, rule]) => rule),
      ...[...ours].filter(([meaning]) => !read.has(meaning) && !theirs.has(meaning)).map(([, rule]) => rule),
      ...kept,
    ];
  }

  // A rule can be written before the bundle it names. It means the first
  // one made under that name, from then on.
  #claim(): void {
    for (const [name, bundle] of this.#drafts) {
      if (nameIn(this.#saved, bundle) !== undefined) continue;
      const waiting = (rule: Rule) => !rule.bundle || (!this.#drafted(rule.bundle) && nameIn(this.#saved, rule.bundle) === undefined);
      this.#eachList(rules => rules.flatMap(rule => waiting(rule) && this.#labels(rule).includes(name)
        ? this.#labels(rule).map(label => label === name ? { name, bundle } : { name: label })
        : [rule]));
    }
  }
}
