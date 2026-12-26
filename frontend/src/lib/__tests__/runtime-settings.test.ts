import { describe, expect, it } from "vitest";
import { runtimeControls, runtimeFieldRefusals, runtimeSettingsForSave } from "../runtime-settings";
import { emptySettings } from "./fixtures/settings";

// The same schemes `image_scheme_settings_refuse_bad_shapes_and_scheme_forms`
// (swage-config) accepts and refuses through the gateway's rule.
describe("the projected image scheme pattern", () => {
  const control = runtimeControls.find(({ path }) => path === "attachments.accepted_schemes")!;
  const pattern = control.schema.type === "array" ? new RegExp(control.schema.items.pattern!) : null;

  it.each(["https", "data", "HTTP", "custom+v1.test-2"])("accepts %s as the gateway does", (scheme) => {
    expect(pattern?.test(scheme)).toBe(true);
  });

  it.each(["https:", "1http", "", "file/path", " http"])("refuses %j as the gateway does", (scheme) => {
    expect(pattern?.test(scheme)).toBe(false);
  });
});

// The same entries `an_old_server_is_a_host_with_its_port` (swage-protocol)
// accepts and refuses through the gateway's rule, but for a port out of range.
describe("the projected old server pattern", () => {
  const control = runtimeControls.find(({ path }) => path === "connections.old_servers")!;
  const pattern = control.schema.type === "array" ? new RegExp(control.schema.items.pattern!) : null;

  it.each([
    "printer.example", "printer.example:8443", "https://printer.example:8443/",
    "192.168.1.9", "[fd00::9]", "[fd00::9]:8443",
  ])("accepts %s as the gateway does", (server) => {
    expect(pattern?.test(server)).toBe(true);
  });

  it.each([
    "", "https://", "http://printer.example", "printer.example:", "printer.example:+80",
    "printer.example/admin", "someone@printer.example", "printer example", "*.example",
    "fd00::9", "[printer.example]", "[fd00::9]8443",
  ])("refuses %j as the gateway does", (server) => {
    expect(pattern?.test(server)).toBe(false);
  });
});

// The Settings page's own save leaves out what it has no controls for, so
// a display choice saved by Appearance after the page was read is kept.
describe("the Settings page's save", () => {
  it("names the sections it has controls for and leaves the display choices out", () => {
    const read = emptySettings();
    const update = runtimeSettingsForSave(read, read, {});
    expect(update).toHaveProperty("sessions");
    expect(update).not.toHaveProperty("display");
    expect(update).not.toHaveProperty("observability");
  });

  it("holds the commands of the person's own password store until all three are given", () => {
    const read = emptySettings();
    const draft = { ...read, logins: { save_command: "pass insert", read_command: "pass show", remove_command: "" } };
    const refusals = runtimeFieldRefusals(draft);
    expect(Object.keys(refusals).sort()).toEqual(["logins.read_command", "logins.remove_command", "logins.save_command"]);
    expect(runtimeSettingsForSave(draft, read, refusals).logins).toEqual(read.logins);

    draft.logins.remove_command = "pass rm";
    expect(runtimeSettingsForSave(draft, read, runtimeFieldRefusals(draft)).logins).toEqual(draft.logins);
    expect(runtimeFieldRefusals(read)).toEqual({});
  });
});
