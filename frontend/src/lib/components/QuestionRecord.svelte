<script lang="ts">
  import type { AgentQuestion } from "../protocol/AgentQuestion";

  let { question }: { question: AgentQuestion } = $props();
  const result = $derived(question.progress);
  const wording = $derived(result.status === "answered" ? result.wording : question.wording);
</script>

<details>
  <summary>{wording.question} · {result.status === "answered" ? "Answered" : "Not answered"}</summary>
  {#each wording.suggestions as choice}
    <p>{choice.label} — {choice.explanation}</p>
  {/each}
  {#if result.status === "answered"}
    {@const answer = result.answer}
    <p><strong>Your answer</strong></p>
    <p>{answer.kind === "choices" ? answer.indices.map(i => wording.suggestions[i].label).join(", ")
      : answer.kind === "text" ? answer.text : "Left to the agent’s judgement"}</p>
    {#if result.revision !== question.revision}<p>The agent changed the question as you answered.</p>{/if}
  {/if}
</details>

<style>
  details { margin-block: var(--space-2); border-left: var(--border); padding-inline-start: var(--space-3); overflow-wrap: anywhere; }
  summary { cursor: pointer; color: var(--accent-text); }
  p { white-space: pre-wrap; }
</style>
