// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import WorkflowRunStanding from "../components/WorkflowRunStanding.svelte";
import type { WorkSurfaceChannel } from "../api/work-surface";
import type { ServerEvent } from "../types";

type MountedComponent = ReturnType<typeof mount>;

function runDetail(state: string, open_decisions = 0) {
  return { state, open_decisions };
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
    expect(fetch).toHaveBeenCalledExactlyOnceWith("/api/workflow-runs/run-1/standing", { method: "GET" });
    expect(signals.close).toHaveBeenCalledOnce();
  });

  it.each(["parked", "interrupted"])("shows the ending when a run cannot resume from %s", async (state) => {
    answering({ ...runDetail(state), cannot_resume: true });
    const signals = channel();
    component = mount(WorkflowRunStanding, { target: document.body, props: { runId: "run-1", notice: true, channelFactory: signals.factory } });
    await vi.waitFor(() => expect(document.querySelector(".standing")?.textContent).toBe("Cannot resume"));
    expect(document.querySelector("a")?.getAttribute("href")).toBe("/workflow-runs/run-1");
    expect(document.querySelector("button")).toBeNull();
    expect(signals.close).toHaveBeenCalledOnce();
  });

  it("follows a going run to its ending, one read to a burst of signals", async () => {
    vi.useFakeTimers();
    const fetch = answering(
      runDetail("running"),
      runDetail("parked", 1),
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

  it("lets the person end the run left going after Stop", async () => {
    const fetch = answering(runDetail("running"), {}, runDetail("cancelled"));
    component = mount(WorkflowRunStanding, { target: document.body, props: { runId: "run-1", notice: true, channelFactory: channel().factory } });
    await vi.waitFor(() => expect(document.querySelector("button")?.textContent).toBe("Cancel run"));
    expect(document.querySelector("a")?.getAttribute("href")).toBe("/workflow-runs/run-1");
    document.querySelector("button")!.click();
    await vi.waitFor(() => expect(document.querySelector(".standing")?.textContent).toBe("Cancelled"));
    expect(fetch.mock.calls[1][0]).toBe("/api/workflow-runs/run-1/cancel");
    expect(document.querySelector("button")).toBeNull();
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
