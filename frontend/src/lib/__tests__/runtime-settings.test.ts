import { describe, expect, it } from "vitest";
import { runtimeControls } from "../runtime-settings";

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
