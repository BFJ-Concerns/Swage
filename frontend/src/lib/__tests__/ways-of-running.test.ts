import { expect, it } from "vitest";
import type { HostSandboxResponse } from "../protocol/HostSandboxResponse";
import { limitWarning, needsConfirming, offeredWays } from "../ways-of-running";

const holds: HostSandboxResponse = { sandbox_enabled: true, allow_degraded_execution: false };

it("offers the four ways, and one no longer offered only where it is in force", () => {
  expect(offeredWays()).toEqual(["workspace", "takes_what_it_needs", "unrestricted_but_asks", "unrestricted"]);
  expect(offeredWays("workspace")).toEqual(offeredWays());
  expect(offeredWays("read_only")).toEqual(["read_only", ...offeredWays()]);
});

it("confirms a move to no limits and no other", () => {
  expect(offeredWays().filter((way) => needsConfirming("workspace", way))).toEqual(["unrestricted"]);
  expect(needsConfirming("unrestricted", "unrestricted")).toBe(false);
});

it("says a limit is not held where the sandbox is off or the machine cannot hold it", () => {
  expect(limitWarning("workspace", true, holds)).toBeNull();
  expect(limitWarning("workspace", true, null)).toBeNull();
  expect(limitWarning("workspace", false, holds)).toContain("The sandbox is off here");
  const cannot: HostSandboxResponse = { ...holds, problem: "missing", detail: "bwrap is not on PATH" };
  expect(limitWarning("takes_what_it_needs", true, cannot)).toContain("You are asked before anything runs without it");
  expect(limitWarning("takes_what_it_needs", true, { ...cannot, allow_degraded_execution: true })).toContain("you are not asked");
  const gaps = { gaps: ["gateway_api" as const], finding: "A command can reach the gateway.", way_out: "Use a newer kernel." };
  expect(limitWarning("unrestricted_but_asks", true, { ...holds, limits: gaps })).toContain(gaps.finding);
});

it("warns of no limit where the way claims none", () => {
  expect(limitWarning("unrestricted", false, holds)).toBeNull();
  expect(limitWarning("read_only", false, holds)).toBeNull();
});
