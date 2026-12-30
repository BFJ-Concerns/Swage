import { expect, test, type Locator } from "@playwright/test";
import type { ApiErrorBody } from "../src/lib/protocol/ApiErrorBody";
import type { SaveSettingsRequest } from "../src/lib/protocol/SaveSettingsRequest";
import type { SettingsChoicesResponse } from "../src/lib/protocol/SettingsChoicesResponse";
import type { SettingsResponse } from "../src/lib/protocol/SettingsResponse";

test("describes the Anthropic Base URL from its field", async ({ page }) => {
  await page.goto("/settings/providers");
  // Every provider's section starts closed; its address is the first field inside.
  await page.getByRole("button", { name: /^Provider .+ — expand$/ }).click();
  await expect(page.getByRole("textbox", { name: /^Base URL for / })).toHaveAccessibleDescription(
    /Leave off \/v1: Swage adds \/v1\/messages/,
  );
});

test("shows the pairing dialog when the gateway is waiting for a code", async ({ page }) => {
  const error: ApiErrorBody = { code: "unauthorised", message: "Pair this device." };
  await page.route((url) => url.pathname === "/api/topics", (route) =>
    route.fulfill({ status: 401, json: error }),
  );
  await page.goto("/");
  await expect(page.getByRole("dialog", { name: "Pair this device" })).toBeVisible();
  await expect(page.getByText("Could not reach the gateway", { exact: false })).toHaveCount(0);
});

test("keeps the Settings save state in view and clear of navigation while a long page scrolls", async ({ page }, testInfo) => {
  await page.setViewportSize({ width: 1440, height: 1000 });
  await page.goto("/settings/providers");
  const heading = page.getByRole("heading", { name: "Providers", exact: true, level: 1 });
  const pages = page.getByRole("navigation", { name: "Settings pages" });
  const places = page.getByRole("navigation", { name: "Places", exact: true });
  const saveState = page.getByRole("status").filter({ hasText: /^(?:All changes saved|Saving…|Changes not saved yet)$/ });
  await expect(heading).toBeVisible();
  // A provider's section starts closed, and its fields are what make the page long.
  await page.getByRole("button", { name: /^Provider .+ — expand$/ }).click();

  async function clearOfNavigation(element: Locator): Promise<void> {
    const box = await element.boundingBox();
    expect(box).not.toBeNull();
    for (const navigation of [places, pages]) {
      const nav = await navigation.boundingBox();
      expect(nav).not.toBeNull();
      const intersects = box!.x < nav!.x + nav!.width && box!.x + box!.width > nav!.x
        && box!.y < nav!.y + nav!.height && box!.y + box!.height > nav!.y;
      expect(intersects, `${await element.innerText()} overlaps navigation`).toBe(false);
    }
    await expect(element).toBeInViewport({ ratio: 1 });
  }

  await clearOfNavigation(heading);
  await clearOfNavigation(saveState);
  await expect(pages).toBeInViewport();
  const modelInput = page.getByRole("textbox", { name: /Add model by id/ });
  async function scrollFields(top: number): Promise<number> {
    return modelInput.evaluate((input, scrollTop) => {
      let parent = input.parentElement;
      while (parent && !(getComputedStyle(parent).overflowY === "auto" && parent.scrollHeight > parent.clientHeight)) {
        parent = parent.parentElement;
      }
      if (!parent) throw new Error("Settings fields have no scrolling container");
      parent.scrollTop = scrollTop;
      return parent.scrollTop;
    }, top);
  }
  // Check on the way as well as at the end: the heading scrolls away with
  // the fields, and the save state must stay where it can be read.
  for (const scrollTop of [20, 60, 120, 240]) {
    expect(await scrollFields(scrollTop)).toBeGreaterThan(0);
    await clearOfNavigation(saveState);
    await expect(pages).toBeInViewport();
  }
  await expect(heading).not.toBeInViewport({ ratio: 1 });

  // A change made with the top of the page out of sight still says it was saved.
  await modelInput.scrollIntoViewIfNeeded();
  await modelInput.fill("settings-layout-model");
  await page.getByRole("button", { name: "Add model", exact: true }).click();
  // The confirmation expires after four seconds. Observe it before the
  // screenshot and scroll, then check the persistent status back at the top.
  await expect(page.getByRole("status").filter({ hasText: "Saved. Changes apply to new turns." })).toBeVisible();
  await expect(saveState).toHaveText("All changes saved");
  await clearOfNavigation(saveState);
  await page.screenshot({ path: testInfo.outputPath("settings-saved.png") });
  await scrollFields(0);
  await expect(saveState).toHaveText("All changes saved");
  await clearOfNavigation(heading);
});

const saveJourneys = [
  { name: "stay", departure: "stay" },
  { name: "leave", departure: "leave" },
  { name: "back", departure: "back" },
  { name: "recover-first", departure: "leave", failAttempt: 1 },
  { name: "retry-follow-up", departure: "leave", failAttempt: 2 },
] as const;

for (const journey of saveJourneys) {
  test(`saves the next edit after a pending Settings save (${journey.name})`, async ({ page }) => {
    const failAttempt = "failAttempt" in journey ? journey.failAttempt : undefined;
    if (failAttempt === 2) await page.setViewportSize({ width: 800, height: 650 });
    const firstReached = Promise.withResolvers<void>();
    const releaseFirst = Promise.withResolvers<void>();
    const submitted: number[] = [];
    await page.route((url) => url.pathname === "/api/settings", async (route) => {
      const request = route.request();
      if (request.method() !== "PUT") {
        await route.continue();
        return;
      }
      submitted.push((request.postDataJSON() as SaveSettingsRequest).sessions?.archive_after_days ?? 0);
      const attempt = submitted.length;
      const fails = attempt === failAttempt;
      const response = fails ? undefined : await route.fetch();
      if (attempt === 1) {
        firstReached.resolve();
        await releaseFirst.promise;
      }
      if (fails) {
        const error: ApiErrorBody = { code: "internal_error", message: "Settings temporarily unavailable." };
        await route.fulfill({ status: 503, json: error });
      } else {
        await route.fulfill({ response });
      }
    });

    await page.goto("/");
    const places = page.getByRole("navigation", { name: "Places", exact: true });
    await places.getByRole("button", { name: "Settings", exact: true }).click();
    const tools = page.getByRole("navigation", { name: "Settings pages" }).getByRole("link", { name: "Tools", exact: true });
    async function openTools() {
      const drawer = page.getByRole("button", { name: "Settings pages", exact: true });
      if (await drawer.isVisible()) await drawer.click();
      await tools.click();
    }
    await openTools();
    const archive = page.getByRole("spinbutton", { name: "Archive sessions after days", exact: true });
    // The journeys share one gateway, so this one starts from whatever the last
    // left saved. An edit back to the saved number has nothing to send.
    const savedDays = Number(await archive.inputValue());
    const firstDays = savedDays + 1;
    const latestDays = savedDays + 2;
    await archive.fill(String(firstDays));
    await archive.blur();
    try {
      await firstReached.promise;
      await expect(page.getByRole("status").filter({ hasText: /^Saving…$/ })).toBeVisible();
      await archive.fill(String(latestDays));
      await archive.blur();
      if (journey.departure === "leave") {
        await places.getByRole("button", { name: "Sessions", exact: true }).click();
        await expect(page).toHaveURL("/");
        await expect(archive).toBeHidden();
      } else if (journey.departure === "back") {
        await page.goBack();
        await expect(page).toHaveURL("/settings/providers");
        await page.goBack();
        await expect(page).toHaveURL("/");
        await expect(archive).toBeHidden();
      }

      expect(submitted).toEqual([firstDays]);
      const alert = page.getByRole("alert").filter({ hasText: "Settings temporarily unavailable." });
      const retry = alert.getByRole("button", { name: "Try again", exact: true });
      if (failAttempt === 2) {
        releaseFirst.resolve();
        await expect(alert).toContainText("Your settings changes were not saved.");
        await expect(retry).toBeInViewport({ ratio: 1 });
        expect(submitted).toEqual([firstDays, latestDays]);

        await places.getByRole("button", { name: "Settings", exact: true }).click();
        await openTools();
        await expect(archive).toHaveValue(String(latestDays));
      }

      const latestSaved = page.waitForResponse((response) => {
        const request = response.request();
        return response.ok() && new URL(response.url()).pathname === "/api/settings" && request.method() === "PUT"
          && (request.postDataJSON() as SaveSettingsRequest).sessions?.archive_after_days === latestDays;
      });
      if (failAttempt === 2) await retry.click();
      else releaseFirst.resolve();
      await latestSaved;
      await expect(alert).toHaveCount(0);
      expect(submitted).toEqual(failAttempt === 2 ? [firstDays, latestDays, latestDays] : [firstDays, latestDays]);
      const persisted = await page.request.get("/api/settings");
      expect(persisted.ok()).toBe(true);
      expect(((await persisted.json()) as SettingsResponse).sessions.archive_after_days).toBe(latestDays);
    } finally {
      releaseFirst.resolve();
    }
  });
}

test("keeps explicit null metadata through an invalid edit, another save and reload", async ({ page }) => {
  await page.clock.install();
  await page.goto("/settings/generation");
  await page.getByRole("button", { name: "+ New", exact: true }).click();
  const metadata = page.getByRole("textbox", { name: "Metadata" });
  await metadata.fill("null");

  async function savedMetadata(): Promise<unknown> {
    const response = await page.request.get("/api/settings");
    expect(response.ok()).toBe(true);
    const settings = await response.json() as SettingsResponse;
    return settings.generation_presets["preset-1"]?.metadata;
  }

  await expect.poll(savedMetadata).toBeNull();
  await expect(page.getByRole("status").filter({ hasText: /^All changes saved$/ })).toBeVisible();
  // Both keystrokes belong to one edit. A pause after the valid JSON number
  // would let autosave replace null with 2 before the draft becomes invalid.
  await page.clock.pauseAt(new Date(Date.now() + 60_000));
  await metadata.fill("2");
  await metadata.press("End");
  await metadata.press("e");
  await page.clock.resume();
  await expect(metadata).toHaveValue("2e");
  await expect(metadata).toHaveAttribute("aria-invalid", "true");
  const updated = page.waitForResponse((response) => {
    if (new URL(response.url()).pathname !== "/api/settings" || response.request().method() !== "PUT") return false;
    return (response.request().postDataJSON() as SaveSettingsRequest).generation_presets["preset-1"]?.max_tokens === 2048;
  });
  // A number is saved once it is finished: Enter says so without leaving
  // the field.
  const tokens = page.getByRole("spinbutton").first();
  await tokens.fill("2048");
  await tokens.press("Enter");
  expect((await updated).ok()).toBe(true);
  await expect(tokens).toBeFocused();
  await expect.poll(savedMetadata).toBeNull();
  await expect(metadata).toHaveValue("2e");
  await page.reload();
  await expect(metadata).toHaveValue("null");
});

// A number field gives its figure when it is left, and closing the tab,
// reloading it and going Back leave no field.
test("keeps a number typed into a Settings field when the page is left from inside the field", async ({ page }) => {
  const field = page.getByRole("spinbutton", { name: "Archive sessions after days" });
  const saveState = page.getByRole("status").filter({ hasText: /^(?:All changes saved|Saving…|Changes not saved yet)$/ });
  async function typeWithoutLeaving(digits: string): Promise<void> {
    await expect(field).toBeVisible();
    await field.click();
    await page.keyboard.press("ControlOrMeta+A");
    await page.keyboard.type(digits);
    await expect(saveState).toHaveText("Changes not saved yet");
  }

  const tools = page.getByRole("navigation", { name: "Settings pages" }).getByRole("link", { name: "Tools", exact: true });
  await page.goto("/settings/providers");
  await tools.click();
  const before = await field.inputValue();
  try {
    // Back takes the page away with the field still in focus.
    await typeWithoutLeaving("44");
    await page.goBack();
    await expect(page).toHaveURL(/\/settings\/providers$/);
    await expect(saveState).toHaveText("All changes saved");
    await tools.click();
    await expect(field).toHaveValue("44");

    // Closing the tab has the browser ask, and staying saves the number.
    await typeWithoutLeaving("45");
    const asked = page.waitForEvent("dialog");
    await page.close({ runBeforeUnload: true });
    const dialog = await asked;
    expect(dialog.type()).toBe("beforeunload");
    await dialog.dismiss();
    await expect(saveState).toHaveText("All changes saved");
    await page.reload();
    await expect(field).toHaveValue("45");
  } finally {
    await field.fill(before);
    await field.blur();
    await expect(saveState).toHaveText("All changes saved");
  }
});

test("finds a tool by what it does, withholds it, and keeps a typed pattern beside it", async ({ page }, testInfo) => {
  const catalogue = page.waitForResponse("/api/settings/choices");
  await page.goto("/settings/tools");
  const { catalogues }: SettingsChoicesResponse = await (await catalogue).json();
  const tools = catalogues.find(group => group.catalogue === "tool")?.choices ?? [];
  const description = tools.find(tool => tool.value === "shell")?.description;
  if (!description) throw new Error("The gateway gave no description for shell.");
  const query = description.split(/\s+/).filter(word => !/shell/i.test(word)).slice(0, 5).join(" ");
  expect(query).not.toBe("");
  const withheld = page.getByRole("group", { name: "Tool deny rules", exact: true });
  const finder = page.getByRole("combobox", { name: "Add to Tool deny rules", exact: true });
  const entries = withheld.getByRole("listitem");
  const offered = page.getByRole("listbox", { name: "Add to Tool deny rules", exact: true }).getByRole("option");
  function savedWithholding(expected: string[]) {
    return page.waitForResponse((response) => {
      const request = response.request();
      if (!response.ok() || new URL(response.url()).pathname !== "/api/settings" || request.method() !== "PUT") return false;
      const deny = (request.postDataJSON() as SaveSettingsRequest).tools?.deny ?? [];
      return deny.length === expected.length && expected.every((name) => deny.includes(name));
    });
  }
  await expect(withheld).toContainText("No tool is withheld.");

  try {
    // Someone who has never seen the tool's name looks for what it does.
    await finder.fill(query);
    const found = offered.filter({ has: page.getByText("shell", { exact: true }) });
    await expect(found).toContainText(description);
    expect(await offered.count()).toBeLessThan(tools.length);
    await expect(page.getByRole("listbox", { name: "Add to Tool deny rules", exact: true })).toBeInViewport();
    await page.screenshot({ path: testInfo.outputPath("finding-a-tool.png") });
    await Promise.all([savedWithholding(["shell"]), found.click()]);
    await expect(entries).toHaveCount(1);
    await expect(entries.first()).toContainText(description);

    // A pattern is no tool's name, and is added as typed.
    await finder.fill("browser_*");
    await expect(offered).toHaveText(/^Add “browser_\*”/);
    await Promise.all([savedWithholding(["shell", "browser_*"]), finder.press("Enter")]);

    await page.reload();
    await expect(entries).toHaveCount(2);
    await expect(entries.nth(0)).toContainText(description);
    await expect(entries.nth(1)).toContainText("A pattern: every tool whose name it matches is withheld.");
    await page.screenshot({ path: testInfo.outputPath("tools-withheld.png"), fullPage: true });
    const persisted = await page.request.get("/api/settings");
    expect(((await persisted.json()) as SettingsResponse).tools.deny).toEqual(["shell", "browser_*"]);
  } finally {
    // The journeys share one gateway: leave it withholding nothing.
    const added = await entries.count();
    for (let remaining = added; remaining > 0; remaining--) {
      await entries.first().getByRole("button", { name: /^Remove / }).click();
      await expect(entries).toHaveCount(remaining - 1);
    }
    if (added) {
      await expect(page.getByRole("status").filter({ hasText: /^All changes saved$/ })).toBeVisible();
    }
  }
});
