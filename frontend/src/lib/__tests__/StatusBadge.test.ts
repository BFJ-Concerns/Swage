// @vitest-environment jsdom
/**
 * Tests for StatusBadge — the register → treatment mapping.
 *
 * The badge is the sole reader of the --status-*-hue tokens; these tests pin
 * the mapping from a register to its treatment (stamp vs. outline, dashed edge,
 * pulsing pip) and to the hue token it reads, so a future edit can't silently
 * repaint a register or drop a cue. The verification script checks the colour
 * values in styles/tokens.css.
 */
import { describe, it, expect, afterEach } from "vitest";
import { mount, unmount } from "svelte";
import StatusBadge, { type Register } from "../components/StatusBadge.svelte";

type MountedComponent = ReturnType<typeof mount>;

let mounted: MountedComponent | null = null;

function render(props: { register: Register; label: string }): HTMLElement {
  const target = document.createElement("div");
  document.body.appendChild(target);
  mounted = mount(StatusBadge, { target, props });
  return target;
}

afterEach(() => {
  if (mounted) {
    unmount(mounted);
    mounted = null;
  }
  document.body.replaceChildren();
});

describe("StatusBadge", () => {
  it.each<{ register: Register; label: string }>([
    { register: "calm", label: "connected" },
    { register: "wants-a-human", label: "interrupted" },
    { register: "not-yet", label: "paused" },
    { register: "in-motion", label: "running" },
    { register: "elsewhere", label: "remote" },
    { register: "trouble", label: "failed" },
  ])("renders the label text for $register", ({ register, label }) => {
    const target = render({ register, label });
    expect(target.textContent?.trim()).toBe(label);
  });

  it("paints stamp registers with a solid hue fill and surface-coloured text", () => {
    const badge = render({ register: "wants-a-human", label: "interrupted" })
      .querySelector(".badge") as HTMLElement;
    expect(badge.style.getPropertyValue("--badge-bg")).toBe("var(--status-wants-human-hue)");
    expect(badge.style.getPropertyValue("--badge-fg")).toBe("var(--surface)");
  });

  it("paints outline registers transparent with hue text", () => {
    const badge = render({ register: "not-yet", label: "paused" })
      .querySelector(".badge") as HTMLElement;
    expect(badge.style.getPropertyValue("--badge-bg")).toBe("transparent");
    expect(badge.style.getPropertyValue("--badge-fg")).toBe("var(--status-not-yet-hue)");
  });

  it("gives in-motion a pulsing pip and no other register one", () => {
    const inMotion = render({ register: "in-motion", label: "running" });
    expect(inMotion.querySelector(".pip")).not.toBeNull();
    unmount(mounted!);
    mounted = null;

    const calm = render({ register: "calm", label: "connected" });
    expect(calm.querySelector(".pip")).toBeNull();
  });

  it("marks the elsewhere register with a dashed edge", () => {
    const elsewhere = render({ register: "elsewhere", label: "remote" })
      .querySelector(".badge") as HTMLElement;
    expect(elsewhere.classList.contains("dashed")).toBe(true);

    unmount(mounted!);
    mounted = null;
    const notYet = render({ register: "not-yet", label: "paused" })
      .querySelector(".badge") as HTMLElement;
    expect(notYet.classList.contains("dashed")).toBe(false);
  });

  it("reads the error red for trouble via the token alias", () => {
    const badge = render({ register: "trouble", label: "failed" })
      .querySelector(".badge") as HTMLElement;
    expect(badge.style.getPropertyValue("--badge-bg")).toBe("var(--status-trouble-hue)");
  });
});
