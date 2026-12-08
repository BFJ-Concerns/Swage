<!--
  The controls installed plugins draw on one assistant reply. A control with a
  text label opens a short form for the optional text before it runs; one
  without runs when pressed. The plugin's answer, or why it failed, is shown
  beside the controls. A handler that starts a fresh reply hands its branch
  to `onReplyStarted`, which opens it. A reply that streamed into this view has no recorded
  id yet; its controls are drawn at once and address the reply the gateway
  recorded for its turn, looked up on first use.
-->
<script lang="ts">
  import { invokeReplyControl, type AvailableReplyControl } from "../api/plugins";
  import { getConversation, getThread } from "../api/conversations";
  import type { StartedReply } from "../protocol/StartedReply";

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
    /** Open the branch a control's fresh reply runs on in its conversation. */
    onReplyStarted?: (conversationId: string, reply: StartedReply) => void | Promise<void>;
  }

  let { conversationId, messageId, turnId, threadId, controls, onReplyStarted }: Props = $props();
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
  // Submitting a draft uses the offer that opened it, even after a refresh.
  let opened = $state.raw<AvailableReplyControl | null>(null);
  let text = $state("");
  let running = $state<string | null>(null);
  let outcome = $state<{ message: string; failed: boolean } | null>(null);

  const key = (available: AvailableReplyControl) => available.function;

  async function run(available: AvailableReplyControl, input: string | null) {
    if (running) return;
    running = key(available);
    outcome = null;
    const conversation = conversationId;
    try {
      const result = await invokeReplyControl(conversation, await replyId(), available, input);
      outcome = { message: result.message, failed: false };
      if (opened?.binding === available.binding) {
        opened = null;
        text = "";
      }
      if (result.started_reply) await onReplyStarted?.(conversation, result.started_reply);
    } catch (err: unknown) {
      outcome = { message: err instanceof Error ? err.message : "The control failed.", failed: true };
    } finally {
      running = null;
    }
  }

  function press(available: AvailableReplyControl) {
    if (available.control.text_label) {
      opened = opened?.binding === available.binding ? null : available;
      text = "";
      outcome = null;
    } else {
      void run(available, null);
    }
  }
</script>

{#if controls.length > 0 || opened || outcome}
  <div class="reply-controls">
    {#if controls.length > 0}
      <div class="buttons">
        {#each controls as available (key(available))}
          <button
            type="button"
            class="reply-control"
            disabled={running !== null}
            aria-expanded={available.control.text_label ? opened?.binding === available.binding : undefined}
            onclick={() => press(available)}
          >{running === key(available) ? `${available.control.label}…` : available.control.label}</button>
        {/each}
      </div>
    {/if}
    {#if opened?.control.text_label}
      <form
        class="reply-control-form"
        aria-label={opened.control.label}
        onsubmit={(event) => {
          event.preventDefault();
          if (opened) void run(opened, text.trim() ? text : null);
        }}
      >
        <label>
          <span>{opened.control.text_label}</span>
          <textarea rows="2" bind:value={text}></textarea>
        </label>
        <div class="buttons">
          <button type="submit" class="reply-control" disabled={running !== null}>{opened.control.label}</button>
          <button
            type="button"
            class="reply-control"
            disabled={running !== null}
            onclick={() => { opened = null; text = ""; outcome = null; }}
          >Cancel</button>
        </div>
      </form>
    {/if}
    {#if outcome}
      <p class="outcome" class:failed={outcome.failed} role={outcome.failed ? "alert" : "status"}>{outcome.message}</p>
    {/if}
  </div>
{/if}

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
