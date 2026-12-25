/**
 * Guards semantic paint in authored styles and the registers used by schedule badges.
 */
// @ts-expect-error Vitest supplies Node APIs; the application has browser types.
import { readFileSync } from "node:fs";
import { mount, unmount } from "svelte";
import { describe, expect, it, vi } from "vitest";

import * as operatorApi from "../api/operator";
import activityPage from "../components/ActivityPage.svelte?raw";
import activityRecord from "../components/ActivityRecord.svelte?raw";
import agentPicker from "../components/AgentPicker.svelte?raw";
import appLayout from "../components/AppLayout.svelte?raw";
import connectionIndicator from "../components/ConnectionIndicator.svelte?raw";
import conversationChannel from "../components/ConversationChannel.svelte?raw";
import messageDisplay from "../components/MessageDisplay.svelte?raw";
import messageInput from "../components/MessageInput.svelte?raw";
import SchedulesPage from "../components/SchedulesPage.svelte";
import schedulesPage from "../components/SchedulesPage.svelte?raw";
import sessionIndex from "../components/SessionIndex.svelte?raw";
import statusBadge from "../components/StatusBadge.svelte?raw";
import surfaceLibrary from "../components/SurfaceLibrary.svelte?raw";
import toolCallDisplay from "../components/ToolCallDisplay.svelte?raw";
import toolCallGroup from "../components/ToolCallGroup.svelte?raw";
import turnContextInspector from "../components/TurnContextInspector.svelte?raw";
import accessibilitySettings from "../components/settings/AccessibilitySettingsPanel.svelte?raw";
import appearanceSettings from "../components/settings/AppearanceSettingsPanel.svelte?raw";
import codexProviderAuthentication from "../components/settings/CodexProviderAuthentication.svelte?raw";
import programAuthentication from "../components/settings/ProgramAuthentication.svelte?raw";
import providerConfiguration from "../components/settings/ProviderConfiguration.svelte?raw";
import providerCreation from "../components/settings/ProviderCreation.svelte?raw";
import providerDefaultModel from "../components/settings/ProviderDefaultModel.svelte?raw";
import providerModelManagement from "../components/settings/ProviderModelManagement.svelte?raw";
import type { ScheduleRun } from "../protocol/ScheduleRun";
import { makeSchedule } from "./fixtures/schedules";

// Vitest stubs CSS imports, including ?raw. Read the authored declarations.
const settingsControls = readFileSync("src/lib/components/settings/controls.css", "utf8");
const primitives = readFileSync("src/lib/styles/primitives.css", "utf8");
const tokens = readFileSync("src/lib/styles/tokens.css", "utf8");

const STYLED_SURFACES: Record<string, string> = {
  SettingsControls: settingsControls,
  Primitives: primitives,
  ActivityPage: activityPage,
  ActivityRecord: activityRecord,
  AgentPicker: agentPicker,
  AppLayout: appLayout,
  ConnectionIndicator: connectionIndicator,
  ConversationChannel: conversationChannel,
  MessageDisplay: messageDisplay,
  MessageInput: messageInput,
  SchedulesPage: schedulesPage,
  SessionIndex: sessionIndex,
  StatusBadge: statusBadge,
  SurfaceLibrary: surfaceLibrary,
  ToolCallDisplay: toolCallDisplay,
  ToolCallGroup: toolCallGroup,
  TurnContextInspector: turnContextInspector,
  AccessibilitySettingsPanel: accessibilitySettings,
  AppearanceSettingsPanel: appearanceSettings,
  CodexProviderAuthentication: codexProviderAuthentication,
  ProgramAuthentication: programAuthentication,
  ProviderConfiguration: providerConfiguration,
  ProviderCreation: providerCreation,
  ProviderDefaultModel: providerDefaultModel,
  ProviderModelManagement: providerModelManagement,
};

describe("design token styles", () => {
  it("keeps component and shared styles on semantic tokens rather than literal hex or rgba paint", () => {
    for (const [name, source] of Object.entries(STYLED_SURFACES)) {
      // Gradient masks use opaque black to set visibility, independent of the palette.
      const paint = source.replace(
        /^(\s*(?:-webkit-)?mask-image:\s*(?:linear|radial)-gradient\([^;]+;)/gm,
        (mask) => mask.replace(/#000\b/g, "black"),
      );
      expect(paint, name).not.toMatch(/(?:#[0-9a-f]{3,8}\b|rgba\s*\()/i);
    }
  });

  it("reserves the error token for connection, tool call and turn failures", () => {
    const connectionStyles = connectionIndicator.split("<style>")[1];
    const errorSelectors = [...connectionStyles.matchAll(/([^{}]+)\{[^{}]*var\(--error\)[^{}]*\}/g)]
      .map(([, selector]) => selector.trim());
    expect(errorSelectors).toEqual([".banner.error", ".error .dot"]);
    expect(toolCallDisplay).toMatch(/\.error \.tool-name\s*\{[^}]*color:\s*var\(--error\);/);
    expect(toolCallDisplay).toMatch(/\.error \.result-content\s*\{[^}]*border-left-color:\s*var\(--error\);/);
    expect(messageDisplay).toMatch(/\.turn-error\s*\{[^}]*border-left:\s*2px solid var\(--error\);/);
  });

  it("marks failures on the collapsed tool call group with the error token", () => {
    expect(toolCallGroup).toMatch(/\[data-state="failed"\] \.station\s*\{[^}]*background:\s*var\(--error\);/);
    expect(toolCallGroup).toMatch(/\.problems\s*\{[^}]*color:\s*var\(--error\);/);
  });

  it("keeps schedule badges on their semantic roles", async () => {
    const cases = [
      { id: "active", label: "Active", hue: "calm" },
      { id: "paused", label: "Paused", hue: "not-yet" },
      { id: "completed", label: "Finished", hue: "calm", state: "completed" },
      { id: "empty", label: "Finished, nothing said", hue: "calm", state: "completed_empty" },
      { id: "failed", label: "Failed", hue: "trouble", state: "failed" },
    ] as const;
    const list = vi.spyOn(operatorApi, "listSchedules").mockResolvedValue({
      schedules: cases.map((entry) => makeSchedule({
        id: entry.id,
        status: entry.id === "paused" ? "paused" : "active",
        ...("state" in entry && { spec: { kind: "one_shot", at: "2026-01-01T00:00:00Z" } }),
      })),
    });
    const history = vi.spyOn(operatorApi, "fetchScheduleRuns").mockImplementation(async (id) => {
      const entry = cases.find((candidate) => candidate.id === id);
      if (!entry || !("state" in entry)) throw new Error(`Unexpected run history for ${id}`);
      const run: ScheduleRun = {
        id: `run-${id}`,
        schedule_id: id,
        trigger: "tick",
        state: entry.state,
        session_deleted: false,
        created_at: "2026-01-01T00:00:00Z",
      };
      return { runs: [run] };
    });

    const target = document.createElement("div");
    const page = mount(SchedulesPage, { target, props: { topicId: null } });
    try {
      await vi.waitFor(() => {
        const labels = [...target.querySelectorAll<HTMLElement>('[aria-label="Schedules"] li span')];
        for (const { label, hue } of cases) {
          const badge = labels.find((element) => element.textContent?.trim() === label);
          expect(badge?.style.getPropertyValue("--badge-hue"), label).toBe(`var(--status-${hue}-hue)`);
        }
      });
      expect(tokens).toMatch(/\.theme-dark\s*\{[^}]*--status-trouble-hue:\s*var\(--error\);/);
      expect(tokens).toMatch(/\.theme-light\s*\{[^}]*--status-trouble-hue:\s*var\(--error\);/);
    } finally {
      await unmount(page);
      list.mockRestore();
      history.mockRestore();
    }
  });

  it("uses shared success, error and warning paint for schedule notices", () => {
    expect(schedulesPage).toMatch(/class="notice success" role="status"/);
    expect(schedulesPage).toMatch(/class="notice error" role="alert"/);
    expect(schedulesPage).toMatch(/class="notice warning" role="note"/);
    expect(primitives).toMatch(/\.notice\.success\s*\{[^}]*border-left-color:\s*var\(--success\);/);
    expect(primitives).toMatch(/\.notice\.error\s*\{[^}]*border-left-color:\s*var\(--error\);/);
    expect(primitives).toMatch(/\.notice\.warning\s*\{[^}]*border-left-color:\s*var\(--warning\);/);
  });
});
