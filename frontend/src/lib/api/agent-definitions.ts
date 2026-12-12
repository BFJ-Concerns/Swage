import type { EffectiveAgentDefinitionResponse } from "../protocol/EffectiveAgentDefinitionResponse";
import type { EffectiveAgentDefinitionListResponse } from "../protocol/EffectiveAgentDefinitionListResponse";
import type { AgentDefinitionListResponse } from "../protocol/AgentDefinitionListResponse";
import { ApiError } from "./error";

async function readDefinitions<T>(path: string): Promise<T> {
  const response = await fetch(path, { method: "GET" });
  if (!response.ok) throw await ApiError.fromResponse(response, "GET", path);
  return response.json();
}

export async function globalAgentDefinitions(): Promise<AgentDefinitionListResponse> {
  return readDefinitions("/api/operator/agent-definitions");
}

/** The scope's effective definitions and model catalogues for existing sessions. */
export async function agentCatalogue(
  topicId: string | null,
): Promise<EffectiveAgentDefinitionListResponse> {
  const path = topicId
    ? `/api/topics/${encodeURIComponent(topicId)}/agent-definitions`
    : "/api/agent-definitions";
  return readDefinitions(path);
}

export async function listEffectiveAgentDefinitions(topicId: string | null): Promise<EffectiveAgentDefinitionResponse[]> {
  return (await agentCatalogue(topicId)).definitions;
}
