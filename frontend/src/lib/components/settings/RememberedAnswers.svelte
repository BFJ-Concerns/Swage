<!--
  The answers the person asked to be remembered — what Swage now does
  without asking — each with a way to forget it, after which it is asked
  about again. Shown for the install (every remembered answer) or for one
  topic (answers for the topic and its sessions). A session answer shows
  its opening message when available and its ID otherwise, and one kept for
  a schedule shows what the schedule asks for. An answer an
  agent gave in the person's place says whose work it leaves out: the
  agent's own conversation and the ones it started or came from, which it
  never answers.
-->
<script lang="ts">
  import { onMount } from "svelte";
  import * as generated from "../../protocol/client";
  import { listTopics } from "../../api/topics";
  import { listSchedules } from "../../api/operator";
  import { getConversation } from "../../api/conversations";
  import type { RememberedAnswerEntry } from "../../protocol/RememberedAnswerEntry";
  import { allowedWords, rememberedForWords } from "../../question-words";
  import { messagePreview } from "../../message-preview";
  import { isPersonsMessage } from "../../message-authorship";

  let { topicId = null }: { topicId?: string | null } = $props();
  let answers = $state<RememberedAnswerEntry[] | null>(null);
  let topicNames = $state(new Map<string, string>());
  let scheduleNames = $state(new Map<string, string>());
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
      if (answers.some((answer) => answer.remembered_for.scope === "schedule")) {
        scheduleNames = new Map((await listSchedules()).schedules.map((schedule) => [schedule.id, messagePreview(schedule.message)]));
      }
      sessionNames = await namesOfSessions(answers);
    } catch (err) {
      error = err instanceof Error ? err.message : "Could not load remembered answers.";
    }
  });

  /** The opening message names each session the list can read. */
  async function namesOfSessions(list: RememberedAnswerEntry[]): Promise<Map<string, string>> {
    const ids = [...new Set(list.flatMap((answer) => [
      ...(answer.remembered_for.scope === "session" ? [answer.remembered_for.session_id] : []),
      ...(answer.leaves_out?.length ? [answer.leaves_out[0]] : []),
    ]))];
    const named = await Promise.all(ids.map(async (id) => {
      try {
        const detail = await getConversation(id);
        const opening = detail.messages.find((message) => isPersonsMessage(message) && message.content.trim());
        return opening ? [id, messagePreview(opening.content)] as const : null;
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
      error = err instanceof Error ? err.message : "Could not forget this answer.";
    } finally {
      forgetting = null;
    }
  }
</script>

<section class="settings-group" aria-label="Remembered answers">
  <div class="settings-group-head"><h2>Allowed without asking</h2></div>
  <p class="settings-group-lead">
    Permissions you chose to remember{topicId ? " in this topic" : ""}. Forgetting one
    makes Swage ask again unless a wider remembered answer still covers it (such as a parent folder).
  </p>
  {#if error}<p class="notice error" role="alert"><span>{error}</span></p>{/if}
  {#if answers}
    <ul class="ruled-list">
      {#each answers as answer (answer.id)}
        {@const reach = topicId && answer.remembered_for.scope === "topic"
          ? "in this topic"
          : rememberedForWords(answer.remembered_for, (id) => topicNames.get(id), (id) => sessionNames.get(id), (id) => scheduleNames.get(id))}
        {@const agentsWork = answer.leaves_out?.length ? answer.leaves_out[0] : null}
        {@const leftOut = agentsWork
          ? `, except for the agent that answered (${sessionNames.has(agentsWork) ? `session “${sessionNames.get(agentsWork)}”` : `session ${agentsWork}`} and its related sessions)`
          : ""}
        {@const description = `${allowedWords(answer.subject)} ${reach}${leftOut}`}
        <li>
          <span>{description}</span>
          <button
            type="button"
            class="btn small"
            aria-label={`Forget “${description}”`}
            onclick={() => forget(answer.id)}
            disabled={forgetting !== null}
          >{forgetting === answer.id ? "Forgetting…" : "Forget"}</button>
        </li>
      {:else}
        <li class="none">No remembered answers{topicId ? " in this topic" : ""}.</li>
      {/each}
    </ul>
  {:else if !error}<p class="settings-empty" role="status">Loading…</p>{/if}
</section>

<style>
  li {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: var(--space-4);
    padding: 0.5rem 0;
    font-size: var(--font-body-sm);
  }

  li > span {
    overflow-wrap: anywhere;
    white-space: pre-wrap;
  }

  .none {
    color: var(--ink-mute);
  }
</style>
