import { selectWebActions } from "../protocol/client";
import type { ConversationDetail } from "../protocol/ConversationDetail";
import { unscopedWebActions, type WebActions } from "./index";

const pending: WebActions = { status: "pending" };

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
      ({ modules, plugins }) => {
        if (active) loaded = { id: sessionId, topic: topicId, actions: { status: "ready", modules, plugins } };
      },
      error => {
        if (!active) return;
        loaded = { id: sessionId, topic: topicId, actions: { status: "failed" } };
        console.warn("Could not load web actions.", error);
      },
    );
    return () => { active = false; };
  });

  // A switch can reach the controls before the effect has run.
  return (): WebActions => {
    if (!id) return unscopedWebActions;
    return loaded && loaded.id === id && loaded.topic === topic ? loaded.actions : pending;
  };
}
