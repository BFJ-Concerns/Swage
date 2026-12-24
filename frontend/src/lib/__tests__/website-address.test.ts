import { expect, it } from "vitest";
import { websiteOf } from "../website-address";

it("takes the site from whatever address of it is typed", () => {
  expect(websiteOf("example.org")).toBe("https://example.org");
  expect(websiteOf(" https://Example.org/login?next=1 ")).toBe("https://example.org");
  expect(websiteOf("localhost:3000")).toBe("https://localhost:3000");
  expect(websiteOf("http://nas.local:8080/")).toBe("http://nas.local:8080");
  for (const none of ["", "  ", "file:///etc", "ftp://example.org", "https://me@example.org", "two words"]) {
    expect(websiteOf(none), none).toBeNull();
  }
});
