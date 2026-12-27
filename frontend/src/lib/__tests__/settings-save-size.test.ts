import { expect, it, vi } from "vitest";
import { saveSettings } from "../api/settings";
import * as client from "../protocol/client";
import type { ModelAnswers } from "../protocol/ModelAnswers";
import type { ModelSettings } from "../protocol/ModelSettings";

vi.mock("../protocol/client", () => ({ saveSettings: vi.fn(), listSecrets: vi.fn() }));

const yes = { answer: true, source: "listing", why: "The provider lists this capability for the model." } as const;
const no = { answer: false, source: "protocol_default", why: "The provider's protocol does not declare this capability." } as const;
const answers: ModelAnswers = {
  accepts_supplied_reasoning: no, drops_earlier_reasoning: no,
  reads_images: yes, supports_tools: yes, several_tool_calls: yes,
  effort_change_costs_cache: no,
  effort: { ...yes, answer: { control: "levels", levels: ["low", "medium", "high"], can_disable: true } },
};

it.each([471, 1000])("saves one edit and a bulk edit with %i listed models", async count => {
  const models: Record<string, ModelSettings> = {};
  for (let i = 0; i < count; i++) {
    models[`remote/model-${i}`] = {
      provider_id: "remote", model_id: `model-${i}`, aliases: [], offered: true,
      from_listing: true, answers, found: answers,
      listed: { name: `Model ${i}`, context_window: 131072, reads_images: true, supports_tools: true },
    };
  }
  const baseline = {
    default_provider: "remote", providers: { remote: { protocol: "openai" as const, base_url: "https://example.test/v1" } },
    default_model: "remote/model-0", models, generation_presets: {},
  };
  const sizes: number[] = [];
  for (const changed of [1, count - 1]) {
    const draft = structuredClone(models);
    for (let i = 1; i <= changed; i++) draft[`remote/model-${i}`].offered = false;
    await saveSettings({ ...baseline, models: draft, model_baseline: baseline });
    const sent = vi.mocked(client.saveSettings).mock.calls.at(-1)![0];
    const bytes = new TextEncoder().encode(JSON.stringify(sent)).length;
    sizes.push(bytes);
    expect(sent.models["remote/model-1"].offered).toBe(false);
    expect(sent.model_baseline?.models["remote/model-1"].offered).toBe(true);
  }
  expect(sizes[0]).toBeLessThan(1024);
  expect(sizes[1]).toBeLessThan(2 * 1024 * 1024);
});
