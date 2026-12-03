<script lang="ts">
  import { isIntegerField, rangeHint, runtimeControls, scalarInputValue, type RuntimeRefusals } from "../../runtime-settings";
  import type { SettingsResponse } from "../../types";
  import type { Snippet } from "svelte";

  interface Props {
    panel: string;
    settings: SettingsResponse;
    refusals: RuntimeRefusals;
    /** Holds the panel's fields still, as while it checks what they name. */
    disabled?: boolean;
    /** Panel-specific guidance shown under a field's control, by field path. */
    fieldNote?: Snippet<[string]>;
  }

  let { panel, settings = $bindable(), refusals, disabled = false, fieldNote }: Props = $props();
  const id = $props.id();
  const controls = $derived(runtimeControls.filter((control) =>
    control.panel === panel && control.schema["x-settings-levels"].includes("Global"),
  ));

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
  <div class="field">
    <div class="key">
      <label for={fieldId}>{schema.title}</label>
      <small id={`${fieldId}-hint`}>{rangeHint(schema)}{schema.description}</small>
    </div>
    <div class="val">
      {#if isIntegerField(schema)}
        <input id={fieldId} {disabled} type="number" class="text small"
          aria-label={schema["x-input-label"] ?? schema.title}
          aria-invalid={problem ? "true" : undefined} aria-describedby={describedBy}
          value={typeof value === "number" ? value : undefined}
          min={schema.minimum} max={schema.maximum} step="1" placeholder={schema.default == null ? undefined : String(schema.default)}
          oninput={({ currentTarget }) => change(control, scalarInputValue(schema, currentTarget))}
        />
      {:else if schema.type === "boolean"}
        <input id={fieldId} {disabled} type="checkbox"
          aria-label={schema["x-input-label"] ?? schema.title}
          aria-invalid={problem ? "true" : undefined} aria-describedby={describedBy}
          checked={value === true} onchange={(event) => change(control, event.currentTarget.checked)}
        />
      {:else if schema.type === "array"}
        <textarea id={fieldId} {disabled} class="text" rows="3"
          aria-label={schema["x-input-label"] ?? schema.title}
          aria-invalid={problem ? "true" : undefined} aria-describedby={describedBy}
          value={lines(value)} oninput={(event) => change(control, entries(event.currentTarget.value))}
        ></textarea>
      {:else if schema.enum}
        <select id={fieldId} {disabled} class="text" aria-label={schema["x-input-label"] ?? schema.title}
          aria-invalid={problem ? "true" : undefined} aria-describedby={describedBy}
          value={value ?? ""} onchange={({ currentTarget }) =>
            change(control, scalarInputValue(schema, currentTarget))}>
          {#each schema.enum as choice (choice)}<option value={choice ?? ""}>{choice ?? "Unset"}</option>{/each}
        </select>
      {:else}
        <input id={fieldId} {disabled} type="text" class="text" autocomplete="off"
          aria-label={schema["x-input-label"] ?? schema.title}
          aria-invalid={problem ? "true" : undefined} aria-describedby={describedBy}
          value={typeof value === "string" ? value : ""} placeholder={schema.default || undefined}
          oninput={({ currentTarget }) =>
            change(control, scalarInputValue(schema, currentTarget))}
        />
      {/if}
      {#if problem}<small id={`${fieldId}-error`} role="alert">{problem}</small>{/if}
      {@render fieldNote?.(control.path)}
    </div>
  </div>
{/each}
