import { type Locator, type Page } from '@playwright/test';
import { BasePage } from './base.page';

export class EvaluatorDetailPage extends BasePage {
  constructor(page: Page, baseUrl: string) {
    super(page, baseUrl);
  }

  /** Opens the page without a wait, so that a test can examine the loading states. */
  async open(name: string) {
    await this.page.goto(`${this.baseUrl}#/evaluators/${encodeURIComponent(name)}`);
  }

  async goto(name: string) {
    await this.open(name);
    await this.waitForDataLoad();
  }

  heading(name: string): Locator {
    return this.page.getByRole('heading', { level: 1, name, exact: true });
  }

  section(name: string): Locator {
    return this.page.getByRole('region', { name, exact: true });
  }

  /** The value of a metric in the group with the heading `group`. */
  metric(group: string, label: string): Locator {
    return this.metricGroup(group)
      .locator('dl > div')
      .filter({ has: this.page.getByText(label, { exact: true }) })
      .locator('dd');
  }

  metricGroup(group: string): Locator {
    return this.section('Metrics')
      .locator('.cds--tile')
      .filter({ has: this.page.getByRole('heading', { level: 3, name: group, exact: true }) });
  }

  failureRange(): Locator {
    return this.section('Recent failures').getByLabel('Time range');
  }

  failuresTable(): Locator {
    return this.page.getByRole('table', { name: 'Evaluator failures' });
  }

  refreshButton(): Locator {
    return this.page.getByRole('button', { name: 'Refresh' });
  }
}
