import { selectWebActions } from "../protocol/client";
import type { ConversationDetail } from "../protocol/ConversationDetail";
import type { WebActions } from "./index";

/** Take one snapshot per open conversation and topic. A press needs no
 * gateway request, even while the gateway is down. */
export function webActionsFor(current: () => Pick<ConversationDetail, "id" | "topic_id"> | null) {
  const id = $derived(current()?.id);
  const topic = $derived(current()?.topic_id);
  let loaded = $state.raw<{ id: string; topic: typeof topic; actions: WebActions } | null>(null);

  $effect(() => {
    const sessionId = id;
    const topicId = topic;
    loaded = null;
    if (!sessionId) return;
    let active = true;
    void selectWebActions(sessionId).then(
      actions => {
        if (active) loaded = { id: sessionId, topic: topicId, actions };
      },
      error => console.warn("Could not load web actions. Using the built-in actions.", error),
    );
    return () => { active = false; };
  });

  // A switch can reach the controls before the effect has run.
  return (): WebActions => loaded && loaded.id === id && loaded.topic === topic ? loaded.actions : null;
}
