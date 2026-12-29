<!--
  The way back from a no: on a call that was refused what it asked for, or
  whose question ran out, the person can allow it after all. The question is
  put again as it was, and the agent is told once it is allowed.
-->
<script lang="ts">
  import ApprovalCard from "./ApprovalCard.svelte";
  import type { ApprovalSummary } from "../protocol/ApprovalSummary";

  interface Props {
    question: ApprovalSummary | undefined;
    onAllowed: () => void;
  }

  let { question, onAllowed }: Props = $props();

  let open = $state(false);
  let allowed = $state(false);
  const forSchedule = $derived(
    question != null && (question.schedule_id != null || question.subject.kind === "schedule_needs"),
  );
</script>

{#if allowed}
  <p class="allowed" role="status">
    {forSchedule ? "Allowed for later runs of this schedule." : "Allowed. The agent has been told and can go on."}
  </p>
{:else if question && open}
  <div class="again">
    <ApprovalCard
      approval={{ ...question, approval_id: question.id }}
      refused
      onAnswered={() => { allowed = true; onAllowed(); }}
    />
    <button type="button" class="text-btn" onclick={() => { open = false; }}>Leave it refused</button>
  </div>
{:else if question}
  <button type="button" class="btn small" onclick={() => { open = true; }}>Allow after all</button>
{/if}

<style>
  .again {
    display: grid;
    justify-items: start;
    gap: var(--space-2);
  }

  .again :global(.approval-card) {
    width: 100%;
  }

  .allowed {
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }
</style>
