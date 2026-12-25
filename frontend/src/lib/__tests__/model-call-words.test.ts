import { describe, expect, it } from "vitest";

import {
  cachedInputWords, cacheVerdictWords, costWords, programTurnsWords, purposeWords, tokenCount,
} from "../model-call-words";

describe("model call words", () => {
  it("says what a call was for, and says so where its record names no purpose", () => {
    expect(purposeWords("reply")).toBe("Agent's turn");
    expect(purposeWords("workflow_wake_check")).toBe("Workflow run's wake check");
    expect(purposeWords(null)).toBe("Not recorded");
    expect(purposeWords(undefined)).toBe("Not recorded");
  });

  it("says how a call fared with the prompt cache", () => {
    expect(cacheVerdictWords("served")).toBe("Served from cache");
    expect(cacheVerdictWords("lapsed")).toBe("Cache had lapsed");
  });

  it("tells the cache counts a provider reported and nothing where it reported none", () => {
    expect(cachedInputWords(1800, 150)).toBe("1,800 read from cache, 150 written to cache");
    expect(cachedInputWords(0, null)).toBe("0 read from cache");
    expect(cachedInputWords(null, undefined)).toBeNull();
  });

  it("says why an installed program's calls are missing and what it reported of them", () => {
    const reported = programTurnsWords({
      program: "Antigravity", provider_id: "google-plan", turns: 1, reported_calls: 1, input_tokens: 1200,
      output_tokens: null, output_turns: 0, cache_read_tokens: null, cache_write_tokens: null,
    });
    expect(reported.missing).toBe(
      "1 turn here ran in Antigravity, a program installed on this computer that sends its own requests to its model. "
        + "Swage never sees those requests, so the model calls made in that turn are not in this list or its totals.",
    );
    expect(reported.reported).toBe(
      "Antigravity reported 1 call of its own: 1,200 tokens in. It may have made others it did not report.",
    );

    // A turn recorded before its program was names the provider alone.
    const unnamed = programTurnsWords({
      program: null, provider_id: "codex", turns: 3, reported_calls: 0, input_tokens: null, output_tokens: null,
      output_turns: 0, cache_read_tokens: null, cache_write_tokens: null,
    });
    expect(unnamed.missing).toContain(
      "3 turns here ran in an installed program (the provider codex) that sends its own requests to its model.",
    );
    expect(unnamed.missing).toContain("the model calls made in those turns are not in this list");
    expect(unnamed.reported).toBe("The program reported none of the calls it made.");
  });

  it("gives tokens out among the calls' figures only where every turn has a count of them", () => {
    const codex = {
      program: "Codex", provider_id: "codex", turns: 2, reported_calls: 5, input_tokens: 63000,
      cache_read_tokens: 57800, cache_write_tokens: null,
    };
    expect(programTurnsWords({ ...codex, output_tokens: 420, output_turns: 2 }).reported).toBe(
      "Codex reported 5 calls of its own: 63,000 tokens in, 420 out, 57,800 read from cache. "
        + "It may have made others it did not report.",
    );
    expect(programTurnsWords({ ...codex, output_tokens: 300, output_turns: 1 }).reported).toBe(
      "Codex reported 5 calls of its own: 63,000 tokens in, 57,800 read from cache. "
        + "It may have made others it did not report. Tokens out are known for 1 of the 2 turns: 300.",
    );
    expect(programTurnsWords({ ...codex, output_tokens: null, output_turns: 0 }).reported).toBe(
      "Codex reported 5 calls of its own: 63,000 tokens in, 57,800 read from cache. "
        + "It may have made others it did not report.",
    );
  });

  it("groups token counts and tells a cost in dollars", () => {
    expect(tokenCount(1234567)).toBe("1,234,567");
    expect(costWords(0)).toBe("$0.0000");
    expect(costWords(1_230_000)).toBe("$0.0123");
    expect(costWords(250_000_000)).toBe("$2.50");
    expect(costWords(898)).toBe("under $0.0001");
  });
});
