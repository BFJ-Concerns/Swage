// @vitest-environment jsdom
import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { fetchOperatorOverview } from "../api/operator";
import DevicesPanel from "../components/DevicesPanel.svelte";
import type { OperatorDeviceSummary } from "../protocol/OperatorDeviceSummary";
import type { OperatorOverviewResponse } from "../protocol/OperatorOverviewResponse";

vi.mock("../api/operator", () => ({ fetchOperatorOverview: vi.fn() }));

const fetchOverview = vi.mocked(fetchOperatorOverview);
const connectedDevice: OperatorDeviceSummary = {
  device_id: "studio-01",
  label: "Studio workstation",
  kind: "remote",
  workspace_root: "/home/agent/studio",
  capabilities: ["shell", "file_read"],
  registered_at: "2030-07-10T11:00:00Z",
  state: "connected",
};

function overview(devices: OperatorDeviceSummary[] = []): OperatorOverviewResponse {
  return {
    gateway: {
      status: "running",
      health: "healthy",
      shutdown_requested: false,
      seconds_since_activity: 0,
      active_turn_count: 0,
      active_connection_count: 0,
    },
    sessions: [],
    workflow_runs: [],
    approvals: [],
    schedules: { schedules: [] },
    channels: { channels: [] },
    devices,
  };
}

let component: ReturnType<typeof mount> | undefined;

function openPanel() {
  component = mount(DevicesPanel, { target: document.body });
  flushSync();
  const panel = document.querySelector<HTMLElement>('section[aria-label="Attached devices"]')!;
  expect(panel).toHaveAccessibleName("Attached devices");
  return panel;
}

afterEach(async () => {
  if (component) await unmount(component);
  component = undefined;
  document.body.replaceChildren();
  fetchOverview.mockReset();
  vi.useRealTimers();
});

describe("Devices settings", () => {
  it("shows loading until the first read completes, then explains an empty list", async () => {
    const response = Promise.withResolvers<OperatorOverviewResponse>();
    fetchOverview.mockReturnValueOnce(response.promise);
    const panel = openPanel();

    expect(fetchOverview).toHaveBeenCalledTimes(1);
    expect(panel).toHaveTextContent("Reading the device list…");
    expect(panel).not.toHaveTextContent("No devices are attached");

    response.resolve(overview());
    await vi.waitFor(() => {
      expect(panel).toHaveTextContent("No devices are attached. An agent works on this machine only.");
      expect(panel).not.toHaveTextContent("Reading the device list…");
    });
  });

  it("lists connected, previously seen and newly registered devices with their details", async () => {
    vi.useFakeTimers({ toFake: ["Date"] });
    vi.setSystemTime(new Date("2030-07-10T12:00:00Z"));
    fetchOverview.mockResolvedValue(overview([
      connectedDevice,
      {
        ...connectedDevice,
        device_id: "workshop-02",
        label: null,
        workspace_root: "/home/agent/workshop",
        state: "disconnected",
        last_seen_at: "2030-07-10T11:55:00Z",
      },
      {
        ...connectedDevice,
        device_id: "spare-03",
        label: "Spare machine",
        workspace_root: "/home/agent/spare",
        state: "disconnected",
        capabilities: [],
      },
    ]));
    const panel = openPanel();

    await vi.waitFor(() => expect(panel.querySelectorAll("li")).toHaveLength(3));
    const [studio, workshop, spare] = panel.querySelectorAll("li");
    expect(studio).toHaveTextContent("Studio workstation");
    expect(studio).toHaveTextContent("Connected now");
    expect(Array.from(studio.querySelectorAll("dt, dd"), (field) => field.textContent)).toEqual([
      "Works in", "/home/agent/studio", "Device id", "studio-01", "Can run", "shell, file_read",
    ]);
    expect(workshop).toHaveTextContent("workshop-02");
    expect(workshop).toHaveTextContent("Not connected");
    expect(workshop).toHaveTextContent("Last seen 5m ago");
    expect(spare).toHaveTextContent("Spare machine");
    expect(spare).toHaveTextContent("Not connected");
    expect(spare).toHaveTextContent("Has not connected yet");
    expect(spare).toHaveTextContent("Nothing reported until it connects");
  });

  it("explains how to attach a device from the command line", () => {
    fetchOverview.mockResolvedValue(overview());
    openPanel();

    expect(document.querySelector("h2")).toHaveTextContent("Attach a device");
    expect(document.body).toHaveTextContent("one-time pairing code");
    expect(document.querySelector("code")).toHaveTextContent("swage device connect");
    expect(document.body).toHaveTextContent("Registration and pairing");
  });

  it("reports a failed read and a failed retry, then clears the alert after a successful retry", async () => {
    fetchOverview
      .mockRejectedValueOnce(new Error("The gateway is unavailable."))
      .mockRejectedValueOnce("unavailable")
      .mockResolvedValueOnce(overview([connectedDevice]));
    const panel = openPanel();
    const alert = () => panel.querySelector('[role="alert"]');

    await vi.waitFor(() => expect(alert()).toHaveTextContent("The gateway is unavailable."));
    expect(panel).not.toHaveTextContent("Reading the device list…");
    expect(panel).not.toHaveTextContent("No devices are attached");
    const retry = alert()!.querySelector("button")!;
    expect(retry).toHaveAccessibleName("Try again");
    expect(retry).toBeEnabled();
    retry.click();
    expect(fetchOverview).toHaveBeenCalledTimes(2);
    await vi.waitFor(() => expect(alert()).toHaveTextContent("The device list could not be read."));

    alert()!.querySelector("button")!.click();
    expect(fetchOverview).toHaveBeenCalledTimes(3);
    await vi.waitFor(() => {
      expect(panel).toHaveTextContent("Studio workstation");
      expect(alert()).toBeNull();
    });
  });

  it("does not submit another retry while the current retry is still pending", async () => {
    const response = Promise.withResolvers<OperatorOverviewResponse>();
    fetchOverview
      .mockRejectedValueOnce(new Error("The gateway is unavailable."))
      .mockReturnValue(response.promise);
    const panel = openPanel();
    await vi.waitFor(() => expect(panel.querySelector('[role="alert"]')).toBeInTheDocument());

    flushSync(() => panel.querySelector("button")!.click());
    expect(fetchOverview).toHaveBeenCalledTimes(2);
    flushSync(() => panel.querySelector("button")?.click());
    expect(fetchOverview).toHaveBeenCalledTimes(2);
  });

  it("keeps the last list visible on a refresh failure, recovers on the next refresh and stops on close", async () => {
    vi.useFakeTimers();
    fetchOverview
      .mockResolvedValueOnce(overview([connectedDevice]))
      .mockRejectedValueOnce(new Error("Could not refresh devices."))
      .mockResolvedValueOnce(overview([{
        ...connectedDevice,
        state: "disconnected",
        last_seen_at: "2030-07-10T12:00:00Z",
      }]));
    vi.setSystemTime(new Date("2030-07-10T12:05:00Z"));
    const panel = openPanel();
    await vi.advanceTimersByTimeAsync(0);
    expect(panel).toHaveTextContent("Connected now");

    await vi.advanceTimersByTimeAsync(15_000);
    expect(panel.querySelector('[role="alert"]')).toHaveTextContent("Could not refresh devices.");
    expect(panel).toHaveTextContent("Studio workstation");
    expect(panel).toHaveTextContent("Connected now");

    await vi.advanceTimersByTimeAsync(15_000);
    expect(panel.querySelector('[role="alert"]')).toBeNull();
    expect(panel).toHaveTextContent("Not connected");
    expect(panel).toHaveTextContent("Last seen 5m ago");
    expect(panel).not.toHaveTextContent("Connected now");

    await unmount(component!);
    component = undefined;
    await vi.advanceTimersByTimeAsync(15_000);
    expect(fetchOverview).toHaveBeenCalledTimes(3);
  });
});
