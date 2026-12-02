// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { mount, unmount } from "svelte";
import PermissionPresetControl from "../components/PermissionPresetControl.svelte";
import * as generated from "../protocol/client";
import type { WorkSurfaceChannel } from "../api/work-surface";
import type { ServerEvent } from "../types";

vi.mock("../protocol/client", () => ({ getPermissionPreset: vi.fn(), switchPermissionPreset: vi.fn() }));

let component: ReturnType<typeof mount>;
afterEach(() => { unmount(component); document.body.innerHTML = ""; vi.resetAllMocks(); });
async function settle() {
  for (let i = 0; i < 12; i++) await new Promise(resolve => setTimeout(resolve, 0));
}

function fakeChannel() {
  const handlers: ((event: ServerEvent) => void)[] = [];
  const channel: WorkSurfaceChannel & { closed: boolean } = {
    closed: false,
    onSignal: (handler) => { handlers.push(handler); },
    onReconnect: () => {},
    close() { this.closed = true; },
  };
  return { channel, signal: (event: ServerEvent) => handlers.forEach((handler) => handler(event)) };
}

const shown = () => (document.querySelector("select") as HTMLSelectElement).value;

it("shows a switch made from another client when the session signal arrives", async () => {
  const fake = fakeChannel();
  vi.mocked(generated.getPermissionPreset).mockResolvedValue({ status: "current", preset: "workspace" });
  component = mount(PermissionPresetControl, {
    target: document.body,
    props: { sessionId: "s1", initial: "workspace", openChannel: () => fake.channel },
  });
  await settle();
  expect(shown()).toBe("workspace");

  vi.mocked(generated.getPermissionPreset).mockResolvedValue({ status: "current", preset: "read_only" });
  fake.signal({ type: "session_updated", session_id: "other" });
  await settle();
  expect(shown()).toBe("workspace");

  fake.signal({ type: "session_updated", session_id: "s1" });
  await settle();
  expect(shown()).toBe("read_only");
  expect(generated.getPermissionPreset).toHaveBeenLastCalledWith("s1");
});
