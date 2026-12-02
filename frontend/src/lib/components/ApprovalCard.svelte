<!--
  Approval card — shown above the message input while a turn is gated on a
  question to the person, with the arguments of the call it asks about. The
  input and its Stop stay usable beside it.

  The question arrives with the answers it offers (`approval.offered`), and
  the card shows exactly those: one allowing answer per offered scope, and
  the refusal. Which scopes a kind of question offers is decided where the
  question is defined (`swage-protocol`, client/question.rs), never here.

  A question asked outside a turn — confirming a switch of the session's
  preset — is shown by the same card, with `answer` carrying the decision to
  whoever asked it.
-->
<script module lang="ts">
  import type { AnswerScope as Scope } from "../protocol/AnswerScope";

  /** Where the card's decision goes. */
  export interface QuestionAnswer {
    allow: (scope: Scope) => Promise<void>;
    deny: () => Promise<void>;
  }
</script>

<script lang="ts">
  import { approvePendingAction, rejectPendingAction } from "../api/operator";
  import type { AnswerScope } from "../protocol/AnswerScope";
  import type { PendingApproval } from "../stores/streaming";
  import { allowLabel } from "../question-words";
  import QuestionArguments from "./QuestionArguments.svelte";

  interface Props {
    approval: Pick<PendingApproval, "subject" | "offered" | "prompt" | "tool_name" | "tool_arguments">
      & Partial<PendingApproval>;
    answer?: QuestionAnswer;
  }

  let { approval, answer }: Props = $props();

  const turnAnswer: QuestionAnswer = {
    allow: (scope) => approvePendingAction(approval.approval_id!, "approval card", scope),
    deny: () => rejectPendingAction(approval.approval_id!, "denied by the user"),
  };

  let busy = $state<AnswerScope | "deny" | null>(null);
  let error = $state<string | null>(null);

  async function allow(scope: AnswerScope): Promise<void> {
    await decide(scope, () => (answer ?? turnAnswer).allow(scope));
  }

  async function deny(): Promise<void> {
    await decide("deny", () => (answer ?? turnAnswer).deny());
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
      error = err instanceof Error ? err.message : "Approval decision failed.";
    } finally {
      busy = null;
    }
  }

  const subjectLabel = $derived(approval.tool_name ?? approval.subject.kind);
</script>

<div class="approval-card" role="dialog" aria-label="Approval required">
  <header class="head">
    <span class="head-label">Approval required</span>
    <span class="head-badge">{subjectLabel}</span>
  </header>
  <p class="body-text">{approval.prompt}</p>
  <div class="arguments"><QuestionArguments args={approval.tool_arguments} /></div>

  {#if error}
    <p class="approval-error" role="alert">{error}</p>
  {/if}

  <div class="actions">
    {#each approval.offered as scope, index (scope)}
      <button
        type="button"
        class="btn"
        class:primary={index === 0}
        onclick={() => allow(scope)}
        disabled={busy !== null}
      >
        {busy === scope ? "Allowing…" : allowLabel(approval.subject, scope)}
      </button>
    {/each}

    <button
      type="button"
      class="btn danger"
      onclick={deny}
      disabled={busy !== null}
    >
      {busy === "deny" ? "Denying…" : "Deny"}
    </button>
  </div>
</div>

<style>
  /*
    Sits flush with the conversation pane edges so the input slot it replaces
    stays the same size.
  */
  .approval-card {
    margin: 12px 22px 18px;
    border: var(--border-strong);
    background: var(--paper);
    display: flex;
    flex-direction: column;
    gap: 10px;
    position: relative;
    isolation: isolate;
  }

  /* No riso offset shadow: the card already carries an ink header band and a
     2px ink frame, which is enough emphasis. Spending the orange-offset
     currency here too means it stops singling out the single active selection
     / primary action it was designed for (UI audit f-18). */

  .head {
    display: flex;
    justify-content: space-between;
    align-items: center;
    padding: 8px 14px;
    background: var(--ink);
    color: var(--paper);
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: 11px;
    line-height: 1;
    letter-spacing: 0.18em;
    text-transform: uppercase;
  }

  .head-badge {
    padding: 2px 8px;
    background: var(--accent);
    color: var(--paper);
    border: 1px solid var(--accent);
    font-size: 10px;
    letter-spacing: 0.12em;
  }

  .body-text {
    margin: 0;
    padding: 0 14px;
    /* A question's prompt can carry a second paragraph: what the location
       it asks about holds. */
    white-space: pre-line;
    font-family: var(--font-body);
    font-size: 13px;
    line-height: 1.55;
    color: var(--ink);
  }

  .arguments {
    padding: 0 14px;
  }

  .arguments:empty {
    display: none;
  }

  .approval-error {
    margin: 0;
    padding: 8px 14px;
    background: color-mix(in srgb, var(--error) 10%, transparent);
    border-left: 3px solid var(--error);
    color: var(--error);
    font-family: var(--font-mono);
    font-weight: 500;
    font-size: var(--font-label-sm);
    letter-spacing: 0.08em;
    text-transform: uppercase;
  }

  .actions {
    display: flex;
    gap: 8px;
    padding: 10px 14px 14px;
    flex-wrap: wrap;
  }

  .btn {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 7px 14px;
    font-family: var(--font-display);
    font-size: 14px;
    line-height: 1;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    background: var(--paper);
    color: var(--ink);
    border: 1px solid var(--ink);
    cursor: pointer;
  }

  .btn:hover:not(:disabled) {
    background: var(--ink);
    color: var(--paper);
  }

  .btn:disabled {
    opacity: 0.55;
    cursor: not-allowed;
  }

  .btn.primary {
    background: var(--accent);
    color: var(--paper);
    border-color: var(--accent);
  }

  .btn.primary:hover:not(:disabled) {
    background: var(--ink);
    color: var(--paper);
    border-color: var(--ink);
  }

  .btn.danger {
    color: var(--ink-orange);
    border-color: var(--accent);
  }

  .btn.danger:hover:not(:disabled) {
    background: var(--accent);
    color: var(--paper);
    border-color: var(--accent);
  }
</style>
