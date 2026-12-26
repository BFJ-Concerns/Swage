// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import WorkflowRunStanding from "../components/WorkflowRunStanding.svelte";
import type { WorkSurfaceChannel } from "../api/work-surface";
import type { ServerEvent } from "../types";

type MountedComponent = ReturnType<typeof mount>;

function runDetail(state: string, holds: unknown[] = []) {
  return { run: { id: "run-1", state }, journal: [], holds };
}

function answering(...bodies: (object | null)[]) {
  const fetch = vi.fn();
  for (const body of bodies) {
    fetch.mockResolvedValueOnce(
      body === null
        ? new Response("{}", { status: 404 })
        : new Response(JSON.stringify(body), { status: 200, headers: { "Content-Type": "application/json" } }),
    );
  }
  vi.stubGlobal("fetch", fetch);
  return fetch;
}

function channel() {
  let signal: ((event: ServerEvent) => void) | undefined;
  let reconnect: (() => void) | undefined;
  const close = vi.fn();
  const factory = (): WorkSurfaceChannel => ({
    onSignal(handler) { signal = handler; },
    onReconnect(handler) { reconnect = handler; },
    close,
  });
  return {
    factory,
    close,
    signal: (event: unknown) => signal?.(event as ServerEvent),
    reconnect: () => reconnect?.(),
  };
}

describe("WorkflowRunStanding", () => {
  let component: MountedComponent | undefined;
  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
    vi.unstubAllGlobals();
    vi.useRealTimers();
  });

  it("says how an ended run ended and stops watching it", async () => {
    const fetch = answering(runDetail("failed"));
    const signals = channel();
    component = mount(WorkflowRunStanding, { target: document.body, props: { runId: "run-1", channelFactory: signals.factory } });
    await vi.waitFor(() => expect(document.querySelector(".standing")?.textContent).toBe("Failed"));
    expect(document.querySelector(".standing")?.classList.contains("trouble")).toBe(true);
    expect(fetch).toHaveBeenCalledExactlyOnceWith("/api/workflow-runs/run-1", { method: "GET" });
    expect(signals.close).toHaveBeenCalledOnce();
  });

  it("follows a going run to its ending, one read to a burst of signals", async () => {
    vi.useFakeTimers();
    const fetch = answering(
      runDetail("running"),
      runDetail("parked", [{ id: "hold-1", run_id: "run-1", seq: 1, content: "Ship?", verdicts: ["ship", "hold"], state: "open", raised_at: "2026-09-02T10:00:00Z", rejections: [] }]),
      runDetail("completed"),
    );
    const signals = channel();
    component = mount(WorkflowRunStanding, { target: document.body, props: { runId: "run-1", channelFactory: signals.factory } });
    await vi.waitFor(() => expect(document.querySelector(".standing")?.textContent).toBe("Running"));

    // Another run's signal is not this card's.
    signals.signal({ type: "workflow_run_updated", run_id: "run-2" });
    signals.signal({ type: "workflow_run_updated", run_id: "run-1" });
    signals.signal({ type: "workflow_run_updated", run_id: "run-1" });
    await vi.advanceTimersByTimeAsync(2_000);
    await vi.waitFor(() => expect(document.querySelector(".standing")?.textContent).toBe("Waiting for a decision"));
    expect(fetch).toHaveBeenCalledTimes(2);

    signals.reconnect();
    await vi.advanceTimersByTimeAsync(2_000);
    await vi.waitFor(() => expect(document.querySelector(".standing")?.textContent).toBe("Finished"));
    expect(signals.close).toHaveBeenCalledOnce();
  });

  it("says a run that is no longer kept is gone", async () => {
    answering(null);
    const signals = channel();
    component = mount(WorkflowRunStanding, { target: document.body, props: { runId: "run-1", channelFactory: signals.factory } });
    await vi.waitFor(() => expect(document.querySelector(".standing")?.textContent).toBe("No longer kept"));
    flushSync();
    expect(signals.close).toHaveBeenCalledOnce();
  });

  it("closes its subscription when the card goes", async () => {
    answering(runDetail("running"));
    const signals = channel();
    component = mount(WorkflowRunStanding, { target: document.body, props: { runId: "run-1", channelFactory: signals.factory } });
    await vi.waitFor(() => expect(document.querySelector(".standing")?.textContent).toBe("Running"));
    unmount(component);
    component = undefined;
    expect(signals.close).toHaveBeenCalledOnce();
  });
});
