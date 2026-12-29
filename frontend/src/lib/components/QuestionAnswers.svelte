<!--
  The answers to a question: one yes, whom the yes is for, and one no. The
  question arrives with the scopes a yes may have, the plain one first, so
  that one is chosen until the person picks another; where there is only one,
  it is said beside the button unless it is this once. A yes for longer than
  this once says beneath what it allows, which is more than the call shown.
  The conversation's card and Activity both answer with these.
-->
<script lang="ts">
  import type { AnswerScope } from "../protocol/AnswerScope";
  import type { QuestionSubject } from "../protocol/QuestionSubject";
  import { answerWords, reachWords, standingYesWords } from "../question-words";

  interface Props {
    subject: QuestionSubject;
    offered: AnswerScope[];
    /** True when the question comes from a plugin's reply control rather than a turn. */
    forAction?: boolean;
    /** The answer on its way, which holds both buttons. */
    busy?: "allow" | "deny" | null;
    disabled?: boolean;
    small?: boolean;
    onAllow: (scope: AnswerScope) => void;
    /** Absent where the question was already refused. */
    onDeny?: () => void;
  }

  let { subject, offered, forAction = false, busy = null, disabled = false, small = false, onAllow, onDeny }: Props = $props();

  let chosen = $state<AnswerScope | null>(null);
  const scope = $derived(chosen !== null && offered.includes(chosen) ? chosen : offered[0]);
  const words = $derived(answerWords(subject));
  const standing = $derived(scope ? standingYesWords(subject, scope, forAction) : null);
  const id = $props.id();
  const held = $derived(disabled || busy !== null);
</script>

<div class="answers">
  {#if scope}
    <button
      type="button"
      class={["btn", "primary", "reactive", small && "small"]}
      aria-describedby={standing ? `${id}-standing` : undefined}
      onclick={() => onAllow(scope)}
      disabled={held}
    >{busy === "allow" ? words.allowing : words.allow}</button>
  {/if}
  {#if offered.length > 1}
    <label class="reach">
      <span class="sr-only">How far your yes reaches</span>
      <select class="input" value={scope} disabled={held} onchange={(event) => { chosen = event.currentTarget.value as AnswerScope; }}>
        {#each offered as option (option)}
          <option value={option}>{reachWords(option, subject, forAction)}</option>
        {/each}
      </select>
    </label>
  {:else if scope && scope !== "once"}
    <span class="only">{reachWords(scope, subject, forAction)}</span>
  {/if}
  {#if onDeny}
    <button
      type="button"
      class={["btn", "danger", "deny", small && "small"]}
      onclick={onDeny}
      disabled={held}
    >{busy === "deny" ? words.denying : words.deny}</button>
  {/if}
  {#if standing}<p class="standing" id={`${id}-standing`} aria-live="polite">{standing}</p>{/if}
</div>

<style>
  .answers {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2) 0.7rem;
  }

  .reach select {
    width: auto;
    min-height: 1.75rem;
    padding-block: 0.15rem;
    font-size: var(--font-body-sm);
  }

  .only {
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  .standing {
    flex-basis: 100%;
    margin: 0;
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
    overflow-wrap: anywhere;
  }

  .deny {
    margin-left: auto;
  }
</style>
