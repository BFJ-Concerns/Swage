import type { OperatorOverview } from "../types";
import type { CreateSecretRequest } from "../protocol/CreateSecretRequest";
import type { ChangeSecretRequest } from "../protocol/ChangeSecretRequest";
import type { SecretResponse } from "../protocol/SecretResponse";
import type { AnswerScope } from "../protocol/AnswerScope";
import type { ApprovalDecisionRequest } from "../protocol/ApprovalDecisionRequest";
import type { OperatorHistoryResponse } from "../protocol/OperatorHistoryResponse";
import type { PersonTimeZone } from "../protocol/PersonTimeZone";
import type { AuditEventListResponse } from "../protocol/AuditEventListResponse";
import type { ModelCallCursor } from "../protocol/ModelCallCursor";
import type { ModelCallListResponse } from "../protocol/ModelCallListResponse";
import type { ScheduleListResponse } from "../protocol/ScheduleListResponse";
import type { ScheduleRunListResponse } from "../protocol/ScheduleRunListResponse";
import type { SendRunAgainRequest } from "../protocol/SendRunAgainRequest";
import type { TriggerScheduleResponse } from "../protocol/TriggerScheduleResponse";
import type { UpdateScheduleRequest } from "../protocol/UpdateScheduleRequest";
import { gatewayRequestInit, SECRET_VERSION_HEADER, SEPARATE_LOGIN_HEADER } from "../protocol/client";
import { ApiError } from "./error";

let baseUrl = "";

export function setOperatorBaseUrl(url: string): void {
  baseUrl = url;
}

async function request(
  path: string,
  method: string,
  body?: unknown,
  headers?: Record<string, string>,
): Promise<Response> {
  const init = gatewayRequestInit(method, body);
  if (headers) {
    init.headers = new Headers(init.headers);
    for (const [name, value] of Object.entries(headers)) init.headers.set(name, value);
  }
  const response = await fetch(`${baseUrl}${path}`, init);

  if (!response.ok) {
    throw await ApiError.fromResponse(response, method, path);
  }

  return response;
}

export async function fetchOperatorOverview(): Promise<OperatorOverview> {
  const response = await request("/api/operator/overview", "GET");
  return response.json() as Promise<OperatorOverview>;
}

export async function fetchOperatorHistory(): Promise<OperatorHistoryResponse> {
  const response = await request("/api/operator/history", "GET");
  return response.json() as Promise<OperatorHistoryResponse>;
}

// The audit record's read: every filter optional, newest first, paged by
// the cursor the previous page handed back.
export interface AuditEventFilter {
  sessionId?: string;
  entityKind?: string;
  entityId?: string;
  eventKind?: string;
  // The cursor the previous page handed back, both halves together.
  before?: { created_at: string; id: string };
  limit?: number;
}

export async function fetchAuditEvents(filter: AuditEventFilter = {}): Promise<AuditEventListResponse> {
  const query = new URLSearchParams();
  if (filter.sessionId) query.set("session_id", filter.sessionId);
  if (filter.entityKind) query.set("entity_kind", filter.entityKind);
  if (filter.entityId) query.set("entity_id", filter.entityId);
  if (filter.eventKind) query.set("event_kind", filter.eventKind);
  if (filter.before) {
    query.set("before", filter.before.created_at);
    query.set("before_id", filter.before.id);
  }
  if (filter.limit !== undefined) query.set("limit", String(filter.limit));
  const suffix = query.size > 0 ? `?${query.toString()}` : "";
  const response = await request(`/api/operator/audit-events${suffix}`, "GET");
  return response.json() as Promise<AuditEventListResponse>;
}

// The model calls a session caused, its own and those of the work it set
// going; with no session, the calls that belong to none. Newest first,
// paged by the cursor the previous page handed back.
export interface ModelCallFilter {
  sessionId?: string;
  before?: ModelCallCursor;
  limit?: number;
}

export async function fetchModelCalls(filter: ModelCallFilter = {}): Promise<ModelCallListResponse> {
  const query = new URLSearchParams();
  if (filter.sessionId) query.set("session_id", filter.sessionId);
  if (filter.before) {
    query.set("before", filter.before.ended_at);
    query.set("before_id", filter.before.id);
  }
  if (filter.limit !== undefined) query.set("limit", String(filter.limit));
  const suffix = query.size > 0 ? `?${query.toString()}` : "";
  const response = await request(`/api/operator/model-calls${suffix}`, "GET");
  return response.json() as Promise<ModelCallListResponse>;
}

export type ApprovalChoice = [scope: AnswerScope, alternative?: number];

export async function approvePendingAction(
  approvalId: string,
  reason?: string,
  scope: AnswerScope = "once",
  ...[choice, reopenedChoice]: [alternative?: number] | [allowAfterAll: true, alternative?: number]
): Promise<void> {
  await request(`/api/approvals/${approvalId}`, "POST", {
    decision: "approved",
    scope,
    alternative: scope === "once" ? undefined : choice === true ? reopenedChoice : choice,
    reason,
    ...(choice === true ? { allow_after_all: true } : {}),
  } satisfies ApprovalDecisionRequest);
}

export async function rejectPendingAction(
  approvalId: string,
  reason?: string,
): Promise<void> {
  await request(`/api/approvals/${approvalId}`, "POST", {
    decision: "rejected",
    reason,
  });
}

/** Add without answering a question, including one arriving during an unlock. */
export async function createSeparateLogin(body: CreateSecretRequest): Promise<void> {
  await request("/api/secrets", "POST", body, { [SEPARATE_LOGIN_HEADER]: "1" });
}

/** The generated changeSecret call cannot send the version the edit was based on. */
export async function changeLogin(current: SecretResponse, body: ChangeSecretRequest): Promise<SecretResponse> {
  const response = await request(`/api/secrets/${encodeURIComponent(current.id)}/details`, "PUT", body, {
    [SECRET_VERSION_HEADER]: current.updated_at,
  });
  return response.json() as Promise<SecretResponse>;
}

export async function listSchedules(): Promise<ScheduleListResponse> {
  const response = await request("/api/schedules", "GET");
  return response.json() as Promise<ScheduleListResponse>;
}

export async function triggerSchedule(
  scheduleId: string,
): Promise<TriggerScheduleResponse> {
  const response = await request(`/api/schedules/${scheduleId}/trigger`, "POST");
  return response.json() as Promise<TriggerScheduleResponse>;
}

/** Stop the script a schedule is running; the schedule stays as it is. */
export async function stopScheduleScript(scheduleId: string): Promise<void> {
  await request(`/api/schedules/${scheduleId}/script/stop`, "POST");
}

/** Send again what a run could not send: to the one destination at a position, or to each marked as next. */
export async function sendScheduleRunAgain(scheduleId: string, runId: string, body: SendRunAgainRequest): Promise<void> {
  await request(`/api/schedules/${scheduleId}/runs/${runId}/send`, "POST", body);
}

export async function pauseSchedule(scheduleId: string): Promise<void> {
  await request(`/api/schedules/${scheduleId}/pause`, "POST");
}

export async function resumeSchedule(scheduleId: string): Promise<void> {
  await request(`/api/schedules/${scheduleId}/resume`, "POST");
}

export async function fetchScheduleRuns(
  scheduleId: string,
): Promise<ScheduleRunListResponse> {
  const response = await request(`/api/schedules/${scheduleId}/runs`, "GET");
  return response.json() as Promise<ScheduleRunListResponse>;
}

export async function updateSchedule(
  scheduleId: string,
  payload: UpdateScheduleRequest,
): Promise<void> {
  await request(`/api/schedules/${scheduleId}`, "PUT", payload);
}

/** Say which time zone the person is in. */
export async function setTimeZone(payload: PersonTimeZone): Promise<void> {
  await request("/api/time-zone", "PUT", payload);
}

/** Delete a schedule together with its recorded runs. */
export async function deleteSchedule(scheduleId: string): Promise<void> {
  await request(`/api/schedules/${scheduleId}`, "DELETE");
}
