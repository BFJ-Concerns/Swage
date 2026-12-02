<script lang="ts">
  import { rangeHint, runtimeControls, type RuntimeRefusals } from "../../runtime-settings";
  import type { SettingsResponse } from "../../types";

  interface Props {
    panel: string;
    settings: SettingsResponse;
    refusals: RuntimeRefusals;
  }

  let { panel, settings = $bindable(), refusals }: Props = $props();
  const id = $props.id();
  const controls = $derived(runtimeControls.filter((control) =>
    control.panel === panel && control.schema["x-settings-levels"].includes("Global"),
  ));

  // A list field is edited one entry per line; blank lines are not entries.
  function lines(value: unknown): string { return Array.isArray(value) ? value.join("\n") : ""; }
  function entries(text: string): string[] { return text.split("\n").map((line) => line.trim()).filter(Boolean); }

  function change({ section, name }: typeof runtimeControls[number], value: string | number | string[]) {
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
      {#if schema.type === "integer"}
        <input id={fieldId} type="number" class="text small"
          aria-label={schema["x-input-label"] ?? schema.title}
          aria-invalid={problem ? "true" : undefined} aria-describedby={describedBy}
          value={typeof value === "number" ? value : undefined}
          min={schema.minimum} max={schema.maximum} step="1" placeholder={String(schema.default)}
          oninput={(event) => change(control, event.currentTarget.valueAsNumber)}
        />
      {:else if schema.type === "array"}
        <textarea id={fieldId} class="text" rows="3"
          aria-label={schema["x-input-label"] ?? schema.title}
          aria-invalid={problem ? "true" : undefined} aria-describedby={describedBy}
          value={lines(value)} oninput={(event) => change(control, entries(event.currentTarget.value))}
        ></textarea>
      {:else if schema.enum}
        <select id={fieldId} class="text" aria-label={schema["x-input-label"] ?? schema.title}
          aria-invalid={problem ? "true" : undefined} aria-describedby={describedBy}
          value={value} onchange={(event) => change(control, event.currentTarget.value)}>
          {#each schema.enum as choice (choice)}<option value={choice}>{choice}</option>{/each}
        </select>
      {:else}
        <input id={fieldId} type="text" class="text" autocomplete="off"
          aria-label={schema["x-input-label"] ?? schema.title}
          aria-invalid={problem ? "true" : undefined} aria-describedby={describedBy}
          value={typeof value === "string" ? value : ""} placeholder={schema.default || undefined}
          oninput={(event) => change(control, event.currentTarget.value)}
        />
      {/if}
      {#if problem}<small id={`${fieldId}-error`} role="alert">{problem}</small>{/if}
    </div>
  </div>
{/each}
