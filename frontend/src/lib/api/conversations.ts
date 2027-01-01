// HTTP API client for conversation CRUD operations.
//
// Wraps the gateway's REST endpoints with typed request/response handling.
// All functions throw on HTTP errors so callers can handle failures uniformly.

import type {
  ChosenPermissions,
  ConversationSummary,
  ConversationDetail,
  ConversationResponse,
  ConversationBranch,
  ConversationThreadDetail,
} from "../types";
import type { ConversationDeletionResponse } from "../protocol/ConversationDeletionResponse";
import type { CreateConversationRequest } from "../protocol/CreateConversationRequest";
import type { Effort } from "../protocol/Effort";
import * as generated from "../protocol/client";

export function setBaseUrl(url: string): void {
  generated.setClientBaseUrl(url);
}

// ---------------------------------------------------------------------------
// API functions
// ---------------------------------------------------------------------------

/**
 * Fetch the conversations of the given topic, or — with no topic — those of
 * the general scope.
 */
export async function listConversations(
  topicId: string | null,
): Promise<ConversationSummary[]> {
  const response = topicId
    ? await generated.listTopicSessions(topicId)
    : await generated.listConversations();
  return response.conversations;
}

/**
 * Create a new conversation and return its metadata: in the given topic, or —
 * with no topic — as a general assistant in the general scope, which the
 * gateway reports as an absent `topic_id`.
 */
export async function createConversation(
  topicId: string | null,
  selectedModelId?: string | null,
  agentId?: string | null,
  effort?: Effort | null,
  permissions?: ChosenPermissions | null,
): Promise<ConversationResponse> {
  const body: CreateConversationRequest = {
    ...(selectedModelId ? { selected_model_id: selectedModelId } : {}),
    ...(agentId ? { agent_id: agentId } : {}),
    ...(effort ? { effort } : {}),
    ...(permissions ? { permission_preset: permissions.preset } : {}),
    ...(permissions?.ask_before_changes ? { ask_before_changes: true } : {}),
    ...(permissions?.confirmed ? { permission_preset_confirmed: true } : {}),
  };
  const payload = Object.keys(body).length > 0 ? body : undefined;
  return topicId
    ? generated.createTopicSession(topicId, payload)
    : generated.createConversation(payload);
}

/** Fetch a conversation's full detail, including its message history. */
export async function getConversation(id: string): Promise<ConversationDetail> {
  return (await generated.getConversation(id)) as unknown as ConversationDetail;
}

/**
 * Delete a conversation by ID. The answer says what went with it and what
 * stayed: work stopped, its folders removed or kept, schedules deleted.
 */
export async function deleteConversation(id: string): Promise<ConversationDeletionResponse> {
  return generated.deleteConversation(id);
}

/**
 * Stop what the conversation is doing, or with `turnId` only that turn.
 * Reaches the turn whichever client holds the conversation's socket; throws
 * with the gateway's reason when nothing is running there, the stop could not
 * be saved or the gateway cannot be reached.
 */
export async function stopConversationTurn(id: string, turnId?: string): Promise<void> {
  await generated.cancelConversationTurn(id, turnId);
}

/** The effort the conversation's next turn asks for; null leaves it to the model's default. */
export async function getConversationEffort(id: string): Promise<Effort | null> {
  return (await generated.getConversationEffort(id)).effort ?? null;
}

/**
 * Set the effort the conversation's turns ask for from its next turn on, or
 * `null` to leave each turn to its model's default. Returns the effort as it
 * now stands.
 */
export async function setConversationEffort(id: string, effort: Effort | null): Promise<Effort | null> {
  return (await generated.setConversationEffort(id, { effort })).effort ?? null;
}

// ---------------------------------------------------------------------------
// Branches — sibling threads taken from an earlier message
// ---------------------------------------------------------------------------

/** The branches taken within a conversation, oldest first. */
export async function listBranches(conversationId: string): Promise<ConversationBranch[]> {
  return (await generated.listConversationBranches(conversationId)).branches;
}

/**
 * Branch `threadId` at `fromMessageId`. The child diverges after the
 * anchor by default. Pass `before` to end its inherited history before it.
 */
export async function createBranch(
  conversationId: string,
  threadId: string,
  fromMessageId: string,
  before = false,
): Promise<ConversationBranch> {
  return generated.createConversationBranch(conversationId, {
    thread_id: threadId,
    from_message_id: fromMessageId,
    ...(before ? { before } : {}),
  });
}

/** One thread's messages and, for a branch, its lineage. */
export async function getThread(threadId: string): Promise<ConversationThreadDetail> {
  return (await generated.getThread(threadId)) as unknown as ConversationThreadDetail;
}

/** Set a branch aside: it keeps its history and takes no further turns. */
export async function abandonThread(threadId: string): Promise<ConversationThreadDetail> {
  return (await generated.abandonThread(threadId)) as unknown as ConversationThreadDetail;
}
