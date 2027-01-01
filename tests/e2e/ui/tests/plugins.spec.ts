import { expect, test } from "@playwright/test";
import { PluginsPage } from "../pages/plugins.page";

const routerUrl = process.env.WANAKU_ROUTER_URL ?? "http://localhost:8080";
const plugin = {
  id: "installed-test",
  name: "Installed Test",
  version: "1.0.0",
  entrypoint: "index.js",
  requires: {
    hostApi: "1",
    services: [{ id: "wanaku-backend", version: "1.0" }],
  },
};

test.describe("Installed Plugins", () => {
  let plugins: PluginsPage;

  test.beforeEach(async ({ page }) => {
    plugins = new PluginsPage(page, `${routerUrl}/admin/`);
    await page.route(/\/api\/v1\/plugins$/, (route) =>
      route.fulfill({ json: { data: [plugin], error: null } }),
    );
  });

  test("shows current service targets and keeps configured services that are not required by the manifest", async ({
    page,
  }) => {
    let savedBody: unknown;
    await page.route(
      /\/api\/v1\/plugins\/installed-test\/config$/,
      async (route) => {
        if (route.request().method() === "GET") {
          await route.fulfill({
            json: {
              data: {
                services: {
                  "wanaku-backend": { target: "http://existing:8080" },
                  "extra-service": { target: "http://extra:8080" },
                },
              },
              error: null,
            },
          });
          return;
        }
        savedBody = route.request().postDataJSON();
        await route.fulfill({ json: { data: {}, error: null } });
      },
    );

    await plugins.goto();
    await plugins.configureButton(plugin.name).click();

    const backend = page.getByLabel("Service: wanaku-backend (v1.0)");
    const extra = page.getByLabel("Service: extra-service", { exact: true });
    await expect(backend).toHaveValue("http://existing:8080");
    await expect(extra).toHaveValue("http://extra:8080");

    await backend.fill("http://updated:8080");
    await plugins.submitModal();

    await expect(page.getByText("Server restart required")).toBeVisible();
    expect(savedBody).toEqual({
      services: {
        "wanaku-backend": { target: "http://updated:8080" },
        "extra-service": { target: "http://extra:8080" },
      },
    });
  });

  test("blocks saving when current configuration cannot be loaded", async ({
    page,
  }) => {
    await page.route(
      /\/api\/v1\/plugins\/installed-test\/config$/,
      (route) =>
        route.fulfill({
          status: 500,
          json: { error: "Configuration unavailable" },
        }),
    );

    await plugins.goto();
    await plugins.configureButton(plugin.name).click();

    const modal = plugins.modal();
    await expect(modal).toContainText("Failed to load current configuration");
    await expect(modal).toContainText("Configuration unavailable");
    await expect(
      modal.getByRole("button", { name: "Save Configuration" }),
    ).toBeDisabled();
  });
});
