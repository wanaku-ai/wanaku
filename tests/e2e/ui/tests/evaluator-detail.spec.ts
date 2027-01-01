import { expect, test } from '@playwright/test';
import {
  evaluatorMetrics,
  failureEvent,
  metricsSnapshot,
  mockAudit,
  mockMetrics,
} from '../helpers/evaluator-detail-mock';
import { mockEvaluators, type RevisionEntry } from '../helpers/evaluator-mock';
import { evaluatorRevision, llmEvaluatorData } from '../helpers/test-data';
import { AuditPage } from '../pages/audit.page';
import { DashboardPage } from '../pages/dashboard.page';
import { EvaluatorDetailPage } from '../pages/evaluator-detail.page';
import { EvaluatorsPage } from '../pages/evaluators.page';

const baseUrl = `${process.env.WANAKU_ROUTER_URL ?? 'http://localhost:8080'}/admin/`;

const gate = {
  ...llmEvaluatorData(),
  name: 'gate',
  trigger: { method: 'tools/call', namespace: 'finance' },
  processor: { path: 'actions/gate.wasm' },
};
const passthrough = {
  name: 'team/gate 100%',
  trigger: { method: 'tools/call' },
  engine: { type: 'passthrough' },
  processor: { path: 'actions/pass.wasm' },
};
const active: RevisionEntry = {
  revision: evaluatorRevision({ id: 2, origin: 'api', checksum: 'checksum-two' }),
  evaluators: [gate, passthrough],
};

test.describe('Evaluator detail', () => {
  let detail: EvaluatorDetailPage;

  test.beforeEach(async ({ page }) => {
    detail = new EvaluatorDetailPage(page, baseUrl);
    await mockEvaluators(page, { revisions: [active], activeId: 2 });
  });

  test('shows the definition, the active revision, metrics, and failures', async ({ page }) => {
    await mockMetrics(page, metricsSnapshot({ gate: evaluatorMetrics() }));
    await mockAudit(page, [
      failureEvent(),
      failureEvent({
        event_id: 'failure-2',
        decision: 'allow',
        policy_revision: '1',
        reason_code: 'evaluator_processor_execution_failed',
      }),
    ]);
    await detail.goto('gate');

    await expect(detail.heading('gate')).toBeVisible();
    const definition = detail.section('Definition');
    for (const text of ['tools/call', 'finance', 'LLM', 'local-llama', 'actions/gate.wasm']) {
      await expect(definition).toContainText(text);
    }
    await expect(detail.section('Active revision')).toContainText('Revision 2');
    await expect(detail.section('Active revision')).toContainText('checksum-two');

    await expect(detail.section('Metrics')).toContainText('since server start');
    await expect(detail.section('Metrics')).toContainText('across all revisions');
    for (const [group, label, value] of [
      ['Decisions', 'Pass', '41'],
      ['Decisions', 'Block', '7'],
      ['LLM', 'Errors', '5'],
      ['LLM', 'Empty results', '4'],
      ['LLM', 'Average latency', '812 ms'],
      ['Schema retries', 'Corrected', '6'],
      ['Schema retries', 'Failed', '1'],
      ['WASM processor', 'Failures', '9'],
      ['Pipeline', 'Average duration', '850 ms'],
    ]) {
      await expect(detail.metric(group, label)).toHaveText(value);
    }

    const rows = detail.failuresTable().locator('tbody tr');
    await expect(rows).toHaveCount(2);
    await expect(rows.nth(0)).toContainText('evaluator_remote_timeout');
    await expect(rows.nth(0)).toContainText('Request blocked');
    await expect(rows.nth(0)).toContainText('2 (active)');
    await expect(rows.nth(1)).toContainText('Request allowed');
    await expect(rows.nth(1)).toContainText('fuel, memory, and timeout limits');
    await expect(detail.section('Troubleshooting')).toContainText('The evaluator does not run');
  });

  test('shows a loading state for each section', async ({ page }) => {
    let release = () => {};
    const released = new Promise<void>((resolve) => {
      release = resolve;
    });
    await page.route('**/api/v1/metrics', async (route) => {
      await released;
      await route.fulfill({ json: { data: metricsSnapshot({ gate: evaluatorMetrics() }) } });
    });
    await mockAudit(page, []);
    await detail.open('gate');

    const metrics = detail.section('Metrics');
    await expect(metrics.getByRole('status')).toContainText('Loading metrics');
    await expect(metrics).toHaveAttribute('aria-busy', 'true');
    await expect(detail.section('Definition')).toContainText('actions/gate.wasm');

    release();
    await expect(detail.metric('Decisions', 'Pass')).toHaveText('41');
    await expect(metrics).toHaveAttribute('aria-busy', 'false');
  });

  test('shows empty states, and new metrics after a refresh', async ({ page }) => {
    await mockMetrics(page, metricsSnapshot());
    await mockAudit(page, []);
    await detail.goto('gate');

    await expect(detail.section('Metrics')).toContainText('has not run since the server started');
    await expect(detail.section('Recent failures')).toContainText('No failures are retained');

    await mockMetrics(page, metricsSnapshot({ gate: evaluatorMetrics() }));
    await detail.refreshButton().click();
    await expect(detail.metric('Decisions', 'Pass')).toHaveText('41');
  });

  test('keeps the other sections when metrics fail, and retries', async ({ page }) => {
    let fail = true;
    await page.route('**/api/v1/metrics', (route) =>
      fail
        ? route.fulfill({ status: 503, json: { error: 'metrics unavailable' } })
        : route.fulfill({ json: { data: metricsSnapshot({ gate: evaluatorMetrics() }) } }),
    );
    await mockAudit(page, [failureEvent()]);
    await detail.goto('gate');

    const metrics = detail.section('Metrics');
    await expect(metrics.getByRole('alert')).toContainText('metrics unavailable');
    await expect(detail.section('Definition')).toContainText('actions/gate.wasm');
    await expect(detail.failuresTable()).toBeVisible();

    fail = false;
    await metrics.getByRole('button', { name: 'Retry' }).press('Enter');
    await expect(detail.metric('Decisions', 'Pass')).toHaveText('41');
    await expect(metrics.getByRole('heading', { name: 'Metrics', exact: true })).toBeFocused();
  });

  test('shows errors for the definition and the failures', async ({ page }) => {
    await page.route('**/api/v1/evaluators/revisions/active', (route) =>
      route.fulfill({ status: 500, json: { error: 'revision store unavailable' } }),
    );
    await page.route('**/api/v1/audit/events?*', (route) =>
      route.fulfill({ status: 500, json: { error: 'audit unavailable' } }),
    );
    await mockMetrics(page, metricsSnapshot({ gate: evaluatorMetrics() }));
    await detail.goto('gate');

    await expect(detail.section('Definition')).toContainText('revision store unavailable');
    await expect(detail.section('Definition')).not.toContainText('Evaluator not found');
    await expect(detail.section('Recent failures')).toContainText('audit unavailable');
    await expect(detail.metric('Decisions', 'Pass')).toHaveText('41');
  });

  test('reports an evaluator that is not in the active revision', async ({ page }) => {
    await mockMetrics(page, metricsSnapshot({ removed: evaluatorMetrics() }));
    await mockAudit(page, []);
    await detail.goto('removed');

    await expect(detail.section('Definition')).toContainText('Evaluator not found');
    await expect(detail.metric('Decisions', 'Pass')).toHaveText('41');
  });

  test('requests failures of the evaluator for the selected range and page', async ({ page }) => {
    await mockMetrics(page, metricsSnapshot());
    const events = Array.from({ length: 12 }, (_, index) =>
      failureEvent({ event_id: `failure-${index}`, target: `tool-${index}` }),
    );
    const queries = await mockAudit(page, events);
    await detail.goto('gate');
    await expect(detail.failuresTable().locator('tbody tr')).toHaveCount(10);

    const first = queries[queries.length - 1];
    expect(first.get('evaluator')).toBe('gate');
    expect(first.get('failure')).toBe('true');
    const age = Date.now() - Date.parse(first.get('from') ?? '');
    expect(Math.abs(age - 24 * 60 * 60 * 1000)).toBeLessThan(60_000);

    await detail.goToNextPage();
    await expect(detail.failuresTable()).toContainText('tool-11');
    await expect(detail.failuresTable().locator('tbody tr')).toHaveCount(2);

    await detail.failureRange().selectOption({ label: 'All retained' });
    await expect(detail.failuresTable().locator('tbody tr')).toHaveCount(10);
    const last = queries[queries.length - 1];
    expect(last.has('from')).toBe(false);
    expect(last.get('offset')).toBe('0');
  });

  test('opens the evidence of a failure with the keyboard', async ({ page }) => {
    await mockMetrics(page, metricsSnapshot());
    await mockAudit(page, [failureEvent()]);
    await detail.goto('gate');

    await detail.failureRange().focus();
    await page.keyboard.press('Tab');
    const evidence = page.getByRole('link', {
      name: /^View evidence for evaluator_remote_timeout at /,
    });
    await expect(evidence).toBeFocused();
    await page.keyboard.press('Enter');

    const audit = new AuditPage(page, baseUrl);
    await expect(audit.eventDetail()).toContainText('failure-1');
    await expect(audit.eventDetail()).toContainText('evaluator_remote_timeout');
    await expect(audit.eventDetail().getByRole('button', { name: 'Close' })).toBeFocused();
    await page.keyboard.press('Enter');
    await expect(audit.eventDetail()).toHaveCount(0);
    await expect(page).toHaveURL(/#\/audit$/);

    await page.goBack();
    await expect(detail.heading('gate')).toBeVisible();
  });

  test('reports linked evidence that is no longer retained', async ({ page }) => {
    await mockAudit(page, []);
    const audit = new AuditPage(page, baseUrl);
    await audit.navigateTo('/audit?event=expired');

    await expect(page.getByText('This audit event is no longer retained.')).toBeVisible();
  });

  test('opens from the evaluator list, also for a name with reserved characters', async ({
    page,
  }) => {
    await mockMetrics(page, metricsSnapshot({ [passthrough.name]: {
      ...evaluatorMetrics(),
      llm: { calls_success: 0, calls_failure: 0, empty_results: 0, duration: { count: 0, avg_ms: 0, total_ms: 0 } },
    } }));
    await mockAudit(page, []);
    const evaluators = new EvaluatorsPage(page, baseUrl);
    await evaluators.goto();
    await page.getByRole('link', { name: passthrough.name }).press('Enter');

    await expect(detail.heading(passthrough.name)).toBeVisible();
    await expect(detail.section('Definition')).toContainText('All namespaces');
    await expect(detail.metricGroup('LLM')).toContainText('Not applicable');

    await page.getByRole('navigation', { name: 'Breadcrumb' }).getByRole('link', { name: 'Evaluators' }).click();
    await expect.poll(() => evaluators.getPageTitle()).toBe('Evaluators');
  });

  test('opens from the dashboard', async ({ page }) => {
    await mockMetrics(page, metricsSnapshot({ gate: evaluatorMetrics() }));
    await mockAudit(page, []);
    await new DashboardPage(page, baseUrl).goto();
    await page.getByRole('link', { name: 'gate', exact: true }).click();

    await expect(detail.heading('gate')).toBeVisible();
  });
});
