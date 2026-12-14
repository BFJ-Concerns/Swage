import type { SkillItem } from "../protocol/SkillItem";
import type { SkillListResponse } from "../protocol/SkillListResponse";
import { ApiError } from "./error";

/**
 * The skills resolved for a topic's hierarchy, or — with no topic — for the
 * general scope.
 */
export async function listSkills(topicId: string | null, agentId?: string): Promise<SkillItem[]> {
  const query: string[] = [];
  if (topicId) query.push(`topic_id=${encodeURIComponent(topicId)}`);
  if (agentId) query.push(`agent_id=${encodeURIComponent(agentId)}`);
  const path = query.length ? `/api/skills?${query.join("&")}` : "/api/skills";
  const response = await fetch(path, { method: "GET" });
  if (!response.ok) {
    throw await ApiError.fromResponse(response, "GET", path);
  }
  const body = (await response.json()) as SkillListResponse;
  return body.skills;
}
