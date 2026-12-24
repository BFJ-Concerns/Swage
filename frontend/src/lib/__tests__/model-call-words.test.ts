import { describe, expect, it } from "vitest";

import { cachedInputWords, cacheVerdictWords, costWords, purposeWords, tokenCount } from "../model-call-words";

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

  it("groups token counts and tells a cost in dollars", () => {
    expect(tokenCount(1234567)).toBe("1,234,567");
    expect(costWords(0)).toBe("$0.0000");
    expect(costWords(1_230_000)).toBe("$0.0123");
    expect(costWords(250_000_000)).toBe("$2.50");
    expect(costWords(898)).toBe("under $0.0001");
  });
});
