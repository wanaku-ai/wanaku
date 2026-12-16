import { test, expect } from '@playwright/test';
import { EvaluatorsPage } from '../pages/evaluators.page';
import { ApiHelper } from '../helpers/api-helpers';
import { mockEvaluators } from '../helpers/evaluator-mock';
import {
  evaluatorData,
  evaluatorRevision,
  llmEvaluatorData,
  opaEvaluatorData,
} from '../helpers/test-data';

const routerUrl = process.env.WANAKU_ROUTER_URL ?? 'http://localhost:8080';
const rawJSON = (JSON as typeof JSON & { rawJSON: (text: string) => object }).rawJSON;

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

  test('preserves an existing result schema and saves a formatted schema edit', async ({ page }) => {
    const evaluator = llmEvaluatorData();
    const schemaInput = evaluators.resultSchemaInput();
    const initialSchema = evaluator.engine.result_schema;
    const updatedSchema = { ...initialSchema, additionalProperties: false };
    const edited = { ...evaluator, engine: { ...evaluator.engine, prompt: 'Check the request.' } };
    const updated = { ...edited, engine: { ...edited.engine, result_schema: updatedSchema } };
    const booleanSchema = { ...updated, engine: { ...updated.engine, result_schema: false } };
    const cleared = { ...booleanSchema, engine: { ...booleanSchema.engine, result_schema: undefined } };
    const first = { revision: evaluatorRevision({ id: 1 }), evaluators: [evaluator] };
    const second = { revision: evaluatorRevision({ id: 2 }), evaluators: [edited] };
    const third = { revision: evaluatorRevision({ id: 3 }), evaluators: [updated] };
    const fourth = { revision: evaluatorRevision({ id: 4 }), evaluators: [booleanSchema] };
    const fifth = { revision: evaluatorRevision({ id: 5 }), evaluators: [cleared] };
    const { updateRequests } = await mockEvaluators(page, {
      revisions: [first],
      activeId: 1,
      updates: [second, third, fourth, fifth].map((revision) => ({
        json: { data: revision },
        apply: (state) => {
          state.revisions.push(revision);
          state.activeId = revision.revision.id;
        },
      })),
    });
    await evaluators.goto();

    const row = evaluators.evaluatorRow(evaluator.name);
    await row.getByRole('button', { name: 'View details', exact: true }).click();
    await expect(row.getByText(evaluator.processor.path, { exact: true })).toBeVisible();
    await expect(row.getByText(JSON.stringify(initialSchema, null, 2), { exact: true })).toBeVisible();

    await evaluators.editEvaluator(evaluator.name);
    await expect(schemaInput).toHaveValue(JSON.stringify(initialSchema, null, 2));
    await evaluators.modal().getByRole('textbox', { name: 'LLM Prompt' }).fill(edited.engine.prompt);
    await evaluators.submitModal();

    await evaluators.editEvaluator(evaluator.name);
    await schemaInput.fill(JSON.stringify(updatedSchema));
    await evaluators.modal().getByRole('button', { name: 'Format JSON' }).click();
    await expect(schemaInput).toHaveValue(JSON.stringify(updatedSchema, null, 2));
    await evaluators.submitModal();
    await evaluators.editEvaluator(evaluator.name);
    await expect(schemaInput).toHaveValue(JSON.stringify(updatedSchema, null, 2));
    await schemaInput.fill('false');
    await evaluators.submitModal();

    await evaluators.editEvaluator(evaluator.name);
    await expect(schemaInput).toHaveValue('false');
    await schemaInput.clear();
    await evaluators.submitModal();
    expect(updateRequests).toEqual([
      { expected_revision: 1, evaluators: [edited] },
      { expected_revision: 2, evaluators: [updated] },
      { expected_revision: 3, evaluators: [booleanSchema] },
      { expected_revision: 4, evaluators: [cleared] },
    ]);
    expect(updateRequests[3]).not.toHaveProperty('evaluators.0.engine.result_schema');

    await evaluators.editEvaluator(evaluator.name);
    await expect(schemaInput).toHaveValue('');
  });

  test('processor-only edit preserves mixed drafts and exact TypeSafe sibling values', async ({ page }) => {
    const evaluator = llmEvaluatorData();
    const schema = {
      $schema: 'https://json-schema.org/draft/2020-12/schema',
      $defs: {
        tuple: {
          $id: 'https://example.org/tuple',
          $schema: 'http://json-schema.org/draft-07/schema#',
          items: [{ type: 'string' }],
        },
      },
      $ref: 'https://example.org/tuple',
    };
    const decimal = rawJSON('0.12345678901234567890123456789');
    const sibling = {
      ...evaluator,
      name: 'typesafe-sibling',
      engine: {
        type: 'typesafe-system-one',
        connection: 'system-one',
        noul: {
          id: 'score',
          instructions: { threshold: decimal },
          criteria: { true: [decimal], false: rawJSON('9007199254740993') },
        },
      },
    };
    const active = {
      revision: evaluatorRevision({ id: 1 }),
      evaluators: [
        { ...evaluator, engine: { ...evaluator.engine, result_schema: schema } },
        sibling,
      ],
    };
    await mockEvaluators(page, {
      revisions: [active],
      activeId: 1,
      updates: [{ json: { data: { ...active, revision: evaluatorRevision({ id: 2 }) } } }],
    });
    await evaluators.goto();
    await evaluators.editEvaluator(evaluator.name);
    await evaluators.modal().getByLabel('Processor Path').fill('/actions/new.wasm');
    const put = page.waitForRequest((request) =>
      request.method() === 'PUT' && new URL(request.url()).pathname === '/api/v1/evaluators',
    );
    await evaluators.submitModal();
    const request = await put;
    expect(request.postDataJSON().evaluators[0]).toMatchObject({
      processor: { path: '/actions/new.wasm' },
      engine: { result_schema: schema },
    });
    expect(request.postData()).toContain(JSON.stringify(sibling));
  });

  test('round trips exact JSON Schema numbers through formatting and saving', async ({ page }) => {
    const integer = '9007199254740993';
    const originalFraction = '0.12345678901234567890123456789';
    const editedFraction = '0.12345678901234567890123456788';
    const evaluator = llmEvaluatorData();
    const schemas = [originalFraction, editedFraction].map((fraction) => ({
      enum: [rawJSON(integer), rawJSON(fraction)],
    }));
    const updatedPrompt = 'Check the exact result.';
    const revisions = [schemas[0], ...schemas].map((schema, index) => ({
      revision: evaluatorRevision({ id: index + 1 }),
      evaluators: [
        {
          ...evaluator,
          engine: {
            ...evaluator.engine,
            prompt: index === 0 ? evaluator.engine.prompt : updatedPrompt,
            result_schema: schema,
          },
        },
      ],
    }));
    await mockEvaluators(page, {
      revisions: [revisions[0]],
      activeId: 1,
      updates: revisions.slice(1).map((revision) => ({
        json: { data: revision },
        apply: (state) => {
          state.revisions.push(revision);
          state.activeId = revision.revision.id;
        },
      })),
    });
    const updateBodies: string[] = [];
    page.on('request', (request) => {
      if (request.method() === 'PUT' && new URL(request.url()).pathname === '/api/v1/evaluators') {
        updateBodies.push(request.postData() ?? '');
      }
    });
    await evaluators.goto();

    const schemaInput = evaluators.resultSchemaInput();
    await evaluators.editEvaluator(evaluator.name);
    await expect(schemaInput).toHaveValue(JSON.stringify(schemas[0], null, 2));
    await evaluators.modal().getByRole('textbox', { name: 'LLM Prompt' }).fill(updatedPrompt);
    await evaluators.submitModal();

    await evaluators.editEvaluator(evaluator.name);
    await schemaInput.fill(`{"enum":[${integer},${editedFraction}]}`);
    await evaluators.modal().getByRole('button', { name: 'Format JSON' }).click();
    const formatted = JSON.stringify(schemas[1], null, 2);
    await expect(schemaInput).toHaveValue(formatted);

    await evaluators.submitModal();
    expect(updateBodies).toHaveLength(2);
    expect(updateBodies[0].replace(/\s/g, '')).toContain(
      `"result_schema":{"enum":[${integer},${originalFraction}]}`,
    );
    expect(updateBodies[1].replace(/\s/g, '')).toContain(
      `"result_schema":{"enum":[${integer},${editedFraction}]}`,
    );

    await evaluators.editEvaluator(evaluator.name);
    await expect(schemaInput).toHaveValue(formatted);
  });

  test('stores exact schema numbers in active and historical API revisions', async ({ request }) => {
    const url = `${routerUrl}/api/v1/evaluators`;
    const active = await request.get(`${url}/revisions/active`);
    await expect(active).toBeOK();
    const previousId = (await active.json()).data.revision.id;
    const integer = '9007199254740993';
    const fraction = '0.12345678901234567890123456789';
    const evaluator = llmEvaluatorData();
    const update = await request.put(url, {
      headers: { 'Content-Type': 'application/json' },
      data: JSON.stringify({
        expected_revision: previousId,
        evaluators: [
          {
            ...evaluator,
            engine: {
              ...evaluator.engine,
              result_schema: { enum: [rawJSON(integer), rawJSON(fraction)] },
            },
          },
        ],
      }),
    });
    await expect(update).toBeOK();
    const savedId = (await update.json()).data.revision.id;
    const expectedSchema = `"result_schema":{"enum":[${integer},${fraction}]}`;
    try {
      expect(await update.text()).toContain(expectedSchema);
      const response = await request.get(`${url}/revisions/active`);
      await expect(response).toBeOK();
      expect(await response.text()).toContain(expectedSchema);
    } finally {
      const restored = await request.post(`${url}/revisions/${previousId}/activate`, {
        data: { expected_revision: savedId },
      });
      await expect(restored).toBeOK();
    }
    const historical = await request.get(`${url}/revisions/${savedId}`);
    await expect(historical).toBeOK();
    expect((await historical.json()).data.revision.status).toBe('superseded');
    expect(await historical.text()).toContain(expectedSchema);
  });

  test('shows JSON and schema errors beside the editor and disables saving', async ({ page }) => {
    const evaluator = llmEvaluatorData();
    const { updateRequests } = await mockEvaluators(page, { revisions: [] });
    await evaluators.goto();
    await evaluators.clickAddEvaluator();
    const modal = evaluators.modal();
    const submit = modal.getByRole('button', { name: 'Add', exact: true });
    const schemaInput = evaluators.resultSchemaInput();
    await modal.getByRole('textbox', { name: 'Name', exact: true }).fill(evaluator.name);
    await modal.getByRole('textbox', { name: 'LLM Prompt' }).fill(evaluator.engine.prompt);
    await evaluators.connectionSelect().selectOption(evaluator.engine.connection);
    await modal.getByRole('textbox', { name: 'Processor Path' }).fill(evaluator.processor.path);
    await expect(submit).toBeEnabled();

    await schemaInput.fill('{');
    await expect(schemaInput).toHaveAttribute('aria-invalid', 'true');
    await expect(schemaInput).toHaveAccessibleErrorMessage(/Invalid JSON\./);
    await expect(submit).toBeDisabled();

    await schemaInput.fill('{"type":"invalid"}');
    await expect(schemaInput).toHaveAccessibleErrorMessage(/Invalid JSON Schema/);
    await expect(submit).toBeDisabled();
    expect(updateRequests).toEqual([]);

    await schemaInput.fill(JSON.stringify(evaluator.engine.result_schema));
    await expect(submit).toBeEnabled();
  });

  test('shows a server schema rejection beside the editor and keeps the draft', async ({ page }) => {
    const evaluator = llmEvaluatorData();
    const revision = { revision: evaluatorRevision({ id: 1 }), evaluators: [evaluator] };
    await mockEvaluators(page, {
      revisions: [revision],
      activeId: 1,
      updates: [
        {
          status: 422,
          json: {
            error: `configuration rejected: evaluator '${evaluator.name}': result schema compilation failed`,
          },
        },
      ],
    });
    await evaluators.goto();
    await evaluators.editEvaluator(evaluator.name);

    const schema = '{"$ref":"#/$defs/missing"}';
    const schemaInput = evaluators.resultSchemaInput();
    await schemaInput.fill(schema);
    await evaluators.clickModalPrimary();

    await expect(schemaInput).toHaveAccessibleErrorMessage(/The server could not compile this schema/);
    await expect(evaluators.modal()).not.toContainText('The server rejected the configuration');
    await expect(schemaInput).toHaveValue(schema);
    await schemaInput.fill('{}');
    await expect(schemaInput).not.toHaveAccessibleErrorMessage(/The server could not compile this schema/);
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
