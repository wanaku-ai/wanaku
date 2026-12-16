import { type Locator, type Page } from '@playwright/test';
import { BasePage } from './base.page';
import { Carbon } from '../helpers/carbon';

export class EvaluatorsPage extends BasePage {
  constructor(page: Page, baseUrl: string) {
    super(page, baseUrl);
  }

  async goto() {
    await this.navigateTo('/evaluators');
  }

  async clickAddEvaluator() {
    await this.page.locator(Carbon.buttonWithText('Add Evaluator')).click();
    await this.modal().waitFor({ state: 'visible' });
  }

  connectionSelect() {
    return this.modal().locator(Carbon.textInput('llm-connection'));
  }

  async isConnectionSelectDisabled(): Promise<boolean> {
    return this.connectionSelect().isDisabled();
  }

  async connectionOptionValues(): Promise<string[]> {
    return this.connectionSelect()
      .locator('option')
      .evaluateAll((opts) =>
        opts.map((o) => (o as HTMLOptionElement).value).filter((v) => v.length > 0)
      );
  }

  async selectEngine(engine: string) {
    await this.modal().locator(Carbon.textInput('evaluator-engine')).selectOption(engine);
  }

  systemOneConnectionInput() {
    return this.modal().locator(Carbon.textInput('system-one-connection'));
  }

  opaConnectionInput() {
    return this.modal().locator(Carbon.textInput('opa-connection'));
  }

  opaDecisionPathInput() {
    return this.modal().locator(Carbon.textInput('opa-decision-path'));
  }

  resultSchemaInput() {
    return this.modal().getByRole('textbox', { name: 'Result Schema (optional)' });
  }

  evaluatorRow(name: string) {
    return this.page.locator(Carbon.tableRow).filter({ hasText: name });
  }

  async deleteEvaluator(name: string) {
    await this.evaluatorRow(name).getByRole('button', { name: 'Delete', exact: true }).click();
    await this.modal().waitFor({ state: 'visible' });
    await this.submitModal();
  }

  async modalHasText(text: string): Promise<boolean> {
    const content = await this.modal().innerText();
    return content.includes(text);
  }

  async editEvaluator(name: string) {
    await this.evaluatorRow(name).getByRole('button', { name: 'Edit', exact: true }).click();
    await this.modal().waitFor({ state: 'visible' });
  }

  async clickModalPrimary() {
    await this.modal().locator(Carbon.modalFooterPrimary).click();
  }

  errorNotification(): Locator {
    return this.page.locator(Carbon.inlineError);
  }

  activeRevision(): Locator {
    return this.page.getByRole('region', { name: 'Active revision' });
  }

  revisionHistory(): Locator {
    return this.page.getByRole('region', { name: 'Revision history' });
  }

  async openRevision(id: number) {
    await this.revisionHistory().getByRole('button', { name: new RegExp(`^Revision ${id} `) }).click();
  }

  async activateRevision(id: number) {
    await this.openRevision(id);
    await this.revisionHistory().getByRole('button', { name: 'Activate as new revision' }).click();
    await this.modal().waitFor({ state: 'visible' });
    await this.modal().getByRole('button', { name: 'Activate', exact: true }).click();
  }
}
