<script lang="ts">
  import { choiceWords, emptyChoice, isIntegerField, rangeHint, runtimeControls, scalarInputValue, showNumber, type RuntimeRefusals } from "../../runtime-settings";
  import { choicesOf, type SettingsChoicesResponse } from "../../settings-choices";
  import ChoiceField from "../choices/ChoiceField.svelte";
  import ChoiceList from "../choices/ChoiceList.svelte";
  import type { SettingsResponse } from "../../types";
  import type { Snippet } from "svelte";

  interface Props {
    panel: string;
    /** The sections of the panel to show, in this order; every section when absent. */
    sections?: readonly string[];
    settings: SettingsResponse;
    refusals: RuntimeRefusals;
    /** What the installation offers for the fields that name one of its own things; null until it has been read. */
    choices?: SettingsChoicesResponse | null;
    /** Holds the panel's fields still, as while it checks what they name. */
    disabled?: boolean;
    /** Panel-specific guidance shown under a field's control, by field path. */
    fieldNote?: Snippet<[string]>;
  }

  let { panel, sections, settings = $bindable(), refusals, choices = null, disabled = false, fieldNote }: Props = $props();
  const id = $props.id();
  const controls = $derived(runtimeControls
    .filter((control) =>
      control.panel === panel
      && control.schema["x-settings-levels"].includes("Global")
      && (sections?.includes(control.section) ?? true),
    )
    .toSorted((a, b) => (sections ? sections.indexOf(a.section) - sections.indexOf(b.section) : 0)));

  // A list field is edited one entry per line; blank lines are not entries.
  function lines(value: unknown): string { return Array.isArray(value) ? value.join("\n") : ""; }
  function entries(text: string): string[] { return text.split("\n").map((line) => line.trim()).filter(Boolean); }

  function change({ section, name }: typeof runtimeControls[number], value: string | number | boolean | string[] | null) {
    settings = { ...settings, [section]: { ...settings[section], [name]: value } };
  }
</script>

{#each controls as control (control.path)}
  {@const schema = control.schema}
  {@const fieldId = `${id}-${control.path}`}
  {@const problem = refusals[control.path]}
  {@const values = settings[control.section] as Record<string, unknown>}
  {@const value = values[control.name]}
  {@const describedBy = problem ? `${fieldId}-hint ${fieldId}-error` : `${fieldId}-hint`}
  <div class="setting">
    <div class="setting-text">
      <label for={fieldId}>{schema.title}</label>
      <small id={`${fieldId}-hint`}>{rangeHint(schema)}{schema.description}</small>
    </div>
    <div class="setting-control">
      {#if isIntegerField(schema)}
        <!-- A number is taken once it has been typed, when the person
             leaves the field or presses Enter: the page saves by itself,
             and the digits typed so far are not a value anyone chose. -->
        <input id={fieldId} {disabled} type="number" class="input small-number"
          aria-label={schema["x-input-label"] ?? schema.title}
          aria-invalid={problem ? "true" : undefined} aria-describedby={describedBy}
          use:showNumber={typeof value === "number" ? value : undefined}
          min={schema.minimum} max={schema.maximum} step="1" placeholder={schema.default == null ? undefined : String(schema.default)}
          onchange={({ currentTarget }) => change(control, scalarInputValue(schema, currentTarget))}
        />
      {:else if schema.type === "boolean"}
        <input id={fieldId} {disabled} type="checkbox"
          aria-label={schema["x-input-label"] ?? schema.title}
          aria-invalid={problem ? "true" : undefined} aria-describedby={describedBy}
          checked={value === true} onchange={(event) => change(control, event.currentTarget.checked)}
        />
      {:else if schema.type === "array" && schema["x-settings-offers"]}
        <ChoiceList id={fieldId} {disabled} label={schema["x-input-label"] ?? schema.title}
          values={Array.isArray(value) ? value : []} choices={choicesOf(choices, schema["x-settings-offers"])} known={choices !== null}
          allowOther emptyWords="None selected." invalid={!!problem} describedBy={describedBy}
          onchange={(values) => change(control, values)}
        />
      {:else if schema.type === "array"}
        <textarea id={fieldId} {disabled} class="input mono" rows="3"
          aria-label={schema["x-input-label"] ?? schema.title}
          aria-invalid={problem ? "true" : undefined} aria-describedby={describedBy}
          value={lines(value)} oninput={(event) => change(control, entries(event.currentTarget.value))}
        ></textarea>
      {:else if schema.enum}
        <select id={fieldId} {disabled} class="input" aria-label={schema["x-input-label"] ?? schema.title}
          aria-invalid={problem ? "true" : undefined} aria-describedby={describedBy}
          value={value ?? ""} onchange={({ currentTarget }) =>
            change(control, scalarInputValue(schema, currentTarget))}>
          {#each schema.enum as choice (choice)}<option value={choice ?? ""}>{choiceWords(control.path, choice)}</option>{/each}
        </select>
      {:else if schema["x-settings-offers"]}
        {@const empty = emptyChoice(control.path, schema)}
        <ChoiceField id={fieldId} {disabled} label={schema["x-input-label"] ?? schema.title}
          value={typeof value === "string" ? value : ""} choices={choicesOf(choices, schema["x-settings-offers"])} known={choices !== null}
          allowOther emptyWords={empty?.words} invalid={!!problem} describedBy={describedBy}
          onchange={(chosen) => change(control, chosen === "" && empty ? empty.value : chosen)}
        />
      {:else}
        <input id={fieldId} {disabled} type="text" class="input" autocomplete="off"
          aria-label={schema["x-input-label"] ?? schema.title}
          aria-invalid={problem ? "true" : undefined} aria-describedby={describedBy}
          value={typeof value === "string" ? value : ""} placeholder={schema.default || undefined}
          oninput={({ currentTarget }) =>
            change(control, scalarInputValue(schema, currentTarget))}
        />
      {/if}
      {#if problem}<small class="setting-error" id={`${fieldId}-error`} role="alert">{problem}</small>{/if}
      {@render fieldNote?.(control.path)}
    </div>
  </div>
{/each}

<style>
  .input {
    width: 100%;
    max-width: 30rem;
  }

  .small-number {
    max-width: 10rem;
  }

  textarea.input {
    resize: vertical;
  }
</style>
