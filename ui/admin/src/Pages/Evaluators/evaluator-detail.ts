import type { DurationSnapshot, EvaluationEngine } from '../../models';

export const ENGINE_LABELS: Record<EvaluationEngine['type'], string> = {
  llm: 'LLM',
  'typesafe-system-one': 'TypeSafe System One',
  opa: 'Open Policy Agent',
  patronus: 'Patronus Protect',
  passthrough: 'Passthrough',
};

const HOUR_MS = 60 * 60 * 1000;

/** The time ranges of the failure list. A range without `hours` has no start time. */
export const FAILURE_RANGES: { id: string; label: string; hours?: number }[] = [
  { id: '1h', label: 'Last hour', hours: 1 },
  { id: '24h', label: 'Last 24 hours', hours: 24 },
  { id: '7d', label: 'Last 7 days', hours: 7 * 24 },
  { id: 'all', label: 'All retained' },
];

/** The ISO 8601 start time of a failure range, or `undefined` when the range has no start. */
export const rangeStart = (rangeId: string, now: number): string | undefined => {
  const hours = FAILURE_RANGES.find(({ id }) => id === rangeId)?.hours;
  return hours === undefined ? undefined : new Date(now - hours * HOUR_MS).toISOString();
};

/** The average of a duration. A duration without samples has no average. */
export const formatAverage = ({ count, avg_ms }: DurationSnapshot): string => {
  if (count === 0) return 'No samples';
  return `${avg_ms.toFixed(avg_ms < 10 ? 2 : 0)} ms`;
};

const GUIDANCE: Record<string, string> = {
  evaluator_connection_unavailable:
    'Make sure that wanaku.yaml defines the connection that the engine names.',
  evaluator_remote_unavailable:
    'The engine endpoint is not reachable. Check the connection URL, the network, and the remote service.',
  evaluator_remote_timeout:
    'The engine endpoint did not answer in time. Check its load, or use a smaller and faster model.',
  evaluator_remote_auth_failed:
    'The engine endpoint refused the credential. Check the api_key of the connection.',
  evaluator_remote_engine_failed:
    'The remote engine call failed. Check the connection and the status of the remote service.',
  evaluator_llm_failed:
    'The LLM returned an error status, or a response that is blank or not valid. Check the LLM server logs and the model name.',
  evaluator_schema_invalid:
    'The LLM output did not match result_schema after the correction retry. Make the prompt more explicit, or simplify the schema.',
  evaluator_policy_error: 'OPA returned an error status. Check the OPA logs and the policy.',
  evaluator_decision_undefined:
    'OPA has no result for the decision path. Check the decision path and the loaded policies.',
  evaluator_decision_invalid:
    'The OPA result has an incorrect shape. Return a boolean, or an object with a boolean allow member.',
  evaluator_patronus_inference_failed:
    'Local inference failed. Check the model directory and the server logs.',
  evaluator_processor_unavailable:
    'No compiled WASM module is available. Check the processor path, and then save the evaluator to compile it again.',
  evaluator_processor_instantiation_failed:
    'The WASM module did not start. Build it with the current evaluator WIT interface.',
  evaluator_processor_execution_failed:
    'The WASM module stopped before it completed. Check for a trap, and check the fuel, memory, and timeout limits of the processor.',
  evaluator_processor_overloaded:
    'All processor slots were in use, so the module did not run. Increase WANAKU_EVALUATOR_PROCESSOR_CONCURRENCY, or reduce the load.',
};

/** What to check for an audit reason code of an evaluator failure. */
export const guidanceFor = (reasonCode: string): string =>
  GUIDANCE[reasonCode] ?? 'Open the evidence, and check the server logs for the same time.';
