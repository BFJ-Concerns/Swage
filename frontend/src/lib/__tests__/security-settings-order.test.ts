// @vitest-environment jsdom
// The order in which install security readings are shown, through the real
// API layer: only the gateway calls are stood in for.
import { afterEach, expect, it, vi } from "vitest";
import { mount, unmount } from "svelte";
import SecuritySettingsPanel from "../components/settings/SecuritySettingsPanel.svelte";
import { saveInstallSecuritySettings } from "../api/settings";
import * as client from "../protocol/client";
import type { SecuritySettingsResponse } from "../protocol/SecuritySettingsResponse";
import { savedInstallSecurity } from "../stores/install-security";

vi.mock("../protocol/client", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../protocol/client")>()),
  getInstallSecuritySettings: vi.fn(),
  saveInstallSecuritySettings: vi.fn(),
}));

let component: ReturnType<typeof mount> | null = null;
afterEach(() => {
  if (component) unmount(component);
  component = null;
  document.body.innerHTML = "";
  vi.resetAllMocks();
  savedInstallSecurity.set(null);
});
async function settle() {
  for (let i = 0; i < 12; i++) await new Promise(resolve => setTimeout(resolve, 0));
}
function reading(enabled: boolean): SecuritySettingsResponse {
  return {
    available_tools: ["shell"],
    scope: { kind: "install" },
    effective: { waits_for_yes: ["administrator", "unconfined", "private"], local_sockets: [], egress_hosts: [], browser_hosts: [], environment_passthrough: [], sandbox_enabled: enabled, sandbox_network: "open", access_gate: "token", require_approval: [], permission_preset: "workspace", ask_before_changes: false, questions_skipped: false },
    overrides: enabled ? {} : { sandbox_enabled: false },
    relaxed: [],
  };
}
function held<T>(): { promise: Promise<T>; release: (value: T) => void } {
  let release!: (value: T) => void;
  return { promise: new Promise<T>(resolve => { release = resolve; }), release };
}

it("shows a save that completes after a reading the gateway answered before it", async () => {
  // The notice's save is sent and held at the gateway.
  const save = held<SecuritySettingsResponse>();
  vi.mocked(client.saveInstallSecuritySettings).mockReturnValueOnce(save.promise);
  const saving = saveInstallSecuritySettings({ sandbox_enabled: false });
  // Security opens and its reading, answered before the save applied, says on.
  vi.mocked(client.getInstallSecuritySettings).mockResolvedValue(reading(true));
  component = mount(SecuritySettingsPanel, { target: document.body, props: { topicId: null } });
  await settle();
  expect(document.body.textContent).toContain("Sandbox: On");
  save.release(reading(false));
  await saving;
  await settle();
  expect(document.body.textContent).toContain("Sandbox: Off");
  expect(document.querySelector<HTMLSelectElement>('[aria-label="Sandbox for this installation"]')!.value).toBe("off");
});

it("reads the install again when two saves were on their way at once", async () => {
  const first = held<SecuritySettingsResponse>();
  const second = held<SecuritySettingsResponse>();
  vi.mocked(client.saveInstallSecuritySettings)
    .mockReturnValueOnce(first.promise)
    .mockReturnValueOnce(second.promise);
  vi.mocked(client.getInstallSecuritySettings).mockResolvedValue(reading(false));
  const shown: boolean[] = [];
  const unsubscribe = savedInstallSecurity.subscribe(saved => {
    if (saved) shown.push(saved.value.effective.sandbox_enabled);
  });
  const saves = [
    saveInstallSecuritySettings({ sandbox_enabled: false }),
    saveInstallSecuritySettings({ sandbox_network: "none" }),
  ];
  // The second answers first; the first's answer may predate the second.
  second.release(reading(false));
  await settle();
  first.release(reading(true));
  await Promise.all(saves);
  await settle();
  unsubscribe();
  expect(client.getInstallSecuritySettings).toHaveBeenCalledTimes(1);
  expect(shown.at(-1), "the gateway's own reading after both saves is shown last").toBe(false);
});
