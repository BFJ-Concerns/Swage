import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { listEffectiveAgentDefinitions } from "../api/agent-definitions";
import { ApiError } from "../api/error";
import { listTopicMaterials, setMaterialsBaseUrl } from "../api/materials";
import { fetchOperatorOverview, setOperatorBaseUrl } from "../api/operator";
import { listSurfaces, setBaseUrl as setSurfacesBaseUrl } from "../api/surfaces";
import { listSkills } from "../api/skills";
import { listTopicWorkspaces, setTopicsBaseUrl } from "../api/topics";
import { fetchTurnContext, setBaseUrl as setTurnsBaseUrl } from "../api/turns";
import { fetchVoiceCapabilities, setWorkflowBaseUrl } from "../api/workflows";
import { listConversations, setBaseUrl as setConversationsBaseUrl } from "../api/conversations";

function failedResponse(body: BodyInit, status: number): Response {
  return new Response(body, { status });
}

const wrappers = [
  { name: "conversations", request: () => listConversations("topic-1") },
  { name: "surfaces", request: () => listSurfaces("topic-1") },
  { name: "operator", request: () => fetchOperatorOverview() },
  { name: "agent definitions", request: () => listEffectiveAgentDefinitions("topic-1") },
  { name: "materials", request: () => listTopicMaterials("topic-1") },
  { name: "skills", request: () => listSkills("topic-1") },
  { name: "topic workspaces", request: () => listTopicWorkspaces("topic-1") },
  { name: "turn context", request: () => fetchTurnContext("turn-1") },
  { name: "workflows", request: () => fetchVoiceCapabilities() },
] as const;

beforeEach(() => {
  vi.stubGlobal("fetch", vi.fn());
  setConversationsBaseUrl("");
  setSurfacesBaseUrl("");
  setOperatorBaseUrl("");
  setMaterialsBaseUrl("");
  setTopicsBaseUrl("");
  setTurnsBaseUrl("");
  setWorkflowBaseUrl("");
});

afterEach(() => vi.restoreAllMocks());

describe("frontend API error contract", () => {
  it.each(wrappers)("reads a contract error through $name", async ({ request }) => {
    vi.mocked(fetch).mockResolvedValueOnce(
      failedResponse(JSON.stringify({ code: "validation_error", message: "invalid input" }), 422),
    );

    const result = request();
    await expect(result).rejects.toBeInstanceOf(ApiError);
    await expect(result).rejects.toMatchObject({
      status: 422,
      code: "validation_error",
      message: "invalid input",
    });
  });

  it.each(wrappers)("keeps an out-of-contract error diagnostic through $name", async ({ request }) => {
    vi.mocked(fetch).mockResolvedValueOnce(failedResponse("upstream unavailable", 502));

    const result = request();
    await expect(result).rejects.toBeInstanceOf(ApiError);
    await expect(result).rejects.toMatchObject({
      status: 502,
      code: null,
      message: expect.stringContaining("upstream unavailable"),
    });
  });
});
