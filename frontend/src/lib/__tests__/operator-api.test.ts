import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  approvePendingAction,
  fetchOperatorOverview,
  fetchOperatorHistory,
  fetchScheduleRuns,
  pauseSchedule,
  rejectPendingAction,
  resumeSchedule,
  sendScheduleRunAgain,
  setOperatorBaseUrl,
} from "../api/operator";

function mockResponse<T>(body: T, status = 200): Response {
  return {
    ok: status >= 200 && status < 300,
    status,
    json: async () => body,
    text: async () => JSON.stringify(body),
  } as unknown as Response;
}

beforeEach(() => {
  vi.stubGlobal("fetch", vi.fn());
  setOperatorBaseUrl("");
});

afterEach(() => {
  vi.restoreAllMocks();
});

describe("fetchOperatorOverview", () => {
  it("sends GET /api/operator/overview and returns the parsed payload", async () => {
    vi.mocked(fetch).mockResolvedValueOnce(
      mockResponse({
        gateway: {
          status: "running",
          health: "healthy",
          shutdown_requested: false,
          seconds_since_activity: 3,
          active_turn_count: 0,
          active_connection_count: 0,
        },
        sessions: [],
        approvals: [],
        schedules: { schedules: [] },
        channels: { channels: [] },
        devices: [],
      }),
    );

    const overview = await fetchOperatorOverview();

    expect(fetch).toHaveBeenCalledWith("/api/operator/overview", { method: "GET" });
    expect(overview.gateway.health).toBe("healthy");
  });
});

describe("fetchOperatorHistory", () => {
  it("sends GET /api/operator/history and returns recorded history", async () => {
    vi.mocked(fetch).mockResolvedValueOnce(
      mockResponse({
        configuration_changes: [{ id: "change-1" }],
        variant_selections: [],
        assembly_reports: [],
      }),
    );

    const history = await fetchOperatorHistory();

    expect(fetch).toHaveBeenCalledWith("/api/operator/history", { method: "GET" });
    expect(history.configuration_changes[0]?.id).toBe("change-1");
  });
});

describe("operator actions", () => {
  it("approves a pending action", async () => {
    vi.mocked(fetch).mockResolvedValueOnce(mockResponse({}, 200));

    await approvePendingAction("approval-1", "approved in test");

    expect(fetch).toHaveBeenCalledWith("/api/approvals/approval-1", {
      method: "POST",
      headers: { "x-swage-page-request": "1", "Content-Type": "application/json" },
      body: JSON.stringify({
        decision: "approved",
        scope: "once",
        reason: "approved in test",
      }),
    });
  });

  it("approves a pending action for the current session", async () => {
    vi.mocked(fetch).mockResolvedValueOnce(mockResponse({}, 200));

    await approvePendingAction("approval-1", "approved in test", "session");

    expect(fetch).toHaveBeenCalledWith("/api/approvals/approval-1", {
      method: "POST",
      headers: { "x-swage-page-request": "1", "Content-Type": "application/json" },
      body: JSON.stringify({
        decision: "approved",
        scope: "session",
        reason: "approved in test",
      }),
    });
  });

  it("approves a pending action for the topic", async () => {
    vi.mocked(fetch).mockResolvedValueOnce(mockResponse({}, 200));

    await approvePendingAction("approval-1", "approved in test", "topic");

    expect(fetch).toHaveBeenCalledWith("/api/approvals/approval-1", {
      method: "POST",
      headers: { "x-swage-page-request": "1", "Content-Type": "application/json" },
      body: JSON.stringify({
        decision: "approved",
        scope: "topic",
        reason: "approved in test",
      }),
    });
  });

  it("approves a pending action everywhere", async () => {
    vi.mocked(fetch).mockResolvedValueOnce(mockResponse({}, 200));

    await approvePendingAction("approval-1", "approved in test", "everywhere");

    expect(fetch).toHaveBeenCalledWith("/api/approvals/approval-1", {
      method: "POST",
      headers: { "x-swage-page-request": "1", "Content-Type": "application/json" },
      body: JSON.stringify({
        decision: "approved",
        scope: "everywhere",
        reason: "approved in test",
      }),
    });
  });

  it("rejects a pending action", async () => {
    vi.mocked(fetch).mockResolvedValueOnce(mockResponse({}, 200));

    await rejectPendingAction("approval-1", "rejected in test");

    expect(fetch).toHaveBeenCalledWith("/api/approvals/approval-1", {
      method: "POST",
      headers: { "x-swage-page-request": "1", "Content-Type": "application/json" },
      body: JSON.stringify({
        decision: "rejected",
        reason: "rejected in test",
      }),
    });
  });

  it("pauses and resumes a schedule", async () => {
    vi.mocked(fetch)
      .mockResolvedValueOnce(mockResponse({}, 200))
      .mockResolvedValueOnce(mockResponse({}, 200));

    await pauseSchedule("schedule-1");
    await resumeSchedule("schedule-1");

    expect(fetch).toHaveBeenNthCalledWith(1, "/api/schedules/schedule-1/pause", {
      method: "POST",
      headers: { "x-swage-page-request": "1" },
    });
    expect(fetch).toHaveBeenNthCalledWith(2, "/api/schedules/schedule-1/resume", {
      method: "POST",
      headers: { "x-swage-page-request": "1" },
    });
  });

  it("fetches a schedule's recorded runs", async () => {
    vi.mocked(fetch).mockResolvedValueOnce(mockResponse({ runs: [] }, 200));

    const response = await fetchScheduleRuns("schedule-1");

    expect(fetch).toHaveBeenCalledWith("/api/schedules/schedule-1/runs", {
      method: "GET",
    });
    expect(response.runs).toEqual([]);
  });

  it("sends again what a run could not send", async () => {
    vi.mocked(fetch).mockResolvedValueOnce(mockResponse({}, 200));

    await sendScheduleRunAgain("schedule-1", "run-1", { expected: [{ position: 1, at: "2026-01-01T00:00:00Z" }] });
    vi.mocked(fetch).mockResolvedValueOnce(mockResponse({}, 200));
    await sendScheduleRunAgain("schedule-1", "run-1", { destination: 0 });

    for (const [call, body] of [[1, '{"expected":[{"position":1,"at":"2026-01-01T00:00:00Z"}]}'], [2, '{"destination":0}']] as const) {
      expect(fetch).toHaveBeenNthCalledWith(
        call,
        "/api/schedules/schedule-1/runs/run-1/send",
        expect.objectContaining({ method: "POST", body }),
      );
    }
  });

  it("prepends the configured base URL", async () => {
    setOperatorBaseUrl("http://localhost:4000");
    vi.mocked(fetch).mockResolvedValueOnce(mockResponse({}, 200));

    await pauseSchedule("schedule-1");

    expect(fetch).toHaveBeenCalledWith(
      "http://localhost:4000/api/schedules/schedule-1/pause",
      { method: "POST", headers: { "x-swage-page-request": "1" } },
    );
  });
});
