import type { SkillItem } from "../protocol/SkillItem";
import type { SkillListResponse } from "../protocol/SkillListResponse";
import { ApiError } from "./error";

/**
 * The skills resolved for a topic's hierarchy, or — with no topic — for the
 * general scope, with the named agent's own.
 */
export async function listSkills(topicId: string | null, agentId?: string): Promise<SkillItem[]> {
  return readSkills(topicId, agentId, false);
}

/**
 * Every skill in a topic, or — with no topic — in the general scope: those
 * it resolves, and those only an agent's own directory there holds, which
 * name their agents.
 */
export async function listEverySkill(topicId: string | null): Promise<SkillItem[]> {
  return readSkills(topicId, undefined, true);
}

async function readSkills(topicId: string | null, agentId: string | undefined, everyAgent: boolean): Promise<SkillItem[]> {
  const query: string[] = [];
  if (topicId) query.push(`topic_id=${encodeURIComponent(topicId)}`);
  if (agentId) query.push(`agent_id=${encodeURIComponent(agentId)}`);
  if (everyAgent) query.push("every_agent=true");
  const path = query.length ? `/api/skills?${query.join("&")}` : "/api/skills";
  const response = await fetch(path, { method: "GET" });
  if (!response.ok) {
    throw await ApiError.fromResponse(response, "GET", path);
  }
  const body = (await response.json()) as SkillListResponse;
  return body.skills;
}
