<!--
  The session's permission preset, shown where the session is and switched
  from here in one step. A switch to unrestricted waits on a question the
  gateway keeps for the session, answered through the same question card
  every other question uses; the gateway says when the person has already
  chosen not to be asked again. A switch or an answer given anywhere else
  reaches the control through the gateway's session signal.
-->
<script lang="ts">
  import { untrack } from "svelte";
  import ApprovalCard from "./ApprovalCard.svelte";
  import { getPermissionPreset, switchPermissionPreset } from "../protocol/client";
  import { openSharedWorkSurfaceChannel, type WorkSurfaceChannel } from "../api/work-surface";
  import { choiceFrom, choicesOffered, choiceValue, type PermissionChoice } from "../permission-choice";
  import type { PermissionPreset } from "../protocol/PermissionPreset";
  import type { PermissionPresetResponse } from "../protocol/PermissionPresetResponse";

  interface Props {
    sessionId: string;
    /** How the conversation's detail said it runs, where it did. */
    initial?: PermissionChoice;
    /** The gateway's session signal; the shared one unless a test supplies its own. */
    openChannel?: () => WorkSurfaceChannel;
  }

  let { sessionId, initial, openChannel = openSharedWorkSurfaceChannel }: Props = $props();

  const LABELS: Record<PermissionPreset, string> = {
    workspace: "Workspace",
    takes_what_it_needs: "Gets what it needs",
    unrestricted_but_asks: "No limits, but the list asks",
    unrestricted: "Unrestricted",
  };
  function label({ preset, ask_before_changes }: PermissionChoice): string {
    return ask_before_changes ? `${LABELS[preset]}, asks before changes` : LABELS[preset];
  }

  let choice = $state<PermissionChoice | null>(null);
  let pending = $state<Extract<PermissionPresetResponse, { status: "confirmation_required" }> | null>(null);
  let error = $state<string | null>(null);

  function settle(response: PermissionPresetResponse): void {
    if (response.status === "current") {
      choice = { preset: response.preset, ask_before_changes: response.ask_before_changes };
      pending = null;
    } else if (response.status === "confirmation_required") {
      choice = { preset: response.current_preset, ask_before_changes: response.current_ask_before_changes };
      pending = response;
    }
  }

  let activeSessionId: string | null = null;
  let responseVersion = 0;
  let switching = false;
  let refreshAfterSwitch = false;

  function isCurrent(id: string, version: number): boolean {
    return id === activeSessionId && version === responseVersion;
  }

  function reread(id: string): void {
    if (id !== activeSessionId) return;
    // Signals can arrive while a switch is being committed. Read after
    // settling the latest selection so an earlier snapshot cannot replace it.
    if (switching) {
      refreshAfterSwitch = true;
      return;
    }
    const version = ++responseVersion;
    getPermissionPreset(id)
      .then((response) => { if (isCurrent(id, version)) settle(response); })
      .catch((err: unknown) => {
        if (isCurrent(id, version)) console.warn("Could not read the session's preset:", err);
      });
  }

  $effect(() => {
    const id = sessionId;
    const seed = untrack(() => initial);
    activeSessionId = id;
    choice = seed ?? null;
    pending = null;
    error = null;
    switching = false;
    refreshAfterSwitch = false;
    reread(id);
    const channel = openChannel();
    channel.onSignal((event) => {
      if ((event.type === "session_updated" && event.session_id === id) || event.type === "lagged") {
        reread(id);
      }
    });
    channel.onReconnect(() => reread(id));
    return () => {
      activeSessionId = null;
      responseVersion++;
      channel.close();
    };
  });

  async function request(next: PermissionChoice): Promise<void> {
    const id = activeSessionId;
    if (id === null) return;
    const version = ++responseVersion;
    switching = true;
    error = null;
    try {
      const response = await switchPermissionPreset(id, next);
      if (isCurrent(id, version)) settle(response);
    } catch (err) {
      if (isCurrent(id, version)) {
        error = err instanceof Error ? err.message : "Could not switch the preset.";
        refreshAfterSwitch = true;
      }
    } finally {
      if (isCurrent(id, version)) {
        switching = false;
        if (refreshAfterSwitch) {
          refreshAfterSwitch = false;
          reread(id);
        }
      }
    }
  }
</script>

<label class="preset" title="What this session may read and change without asking you first">
  <span class="preset-label">Permissions</span>
  <select
    class="input"
    aria-label="Permission preset"
    value={choice ? choiceValue(choice) : "workspace"}
    disabled={choice === null || pending !== null}
    onchange={(event) => {
      const control = event.currentTarget;
      const next = choiceFrom(control.value);
      control.value = choice ? choiceValue(choice) : "workspace";
      void request(next);
    }}
  >
    {#each choicesOffered(choice) as offered (choiceValue(offered))}
      <option value={choiceValue(offered)}>{label(offered)}</option>
    {/each}
  </select>
</label>
{#if error}<p class="preset-error" role="alert">{error}</p>{/if}
{#if pending}
  <div class="preset-question">
    <ApprovalCard
      approval={{
        approval_id: pending.approval_id,
        subject: pending.subject,
        offered: pending.offered,
        prompt: pending.prompt,
        tool_name: null,
        tool_arguments: null,
      }}
    />
  </div>
{/if}

<style>
  .preset {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  select {
    width: auto;
    min-height: 1.75rem;
    padding-block: 0.15rem;
    font-size: var(--font-label-md);
  }

  .preset-error {
    color: var(--error);
    font-size: var(--font-label-md);
  }

  /* The question a switch to unrestricted waits on hangs below the header. */
  .preset-question {
    position: absolute;
    z-index: 15;
    left: 0;
    right: 0;
    top: 100%;
  }

  @media (max-width: 640px) {
    .preset-label {
      display: none;
    }
  }
</style>
