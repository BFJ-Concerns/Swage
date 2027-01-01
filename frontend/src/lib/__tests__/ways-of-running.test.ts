import { expect, it } from "vitest";
import type { HostSandboxResponse } from "../protocol/HostSandboxResponse";
import { OFFERED_WAYS, limitWarning, meaningOf, needsConfirming } from "../ways-of-running";

const holds: HostSandboxResponse = { sandbox_enabled: true, allow_degraded_execution: false };

it("confirms a move to no limits and no other", () => {
  expect(OFFERED_WAYS.filter((way) => needsConfirming("workspace", way))).toEqual(["unrestricted"]);
  expect(needsConfirming("unrestricted", "unrestricted")).toBe(false);
});

it("does not say that an agent asks only about one thing where each change waits", () => {
  const only = /asks (you )?only/i;
  for (const preset of ["takes_what_it_needs", "unrestricted_but_asks"] as const) {
    expect(meaningOf({ preset, ask_before_changes: false })).toMatch(only);
    expect(meaningOf({ preset, ask_before_changes: true })).not.toMatch(only);
  }
});

it("explains when No limits asks and when it tells you afterwards", () => {
  const free = meaningOf({ preset: "unrestricted", ask_before_changes: false });
  expect(free).toContain("without asking");
  expect(free).toContain("notifies you");
  const checked = meaningOf({ preset: "unrestricted", ask_before_changes: true });
  expect(checked).toContain("asking before each change");
  expect(checked).not.toContain("without asking");
});

it("says a limit is not held where the sandbox is off or the machine cannot hold it", () => {
  expect(limitWarning("workspace", true, holds)).toBeNull();
  expect(limitWarning("workspace", true, null)).toBeNull();
  expect(limitWarning("workspace", false, holds)).toContain("The sandbox is off,");
  const cannot: HostSandboxResponse = { ...holds, problem: "missing", detail: "bwrap is not on PATH" };
  expect(limitWarning("takes_what_it_needs", true, cannot)).toContain("asks before running commands without the sandbox");
  expect(limitWarning("takes_what_it_needs", true, { ...cannot, allow_degraded_execution: true })).toContain("without asking");
  const gaps = { gaps: ["gateway_api" as const], finding: "A command can reach the gateway.", way_out: "Use a newer kernel." };
  expect(limitWarning("unrestricted_but_asks", true, { ...holds, limits: gaps })).toContain(gaps.finding);
});

it("warns of no limit where the way claims none", () => {
  expect(limitWarning("unrestricted", false, holds)).toBeNull();
});
