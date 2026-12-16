import { expect, test, type Page } from "@playwright/test";
import { ApiHelper } from "../helpers/api-helpers";
import { Carbon } from "../helpers/carbon";
import { bindingData } from "../helpers/test-data";
import { BindingsPage } from "../pages/bindings.page";

const routerUrl = process.env.WANAKU_ROUTER_URL ?? "http://localhost:8080";

const routeBindings = async (page: Page, bindings: unknown[]) => {
  await page.route("**/api/v1/bindings", (route) => route.fulfill({
    json: { data: bindings },
  }));
};

test.describe("Credential Bindings", () => {
  let bindings: BindingsPage;

  test.beforeEach(async ({ page }) => {
    bindings = new BindingsPage(page, `${routerUrl}/admin/`);
  });

  test("lists credential bindings and shows details", async ({ page }) => {
    const binding = bindingData();
    await routeBindings(page, [binding]);

    await bindings.goto();

    await expect.poll(() => bindings.getPageTitle()).toBe("Credential Bindings");

    const headerNavigation = page.getByRole("navigation", { name: "Wanaku" });
    await headerNavigation.getByRole("link", { name: "Admin" }).click();
    await expect(headerNavigation.getByRole("link", { name: "Credential Bindings" })).toBeVisible();

    await expect(bindings.bindingsTable()).toContainText(binding.forwardId);
    await expect(bindings.bindingsTable()).toContainText(binding.origin);
    await expect(bindings.bindingsTable()).toContainText(binding.secretRefs[0]);
    await expect(bindings.bindingsTable()).toContainText("invocation");

    await page.getByRole("button", { name: `View binding ${binding.id}` }).click();
    await expect(bindings.detailModal()).toContainText(binding.id);
    await expect(bindings.detailModal()).toContainText(binding.forwardId);
    await expect(bindings.detailModal()).toContainText(binding.secretRefs[0]);

    await expect(page.getByRole("button", { name: `Edit binding ${binding.id}` })).toBeVisible();
    await expect(page.getByRole("button", { name: `Delete binding ${binding.id}` })).toBeVisible();
  });

  test("renders the empty state when no bindings exist", async ({ page }) => {
    await routeBindings(page, []);

    await bindings.goto();

    await expect.poll(() => bindings.getPageTitle()).toBe("Credential Bindings");
    await expect(bindings.bindingsTable()).toContainText("No credential bindings");
  });
});

test.describe("Credential Bindings management", () => {
  let bindings: BindingsPage;
  let api: ApiHelper;
  const createdBindings: string[] = [];

  test.beforeEach(async ({ page, request }) => {
    bindings = new BindingsPage(page, `${routerUrl}/admin/`);
    api = new ApiHelper(request, routerUrl);
  });

  test.afterEach(async () => {
    for (const id of createdBindings) {
      await api.deleteBinding(id);
    }
    createdBindings.length = 0;
  });

  test("adds a binding via the modal", async () => {
    const data = bindingData();
    createdBindings.push(data.id);

    await bindings.goto();
    await bindings.clickAddBinding();
    expect(await bindings.getModalHeading()).toBe("Add a credential binding");

    await bindings.fillBindingForm({
      id: data.id,
      forwardId: data.forwardId,
      origin: "HTTPS://API.Example.com",
      secretRef: data.secretRefs[0],
    });
    await expect(bindings.primaryButton()).toBeDisabled();
    await bindings.checkPurpose("discovery");
    await bindings.checkPurpose("invocation");
    await bindings.submitModal();

    await bindings.waitForBindingInTable(data.id);
    const row = bindings.rowWithText(data.id);
    await expect(row).toContainText(data.forwardId);
    // The server normalizes the origin to the scheme, host, and explicit port.
    await expect(row).toContainText("https://api.example.com:443");
    await expect(row).toContainText("discovery");
    await expect(row).toContainText("invocation");
  });

  test("asks for two secret references for basic auth", async ({ page }) => {
    await bindings.goto();
    await bindings.clickAddBinding();

    await page.locator("#binding-mechanism").selectOption("basic");
    await expect(page.locator("#binding-secret-ref-0")).toBeVisible();
    await expect(page.locator("#binding-secret-ref-1")).toBeVisible();

    await page.locator("#binding-mechanism").selectOption("named_header");
    await expect(page.locator("#binding-header")).toBeVisible();
    await expect(page.locator("#binding-secret-ref-1")).toHaveCount(0);

    await bindings.cancelModal();
  });

  test("edits a binding and keeps its ID and owner", async ({ page }) => {
    const data = bindingData();
    await api.addBinding(data);
    createdBindings.push(data.id);

    await bindings.goto();
    await bindings.clickEditBinding(data.id);
    expect(await bindings.getModalHeading()).toBe("Edit credential binding");
    await expect(page.locator("#binding-id")).toBeDisabled();
    await expect(page.locator("#binding-forward-id")).toBeDisabled();
    await expect(page.locator("#binding-origin")).toHaveValue(data.origin);

    await page.locator("#binding-origin").fill("https://other.example.com:8443");
    await page.locator("#binding-namespaces").fill("finance, hr");
    await bindings.submitModal();

    const row = bindings.rowWithText(data.id);
    await expect(row).toContainText("https://other.example.com:8443");

    await page.getByRole("button", { name: `View binding ${data.id}` }).click();
    await expect(bindings.detailModal()).toContainText("finance, hr");
  });

  test("keeps the modal open and shows the server error when a save fails", async () => {
    const existing = bindingData();
    await api.addBinding(existing);
    createdBindings.push(existing.id);

    await bindings.goto();
    await bindings.clickAddBinding();
    await bindings.fillBindingForm({
      id: existing.id,
      forwardId: existing.forwardId,
      origin: existing.origin,
      secretRef: existing.secretRefs[0],
    });
    await bindings.checkPurpose("invocation");
    await bindings.primaryButton().click();

    await expect(bindings.modal().locator(Carbon.inlineError)).toBeVisible();
    await expect(bindings.modal()).toContainText("Could not save the binding");
    await bindings.cancelModal();
  });

  test("deletes a binding after confirmation", async () => {
    const data = bindingData();
    await api.addBinding(data);
    createdBindings.push(data.id);

    await bindings.goto();
    await bindings.waitForBindingInTable(data.id);
    await bindings.clickDeleteBinding(data.id);
    await expect(bindings.modal()).toContainText(data.id);
    await bindings.submitModal();

    await bindings.waitForBindingRemoved(data.id);
  });
});
