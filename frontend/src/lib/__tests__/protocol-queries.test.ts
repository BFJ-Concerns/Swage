import { afterEach, expect, it, vi } from "vitest";
import {
  getMemoryPage,
  listConversationTurns,
  listMemoryPages,
  listRecentSessions,
  listWorkflowRuns,
} from "../protocol/client";

afterEach(() => vi.unstubAllGlobals());

const topic = "a4d39a36-e4b6-4339-a8a8-8c9650c2466e";

it.each([
  ["workflow task", () => listWorkflowRuns(topic, null), `/api/topics/${topic}/workflow-runs`],
  ["memory scope", () => listMemoryPages(null), "/api/memory/pages"],
  ["memory page", () => getMemoryPage("general/a & b", null), "/api/memory/page?reference=general%2Fa+%26+b"],
  ["recent sessions", () => listRecentSessions(null, false), "/api/sessions?archived=false"],
  ["turn filters", () => listConversationTurns(topic, null, null, null), `/api/conversations/${topic}/turns`],
  ["empty task", () => listWorkflowRuns(topic, ""), `/api/topics/${topic}/workflow-runs?task=`],
  ["topic memory page", () => getMemoryPage("topic/a", topic), `/api/memory/page?reference=topic%2Fa&topic_id=${topic}`],
  ["omitted task", () => listWorkflowRuns(topic), `/api/topics/${topic}/workflow-runs`],
])("encodes the %s query", async (_case, request, url) => {
  const fetch = vi.fn().mockResolvedValue(Response.json({}));
  vi.stubGlobal("fetch", fetch);

  await request();

  expect(fetch).toHaveBeenCalledExactlyOnceWith(url, { method: "GET" });
});
