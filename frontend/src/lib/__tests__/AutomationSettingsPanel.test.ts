// @vitest-environment jsdom
import "@testing-library/jest-dom/vitest";
import { afterEach, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";

vi.mock("../api/settings", () => ({ trustServiceAddress: vi.fn() }));
import { trustServiceAddress } from "../api/settings";
import AutomationSettingsPanel from "../components/settings/AutomationSettingsPanel.svelte";
import { emptySettings } from "./fixtures/settings";

let component: ReturnType<typeof mount> | undefined;
afterEach(() => {
  if (component) unmount(component);
  component = undefined;
  document.body.innerHTML = "";
});

it("names every Automation input and visibly labels approval-default, context and permission fields", () => {
  const settings = emptySettings();
  settings.tools.search = { provider_type: "searxng", base_url: "https://search.example.org" };
  component = mount(AutomationSettingsPanel, { target: document.body, props: { settings } });
  flushSync();
  for (const input of document.querySelectorAll("input, textarea, select")) {
    expect.soft(input).toHaveAccessibleName();
  }
  for (const name of [
    "Approval timeout", "Context assembly", "Context assembly timeout",
    "Context token budget", "Tool allow rules", "Tool deny rules", "Tool bundles",
  ]) {
    const label = [...document.querySelectorAll("label")].find((label) => label.textContent?.trim() === name);
    expect.soft(label, `${name}: visible associated label`).toBeDefined();
    const input = label?.control;
    expect.soft(input, `${name}: labelled control`).toBeTruthy();
    if (input) expect.soft(input).toHaveAccessibleName(name);
  }
});

it("locates an empty bundle JSON input at line 1 column 1", () => {
  component = mount(AutomationSettingsPanel, { target: document.body, props: { settings: emptySettings() } });
  flushSync();
  const editor = document.querySelector<HTMLTextAreaElement>('[aria-label="Tool bundles"]')!;
  editor.value = "";
  editor.dispatchEvent(new Event("input", { bubbles: true }));
  flushSync();
  expect(editor).toHaveAttribute("aria-invalid", "true");
  expect(document.querySelector('[role="alert"]')).toHaveTextContent("invalid JSON at line 1, column 1");
});

it("sets the shell command time limit among the tools", () => {
  component = mount(AutomationSettingsPanel, { target: document.body, props: { settings: emptySettings() } });
  flushSync();
  const limit = document.querySelector<HTMLInputElement>('[aria-label="Shell command time limit in seconds"]')!;
  expect(limit.value).toBe("30");
  expect(limit.min).toBe("1");
});

it("names old servers to connect to, one to a line, and says what that gives up", () => {
  const settings = emptySettings();
  component = mount(AutomationSettingsPanel, { target: document.body, props: { settings } });
  flushSync();
  const servers = document.querySelector<HTMLTextAreaElement>('[aria-label="Old servers"]')!;
  expect(servers.value).toBe("");
  expect(servers.closest(".setting")).toHaveTextContent("could read or change what is sent");
});

it("offers to trust the search address the gateway holds, and not one still being typed", async () => {
  const settings = emptySettings();
  settings.tools.search = { provider_type: "searxng", base_url: "https://search.example.org" };
  settings.agent_set_addresses = ["tools.search.base_url"];
  vi.mocked(trustServiceAddress).mockResolvedValue({ ...emptySettings(), agent_set_addresses: [] });
  component = mount(AutomationSettingsPanel, {
    target: document.body,
    props: { settings, savedSearch: { provider_type: "searxng", base_url: "https://search.example.org" } },
  });
  flushSync();
  const trust = () => [...document.querySelectorAll("button")].find((button) => button.textContent?.trim() === "Trust this address");
  const address = document.querySelector<HTMLInputElement>('[aria-label="Search base URL"]')!;
  const type = (value: string) => {
    address.value = value;
    address.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
  };
  expect(trust()).toBeDefined();

  type("https://search.example.org/draft");
  expect(trust()).toBeUndefined();

  type("https://search.example.org");
  trust()!.click();
  await vi.waitFor(() => expect(trustServiceAddress).toHaveBeenCalledWith({
    tools: { search: { base_url: "https://search.example.org" } },
  }));
});
