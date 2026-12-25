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
  import type { SelfConfiningProgram } from "../protocol/SelfConfiningProgram";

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
    takes_what_it_needs: "Gets what it needs",
    unrestricted_but_asks: "No limits, but the list asks",
    unrestricted: "Unrestricted",
  };
  const OFFERED: PermissionPreset[] = ["workspace", "read_only", "unrestricted"];

  /** What a program that runs commands of its own holds them to, or does not. */
  const HELD_BY_PROGRAM: Record<SelfConfiningProgram, string> = {
    codex:
      "Codex holds its own commands to these limits, and they have no network unless you allow one of them out of its sandbox. A private folder you allow opens to them from your next message.",
    antigravity:
      "Swage tells Antigravity which folders its own commands can change. Antigravity's own sandbox, not Swage, decides whether they can read your private files or use the network.",
  };

  const controlId = $props.id();
  let preset = $state<PermissionPreset | null>(null);
  let program = $state<SelfConfiningProgram | null>(null);
  // Without limits there is none to hold.
  const heldByProgram = $derived(program !== null && preset !== "unrestricted" ? HELD_BY_PROGRAM[program] : null);
  let pending = $state<Extract<PermissionPresetResponse, { status: "confirmation_required" }> | null>(null);
  let error = $state<string | null>(null);

  function settle(response: PermissionPresetResponse): void {
    if (response.status === "current") {
      preset = response.preset;
      program = response.program ?? null;
      pending = null;
    } else if (response.status === "confirmation_required") {
      preset = response.current_preset;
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
    program = null;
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

<label
  class="preset"
  title={["What this session may read and change without asking you first", heldByProgram].filter(Boolean).join(". ")}
>
  <span class="preset-label">Permissions</span>
  <select
    class="input"
    aria-label="Permission preset"
    aria-describedby={heldByProgram ? `${controlId}-held` : undefined}
    value={preset ?? "workspace"}
    disabled={preset === null || pending !== null}
    onchange={(event) => {
      const control = event.currentTarget;
      const next = control.value as PermissionPreset;
      control.value = preset ?? "workspace";
      void request(next);
    }}
  >
    {#each Object.keys(LABELS) as PermissionPreset[] as value (value)}
      {#if OFFERED.includes(value) || value === preset}
        <option {value}>{LABELS[value]}</option>
      {/if}
    {/each}
  </select>
</label>
{#if heldByProgram}<p class="sr-only" id={`${controlId}-held`}>{heldByProgram}</p>{/if}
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
