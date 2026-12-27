// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import SettingsPage from "../components/SettingsPage.svelte";
import type { ModelAnswer } from "../protocol/ModelAnswer";
import type { ProviderCapabilitiesRequest } from "../protocol/ProviderCapabilitiesRequest";
import { emptySettings } from "./fixtures/settings";
import { fetchSettings } from "../api/settings";

vi.mock("../api/plugins", () => ({
  readPluginListing: async () => ({ plugins: [], provider_calls: { file: "", wrappers: [] } }),
}));
vi.mock("../api/settings", () => ({
  fetchSettings: vi.fn(),
  fetchSettingsChoices: async () => ({ catalogues: [] }),
  fetchProviderSecrets: async () => ({ secrets: [] }),
  fetchProviderWrappers: async () => ({ file: "", saved: [], restart_required: false, offered: [] }),
  describeProviderCapabilities: async ({ models }: ProviderCapabilitiesRequest) => ({
    effort_choices: Object.fromEntries(Object.entries(models).map(([key, model]) => [
      key, { levels: model.effort?.control === "levels" ? model.effort.levels : [], served_default: model.listed_default_effort },
    ])),
    effort_change_costs_cache: {},
  }),
}));

let component: ReturnType<typeof mount>;
afterEach(() => {
  unmount(component);
  document.body.innerHTML = "";
});

function catalogue() {
  const settings = emptySettings();
  settings.providers.local = { protocol: "openai", has_credential: false };
  settings.default_provider = "local";
  settings.default_model = "main";
  settings.light_model = "quick";
  for (const key of ["quick", "main", "extra"]) {
    settings.models[key] = { model_id: key, provider_id: "local", aliases: [] };
  }
  return settings;
}

async function open(settings: ReturnType<typeof catalogue>) {
  vi.mocked(fetchSettings).mockResolvedValue(settings);
  component = mount(SettingsPage, { target: document.body, props: { tab: "providers", provider: "local" } });
  await vi.waitFor(() => expect(document.querySelector('[aria-label="Offer quick"]')).toBeTruthy());
}

const button = (label: string) => document.querySelector<HTMLButtonElement>(`button[aria-label^="${label}"]`)!;
const byText = (text: string) => [...document.querySelectorAll("button")].find(item => item.textContent?.trim() === text)!;

it("keeps Light work on through individual, bulk and filtered exclusive switches until cleared", async () => {
  await open(catalogue());
  expect(button("Offer quick").disabled).toBe(true);
  expect(document.body.textContent).toContain("quick (Light work)");
  flushSync(() => byText("Switch off").click());
  expect(button("Offer quick").getAttribute("aria-checked")).toBe("true");
  expect(button("Offer main").getAttribute("aria-checked")).toBe("false");
  flushSync(() => byText("Switch on").click());
  const search = document.querySelector<HTMLInputElement>(".models-head input")!;
  function filter(text: string) {
    search.value = text;
    flushSync(() => search.dispatchEvent(new Event("input")));
  }
  filter("main");
  flushSync(() => button("Offer only main").click());
  filter("");
  expect(button("Offer quick").getAttribute("aria-checked")).toBe("true");
  expect(button("Offer extra").getAttribute("aria-checked")).toBe("false");
  const light = document.querySelector<HTMLSelectElement>("#light-model")!;
  light.value = "";
  flushSync(() => light.dispatchEvent(new Event("change", { bubbles: true })));
  expect(button("Offer quick").disabled).toBe(false);
});

it("drops the saved source when clearing overrides with no detected answer, and updates narrowed effort", async () => {
  const settings = catalogue();
  const row = settings.models.main;
  const answer: ModelAnswer = { answer: true, source: "protocol_default", why: "Default" };
  row.found = {
    accepts_supplied_reasoning: answer, drops_earlier_reasoning: answer,
    reads_images: answer, supports_tools: answer, effort_change_costs_cache: answer,
  };
  const effort = { control: "levels", levels: ["low", "medium", "high"], can_disable: false } as const;
  row.capabilities = { several_tool_calls: true, effort: { ...effort, levels: [...effort.levels] } };
  row.answers = {
    ...row.found, several_tool_calls: { ...answer, source: "model" },
    effort: { answer: row.capabilities.effort!, source: "model", why: "Override" },
  };
  row.default_effort = "high";
  row.listed = { default_effort: "low" };
  settings.model_effort_choices.main = { levels: [...effort.levels], served_default: "high" };
  await open(settings);
  flushSync(() => button("Settings for main").click());
  const facts = () => document.querySelector(".model-row.open .model-facts")!.textContent;
  expect(facts()).toContain("Low, Medium, High");
  const calls = document.querySelector<HTMLSelectElement>("#main-several_tool_calls")!;
  calls.value = "";
  flushSync(() => calls.dispatchEvent(new Event("change", { bubbles: true })));
  expect(facts()).not.toContain("Set on this model");
  flushSync(() => byText("Change supported effort").click());
  flushSync(() => document.querySelector<HTMLInputElement>('.effort-control input[value="high"]')!.click());
  flushSync(() => byText("Apply effort control").click());
  await vi.waitFor(() => expect(facts()).toContain("Low, Medium · Cannot switch off (Your setting)"));
  const detail = document.querySelector("#main-effort")!.parentElement!;
  expect(detail.textContent).toContain("High (unavailable)");
  expect(detail.textContent).not.toContain("Swage sends Low instead.");
  flushSync(() => byText("Use detected effort control").click());
  await vi.waitFor(() => expect(facts()).not.toContain("Your setting"));
  expect(facts()).not.toContain("Set on this model");
});
