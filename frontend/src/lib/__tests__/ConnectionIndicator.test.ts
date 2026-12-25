// @vitest-environment jsdom
import { afterEach, describe, expect, it } from "vitest";
import { mount, unmount } from "svelte";

import ConnectionIndicator from "../components/ConnectionIndicator.svelte";
import type { ConnectionStore } from "../stores/connection";

let component: ReturnType<typeof mount> | undefined;

afterEach(() => {
  if (component) unmount(component);
  component = undefined;
  document.body.replaceChildren();
});

function store(status: ConnectionStore["status"], hasConnected = true): ConnectionStore {
  return {
    get status() { return status; },
    get hasConnected() { return hasConnected; },
    get errorMessage() { return "Gateway refused the connection"; },
    hasLocalStream: () => false,
    connectTo: () => {},
    disconnect: () => {},
    sendMessage: () => {},
    onServerEvent: () => {},
  };
}

describe("ConnectionIndicator", () => {
  it("marks only a connection error as the error banner", () => {
    for (const status of ["disconnected", "reconnecting", "error"] as const) {
      component = mount(ConnectionIndicator, { target: document.body, props: { store: store(status) } });
      const banner = document.querySelector(".banner");
      expect(banner).not.toBeNull();
      expect(banner!.classList.contains("error")).toBe(status === "error");
      unmount(component);
      component = undefined;
      document.body.replaceChildren();
    }
  });

  it("says it is connecting where no connection has been made, and that one dropped only where one was", () => {
    const said = (status: ConnectionStore["status"], hasConnected: boolean) => {
      component = mount(ConnectionIndicator, { target: document.body, props: { store: store(status, hasConnected) } });
      const text = document.querySelector(".banner")?.textContent?.trim();
      unmount(component);
      component = undefined;
      document.body.replaceChildren();
      return text;
    };
    expect(said("disconnected", false)).toBe("Connecting to the gateway…");
    expect(said("reconnecting", false)).toBe("Connecting to the gateway…");
    expect(said("disconnected", true)).toBe("The connection to the gateway dropped.");
    expect(said("reconnecting", true)).toBe("Reconnecting to the gateway…");
    // A connection that cannot be made says why, whether or not one was before.
    expect(said("error", false)).toContain("Gateway refused the connection");
  });
});
