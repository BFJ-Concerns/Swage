/**
 * Palette guard for the status registers.
 *
 * Run the CLI verifier against tokens.css and check that the shared button
 * styles use the measured colour roles.
 */
import { describe, it, expect } from "vitest";
// @ts-expect-error Vitest supplies Node APIs. The application has browser types.
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
// @ts-expect-error Vitest supplies Node APIs. The application has browser types.
import { tmpdir } from "node:os";
// @ts-expect-error Vitest supplies Node APIs. The application has browser types.
import { join } from "node:path";
import { measure, RISO_CSS_PATH as TOKENS_CSS_PATH } from "../../../scripts/verify-status-hues.mjs";

describe("status register hues", () => {
  const result = measure(TOKENS_CSS_PATH);

  it("passes every AA contrast and ΔE00 role-separation check", () => {
    // A non-empty failures array is the script's own verdict — surface it
    // verbatim so a broken token names itself in the test output.
    expect(result.failures).toEqual([]);
    expect(result.ok).toBe(true);
  });

  it("keeps shared primary-button ink AA-safe on the accent fill", () => {
    const primaryFillRows = result.rows.filter(
      (r) => r.register === "--on-accent on --accent",
    );
    expect(primaryFillRows).toHaveLength(2);
    for (const row of primaryFillRows) {
      expect(row.contrast).toBeGreaterThanOrEqual(4.5);
    }
  });

  it("routes shared primary-button foreground paint through the AA-safe role", () => {
    const primitives = readFileSync("src/lib/styles/primitives.css", "utf8");
    const primaryRule = primitives.match(/\.btn\.primary\s*\{([^}]*)\}/)?.[1];
    expect(primaryRule).toMatch(/(?:^|;)\s*color:\s*var\(--on-accent\)\s*;/);
    expect(primaryRule).toMatch(/(?:^|;)\s*background:\s*var\(--accent\)\s*;/);
  });

  it("keeps the dark error red clear of the action orange (the collision fix)", () => {
    const darkErrorVsAccent = result.rows.find(
      (r) => r.scheme === "dark" && r.errorVsAccent != null,
    );
    // The dark --error/--accent gap was ~6 ΔE00 before this work; hold it wide.
    expect(darkErrorVsAccent?.errorVsAccent).toBeGreaterThan(15);
  });

  it("keeps confirmation feedback distinct from every dark status register", () => {
    const darkSuccessDistances = result.rows.filter(
      (r) => r.scheme === "dark" && r.successVsRegister != null,
    );
    expect(darkSuccessDistances).toHaveLength(6);
    for (const row of darkSuccessDistances) {
      expect(row.successVsRegister).toBeGreaterThanOrEqual(12);
    }
  });

  it("rejects an unresolved fallback that is not a colour", () => {
    expect(() =>
      measureWithOverride(".theme-light { --status-in-motion-hue: var(--missing-hue, not-a-colour); }"),
    ).toThrow("expected a hex colour, received not-a-colour");
  });

  it("uses a later root block when resolving shared tokens", () => {
    const result = measureWithOverride(":root { --on-accent: var(--accent); }");
    expect(result.ok).toBe(false);
    expect(result.failures).toEqual([
      "[light] --on-accent: contrast 1.00 < 4.5 (text on --accent)",
      "[dark] --on-accent: contrast 1.00 < 4.5 (text on --accent)",
    ]);
  });

  it("rejects a trouble stamp whose text matches its fill", () => {
    const result = measureWithOverride(".theme-light { --surface: var(--status-trouble-hue); }");
    expect(result.failures).toContain(
      "[light] trouble: contrast 1.00 < 4.5 (text on fill)",
    );
  });
});

function measureWithOverride(rule: string): ReturnType<typeof measure> {
  const css = readFileSync(TOKENS_CSS_PATH, "utf8");
  const directory = mkdtempSync(join(tmpdir(), "swage-status-hues-"));
  try {
    const fixturePath = join(directory, "tokens.css");
    writeFileSync(fixturePath, `${css}\n${rule}\n`);
    return measure(fixturePath);
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
}
