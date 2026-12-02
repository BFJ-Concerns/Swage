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
  import type { PermissionPreset } from "../protocol/PermissionPreset";
  import type { PermissionPresetResponse } from "../protocol/PermissionPresetResponse";

  interface Props {
    sessionId: string;
    /** The preset the conversation's detail carried, where it did. */
    initial?: PermissionPreset;
    /** The gateway's session signal; the shared one unless a test supplies its own. */
    openChannel?: () => WorkSurfaceChannel;
  }

  let { sessionId, initial, openChannel = openSharedWorkSurfaceChannel }: Props = $props();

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
    preset = seed ?? null;
    selected = seed ?? "workspace";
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

  async function request(next: PermissionPreset): Promise<void> {
    const id = activeSessionId;
    if (id === null) return;
    const version = ++responseVersion;
    switching = true;
    error = null;
    try {
      const response = await switchPermissionPreset(id, { preset: next });
      if (isCurrent(id, version)) settle(response);
    } catch (err) {
      if (isCurrent(id, version)) {
        selected = preset ?? selected;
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

<label class="preset">
  <span class="preset-label">Preset</span>
  <select
    aria-label="Permission preset"
    bind:value={selected}
    disabled={preset === null || pending !== null}
    onchange={() => { void request(selected); }}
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
        approval_id: pending.approval_id,
        subject: pending.subject,
        offered: pending.offered,
        prompt: "Unrestricted asks nothing and runs this session's commands without the sandbox. The session's grants still decide which tools it may call.",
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
