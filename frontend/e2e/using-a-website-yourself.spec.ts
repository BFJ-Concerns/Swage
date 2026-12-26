import { randomUUID } from "node:crypto";
import { createServer, type IncomingMessage, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { expect, test, type Page } from "@playwright/test";

const PASSWORD = "correct-horse-battery";
const CODE = "493817";

/** A website that asks for a password and then a code, and knows who signed in by a cookie with no end date. */
class SignInSite {
  readonly #server: Server;

  private constructor(server: Server) {
    this.#server = server;
  }

  static async start(): Promise<SignInSite> {
    const page = (body: string) => `<!doctype html><meta name="viewport" content="width=device-width">
      <title>Example account</title><style>
      input { position: absolute; left: 20px; top: 80px; width: 240px; height: 40px }
      button { position: absolute; left: 20px; top: 140px; width: 240px; height: 40px }
      </style>${body}`;
    const typed = async (request: IncomingMessage) => {
      let body = "";
      for await (const chunk of request) body += chunk;
      return new URLSearchParams(body);
    };
    // A cookie is every port's of its host, so each website names its own.
    const account = `account-${randomUUID()}`;
    const server = createServer(async (request, response) => {
      const cookie = (request.headers.cookie ?? "").split("; ").find((one) => one.startsWith(`${account}=`)) ?? "";
      const to = (path: string, set?: string) => {
        response.writeHead(303, { location: path, ...(set ? { "set-cookie": `${account}=${set}; Path=/; HttpOnly` } : {}) });
        response.end();
      };
      if (request.method === "POST") {
        const form = await typed(request);
        if (form.get("password") === PASSWORD) to("/", "password-given");
        else if (cookie.includes("password-given") && form.get("code") === CODE) to("/", "signed-in");
        else to("/");
        return;
      }
      response.setHeader("content-type", "text/html");
      if (request.url === "/moves-on") {
        // The cursor leaves the password's field by itself, and a click on the
        // page is answered with a message.
        response.end(page(`<label>Password <input id="password" type="password"></label>
          <label>Name <input id="who" style="top: 200px"></label>
          <button onclick="who.focus()">Move on</button>
          <button style="top: 260px" onclick="told.textContent = confirm('Share your name?') ? 'Shared' : 'Kept'">Share</button>
          <p id="told"></p>
          <script>addEventListener("input", () => { told.textContent = password.value.length + " and " + who.value.length; });</script>`));
        return;
      }
      if (cookie.includes("signed-in")) response.end(page("<h1>Signed in as Ada</h1>"));
      else if (cookie.includes("password-given")) {
        response.end(page(`<form method="post"><label>Code <input name="code" inputmode="numeric" autocomplete="one-time-code"></label><button>Continue</button></form>`));
      } else {
        response.end(page(`<form method="post"><label>Password <input name="password" type="password"></label><button>Sign in</button></form>`));
      }
    });
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    return new SignInSite(server);
  }

  get address(): string {
    return `http://127.0.0.1:${(this.#server.address() as AddressInfo).port}/`;
  }

  stop(): void {
    this.#server.closeAllConnections();
    this.#server.close();
  }
}

let site: SignInSite;
test.beforeEach(async () => { site = await SignInSite.start(); });
test.afterEach(() => site.stop());

const listed = (page: Page) => page.getByRole("region", { name: "The page as a list" });

test("signs in to a website from the keyboard alone, and finds it still signed in", async ({ page }) => {
  await page.goto("/settings/security");
  await page.getByRole("link", { name: "Open a website", exact: true }).focus();
  await page.keyboard.press("Enter");
  await page.getByRole("textbox", { name: "Website" }).focus();
  await page.keyboard.type(site.address);
  await page.keyboard.press("Enter");

  await listed(page).getByLabel("Password").focus();
  await page.keyboard.type(PASSWORD);
  // What is typed goes to the website on leaving the field, and Enter still
  // sends the form on coming back to it.
  await page.keyboard.press("Tab");
  await page.keyboard.press("Shift+Tab");
  await page.keyboard.press("Enter");
  await listed(page).getByLabel("Code").focus();
  await page.keyboard.type(CODE);
  await listed(page).getByRole("button", { name: "Continue" }).focus();
  await page.keyboard.press("Enter");
  await expect(listed(page).getByRole("heading", { name: "Signed in as Ada" })).toBeVisible();

  await page.getByRole("button", { name: "Done", exact: true }).focus();
  await page.keyboard.press("Enter");
  await page.getByRole("textbox", { name: "Website" }).fill(site.address);
  await page.keyboard.press("Enter");
  await expect(listed(page).getByRole("heading", { name: "Signed in as Ada" })).toBeVisible();
  await page.getByRole("button", { name: "Done", exact: true }).click();
  await expect(page).toHaveURL(/\/browser$/);
});

test("keeps a password for its own field when the page moves the cursor on, through a message too", async ({ page }) => {
  await page.goto(`/browser?website=${encodeURIComponent(`${site.address}moves-on`)}`);
  await page.getByRole("button", { name: "Open", exact: true }).click();
  const picture = page.getByRole("application", { name: "Picture of Example account" });
  await expect(picture.locator("img")).toBeVisible();
  await picture.click({ position: { x: 100, y: 100 } });
  const typing = page.getByLabel("Type in “Password” on the page");
  await typing.fill(PASSWORD);

  await listed(page).getByRole("button", { name: "Move on" }).click();
  await expect(listed(page).getByLabel("Name")).toBeVisible();
  await expect(typing).toHaveAttribute("type", "password");
  await listed(page).getByRole("button", { name: "Share" }).click();
  await expect(page.getByRole("alertdialog")).toContainText("Share your name?");
  await page.getByRole("button", { name: "Cancel", exact: true }).click();
  await expect(listed(page).getByText("Kept")).toBeVisible();

  await expect(typing).toHaveValue(PASSWORD);
  await page.getByRole("button", { name: "Type it" }).click();
  await expect(listed(page).getByText(`${PASSWORD.length} and 0`)).toBeVisible();
  await page.getByRole("button", { name: "Done", exact: true }).click();
  await expect(page).toHaveURL(/\/browser$/);
});

test.describe("on a phone", () => {
  test.use({ viewport: { width: 390, height: 800 }, deviceScaleFactor: 3, hasTouch: true, isMobile: true });

  test("signs in by touching the picture of the page", async ({ page }) => {
    await page.goto(`/browser?website=${encodeURIComponent(site.address)}`);
    await page.getByRole("button", { name: "Open", exact: true }).tap();
    const picture = page.getByRole("application", { name: "Picture of Example account" });
    await expect(picture.locator("img")).toBeVisible();
    // The website lays itself out in the phone's width.
    await expect.poll(async () => Number(await picture.locator("img").getAttribute("width"))).toBeLessThan(400);

    await picture.tap({ position: { x: 100, y: 100 } });
    await page.getByLabel("Type in “Password” on the page").fill(PASSWORD);
    await page.getByRole("button", { name: "Type it" }).tap();
    await picture.tap({ position: { x: 100, y: 160 } });
    await expect(listed(page).getByLabel("Code")).toBeVisible();

    await picture.tap({ position: { x: 100, y: 100 } });
    await page.getByLabel("Type in “Code” on the page").fill(CODE);
    await page.getByRole("button", { name: "Type it" }).tap();
    await page.getByRole("group", { name: "Keys to press on the page" }).getByRole("button", { name: "Enter" }).tap();
    await expect(listed(page).getByRole("heading", { name: "Signed in as Ada" })).toBeVisible();
    await page.getByRole("button", { name: "Done", exact: true }).tap();
  });
});
