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
  settings.tools.bundles = { research: ["web_search"] };
  component = mount(AutomationSettingsPanel, { target: document.body, props: { settings } });
  flushSync();
  for (const input of document.querySelectorAll("input, textarea, select")) {
    expect.soft(input).toHaveAccessibleName();
  }
  for (const name of ["Approval timeout", "Context assembly", "Context assembly timeout", "Context token budget"]) {
    const label = [...document.querySelectorAll("label")].find((label) => label.textContent?.trim() === name);
    expect.soft(label, `${name}: visible associated label`).toBeDefined();
    const input = label?.control;
    expect.soft(input, `${name}: labelled control`).toBeTruthy();
    if (input) expect.soft(input).toHaveAccessibleName(name);
  }
  // A list is named by its visible words, and the field that adds to it by those words too.
  for (const name of ["Tool allow rules", "Tool deny rules"]) {
    const label = [...document.querySelectorAll("label")].find((label) => label.textContent?.trim() === name);
    expect.soft(label, `${name}: visible associated label`).toBeDefined();
    expect.soft(label?.control, `${name}: labelled control`).toHaveAccessibleName(`Add to ${name}`);
    expect.soft(document.querySelector(`[role="group"][aria-label="${name}"]`), `${name}: the list`).not.toBeNull();
  }
  const bundles = [...document.querySelectorAll('[role="group"]')].find((group) => group.querySelector('[aria-label="Name for a new bundle"]'));
  expect(bundles).toHaveAccessibleName("Tool bundles");
});

it("says what each tool a rule names does, and which entry the installation does not have", () => {
  const settings = emptySettings();
  settings.tools.allow = ["*", "research"];
  settings.tools.deny = ["shell", "browser_*", "gone_tool"];
  settings.tools.bundles = { research: ["web_search", "web_fetch"] };
  component = mount(AutomationSettingsPanel, {
    target: document.body,
    props: {
      settings,
      choices: {
        catalogues: [{
          catalogue: "tool",
          choices: [
            { value: "shell", description: "Runs a command on the machine.", group: "Built in" },
            { value: "web_search", description: "Searches the web.", group: "Built in" },
            { value: "web_fetch", description: "Reads a page.", group: "Built in" },
          ],
        }],
      },
    },
  });
  flushSync();
  const entries = (list: string) => [...document.querySelectorAll(`[role="group"][aria-label="${list}"] li`)]
    .map((entry) => entry.querySelector(".what")!.textContent!.replace(/\s+/g, " ").trim());

  expect(entries("Tool allow rules")).toEqual([
    "* All standard tools (excludes sensitive tools, which must be granted by name or through a bundle).",
    "research Stands for web_search, web_fetch.",
  ]);
  expect(entries("Tool deny rules")).toEqual([
    "shell Runs a command on the machine.",
    "browser_* A pattern: every tool whose name it matches is withheld.",
    "gone_tool Not among what is offered here now.",
  ]);
  expect(entries("Tools in research")).toEqual(["web_search Searches the web.", "web_fetch Reads a page."]);
});

it("keeps a bundle that an approval rule names under its name, whichever form the rule takes", () => {
  const settings = emptySettings();
  settings.tools.bundles = { risky: ["shell"], slow: ["web_fetch"], reading: ["file_read"] };
  // A rule that names a tool, or a bundle since removed, holds no bundle here.
  settings.tools.require_approval = ["risky", { tool: "slow", timeout: 30 }, "file_read", "gone"];
  component = mount(AutomationSettingsPanel, { target: document.body, props: { settings } });
  flushSync();
  const name = (bundle: string) => document.querySelector<HTMLInputElement>(`input[aria-label="Name of the bundle ${bundle}"]`)!;
  const remove = (bundle: string) => document.querySelector<HTMLButtonElement>(`button[aria-label="Remove the bundle ${bundle}"]`)!;
  for (const bundle of ["risky", "slow"]) {
    expect(name(bundle).readOnly, bundle).toBe(true);
    expect(remove(bundle), bundle).toBeDisabled();
  }
  expect(name("reading").readOnly).toBe(false);
  expect(remove("reading")).toBeEnabled();
});

it("holds back its judgement of an entry until the installation's tools have been read", () => {
  const settings = emptySettings();
  settings.tools.deny = ["shell"];
  component = mount(AutomationSettingsPanel, { target: document.body, props: { settings } });
  flushSync();
  expect(document.querySelector('[role="group"][aria-label="Tool deny rules"] li')).toHaveTextContent(/^shell\s*Remove$/);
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

it("shows both meanings of a shared name and keeps the tool when the bundle moves", () => {
  const settings = emptySettings();
  settings.tools.allow = ["shell"];
  settings.tools.require_approval = [];
  settings.tools.deny = ["shell"];
  settings.tools.bundles = { shell: ["web_search"] };
  component = mount(AutomationSettingsPanel, { target: document.body, props: {
    settings, choices: { catalogues: [{ catalogue: "tool", choices: [
      { value: "shell", description: "Runs a command.", group: "Built in" },
    ] }] },
  } });
  flushSync();
  for (const label of ["Tool allow rules", "Tool deny rules"]) {
    const entry = document.querySelector(`[aria-label="${label}"] li`);
    expect.soft(entry).toHaveTextContent("Runs a command.");
    expect.soft(entry).toHaveTextContent("web_search");
  }
  const field = document.querySelector<HTMLInputElement>('[aria-label="Name of the bundle shell"]')!;
  field.value = "research";
  field.dispatchEvent(new Event("change", { bubbles: true }));
  flushSync();
  for (const label of ["Tool allow rules", "Tool deny rules"]) {
    const names = [...document.querySelectorAll(`[aria-label="${label}"] li .name`)].map((el) => el.textContent);
    expect.soft(names).toEqual(["shell", "research"]);
  }
});

it.each(["browser_**", "[", "file_["])("does not promise that %s withholds tools", (pattern) => {
  const settings = emptySettings();
  settings.tools.deny = [pattern];
  component = mount(AutomationSettingsPanel, { target: document.body, props: { settings } });
  flushSync();
  expect(document.querySelector('[aria-label="Tool deny rules"] li')).not.toHaveTextContent("every tool whose name it matches is withheld");
});

it("refuses a bundle rename that would grant another tool", () => {
  const settings = emptySettings();
  settings.tools.allow = ["research"];
  settings.tools.bundles = { research: ["web_search"] };
  component = mount(AutomationSettingsPanel, { target: document.body, props: {
    settings, choices: { catalogues: [{ catalogue: "tool", choices: [
      { value: "shell", description: "Runs a command.", group: "Built in" },
    ] }] },
  } });
  flushSync();
  const field = document.querySelector<HTMLInputElement>('[aria-label="Name of the bundle research"]')!;
  field.value = "shell";
  field.dispatchEvent(new Event("change", { bubbles: true }));
  flushSync();
  expect(field.value).toBe("research");
  expect(document.querySelector('[role="alert"]')).toHaveTextContent("would change access");
});

for (const list of ["allow", "deny"] as const) {
  it.each([["shell", "research"], ["research", "shell"]])(`protects ${list} rules when renaming %s to %s without a catalogue`, (from, to) => {
    const settings = emptySettings();
    settings.tools.require_approval = [];
    settings.tools[list] = [from];
    settings.tools.bundles = { [from]: ["web_search"] };
    component = mount(AutomationSettingsPanel, { target: document.body, props: { settings, choices: null } });
    flushSync();
    const field = document.querySelector<HTMLInputElement>(`[aria-label="Name of the bundle ${from}"]`)!;
    field.value = to;
    field.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    expect(field.value).toBe(from);
    expect(document.querySelector('[role="alert"]')).toHaveTextContent("tool list");
    expect(settings.tools[list]).toEqual([from]);
  });
}

for (const list of ["allow", "deny"] as const) {
  it.each([["echo", "research"], ["research", "echo"]])(`protects ${list} rules when renaming %s to %s while the echo plugin cannot serve`, (from, to) => {
    const settings = emptySettings();
    settings.tools.require_approval = [];
    settings.tools[list] = [from];
    settings.tools.bundles = { [from]: ["web_search"] };
    const choices = { catalogues: [{ catalogue: "tool" as const, choices: [] }], unavailable_tool_names: ["echo"] };
    component = mount(AutomationSettingsPanel, { target: document.body, props: { settings, choices } });
    flushSync();
    if (from === "echo") {
      expect(document.querySelector(`[aria-label="Tool ${list} rules"] li`)).toHaveTextContent("currently unavailable");
    }
    const field = document.querySelector<HTMLInputElement>(`[aria-label="Name of the bundle ${from}"]`)!;
    field.value = to;
    field.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    const entries = [...document.querySelectorAll(`[aria-label="Tool ${list} rules"] li .name`)].map((entry) => entry.textContent);
    if (from === "echo") {
      expect(entries).toEqual(["echo", "research"]);
      expect(document.querySelector(`[aria-label="Tool ${list} rules"] li`)).toHaveTextContent("Not among what is offered");
    } else {
      expect(field.value).toBe(from);
      expect(entries).toEqual([from]);
      expect(document.querySelector('[role="alert"]')).toHaveTextContent("would change access");
    }
  });
}

it.each([["allow", "put review in"], ["require_approval", "in place of checks: shell"]] as const)("says how to rename onto an existing %s rule", (list, words) => {
  const settings = emptySettings();
  settings.tools[list] = ["checks"];
  settings.tools.bundles = { review: ["shell"] };
  component = mount(AutomationSettingsPanel, { target: document.body, props: { settings, choices: { catalogues: [] } } });
  flushSync();
  const field = document.querySelector<HTMLInputElement>('[aria-label="Name of the bundle review"]')!;
  field.value = "checks";
  field.dispatchEvent(new Event("change", { bubbles: true }));
  flushSync();
  expect(field.value).toBe("review");
  expect(document.querySelector('[role="alert"]')).toHaveTextContent(words);
});

it("lets a deny rule already given the new name take hold", () => {
  const settings = emptySettings();
  settings.tools.deny = ["checks"];
  settings.tools.bundles = { review: ["shell"] };
  component = mount(AutomationSettingsPanel, { target: document.body, props: { settings, choices: { catalogues: [] } } });
  flushSync();
  const field = document.querySelector<HTMLInputElement>('[aria-label="Name of the bundle review"]')!;
  field.value = "checks";
  field.dispatchEvent(new Event("change", { bubbles: true }));
  flushSync();
  expect(document.querySelector('[role="alert"]')).toBeNull();
  expect(document.querySelector('[aria-label="Name of the bundle checks"]')).not.toBeNull();
  expect(document.querySelector('[aria-label="Tool deny rules"] li')).toHaveTextContent("Stands for shell");
});
