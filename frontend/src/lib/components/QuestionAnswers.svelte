<!--
  The answers to a question: one yes, whom the yes is for, and one no. The
  question arrives with the scopes a yes may have, the plain one first, so
  that one is chosen until the person picks another; where there is only one,
  it is said beside the button unless it is this once. A yes for longer than
  this once says what it allows. Only a remembered answer can cover an
  alternative to what was asked.
  The conversation's card and Activity both answer with these.
-->
<script lang="ts">
  import type { ApprovalChoice } from "../api/operator";
  import type { AnswerScope } from "../protocol/AnswerScope";
  import type { QuestionSubject } from "../protocol/QuestionSubject";
  import { allowedWords, answerWords, exactWords, reachWords, standingYesWords } from "../question-words";

  interface Props {
    subject: QuestionSubject;
    alternatives?: QuestionSubject[];
    offered: AnswerScope[];
    /** True when the question comes from a plugin's reply control rather than a turn. */
    forAction?: boolean;
    /** The answer on its way, which holds both buttons. */
    busy?: "allow" | "deny" | null;
    disabled?: boolean;
    small?: boolean;
    onAllow: (...choice: ApprovalChoice) => void;
    /** Absent where the question was already refused. */
    onDeny?: () => void;
  }

  let { subject, alternatives = [], offered, forAction = false, busy = null, disabled = false, small = false, onAllow, onDeny }: Props = $props();

  let chosen = $state<AnswerScope | null>(null);
  let selected = $state<number>();
  const scope = $derived(chosen !== null && offered.includes(chosen) ? chosen : offered[0]);
  const hasChoice = $derived(alternatives.length > 0 && offered.some(option => option !== "once"));
  const alternative = $derived(scope !== "once" && selected != null && alternatives[selected] ? selected : undefined);
  const choice: ApprovalChoice = $derived(alternative == null ? [scope] : [scope, alternative]);
  const words = $derived(answerWords(subject));
  const allows = $derived(alternative == null ? subject : alternatives[alternative]);
  const standing = $derived(scope === "once" && hasChoice
    ? "“Just this once” covers only what was requested. To allow more, choose where to remember your answer."
    : scope && standingYesWords(allows, scope, forAction));
  const id = $props.id();
  const held = $derived(disabled || busy !== null);

  function chooseScope(value: AnswerScope): void {
    chosen = value;
    if (value === "once") selected = undefined;
  }
</script>

{#snippet reach()}
  {#if offered.length > 1}
    <label class="reach">
      <span class:sr-only={!hasChoice}>How far your yes reaches</span>
      <select class="input" value={scope} disabled={held} onchange={(event) => chooseScope(event.currentTarget.value as AnswerScope)}>
        {#each offered as option (option)}
          <option value={option}>{reachWords(option, subject, forAction)}</option>
        {/each}
      </select>
    </label>
  {:else if scope && scope !== "once"}
    <span class="only">{reachWords(scope, subject, forAction)}</span>
  {/if}
{/snippet}

<div class="answers">
  {#if hasChoice}
    {@render reach()}
    <fieldset disabled={held}>
      <legend>What to allow</legend>
      <label class="check">
        <input type="radio" name={id} checked={alternative == null} onchange={() => selected = undefined} />
        {exactWords(subject)}
      </label>
      {#each alternatives as option, index (index)}
        <label class="check">
          <input type="radio" name={id} checked={alternative === index} disabled={scope === "once"} onchange={() => selected = index} />
          {allowedWords(option)}
        </label>
      {/each}
    </fieldset>
  {/if}
  {#if scope}
    <button
      type="button"
      class={["btn", "primary", "reactive", small && "small"]}
      aria-describedby={standing ? `${id}-standing` : undefined}
      onclick={() => onAllow(...choice)}
      disabled={held}
    >{busy === "allow" ? words.allowing : words.allow}</button>
  {/if}
  {#if !hasChoice}{@render reach()}{/if}
  {#if onDeny}
    <button
      type="button"
      class={["btn", "danger", "deny", small && "small"]}
      onclick={onDeny}
      disabled={held}
    >{busy === "deny" ? words.denying : words.deny}</button>
  {/if}
  {#if standing}
    <!-- The alternative's full description is already visible on its radio. -->
    <p class="standing" class:sr-only={alternative != null} id={`${id}-standing`} aria-live="polite">{standing}</p>
  {/if}
</div>

<style>
  .answers {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2) 0.7rem;
  }

  fieldset {
    display: grid;
    flex-basis: 100%;
    min-width: 0;
    border: 0;
    gap: var(--space-2);
    overflow-wrap: anywhere;
    font-size: var(--font-body-sm);
  }

  legend {
    padding-bottom: var(--space-1);
  }

  .check:has(input:disabled) {
    color: var(--ink-mute);
    cursor: default;
  }

  .reach {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2);
    font-size: var(--font-body-sm);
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
    white-space: pre-wrap;
  }

  .deny {
    margin-left: auto;
  }
</style>
