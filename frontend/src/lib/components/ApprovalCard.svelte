<!--
  A question waiting on the person: what the agent wants to do, the call it
  would make, and the answers on offer. It lies over the foot of the
  conversation, above the composer, so it arrives and leaves without moving
  what is being read; the composer and its Stop stay usable beneath it.

  The question arrives with the answers it offers (`approval.offered`), and
  the card shows exactly those: one allowing answer per offered scope, and
  the refusal. Which scopes a kind of question offers is decided where the
  question is defined (`swage-protocol`, client/question.rs), never here.

  Where the agent asks the person to do something themselves in its browser,
  the card takes them to the page. The question is answered as they leave it.

  A question a session owns rather than a turn (confirming a switch of the
  session's permissions) is shown and answered by the same card.
-->
<script lang="ts">
  import { approvePendingAction, rejectPendingAction } from "../api/operator";
  import type { AnswerScope } from "../protocol/AnswerScope";
  import type { PendingApproval } from "../stores/streaming";
  import { takeSessionPage } from "../browser-page";
  import { allowLabel, refuseLabel } from "../question-words";
  import QuestionArguments from "./QuestionArguments.svelte";

  interface Props {
    approval: Pick<PendingApproval, "subject" | "offered" | "prompt" | "tool_name" | "tool_arguments">
      & Partial<PendingApproval>;
    onNavigate?: (path: string) => void;
  }

  let { approval, onNavigate }: Props = $props();

  let busy = $state<AnswerScope | "deny" | null>(null);
  let error = $state<string | null>(null);

  async function allow(scope: AnswerScope): Promise<void> {
    const { subject } = approval;
    if (subject.kind === "sign_in") {
      await decide(scope, async () => onNavigate?.(await takeSessionPage(subject.session_id, subject.site)));
      return;
    }
    await decide(scope, () => approvePendingAction(approval.approval_id!, "approval card", scope));
  }

  async function deny(): Promise<void> {
    await decide("deny", () => rejectPendingAction(approval.approval_id!, "denied by the user"));
  }

  async function decide(
    action: AnswerScope | "deny",
    send: () => Promise<void>,
  ): Promise<void> {
    busy = action;
    error = null;
    try {
      await send();
    } catch (err) {
      error = err instanceof Error ? err.message : "Your answer did not reach the gateway. Try again.";
    } finally {
      busy = null;
    }
  }

  const SUBJECT_WORDS: Record<PendingApproval["subject"]["kind"], string> = {
    tool_call: "Tool call",
    skill: "Skill",
    location: "Folder access",
    site: "Website",
    secret: "Secret",
    resource: "Access",
    unsandboxed: "Outside the sandbox",
    sign_in: "For you to do",
    unrestricted: "Permissions",
  };
  const subjectLabel = $derived(
    (approval.subject.kind === "sign_in" ? null : approval.tool_name) ?? SUBJECT_WORDS[approval.subject.kind],
  );
</script>

<div class="approval-card float" role="dialog" aria-label="Approval required">
  <div class="tape" aria-hidden="true"></div>
  <div class="body">
    <header class="head">
      <span class="eyebrow head-label">Waiting for your answer</span>
      <span class="tag head-badge">{subjectLabel}</span>
    </header>
    <p class="body-text">{approval.prompt}</p>
    {#if approval.subject.kind === "skill"}
      <p class="skill-version">{approval.subject.directory} · Version {approval.subject.digest.slice(0, 12)}</p>
    {/if}
    {#if approval.subject.kind !== "sign_in"}
      <div class="arguments"><QuestionArguments args={approval.tool_arguments} /></div>
    {/if}

    {#if error}
      <p class="approval-error" role="alert">{error}</p>
    {/if}

    <div class="actions">
      {#each approval.offered as scope, index (scope)}
        <button
          type="button"
          class="btn"
          class:primary={index === 0}
          class:reactive={index === 0}
          onclick={() => allow(scope)}
          disabled={busy !== null}
        >
          {busy === scope ? (approval.subject.kind === "sign_in" ? "Opening…" : "Allowing…") : allowLabel(approval.subject, scope)}
        </button>
      {/each}

      <button
        type="button"
        class="btn danger deny"
        onclick={deny}
        disabled={busy !== null}
      >
        {refuseLabel(approval.subject, busy === "deny")}
      </button>
    </div>
  </div>
</div>

<style>
  .approval-card {
    display: grid;
    grid-template-columns: 0.6rem minmax(0, 1fr);
    max-width: 50rem;
    margin: 0 auto;
    border-color: color-mix(in srgb, var(--warning) 55%, transparent);
    animation: arrive 0.45s var(--ease-spring) both;
  }

  @keyframes arrive {
    from {
      opacity: 0;
      translate: 0 0.6rem;
    }
  }

  /* Hazard tape down the edge: the card is marked by pattern as well as colour. */
  .tape {
    background: repeating-linear-gradient(-45deg, var(--warning) 0 4px, transparent 4px 8px);
  }

  .body {
    min-width: 0;
    padding: 0.7rem 0.9rem 0.8rem;
  }

  .head {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    margin-bottom: var(--space-1);
  }

  .head-label {
    color: var(--warning);
  }

  .body-text {
    font-size: var(--font-body-lg);
    font-weight: 500;
    line-height: 1.35;
    overflow-wrap: anywhere;
    white-space: pre-line;
  }

  .skill-version {
    overflow-wrap: anywhere;
    font-size: var(--font-body-sm);
  }

  .arguments {
    margin-top: var(--space-2);
  }

  .arguments:empty {
    display: none;
  }

  .approval-error {
    margin-top: var(--space-2);
    color: var(--error);
    font-size: var(--font-body-sm);
  }

  .actions {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2) 0.7rem;
    margin-top: var(--space-3);
  }

  .deny {
    margin-left: auto;
  }
</style>
