import { afterEach, describe, expect, it, vi } from "vitest";
import { get } from "svelte/store";

vi.mock("../api/conversations", () => ({
  getConversationEffort: vi.fn(),
  setConversationEffort: vi.fn(),
}));

import * as conversationsApi from "../api/conversations";
import { askSessionEffort, changeSessionEffort, forgetSessionEffort, readSessionEffort, sessionEfforts } from "../stores/session-effort";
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

  // A change held at the gateway until the test lets it land.
  function heldChanges(): ((effort: Effort | null) => void)[] {
    const changes: ((effort: Effort | null) => void)[] = [];
    vi.mocked(conversationsApi.setConversationEffort).mockImplementation(() =>
      new Promise((land) => { changes.push(land); }));
    return changes;
  }
  const changing = () => get(sessionEfforts).get("session")?.changing;

  it("ends a change at what the gateway holds where another client changed it after the change was answered", async () => {
    const answers = heldAnswers();
    const changes = heldChanges();
    const change = changeSessionEffort("session", "high");
    await vi.waitFor(() => expect(changes).toHaveLength(1));
    // The other client's change reaches this browser before the answer to
    // this one does.
    const read = readSessionEffort("session");
    answers[0]("off");
    await read;
    changes[0]("high");
    await vi.waitFor(() => expect(answers).toHaveLength(2));
    expect(changing()).toBe(1);
    answers[1]("off");
    await change;
    expect(held()).toBe("off");
    expect(changing()).toBe(0);
  });

  it("ends a change at what the gateway holds where a read asked before it landed is answered after it", async () => {
    const answers = heldAnswers();
    const changes = heldChanges();
    const change = changeSessionEffort("session", "high");
    await vi.waitFor(() => expect(changes).toHaveLength(1));
    const read = readSessionEffort("session");
    changes[0]("high");
    await vi.waitFor(() => expect(answers).toHaveLength(2));
    answers[0]("off");
    await read;
    expect(held()).toBe("high");
    answers[1]("off");
    await change;
    expect(held()).toBe("off");
  });

  it("keeps the effort a change was answered with where the read after it fails", async () => {
    vi.mocked(conversationsApi.getConversationEffort).mockRejectedValue(new Error("the gateway is away"));
    vi.mocked(conversationsApi.setConversationEffort).mockResolvedValue("high");
    await changeSessionEffort("session", "high");
    expect(held()).toBe("high");
    expect(changing()).toBe(0);
  });

  it("keeps an effort answered with a conversation where a later read of the effort alone fails", async () => {
    askSessionEffort("session")("low");
    askSessionEffort("session")("high");
    vi.mocked(conversationsApi.getConversationEffort).mockRejectedValue(new Error("the gateway is away"));
    await readSessionEffort("session");
    expect(held()).toBe("high");
  });
});
