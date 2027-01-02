<script lang="ts">
  import { fromStore } from "svelte/store";
  import { drafts, draftOf, prepareSentDraft } from "../stores/drafts";
  import type { AgentQuestion } from "../protocol/AgentQuestion";
  import type { PersonAnswer } from "../protocol/PersonAnswer";
  import { respondToAgentQuestion } from "../protocol/client";
  import { questionDraft, writeAnswer } from "../stores/question-drafts";

  interface Props {
    question: AgentQuestion;
    refresh: () => void;
    besideComposer?: boolean;
  }
  let { question, refresh, besideComposer = false }: Props = $props();
  const held = fromStore(drafts);
  const message = $derived.by(() => {
    if (!besideComposer) return "";
    const current = draftOf(held.current, question.session_id);
    return current.pictures.length || current.retry || !current.text.trim() ? "" : current.text;
  });
  const group = $props.id();
  const draft = $derived(questionDraft(question.id));
  const text = $derived(draft?.text ?? "");
  // Positions belong to the wording on which the selection was made.
  const indices = $derived(draft?.revision === question.revision ? draft.indices : []);
  const wording = $derived(question.wording);
  let beginning: Promise<void> | null = null;
  let busy = $state(false);
  let error = $state("");

  function edit(text: string, indices: number[]) {
    const { id, revision } = question;
    writeAnswer(id, { text, indices, revision });
    if (!beginning && !question.drafting) {
      beginning = respondToAgentQuestion(id, { action: "begin", revision })
        .then(() => { error = ""; refresh(); })
        .catch(() => { error = "Your draft is here, but the agent may still move on. Check the connection."; })
        .finally(() => { beginning = null; });
    }
  }

  function choose(index: number) {
    const next = !wording.multiple ? [index] : indices.includes(index)
      ? indices.filter(i => i !== index) : [...indices, index];
    edit(text, next);
  }

  async function finish(answer?: PersonAnswer, sentMessage?: string) {
    if (busy) return;
    const { id, revision, session_id } = question;
    busy = true;
    error = "";
    try {
      await beginning;
      await respondToAgentQuestion(id, answer ? { action: "send", revision, answer } : { action: "discard", revision });
      if (sentMessage) prepareSentDraft(session_id, sentMessage, [])();
      writeAnswer(id);
      refresh();
    } catch (err) {
      error = err instanceof Error ? err.message : "Could not send your answer. Try again.";
    } finally {
      busy = false;
    }
  }

  function submit() {
    if (text.trim()) void finish({ kind: "text", text });
    else if (indices.length) void finish({ kind: "choices", indices });
  }
</script>

<form class="float" class:beside={besideComposer} onsubmit={(event) => { event.preventDefault(); submit(); }}>
  <div class="status">
    <strong>{question.waiting ? "Waiting for your answer" : question.timed_out ? "Time’s up · you can still answer" : "Optional · you can answer later while work continues"}</strong>
    {#if question.deadline}
      <span>Until {new Date(question.deadline).toLocaleString(undefined, { dateStyle: "short", timeStyle: "short" })}</span>
    {:else if question.drafting}
      <span>Answer in progress</span>
    {/if}
  </div>
  <fieldset disabled={busy}>
    <legend>{wording.question}</legend>
    {#if question.revision > 1}
      <p role="status">The agent changed this question. Check your answer before sending.</p>
    {/if}
    {#if wording.suggestions.length}
      {#if wording.multiple}<p>Choose as many as apply.</p>{/if}
      <div class="choices">
        {#each wording.suggestions as choice, i}
          <label class:chosen={indices.includes(i) && !text.trim()}>
            <input type={wording.multiple ? "checkbox" : "radio"} name={group} checked={indices.includes(i)} onchange={() => choose(i)} />
            <span>{choice.label}{#if i === 0}{" "}<small>Recommended</small>{/if}
              <span class="detail">{choice.explanation}</span>
            </span>
          </label>
        {/each}
      </div>
    {/if}
    <textarea class="input" rows="2" aria-label="Your own answer" placeholder="Write your own answer" value={text}
      oninput={event => edit(event.currentTarget.value, indices)}
      onkeydown={event => {
        if (event.key === "Enter" && !event.isComposing && (event.ctrlKey || event.metaKey)) {
          event.preventDefault();
          submit();
        }
      }}></textarea>
    {#if text.trim() && indices.length}<p>Your written answer will be sent instead of the selection.</p>{/if}
    <div class="actions">
      <button type="submit" class="btn primary" disabled={!indices.length && !text.trim()} title="Ctrl+Enter or ⌘+Enter">Send answer</button>
      {#if message && !text.trim() && !indices.length}
        <button type="button" class="btn" onclick={() => finish({ kind: "text", text: message }, message)}>Send my message as the answer</button>
      {/if}
      <button type="button" class="btn" onclick={() => finish({ kind: "use_judgement" })}>Let the agent decide</button>
      {#if draft || question.drafting}
        <button type="button" class="btn quiet" onclick={() => finish()}>Discard draft</button>
      {/if}
    </div>
  </fieldset>
  {#if error}<p class="error" role="alert">{error}</p>{/if}
</form>

<style>
  form { width: 100%; max-width: 50rem; padding: var(--space-3); overflow-wrap: anywhere; }
  /* Level with the message box under it. */
  .beside { margin: 0 auto; }
  .status, .actions { display: flex; align-items: center; gap: var(--space-2); flex-wrap: wrap; }
  .status { color: var(--accent-text); font-size: var(--font-body-sm); justify-content: space-between; }
  fieldset { padding: 0; border: 0; margin: var(--space-2) 0 0; min-width: 0; }
  legend { font-size: var(--font-body-lg); white-space: pre-wrap; }
  .choices { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(100%, 14rem), 1fr)); gap: var(--space-2); }
  label { display: flex; align-items: baseline; gap: var(--space-2); padding: var(--space-3); border: var(--border); border-radius: var(--radius); cursor: pointer; }
  .chosen, label:focus-within { border-color: var(--accent); background: var(--surface-2); }
  small { color: var(--accent-text); }
  .detail, p { display: block; color: var(--ink-soft); font-size: var(--font-body-sm); }
  .choices, textarea, .actions { margin-top: var(--space-2); }
  .error { color: var(--error); }
</style>
