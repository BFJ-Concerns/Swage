<!--
  The answers the person asked to be remembered — what Swage now does
  without asking — each with a way to forget it, after which it is asked
  about again. Shown for the install (every remembered answer) or for one
  topic (those given for that topic). An answer kept for one session names
  that session by its opening message, so the person can tell which
  conversation's allowance they are forgetting.
-->
<script lang="ts">
  import { onMount } from "svelte";
  import * as generated from "../../protocol/client";
  import { listTopics } from "../../api/topics";
  import { getConversation } from "../../api/conversations";
  import type { RememberedAnswerEntry } from "../../protocol/RememberedAnswerEntry";
  import { allowedWords, rememberedForWords } from "../../question-words";
  import { messagePreview } from "../../message-preview";
  import { isPersonsMessage } from "../../message-authorship";

  let { topicId = null }: { topicId?: string | null } = $props();
  let answers = $state<RememberedAnswerEntry[] | null>(null);
  let topicNames = $state(new Map<string, string>());
  let sessionNames = $state(new Map<string, string>());
  let forgetting = $state<string | null>(null);
  let error = $state<string | null>(null);

  onMount(async () => {
    try {
      const list = await (topicId
        ? generated.listTopicRememberedAnswers(topicId)
        : generated.listRememberedAnswers());
      answers = list.answers;
      if (!topicId && answers.some((answer) => answer.remembered_for.scope === "topic")) {
        topicNames = new Map((await listTopics()).map((topic) => [topic.id, topic.name]));
      }
      sessionNames = await namesOfSessions(answers);
    } catch (err) {
      error = err instanceof Error ? err.message : "Failed to load remembered answers.";
    }
  });

  /** Each session an answer is kept for, named by its opening message. A
   *  session that cannot be read keeps the general wording. */
  async function namesOfSessions(list: RememberedAnswerEntry[]): Promise<Map<string, string>> {
    const ids = [...new Set(list.flatMap((answer) =>
      answer.remembered_for.scope === "session" ? [answer.remembered_for.session_id] : []))];
    const named = await Promise.all(ids.map(async (id) => {
      try {
        const detail = await getConversation(id);
        const opening = detail.messages.find((message) => isPersonsMessage(message) && message.content.trim());
        return [id, messagePreview(opening?.content ?? "New conversation")] as const;
      } catch {
        return null;
      }
    }));
    return new Map(named.filter((entry) => entry !== null));
  }

  async function forget(id: string): Promise<void> {
    forgetting = id;
    error = null;
    try {
      await generated.forgetRememberedAnswer(id);
      answers = answers?.filter((answer) => answer.id !== id) ?? null;
    } catch (err) {
      error = err instanceof Error ? err.message : "Failed to forget the answer.";
    } finally {
      forgetting = null;
    }
  }
</script>

<section aria-label="Remembered answers">
  <h2>Allowed without asking</h2>
  <p>
    Answers you chose to have remembered{topicId ? " for this topic" : ""}. Forget one and Swage
    asks again from the next turn.
  </p>
  {#if error}<p role="alert">{error}</p>{/if}
  {#if answers}
    <ul>
      {#each answers as answer (answer.id)}
        <li>
          <span>
            {allowedWords(answer.subject)}
            {#if !topicId || answer.remembered_for.scope === "session"}{rememberedForWords(
              answer.remembered_for,
              (id) => topicNames.get(id),
              (id) => sessionNames.get(id),
            )}{/if}
          </span>
          <button
            type="button"
            onclick={() => forget(answer.id)}
            disabled={forgetting !== null}
          >{forgetting === answer.id ? "Forgetting…" : "Forget"}</button>
        </li>
      {:else}
        <li>Nothing{topicId ? " for this topic" : ""}: every question is asked.</li>
      {/each}
    </ul>
  {:else if !error}<p>Loading…</p>{/if}
</section>

<style>
  section { display: grid; gap: 0.5rem; }
  ul { list-style: none; margin: 0; padding: 0; display: grid; gap: 0.5rem; }
  li { display: flex; justify-content: space-between; align-items: center; gap: 1rem; }
  button { color: var(--ink); background: var(--paper); border: 1px solid var(--rule); padding: 0.25rem 0.5rem; }
</style>
