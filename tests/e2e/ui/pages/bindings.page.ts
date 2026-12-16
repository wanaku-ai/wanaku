import { type Locator, type Page, expect } from "@playwright/test";
import { BasePage } from "./base.page";
import { Carbon } from "../helpers/carbon";

export class BindingsPage extends BasePage {
  constructor(page: Page, baseUrl: string) {
    super(page, baseUrl);
  }

  async goto() {
    await this.navigateTo("/bindings");
  }

  bindingsTable(): Locator {
    return this.page.getByTestId("bindings-table");
  }

  detailModal(): Locator {
    return this.page.getByTestId("binding-detail-modal");
  }

  async clickAddBinding() {
    await this.page.locator(Carbon.buttonWithText("Add Binding")).click();
    await this.modal().waitFor({ state: "visible" });
  }

  async clickEditBinding(id: string) {
    await this.page.getByRole("button", { name: `Edit binding ${id}` }).click();
    await this.modal().waitFor({ state: "visible" });
  }

  async clickDeleteBinding(id: string) {
    await this.page.getByRole("button", { name: `Delete binding ${id}` }).click();
    await this.modal().waitFor({ state: "visible" });
  }

  async fillBindingForm(binding: {
    id: string;
    forwardId: string;
    origin: string;
    secretRef: string;
  }) {
    await this.page.locator(Carbon.textInput("binding-id")).fill(binding.id);
    await this.page.locator(Carbon.textInput("binding-forward-id")).fill(binding.forwardId);
    await this.page.locator(Carbon.textInput("binding-origin")).fill(binding.origin);
    await this.page.locator(Carbon.textInput("binding-secret-ref-0")).fill(binding.secretRef);
  }

  async checkPurpose(purpose: "discovery" | "invocation") {
    await this.modal().getByText(purpose, { exact: true }).click();
  }

  primaryButton(): Locator {
    return this.modal().locator(Carbon.modalFooterPrimary);
  }

  async waitForBindingInTable(id: string) {
    await expect(this.rowWithText(id)).toBeVisible({ timeout: 10_000 });
  }

  async waitForBindingRemoved(id: string) {
    await expect(this.rowWithText(id)).toBeHidden({ timeout: 5_000 });
  }
}
