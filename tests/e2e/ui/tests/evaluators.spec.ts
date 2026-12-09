import { test, expect } from '@playwright/test';
import { EvaluatorsPage } from '../pages/evaluators.page';
import { ApiHelper } from '../helpers/api-helpers';
import { mockEvaluators } from '../helpers/evaluator-mock';
import { evaluatorData, evaluatorRevision, opaEvaluatorData } from '../helpers/test-data';

const routerUrl = process.env.WANAKU_ROUTER_URL ?? 'http://localhost:8080';

test.describe('Evaluators', () => {
  let evaluators: EvaluatorsPage;

  test.beforeEach(async ({ page }) => {
    evaluators = new EvaluatorsPage(page, `${routerUrl}/admin/`);
  });

  test('displays page title', async () => {
    await evaluators.goto();
    const title = await evaluators.getPageTitle();
    expect(title).toBe('Evaluators');
  });

  test('does not offer namespace to conversation bindings', async ({ page }) => {
    await evaluators.goto();
    await expect(page.getByRole('heading', { name: 'Evaluators', level: 1 })).toBeVisible();
    await expect(page.getByText('Namespace Bindings')).toHaveCount(0);
    await expect(page.getByRole('button', { name: 'Add Binding' })).toHaveCount(0);
  });

  test('LLM connection select is enabled and populated from configured connections', async () => {
    // The e2e server loads the repository wanaku.yaml, which configures
    // llm_connections. The select must therefore be enabled and list them.
    await evaluators.goto();
    await evaluators.clickAddEvaluator();
    await expect(evaluators.modal().locator('#on-error')).toHaveCount(0);

    const isDisabled = await evaluators.isConnectionSelectDisabled();
    expect(isDisabled).toBeFalsy();

    const options = await evaluators.connectionOptionValues();
    expect(options).toContain('local-llama');
  });

  test('deletes an evaluator without a legacy error policy', async ({ request }) => {
    const api = new ApiHelper(request, routerUrl);
    const original = await api.getEvaluators();
    const evaluator = evaluatorData();
    try {
      await api.setEvaluators([...original, evaluator]);
      await evaluators.goto();
      await expect(evaluators.evaluatorRow(evaluator.name)).toBeVisible();
      await evaluators.deleteEvaluator(evaluator.name);
      await expect(evaluators.evaluatorRow(evaluator.name)).toHaveCount(0);
      expect((await api.getEvaluators()).some((entry: { name: string }) => entry.name === evaluator.name)).toBeFalsy();
    } finally {
      await api.setEvaluators(original);
    }
  });

  test('TypeSafe System One engine displays Noul configuration', async () => {
    await evaluators.goto();
    await evaluators.clickAddEvaluator();
    await evaluators.selectEngine('typesafe-system-one');

    await expect(evaluators.systemOneConnectionInput()).toBeVisible();
    expect(await evaluators.modalHasText('Noul Primitive ID')).toBeTruthy();
    expect(await evaluators.modalHasText('State Mapping')).toBeTruthy();
  });

  test('TypeSafe System One criteria must be supplied as a pair', async () => {
    await evaluators.goto();
    await evaluators.clickAddEvaluator();
    await evaluators.selectEngine('typesafe-system-one');

    const modal = evaluators.modal();
    await modal.locator('#evaluator-name').fill('typesafe-criteria-test');
    await evaluators.systemOneConnectionInput().fill('typesafe');
    await modal.locator('#system-one-noul-instructions').fill('Is this request safe?');
    await modal.locator('#processor-path').fill('actions/dist/safety_review_action.wasm');
    await modal.locator('#system-one-noul-true').fill('The request is safe.');

    await expect(modal.locator('.cds--modal-footer .cds--btn--primary')).toBeDisabled();
    await expect(modal).toContainText('Set both true and false criteria, or leave both empty');
  });

  test('OPA engine requires a connection and a valid decision path', async () => {
    await evaluators.goto();
    await evaluators.clickAddEvaluator();
    await evaluators.selectEngine('opa');

    const modal = evaluators.modal();
    const submit = modal.locator('.cds--modal-footer .cds--btn--primary');
    await modal.locator('#evaluator-name').fill('opa-modal-test');
    await evaluators.opaConnectionInput().fill('local-policy');
    await modal.locator('#processor-path').fill('actions/dist/opa_allow_action.wasm');
    await evaluators.opaDecisionPathInput().fill('/v1/data/wanaku');

    await expect(submit).toBeDisabled();
    await expect(modal).toContainText('Use path segments of letters, digits, and underscores');

    await evaluators.opaDecisionPathInput().fill('wanaku/tool_call/allow');
    await expect(submit).toBeEnabled();
  });

  test('lists an OPA evaluator with its decision path', async ({ request }) => {
    const api = new ApiHelper(request, routerUrl);
    const original = await api.getEvaluators();
    const evaluator = opaEvaluatorData();
    try {
      await api.setEvaluators([...original, evaluator]);
      await evaluators.goto();
      const row = evaluators.evaluatorRow(evaluator.name);
      await expect(row).toContainText('Open Policy Agent');
      await expect(row).toContainText('Decision: wanaku/tool_call/allow');
      await expect(row).toContainText('local-policy');
    } finally {
      await api.setEvaluators(original);
    }
  });

  test('configures, edits, and deletes a Patronus evaluator', async ({ page }) => {
    const evaluator = {
      name: 'patronus-test',
      trigger: { method: 'tools/call', namespace: 'support' },
      engine: {
        type: 'patronus',
        model: 'tiger-guard',
        model_dir: '/models/tiger',
        threshold: 0.7,
      },
      processor: { path: '/actions/patronus.wasm' },
    };
    const added = { revision: evaluatorRevision({ id: 1 }), evaluators: [evaluator] };
    const edited = {
      revision: evaluatorRevision({ id: 2 }),
      evaluators: [{ ...evaluator, engine: { ...evaluator.engine, threshold: 0.8 } }],
    };
    const deleted = { revision: evaluatorRevision({ id: 3 }), evaluators: [] };
    const { updateRequests } = await mockEvaluators(page, {
      revisions: [],
      updates: [added, edited, deleted].map((entry) => ({
        json: { data: entry },
        apply: (state) => {
          state.revisions = [entry];
          state.activeId = entry.revision.id;
        },
      })),
    });
    await page.route('**/api/v1/evaluators/patronus/downloads', (route) =>
      route.fulfill({ json: { data: { enabled: true } } }),
    );
    let installAttempts = 0;
    await page.route('**/api/v1/evaluators/patronus/models/tiger-guard/install', (route) => {
      expect(route.request().method()).toBe('POST');
      installAttempts += 1;
      return installAttempts === 1
        ? route.fulfill({ status: 502, json: { error: 'Model download failed' } })
        : route.fulfill({ json: { data: { model_dir: evaluator.engine.model_dir } } });
    });

    await evaluators.goto();
    await evaluators.clickAddEvaluator();
    await evaluators.selectEngine('patronus');
    const modal = evaluators.modal();
    const model = modal.getByLabel('Model', { exact: true });
    await expect(model).toHaveValue('wolf-defender');
    await model.selectOption('tiger-guard');

    await modal.getByLabel('Name', { exact: true }).fill(evaluator.name);
    await modal.getByLabel('Trigger Namespace (optional)').fill('support');
    await modal.getByLabel('Processor Path').fill(evaluator.processor.path);
    const submit = modal.getByRole('button', { name: 'Add', exact: true });
    await expect(submit).toBeDisabled();
    const install = modal.getByRole('button', { name: 'Install model on router' });
    const modelDir = modal.getByLabel('Model Directory');
    await install.click();
    await expect(modal.getByText('Model download failed')).toBeVisible();
    await expect(modelDir).toHaveValue('');
    await expect(submit).toBeDisabled();
    await install.click();
    await expect(modal.getByText('Model installed')).toBeVisible();
    await expect(modelDir).toHaveValue(evaluator.engine.model_dir);
    expect(updateRequests).toHaveLength(0);
    const threshold = modal.getByLabel('Threshold (optional)');
    await threshold.fill('1.1');
    await expect(submit).toBeDisabled();
    await threshold.fill('0.7');
    await evaluators.submitModal();

    const row = evaluators.evaluatorRow(evaluator.name);
    await expect(row).toContainText('Patronus Protect');
    await expect(row).toContainText('tiger-guard');
    expect(updateRequests[0]).toMatchObject({ evaluators: [evaluator] });

    await evaluators.editEvaluator(evaluator.name);
    await expect(model).toHaveValue('tiger-guard');
    await expect(modal.getByLabel('Model Directory')).toHaveValue(evaluator.engine.model_dir);
    await expect(threshold).toHaveValue('0.7');
    await threshold.fill('0.8');
    await evaluators.submitModal();
    await expect(evaluators.activeRevision()).toContainText('Revision 2');
    expect(updateRequests[1]).toMatchObject({ evaluators: edited.evaluators, expected_revision: 1 });

    await evaluators.deleteEvaluator(evaluator.name);
    await expect(row).toHaveCount(0);
    expect(updateRequests[2]).toMatchObject({ evaluators: [], expected_revision: 2 });
  });

  test('controls router downloads while allowing a manually provisioned Patronus model', async ({ page }) => {
    await page.clock.install();
    await mockEvaluators(page, { revisions: [] });
    let enabled = false;
    const updates: boolean[] = [];
    await page.route('**/api/v1/evaluators/patronus/downloads', (route) => {
      if (route.request().method() === 'PUT') {
        ({ enabled } = route.request().postDataJSON());
        updates.push(enabled);
      }
      return route.fulfill({ json: { data: { enabled } } });
    });
    await page.route('**/api/v1/evaluators/patronus/models/wolf-defender/install', (route) => {
      enabled = false;
      return route.fulfill({ status: 403, json: { error: 'Router model downloads are disabled' } });
    });

    await evaluators.goto();
    await evaluators.clickAddEvaluator();
    await evaluators.selectEngine('patronus');
    const modal = evaluators.modal();
    const downloads = modal.getByRole('switch', { name: 'Allow router model downloads' });
    const install = modal.getByRole('button', { name: 'Install model on router' });
    const submit = modal.getByRole('button', { name: 'Add', exact: true });
    const modelDir = modal.getByLabel('Model Directory');
    await expect(downloads).toBeEnabled();
    await expect(downloads).not.toBeChecked();
    await expect(install).toBeDisabled();
    await modal.getByLabel('Name', { exact: true }).fill('manual-patronus');
    await modal.getByLabel('Processor Path').fill('/actions/patronus.wasm');
    await modelDir.fill('/models/manual');
    await expect(submit).toBeEnabled();

    await downloads.press('Space');
    await expect(install).toBeEnabled();
    await downloads.press('Space');
    await expect(install).toBeDisabled();
    await expect(downloads).toBeEnabled();
    expect(updates).toEqual([true, false]);
    enabled = true;
    await page.evaluate(() => window.dispatchEvent(new Event('focus')));
    await expect(install).toBeEnabled();
    enabled = false;
    await page.clock.fastForward(15_000);
    await expect(install).toBeDisabled();
    await downloads.press('Space');
    await install.click();
    await expect(modal.getByText('Router model downloads are disabled')).toBeVisible();
    await expect(downloads).not.toBeChecked();
    await expect(install).toBeDisabled();
    await expect(modelDir).toHaveValue('/models/manual');
    await expect(submit).toBeEnabled();
  });

});
