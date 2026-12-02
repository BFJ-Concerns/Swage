<!--
  The controls installed plugins draw on one assistant reply. A control with a
  text label opens a short form for the optional text before it runs; one
  without runs when pressed. The plugin's answer, or why it failed, is shown
  beside the controls. A reply that streamed into this view has no recorded
  id yet; its controls are drawn at once and address the reply the gateway
  recorded for its turn, looked up on first use.
-->
<script lang="ts">
  import { invokeReplyControl, type AvailableReplyControl } from "../api/plugins";
  import { getConversation, getThread } from "../api/conversations";

  interface Props {
    conversationId: string;
    /** The reply's recorded id; absent on a reply that streamed in here. */
    messageId?: string;
    /** The turn that produced the reply, to find its recorded id. */
    turnId?: string | null;
    /** The thread the reply belongs to, when the view knows it; otherwise
     * the conversation's own thread is read. */
    threadId?: string | null;
    controls: AvailableReplyControl[];
  }

  let { conversationId, messageId, turnId, threadId, controls }: Props = $props();
  let recordedId = $state<string | null>(null);

  /** The reply's recorded id: given, or the thread's reply for its turn. */
  async function replyId(): Promise<string> {
    const known = messageId ?? recordedId;
    if (known) return known;
    if (!turnId) throw new Error("This reply has not been recorded yet; try again in a moment.");
    const { messages } = threadId ? await getThread(threadId) : await getConversation(conversationId);
    const recorded = messages.findLast((message) => message.role === "assistant" && message.turn_id === turnId);
    if (!recorded?.id) throw new Error("This reply has not been recorded yet; try again in a moment.");
    recordedId = recorded.id;
    return recorded.id;
  }
  let open = $state<string | null>(null);
  let text = $state("");
  let running = $state<string | null>(null);
  let outcome = $state<{ message: string; failed: boolean } | null>(null);

  const key = (available: AvailableReplyControl) => `${available.plugin}/${available.control.name}`;
  const opened = $derived(controls.find((available) => key(available) === open) ?? null);

  async function run(available: AvailableReplyControl, input: string | null) {
    if (running) return;
    running = key(available);
    outcome = null;
    try {
      const result = await invokeReplyControl(conversationId, await replyId(), available, input);
      outcome = { message: result.message, failed: false };
      open = null;
      text = "";
    } catch (err: unknown) {
      outcome = { message: err instanceof Error ? err.message : "The control failed.", failed: true };
    } finally {
      running = null;
    }
  }

  function press(available: AvailableReplyControl) {
    if (available.control.text_label) {
      open = open === key(available) ? null : key(available);
      text = "";
      outcome = null;
    } else {
      void run(available, null);
    }
  }
</script>

<div class="reply-controls">
  <div class="buttons">
    {#each controls as available (key(available))}
      <button
        type="button"
        class="reply-control"
        disabled={running !== null}
        aria-expanded={available.control.text_label ? open === key(available) : undefined}
        onclick={() => press(available)}
      >{running === key(available) ? `${available.control.label}…` : available.control.label}</button>
    {/each}
  </div>
  {#if opened?.control.text_label}
    <form
      class="reply-control-form"
      aria-label={opened.control.label}
      onsubmit={(event) => {
        event.preventDefault();
        void run(opened, text.trim() ? text : null);
      }}
    >
      <label>
        <span>{opened.control.text_label}</span>
        <textarea rows="2" bind:value={text}></textarea>
      </label>
      <button type="submit" class="reply-control" disabled={running !== null}>{opened.control.label}</button>
    </form>
  {/if}
  {#if outcome}
    <p class="outcome" class:failed={outcome.failed} role={outcome.failed ? "alert" : "status"}>{outcome.message}</p>
  {/if}
</div>

<style>
  .reply-controls { display: flex; flex-direction: column; gap: 6px; margin-top: 4px; align-self: flex-start; max-width: 100%; }
  .buttons { display: flex; flex-wrap: wrap; gap: 10px; }
  .reply-control {
    border: none;
    background: none;
    padding: 0;
    font-size: 0.75rem;
    color: var(--ink-soft);
    cursor: pointer;
    text-decoration: underline dotted;
  }
  .reply-control:hover { color: var(--ink); }
  .reply-control:disabled { opacity: .5; cursor: default; }
  .reply-control-form { display: flex; flex-direction: column; gap: 6px; }
  .reply-control-form label { display: flex; flex-direction: column; gap: 4px; font-size: 0.75rem; color: var(--ink-soft); }
  .reply-control-form textarea { font: inherit; font-size: 0.85rem; padding: 6px 8px; border: 1px solid var(--rule-soft); background: var(--paper); color: var(--ink); min-width: min(28rem, 100%); }
  .reply-control-form .reply-control { align-self: flex-start; }
  .outcome { margin: 0; font-size: 0.75rem; color: var(--ink-soft); white-space: pre-wrap; overflow-wrap: anywhere; }
  .outcome.failed { color: var(--accent); }
</style>
