import { describe, expect, it } from "vitest";

import type { MessageView } from "../types";

describe("MessageView parts", () => {
  it("can represent a text-only row appended on the page, which carries no parts", () => {
    const msg: MessageView = {
      role: "assistant",
      content: "Hello",
      timestamp: "2025-01-01T00:00:00Z",
      turn_state: "completed",
    };

    expect("parts" in msg).toBe(false);
    expect(msg.parts).toBeUndefined();
  });
});
