import { afterEach, describe, expect, it, vi } from "vitest";
import { get } from "svelte/store";

vi.mock("../api/conversations", () => ({
  getConversationEffort: vi.fn(),
  setConversationEffort: vi.fn(),
}));

import * as conversationsApi from "../api/conversations";
import { changeSessionEffort, forgetSessionEffort, readSessionEffort, sessionEfforts } from "../stores/session-effort";
import type { Effort } from "../protocol/Effort";

function heldAnswers(): ((effort: Effort | null) => void)[] {
  const answers: ((effort: Effort | null) => void)[] = [];
  vi.mocked(conversationsApi.getConversationEffort).mockImplementation(() =>
    new Promise((answer) => { answers.push(answer); }));
  return answers;
}

const held = () => get(sessionEfforts).get("session")?.held;

describe("session effort", () => {
  afterEach(async () => {
    for (let tick = 0; tick < 5; tick++) await Promise.resolve();
    vi.mocked(conversationsApi.getConversationEffort).mockReset();
    vi.mocked(conversationsApi.setConversationEffort).mockReset();
    forgetSessionEffort("session");
  });

  it("keeps the answer to the latest read where an earlier one arrives after it", async () => {
    const answers = heldAnswers();
    const older = readSessionEffort("session");
    const newer = readSessionEffort("session");
    answers[1]("high");
    await newer;
    answers[0]("low");
    await older;
    expect(held()).toBe("high");
  });

  it("keeps an earlier read's answer where it arrives before a later read's", async () => {
    const answers = heldAnswers();
    const older = readSessionEffort("session");
    const newer = readSessionEffort("session");
    answers[0]("low");
    await older;
    expect(held()).toBe("low");
    answers[1]("high");
    await newer;
    expect(held()).toBe("high");
  });

  it("does not take a read asked before a change landed over the effort the change left", async () => {
    const answers = heldAnswers();
    vi.mocked(conversationsApi.setConversationEffort).mockResolvedValue("high");
    const read = readSessionEffort("session");
    await changeSessionEffort("session", "high");
    answers[0]("low");
    await read;
    expect(held()).toBe("high");
  });
});
