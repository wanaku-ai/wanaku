import { test, expect } from '@playwright/test';
import { EvaluatorsPage } from '../pages/evaluators.page';
import { mockEvaluators, type EvaluatorMockState, type RevisionEntry } from '../helpers/evaluator-mock';
import { evaluatorRevision, llmEvaluatorData } from '../helpers/test-data';

const routerUrl = process.env.WANAKU_ROUTER_URL ?? 'http://localhost:8080';

const evaluator = (name: string, path: string) => ({
  name,
  trigger: { method: 'tools/call' },
  engine: { type: 'passthrough' },
  processor: { path },
});

const gateOld = evaluator('gate', 'actions/old.wasm');
const gateNew = evaluator('gate', 'actions/new.wasm');
const audit = evaluator('audit', 'actions/audit.wasm');

const superseded: RevisionEntry = {
  revision: evaluatorRevision({
    id: 1,
    status: 'superseded',
    checksum: 'checksum-one',
    actor: 'alice',
  }),
  evaluators: [gateOld],
};
const active: RevisionEntry = {
  revision: evaluatorRevision({
    id: 2,
    origin: 'api',
    checksum: 'checksum-two',
    activated_at: '2026-08-28T10:00:00Z',
  }),
  evaluators: [gateNew, audit],
};
const rejected: RevisionEntry = {
  revision: evaluatorRevision({
    id: 3,
    status: 'rejected',
    activated_at: null,
    origin: 'api',
    checksum: 'checksum-three',
    failure_reason: 'processor actions/missing.wasm cannot be compiled',
  }),
  evaluators: [evaluator('gate', 'actions/missing.wasm')],
};

test.describe('Evaluator revisions', () => {
  let evaluators: EvaluatorsPage;

  test.beforeEach(async ({ page }) => {
    evaluators = new EvaluatorsPage(page, `${routerUrl}/admin/`);
  });

  test('displays the active revision and the revision history', async ({ page }) => {
    await mockEvaluators(page, { revisions: [superseded, active, rejected], activeId: 2 });
    await evaluators.goto();

    await expect(evaluators.evaluatorRow('gate')).toBeVisible();
    await expect(evaluators.evaluatorRow('audit')).toBeVisible();
    await expect(evaluators.activeRevision()).toContainText('Revision 2');
    await expect(evaluators.activeRevision()).toContainText('checksum-two');
    await expect(evaluators.activeRevision()).toContainText('api');
    await expect(evaluators.activeRevision()).toContainText('active');

    const history = evaluators.revisionHistory();
    await expect(history).toContainText('Revision 3 — rejected');
    await expect(history).toContainText('Revision 2 — active');
    await expect(history).toContainText('Revision 1 — superseded');

    await evaluators.openRevision(1);
    await expect(history).toContainText('checksum-one');
    await expect(history).toContainText('startup');
    await expect(history).toContainText('alice');
  });

  test('displays a rejected revision with its failure reason', async ({ page }) => {
    await mockEvaluators(page, { revisions: [active, rejected], activeId: 2 });
    await evaluators.goto();

    await evaluators.openRevision(3);
    await expect(evaluators.revisionHistory()).toContainText(
      'processor actions/missing.wasm cannot be compiled',
    );
    await expect(evaluators.revisionHistory()).toContainText('checksum-three');
    await expect(
      evaluators.revisionHistory().getByRole('button', { name: 'Activate as new revision' }),
    ).toHaveCount(0);
  });

  test('shows an empty state when no revision is active', async ({ page }) => {
    await mockEvaluators(page, { revisions: [rejected] });
    await evaluators.goto();

    await expect(evaluators.activeRevision()).toContainText('No evaluator revision is currently active');
    await expect(evaluators.revisionHistory()).toContainText('Revision 3 — rejected');
  });

  test('sends the active revision as the expected revision', async ({ page }) => {
    const { updateRequests } = await mockEvaluators(page, {
      revisions: [active],
      activeId: 2,
      updates: [
        {
          json: { data: { revision: active.revision, evaluators: active.evaluators } },
          apply: (state) => {
            state.revisions = [
              { ...active, revision: { ...active.revision, status: 'superseded' } },
              {
                revision: evaluatorRevision({ id: 4, origin: 'api', checksum: 'checksum-four' }),
                evaluators: [evaluator('gate', 'actions/edited.wasm'), audit],
              },
            ];
            state.activeId = 4;
          },
        },
      ],
    });
    await evaluators.goto();

    await evaluators.editEvaluator('gate');
    await evaluators.modal().locator('#processor-path').fill('actions/edited.wasm');
    await evaluators.submitModal();

    expect(updateRequests).toHaveLength(1);
    expect(updateRequests[0]).toMatchObject({ expected_revision: 2 });
    await expect(evaluators.activeRevision()).toContainText('Revision 4');
  });

  test('keeps the edits when a conflict reload fails and saves them after a retry', async ({
    page,
  }) => {
    const llm = llmEvaluatorData();
    const current = { ...active, evaluators: [llm, audit] };
    const concurrentSchema = { ...llm.engine.result_schema, additionalProperties: false };
    const concurrentLlm = {
      ...llm,
      engine: {
        ...llm.engine,
        operation: 'filter',
        prompt: 'Identify records to redact.',
        connection: 'concurrent-llm',
        result_schema: concurrentSchema,
      },
    };
    const editedProcessor = { path: 'actions/edited.wasm' };
    const concurrent: RevisionEntry = {
      revision: evaluatorRevision({ id: 4, origin: 'api', checksum: 'checksum-four' }),
      evaluators: [concurrentLlm, audit, evaluator('extra', 'actions/extra.wasm')],
    };
    const saved: RevisionEntry = {
      revision: evaluatorRevision({ id: 5, origin: 'api', checksum: 'checksum-five' }),
      evaluators: [{ ...concurrentLlm, processor: editedProcessor }, ...concurrent.evaluators.slice(1)],
    };
    const { updateRequests } = await mockEvaluators(page, {
      revisions: [current],
      activeId: 2,
      connections: [llm.engine.connection, concurrentLlm.engine.connection],
      updates: [
        {
          status: 409,
          json: { error: 'expected active revision 2, but current is 4' },
          apply: (state) => {
            state.revisions = [
              { ...current, revision: { ...current.revision, status: 'superseded' } },
              concurrent,
            ];
            state.activeId = 4;
          },
        },
        {
          json: { data: saved },
          apply: (state) => {
            state.revisions = [
              ...state.revisions.map((entry) => ({
                ...entry,
                revision: { ...entry.revision, status: 'superseded' },
              })),
              saved,
            ];
            state.activeId = 5;
          },
        },
      ],
    });
    await evaluators.goto();

    await evaluators.editEvaluator(llm.name);
    await evaluators.modal().locator('#processor-path').fill(editedProcessor.path);
    await evaluators.clickModalPrimary();

    const modal = evaluators.modal();
    await expect(modal).toContainText('Another change was activated first');
    await expect(modal).toContainText('expected active revision 2, but current is 4');
    await expect(modal.locator('#processor-path')).toHaveValue('actions/edited.wasm');
    const loadLatest = modal.getByRole('button', { name: 'Load latest revision' });
    const save = modal.getByRole('button', { name: 'Save', exact: true });

    await page.route(
      '**/api/v1/evaluators/revisions/active',
      (route) => route.fulfill({ status: 503, json: { error: 'Evaluator service unavailable' } }),
      { times: 1 },
    );
    await loadLatest.click();
    await expect(modal).toContainText('Could not load the latest revision');
    await expect(evaluators.activeRevision()).toContainText('Revision 2');
    await expect(modal.locator('#processor-path')).toHaveValue('actions/edited.wasm');
    await expect(save).toBeDisabled();
    expect(updateRequests).toHaveLength(1);
    const history = evaluators.revisionHistory();
    await expect(history).toContainText('Revision 4');

    let releaseHistory!: () => void;
    const historyFailure = new Promise<void>((resolve) => {
      releaseHistory = resolve;
    });
    await page.route(
      '**/api/v1/evaluators/revisions/2',
      async (route) => {
        await historyFailure;
        await route.fulfill({ status: 503, json: { error: 'Revision details unavailable' } });
      },
      { times: 1 },
    );
    try {
      await loadLatest.click();
      await expect(evaluators.activeRevision()).toContainText('Revision 4');
      await expect(save).toBeEnabled();
    } finally {
      releaseHistory();
    }
    await expect(evaluators.errorNotification()).toContainText('Revision details unavailable');
    await expect(history).toContainText('Revision 2');
    await expect(history).toContainText('Revision 4');
    await expect(modal.locator('#processor-path')).toHaveValue('actions/edited.wasm');
    await expect(modal.getByRole('combobox', { name: 'LLM Operation' })).toHaveValue(
      concurrentLlm.engine.operation,
    );
    await expect(modal.getByRole('textbox', { name: 'LLM Prompt' })).toHaveValue(
      concurrentLlm.engine.prompt,
    );
    await expect(evaluators.connectionSelect()).toHaveValue(concurrentLlm.engine.connection);
    await expect(evaluators.resultSchemaInput()).toHaveValue(JSON.stringify(concurrentSchema, null, 2));

    await evaluators.submitModal();
    expect(updateRequests).toHaveLength(2);
    expect(updateRequests[0]).toMatchObject({ expected_revision: 2 });
    expect(updateRequests[1]).toMatchObject({
      expected_revision: 4,
      evaluators: saved.evaluators,
    });
    await expect(evaluators.evaluatorRow('extra')).toBeVisible();
    await expect(evaluators.activeRevision()).toContainText('Revision 5');
    await expect(history).toContainText('Revision 5');
  });

  test('keeps the latest LLM fields with local edits after two consecutive conflicts', async ({
    page,
  }) => {
    const llm = llmEvaluatorData();
    const latestLlm = {
      ...llm,
      engine: {
        ...llm.engine,
        connection: 'latest-llm',
        result_schema: { type: 'boolean' },
      },
    };
    const opa = {
      ...llm,
      engine: { type: 'opa', connection: 'remote-opa', decision_path: 'policy/allow' },
    };
    const promptDraft = 'Use the operator’s edited prompt.';
    const editedLlm = { ...latestLlm, engine: { ...latestLlm.engine, prompt: promptDraft } };
    const current = { ...active, evaluators: [llm] };
    const firstReload = { revision: evaluatorRevision({ id: 4 }), evaluators: [latestLlm] };
    const secondReload = { revision: evaluatorRevision({ id: 5 }), evaluators: [opa] };
    const saved = { revision: evaluatorRevision({ id: 6 }), evaluators: [editedLlm] };
    const { updateRequests } = await mockEvaluators(page, {
      revisions: [current],
      activeId: 2,
      connections: [llm.engine.connection, latestLlm.engine.connection],
      updates: [
        ...[firstReload, secondReload].map((revision) => ({
          status: 409,
          json: { error: 'The active revision has changed.' },
          apply: (state: EvaluatorMockState) => {
            state.revisions.push(revision);
            state.activeId = revision.revision.id;
          },
        })),
        {
          json: { data: saved },
          apply: (state) => {
            state.revisions.push(saved);
            state.activeId = saved.revision.id;
          },
        },
      ],
    });
    await evaluators.goto();
    await evaluators.editEvaluator(llm.name);

    const modal = evaluators.modal();
    const prompt = modal.getByRole('textbox', { name: 'LLM Prompt' });
    const loadLatest = modal.getByRole('button', { name: 'Load latest revision' });
    await prompt.fill(promptDraft);
    await evaluators.clickModalPrimary();
    await loadLatest.click();
    await expect(evaluators.activeRevision()).toContainText('Revision 4');
    await expect(evaluators.connectionSelect()).toHaveValue(latestLlm.engine.connection);
    await expect(evaluators.resultSchemaInput()).toHaveValue(
      JSON.stringify(latestLlm.engine.result_schema, null, 2),
    );

    await evaluators.clickModalPrimary();
    await loadLatest.click();
    await expect(evaluators.activeRevision()).toContainText('Revision 5');
    await modal.getByRole('button', { name: 'Keep my engine edits' }).click();
    await expect(prompt).toHaveValue(promptDraft);
    await expect(evaluators.connectionSelect()).toHaveValue(latestLlm.engine.connection);
    await expect(evaluators.resultSchemaInput()).toHaveValue(
      JSON.stringify(latestLlm.engine.result_schema, null, 2),
    );
    await evaluators.submitModal();

    expect(updateRequests).toEqual([
      { expected_revision: 2, evaluators: [{ ...llm, engine: { ...llm.engine, prompt: promptDraft } }] },
      { expected_revision: 4, evaluators: [editedLlm] },
      { expected_revision: 5, evaluators: [editedLlm] },
    ]);
  });

  for (const choice of [undefined, 'Use latest engine', 'Keep my engine edits'] as const) {
    test(`rebases a concurrent engine, trigger and processor change (${choice ?? 'untouched engine'})`, async ({
      page,
    }) => {
      const llm = llmEvaluatorData();
      const current = { ...active, evaluators: [llm] };
      const remoteEngine = choice
        ? { type: 'opa' as const, connection: 'remote-opa', decision_path: 'policy/allow' }
        : {
            type: 'patronus' as const,
            model: 'tiger-guard',
            model_dir: '/models/remote',
            threshold: 0.7,
          };
      const replacement = {
        ...llm,
        trigger: { method: 'resources/read', namespace: 'remote-namespace' },
        processor: { path: 'actions/remote.wasm' },
        engine: remoteEngine,
      };
      const concurrent = { revision: evaluatorRevision({ id: 4 }), evaluators: [replacement] };
      const keepLocalEngine = choice === 'Keep my engine edits';
      const localEngine = { ...llm.engine, prompt: 'Use the operator’s edited prompt.' };
      const saved = {
        revision: evaluatorRevision({ id: 5 }),
        evaluators: [
          {
            ...replacement,
            trigger: { ...replacement.trigger, namespace: 'local-namespace' },
            engine: keepLocalEngine ? localEngine : replacement.engine,
          },
        ],
      };
      const { updateRequests } = await mockEvaluators(page, {
        revisions: [current],
        activeId: 2,
        updates: [
          {
            status: 409,
            json: { error: 'expected active revision 2, but current is 4' },
            apply: (state) => {
              state.revisions.push(concurrent);
              state.activeId = 4;
            },
          },
          {
            json: { data: saved },
            apply: (state) => {
              state.revisions.push(saved);
              state.activeId = 5;
            },
          },
        ],
      });
      await evaluators.goto();
      await evaluators.editEvaluator(llm.name);

      const modal = evaluators.modal();
      const save = modal.getByRole('button', { name: 'Save', exact: true });
      const engine = modal.getByRole('combobox', { name: 'Evaluation Engine' });
      const namespace = modal.getByRole('textbox', { name: 'Trigger Namespace (optional)' });
      await namespace.fill('local-namespace');
      const prompt = modal.getByRole('textbox', { name: 'LLM Prompt' });
      if (keepLocalEngine) {
        await prompt.fill(localEngine.prompt);
      } else if (choice) {
        await evaluators.selectEngine('passthrough');
      }
      await evaluators.clickModalPrimary();
      await modal.getByRole('button', { name: 'Load latest revision' }).click();
      await expect(evaluators.activeRevision()).toContainText('Revision 4');

      if (choice) {
        await expect(modal).toContainText('The evaluation engine changed');
        await expect(save).toBeDisabled();
        await modal.getByRole('button', { name: choice }).click();
      }
      await expect(engine).toHaveValue(keepLocalEngine ? 'llm' : remoteEngine.type);
      if (keepLocalEngine) {
        await expect(prompt).toHaveValue(localEngine.prompt);
      } else if (remoteEngine.type === 'patronus') {
        await expect(modal.getByLabel('Model', { exact: true })).toHaveValue(remoteEngine.model);
        await expect(modal.getByLabel('Model Directory')).toHaveValue(remoteEngine.model_dir);
        await expect(modal.getByLabel('Threshold (optional)')).toHaveValue('0.7');
      } else {
        await expect(evaluators.opaConnectionInput()).toHaveValue(remoteEngine.connection);
        await expect(evaluators.opaDecisionPathInput()).toHaveValue(remoteEngine.decision_path);
      }
      await expect(modal.getByRole('combobox', { name: 'Trigger Method' })).toHaveValue(
        replacement.trigger.method,
      );
      await expect(namespace).toHaveValue('local-namespace');
      await expect(modal.getByRole('textbox', { name: 'Processor Path' })).toHaveValue(
        replacement.processor.path,
      );
      await evaluators.submitModal();
      expect(updateRequests).toHaveLength(2);
      expect(updateRequests[1]).toEqual({ expected_revision: 4, evaluators: saved.evaluators });
    });
  }

  test('keeps the edits and lists the rejected revision after a 422 rejection', async ({
    page,
  }) => {
    await mockEvaluators(page, {
      revisions: [active],
      activeId: 2,
      updates: [
        {
          status: 422,
          json: { error: 'configuration rejected: processor actions/bad.wasm cannot be compiled' },
          apply: (state) => {
            state.revisions = [
              ...state.revisions,
              {
                revision: evaluatorRevision({
                  id: 3,
                  status: 'rejected',
                  activated_at: null,
                  origin: 'api',
                  failure_reason: 'processor actions/bad.wasm cannot be compiled',
                }),
                evaluators: [evaluator('gate', 'actions/bad.wasm'), audit],
              },
            ];
          },
        },
      ],
    });
    await evaluators.goto();

    await evaluators.editEvaluator('gate');
    await evaluators.modal().locator('#processor-path').fill('actions/bad.wasm');
    await evaluators.clickModalPrimary();

    const modal = evaluators.modal();
    await expect(modal).toContainText('The server rejected the configuration');
    await expect(modal.locator('#processor-path')).toHaveValue('actions/bad.wasm');
    await expect(evaluators.revisionHistory()).toContainText('Revision 3 — rejected');
    await expect(evaluators.activeRevision()).toContainText('Revision 2');
  });

  test('compares a historical revision with the active revision', async ({ page }) => {
    await mockEvaluators(page, { revisions: [superseded, active], activeId: 2 });
    await evaluators.goto();

    await evaluators.openRevision(1);
    const comparison = evaluators.revisionHistory().getByTestId('comparison-1');
    await expect(comparison).toContainText('Comparison with active revision 2');
    await expect(comparison).toContainText('audit');
    await expect(comparison).toContainText('is only in the active revision');
    await expect(comparison).toContainText('processor.path');
    await expect(comparison).toContainText('actions/new.wasm');
    await expect(comparison).toContainText('actions/old.wasm');
  });

  test('activates a historical revision as a new revision', async ({ page }) => {
    const restored: RevisionEntry = {
      revision: evaluatorRevision({ id: 3, origin: 'api', checksum: 'checksum-one' }),
      evaluators: superseded.evaluators,
    };
    const { activateRequests } = await mockEvaluators(page, {
      revisions: [superseded, active],
      activeId: 2,
      activations: [
        {
          json: { data: restored },
          apply: (state) => {
            state.revisions = [
              { ...superseded },
              { ...active, revision: { ...active.revision, status: 'superseded' } },
              restored,
            ];
            state.activeId = 3;
          },
        },
      ],
    });
    await evaluators.goto();
    await expect(evaluators.evaluatorRow('audit')).toBeVisible();

    await evaluators.activateRevision(1);

    expect(activateRequests).toEqual([{ expected_revision: 2 }]);
    await expect(page.getByText('Revision 1 is active again as revision 3')).toBeVisible();
    await expect(evaluators.activeRevision()).toContainText('Revision 3');
    await expect(evaluators.evaluatorRow('audit')).toHaveCount(0);
    await expect(evaluators.evaluatorRow('gate')).toContainText('gate');
    await expect(evaluators.revisionHistory()).toContainText('Revision 3 — active');
    await expect(evaluators.revisionHistory()).toContainText('Revision 2 — superseded');
  });

  test('reports a 409 conflict when a rollback is stale', async ({ page }) => {
    await mockEvaluators(page, {
      revisions: [superseded, active],
      activeId: 2,
      activations: [
        { status: 409, json: { error: 'expected active revision 2, but current is 4' } },
      ],
    });
    await evaluators.goto();

    await evaluators.activateRevision(1);

    await expect(evaluators.errorNotification()).toContainText(
      'expected active revision 2, but current is 4',
    );
    await expect(evaluators.activeRevision()).toContainText('Revision 2');
  });
});
