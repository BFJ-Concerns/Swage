<!--
  A question waiting on the person: what would change, in the words the
  gateway put it with, and the answers on offer. The call as the agent made it
  is one step away. It lies over the foot of the
  conversation, above the composer, so it arrives and leaves without moving
  what is being read; the composer and its Stop stay usable beneath it.

  The question arrives with the answers it offers (`approval.offered`), and
  the card shows exactly those (QuestionAnswers). Which scopes a kind of
  question offers is decided where the question is defined (`swage-protocol`,
  client/question.rs), never here.

  Where the question was refused, or ran out, the same card lets the person
  allow it after all (`refused`), and has no refusal to give again.

  Where the agent asks the person to do something themselves in its browser,
  the card takes them to the page. The question is answered as they leave it.

  A question a session owns rather than a turn (confirming a switch of the
  session's permissions) is shown and answered by the same card.
-->
<script lang="ts">
  import { approvePendingAction, rejectPendingAction, type ApprovalChoice } from "../api/operator";
  import type { AnswerScope } from "../protocol/AnswerScope";
  import type { PendingApproval } from "../stores/streaming";
  import { takeSessionPage } from "../browser-page";
  import QuestionAnswers from "./QuestionAnswers.svelte";
  import QuestionArguments from "./QuestionArguments.svelte";

  interface Props {
    approval: Pick<PendingApproval, "subject" | "offered" | "prompt"> & Partial<PendingApproval>;
    /** The question was refused, or ended with no answer. */
    refused?: boolean;
    /** Told once an answer was taken. */
    onAnswered?: (scope?: AnswerScope) => void;
    onNavigate?: (path: string) => void;
  }

  let { approval, refused = false, onAnswered, onNavigate }: Props = $props();

  let busy = $state<"allow" | "deny" | null>(null);
  let error = $state<string | null>(null);

  async function allow(...choice: ApprovalChoice): Promise<void> {
    const { subject } = approval;
    if (subject.kind === "sign_in") {
      await decide("allow", async () => onNavigate?.(await takeSessionPage(subject.session_id, subject.site)));
      return;
    }
    const [scope, ...selection] = choice;
    await decide("allow", () => refused
      ? approvePendingAction(approval.approval_id!, "approval card", scope, true, ...selection)
      : approvePendingAction(approval.approval_id!, "approval card", ...choice), scope);
  }

  async function deny(): Promise<void> {
    await decide("deny", () => rejectPendingAction(approval.approval_id!, "denied by the user"));
  }

  async function decide(
    action: "allow" | "deny",
    send: () => Promise<void>,
    scope?: AnswerScope,
  ): Promise<void> {
    busy = action;
    error = null;
    try {
      await send();
      onAnswered?.(scope);
    } catch (err) {
      error = err instanceof Error ? err.message : "Your answer did not reach the gateway. Try again.";
    } finally {
      busy = null;
    }
  }

  const goesBackAt = $derived(
    approval.subject.kind === "keep_change" && approval.timeout_at
      ? new Date(approval.timeout_at).toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" })
      : null,
  );
  // The first line is the question; what follows it is what it is about.
  const lines = $derived(approval.prompt.split("\n"));
  const detail = $derived(lines.slice(1).join("\n").trim());
  const hasCall = $derived(
    approval.subject.kind !== "sign_in" && (approval.tool_arguments != null || approval.tool_name != null),
  );
</script>

<div class="approval-card float" role="dialog" aria-label={refused ? "Allow after all" : "Your answer is needed"}>
  <div class="tape" aria-hidden="true"></div>
  <div class="body">
    <header class="head">
      <span class="eyebrow head-label">{refused ? "You did not allow this" : "Waiting for your answer"}</span>
      {#if goesBackAt}<span class="tag">Goes back at {goesBackAt}</span>{/if}
    </header>
    <p class="body-text">{lines[0]}</p>
    {#if detail}<p class="detail">{detail}</p>{/if}
    {#if approval.subject.kind === "skill"}
      <p class="skill-directory">{approval.subject.directory}</p>
    {/if}
    {#if hasCall}
      <details class="call">
        <summary>The call{approval.tool_name ? `: ${approval.tool_name}` : ""}</summary>
        <QuestionArguments args={approval.tool_arguments} />
      </details>
    {/if}

    {#if error}
      <p class="approval-error" role="alert">{error}</p>
    {/if}

    <div class="actions">
      <QuestionAnswers
        subject={approval.subject}
        alternatives={approval.alternatives}
        offered={approval.offered}
        use={approval.for_action || "reply_action" in approval ? "action"
          : refused || !approval.turn_id ? "resumption" : "turn"}
        {busy}
        onAllow={allow}
        onDeny={refused ? undefined : deny}
      />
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
    white-space: pre-wrap;
  }

  .skill-directory {
    overflow-wrap: anywhere;
    font-size: var(--font-body-sm);
  }

  .detail {
    max-height: 12rem;
    margin-top: var(--space-1);
    overflow-y: auto;
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  .call {
    margin-top: var(--space-2);
    font-size: var(--font-body-sm);
  }

  .call summary {
    color: var(--ink-mute);
    cursor: pointer;
  }

  .approval-error {
    margin-top: var(--space-2);
    color: var(--error);
    font-size: var(--font-body-sm);
  }

  .actions {
    margin-top: var(--space-3);
  }
</style>
