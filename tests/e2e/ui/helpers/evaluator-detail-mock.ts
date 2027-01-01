import { type Page } from '@playwright/test';

const duration = (count: number, avg_ms: number) => ({ count, avg_ms, total_ms: count * avg_ms });

export const evaluatorMetrics = () => ({
  decisions: { pass: 41, block: 7, reject_malformed: 2, warn: 3, filter_tools: 0, set_metadata: 0 },
  engine: {
    llm_success: 48,
    llm_failure: 5,
    passthrough_success: 0,
    passthrough_failure: 0,
    typesafe_system_one_success: 0,
    typesafe_system_one_failure: 0,
    duration: duration(53, 820),
  },
  llm: { calls_success: 48, calls_failure: 5, empty_results: 4, duration: duration(53, 812) },
  schema: { validations_pass: 40, validations_fail: 8, retries_success: 6, retries_failure: 1 },
  wasm: { executions: 46, failures: 9, not_found: 0, duration: duration(46, 1.5) },
  pipeline_duration: duration(53, 850),
});

export const metricsSnapshot = (evaluators: Record<string, unknown> = {}) => ({
  collected_since: '2026-09-14T08:00:00Z',
  evaluator_governance: [],
  filters: {},
  evaluators,
  pipeline: {
    trigger_matches: 0,
    trigger_misses: 0,
    skipped_no_method: 0,
    skipped_no_state: 0,
    skipped_no_match: 0,
    skipped_no_registry: 0,
    skipped_no_interactions: 0,
  },
  gauges: { evaluators_loaded: 1, wasm_compiled: 1 },
  audit: { storage_failures: 0 },
});

export const failureEvent = (overrides: Record<string, unknown> = {}) => ({
  actor: null,
  attributes: { failure: true, effective_action: 'block', evaluation_status: 'error' },
  audience: null,
  category: 'decision',
  conversation_id: null,
  correlation_id: 'execution-7',
  coverage_complete: true,
  decision: 'block',
  dropped_events: 0,
  duration_ms: 30000,
  evaluator: 'gate',
  event_id: 'failure-1',
  explanation: 'Evaluator governance decision.',
  filter: 'wanaku_evaluator',
  namespace: 'finance',
  operation: 'tools/call',
  payload: null,
  policy_revision: '2',
  protocol: 'mcp',
  reason_code: 'evaluator_remote_timeout',
  redaction: { payload_captured: false, payload_truncated: false, redacted_fields: [] },
  request_id: 'request-7',
  response_status: null,
  schema_version: '1.0',
  sequence: 7,
  stream_id: 'execution-7',
  target: 'restart-service',
  target_type: 'tool',
  timestamp: '2026-09-14T12:00:00Z',
  upstream_id: null,
  workload: null,
  ...overrides,
});

export type MockEvent = ReturnType<typeof failureEvent>;

/** Serves the metrics snapshot. */
export const mockMetrics = (page: Page, snapshot: unknown) =>
  page.route('**/api/v1/metrics', (route) => route.fulfill({ json: { data: snapshot } }));

/**
 * Serves the audit routes for `events`. The list applies only pagination. The returned array
 * holds the query parameters of each list request.
 */
export async function mockAudit(page: Page, events: MockEvent[]) {
  const queries: URLSearchParams[] = [];
  await page.route(/\/api\/v1\/audit\/(events|health|schema)/, (route) => {
    const url = new URL(route.request().url());
    if (url.pathname.endsWith('/health')) {
      return route.fulfill({
        json: {
          data: {
            capacity: 10000,
            dropped_events: 0,
            healthy: true,
            last_error: null,
            retained_events: events.length,
          },
        },
      });
    }
    if (url.pathname.endsWith('/schema')) {
      return route.fulfill({ json: { data: { schema_version: '1.0' } } });
    }
    const id = /\/events\/(.+)$/.exec(url.pathname)?.[1];
    if (id) {
      const event = events.find((entry) => entry.event_id === decodeURIComponent(id));
      return event
        ? route.fulfill({ json: { data: event } })
        : route.fulfill({ status: 404, json: { error: 'audit event not found' } });
    }
    queries.push(url.searchParams);
    const offset = Number(url.searchParams.get('offset') ?? 0);
    const limit = Number(url.searchParams.get('limit') ?? 100);
    return route.fulfill({
      json: {
        data: {
          events: events.slice(offset, offset + limit),
          limit,
          offset,
          total: events.length,
        },
      },
    });
  });
  return queries;
}
