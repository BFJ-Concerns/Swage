import type { EffectiveAgentDefinitionResponse } from "../protocol/EffectiveAgentDefinitionResponse";
import type { EffectiveAgentDefinitionListResponse } from "../protocol/EffectiveAgentDefinitionListResponse";
import { ApiError } from "./error";

/** The scope's effective definitions and model catalogues for existing sessions. */
export async function agentCatalogue(
  topicId: string | null,
): Promise<EffectiveAgentDefinitionListResponse> {
  const path = topicId
    ? `/api/topics/${encodeURIComponent(topicId)}/agent-definitions`
    : "/api/agent-definitions";
  const response = await fetch(path, { method: "GET" });
  if (!response.ok) {
    throw await ApiError.fromResponse(response, "GET", path);
  }
  const body = (await response.json()) as EffectiveAgentDefinitionListResponse;
  return body;
}

export async function listEffectiveAgentDefinitions(topicId: string | null): Promise<EffectiveAgentDefinitionResponse[]> {
  return (await agentCatalogue(topicId)).definitions;
}
