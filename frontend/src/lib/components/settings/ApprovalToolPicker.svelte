<script lang="ts">
  import { showNumber } from "../../runtime-settings";
  import type { RequireApprovalEntry } from "../../protocol/RequireApprovalEntry";
  interface Props {
    tools: string[];
    bundles?: string[];
    entries: RequireApprovalEntry[];
    onTyping?: (typing: boolean) => void;
    onChange: (entries: RequireApprovalEntry[]) => void;
  }
  let { tools, bundles = [], entries, onChange, onTyping }: Props = $props();
  let selectedTool = $state("");
  const name = (entry: RequireApprovalEntry) => typeof entry === "string" ? entry : entry.tool;
  const available = $derived([...new Set([...tools, ...bundles])].filter((tool) => !entries.some((entry) => name(entry) === tool)));
  function timeout(entry: RequireApprovalEntry, value: string): void {
    const seconds = value === "" ? null : Number(value);
    if (seconds !== null && (!Number.isSafeInteger(seconds) || seconds < 1)) return;
    onChange(entries.map((item) => item === entry
      ? { ...(typeof item === "string" ? { tool: item, timeout_policy: null } : item), timeout: seconds }
      : item));
  }
</script>

<div class="picker" aria-label="Approval-gated tools">
  {#each entries as entry (name(entry))}
    <div class="tool-row">
      <code>{name(entry)}</code>
      <label>Timeout (seconds)
        <input class="input" type="number" min="1" max={Number.MAX_SAFE_INTEGER} step="1" aria-label={`Timeout for ${name(entry)}`}
          use:showNumber={typeof entry === "string" ? undefined : entry.timeout} placeholder="Use default"
          oninput={() => onTyping?.(true)}
          onblur={() => onTyping?.(false)}
          onchange={(event) => { if (!event.currentTarget.validity.badInput) timeout(entry, event.currentTarget.value); }} />
      </label>
      <button type="button" class="btn small" aria-label={`Remove ${name(entry)} approval`} onclick={() => onChange(entries.filter((item) => item !== entry))}>Remove</button>
    </div>
  {/each}
  <div class="tool-row">
    <select class="input" aria-label="Tool to require approval" bind:value={selectedTool}>
      <option value="">Choose a tool or bundle</option>
      {#each available as tool}<option value={tool}>{tool}{bundles.includes(tool) ? tools.includes(tool) ? " (tool and bundle)" : " (bundle)" : ""}</option>{/each}
    </select>
    <button type="button" class="btn small" disabled={!available.includes(selectedTool)} onclick={() => {
      onChange([...entries, selectedTool]); selectedTool = "";
    }}>Add tool</button>
  </div>
</div>

<style>
  .picker {
    display: grid;
    gap: var(--space-2);
  }

  .tool-row {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-3);
  }

  code {
    flex: 1;
    min-width: 8rem;
    font-family: var(--font-mono);
    font-size: var(--font-body-sm);
  }

  label {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  input {
    width: 8rem;
  }

  select {
    flex: 1;
    min-width: 10rem;
  }
</style>
