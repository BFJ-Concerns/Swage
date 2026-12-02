<!--
  The session's permission preset, shown where the session is and switched
  from here in one step. A switch to unrestricted is confirmed first, through
  the same question card every other question uses; the gateway says when
  the person has already chosen not to be asked again.
-->
<script lang="ts">
  import ApprovalCard, { type QuestionAnswer } from "./ApprovalCard.svelte";
  import { getPermissionPreset, switchPermissionPreset } from "../protocol/client";
  import type { AnswerScope } from "../protocol/AnswerScope";
  import type { PermissionPreset } from "../protocol/PermissionPreset";
  import type { PermissionPresetResponse } from "../protocol/PermissionPresetResponse";

  interface Props {
    sessionId: string;
    /** The preset the conversation's detail carried, where it did. */
    initial?: PermissionPreset;
  }

  let { sessionId, initial }: Props = $props();

  const LABELS: Record<PermissionPreset, string> = {
    workspace: "Workspace",
    read_only: "Read-only",
    unrestricted: "Unrestricted",
  };

  let preset = $state<PermissionPreset | null>(null);
  let selected = $state<PermissionPreset>("workspace");
  let pending = $state<Extract<PermissionPresetResponse, { status: "confirmation_required" }> | null>(null);
  let error = $state<string | null>(null);

  function settle(response: PermissionPresetResponse): void {
    if (response.status === "current") {
      preset = response.preset;
      selected = response.preset;
      pending = null;
    } else if (response.status === "confirmation_required") {
      pending = response;
    }
  }

  $effect(() => {
    const id = sessionId;
    pending = null;
    error = null;
    if (initial) {
      preset = initial;
      selected = initial;
    }
    getPermissionPreset(id)
      .then((response) => { if (id === sessionId) settle(response); })
      // The detail's preset stands until a read succeeds; a switch reports
      // its own failure.
      .catch((err: unknown) => { console.warn("Could not read the session's preset:", err); });
  });

  async function request(next: PermissionPreset, answer?: AnswerScope): Promise<void> {
    error = null;
    try {
      settle(await switchPermissionPreset(sessionId, { preset: next, ...(answer ? { answer } : {}) }));
    } catch (err) {
      selected = preset ?? selected;
      error = err instanceof Error ? err.message : "Could not switch the preset.";
      throw err;
    }
  }

  const confirmation: QuestionAnswer = {
    allow: (scope) => request(pending!.preset, scope),
    deny: async () => {
      pending = null;
      selected = preset ?? selected;
    },
  };
</script>

<label class="preset">
  <span class="preset-label">Preset</span>
  <select
    aria-label="Permission preset"
    bind:value={selected}
    disabled={preset === null || pending !== null}
    onchange={() => { void request(selected).catch(() => {}); }}
  >
    {#each Object.entries(LABELS) as [value, label] (value)}
      <option {value}>{label}</option>
    {/each}
  </select>
</label>
{#if error}<p class="preset-error" role="alert">{error}</p>{/if}
{#if pending}
  <div class="preset-question">
    <ApprovalCard
      approval={{
        subject: pending.subject,
        offered: pending.offered,
        prompt: "Unrestricted asks nothing and runs this session's commands without the sandbox. The session's grants still decide which tools it may call.",
        tool_name: null,
        tool_arguments: null,
      }}
      answer={confirmation}
    />
  </div>
{/if}

<style>
  .preset {
    display: flex;
    align-items: center;
    gap: 6px;
    color: var(--ink-soft);
    font-family: var(--font-mono);
    font-size: .72rem;
  }

  select {
    background: var(--paper);
    border: 1px solid var(--rule-soft);
    color: var(--ink);
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: 11px;
    line-height: 1.4;
    letter-spacing: 0.08em;
    padding: 3px 6px;
  }

  .preset-error {
    margin: 0;
    color: var(--error);
    font-family: var(--font-mono);
    font-size: 11px;
  }

  .preset-question {
    position: absolute;
    z-index: 2;
    left: 0;
    right: 0;
    top: 100%;
    background: var(--paper);
  }
</style>
