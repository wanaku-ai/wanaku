import { Tile } from '@carbon/react';
import type { EvaluationEngine, EvaluatorSnapshot } from '../../models';
import { ENGINE_LABELS, formatAverage } from './evaluator-detail';

interface EvaluatorMetricsProps {
  metrics: EvaluatorSnapshot;
  /** The engine in the active revision, when it is known. */
  engine?: EvaluationEngine;
}

interface MetricGroupProps {
  title: string;
  values: [string, string | number][];
  note?: string;
}

const MetricGroup = ({ title, values, note }: MetricGroupProps) => (
  <Tile>
    <h3>{title}</h3>
    {values.length > 0 && (
      <dl>
        {values.map(([label, value]) => (
          <div key={label}>
            <dt>{label}</dt>
            <dd>{value}</dd>
          </div>
        ))}
      </dl>
    )}
    {note && <p>{note}</p>}
  </Tile>
);

export const EvaluatorMetrics = ({ metrics, engine }: EvaluatorMetricsProps) => {
  const { decisions, llm, schema, wasm, pipeline_duration: pipeline } = metrics;
  const llmCalls = llm.calls_success + llm.calls_failure;
  // An earlier revision can have used an LLM, so keep the counts that exist.
  const llmNotApplicable = engine !== undefined && engine.type !== 'llm' && llmCalls === 0;
  const notApplicable = llmNotApplicable
    ? `Not applicable. The ${ENGINE_LABELS[engine.type]} engine does not call an LLM.`
    : undefined;

  return (
    <div className="evaluator-detail__metrics">
      <MetricGroup
        title="Decisions"
        values={[
          ['Pass', decisions.pass],
          ['Block', decisions.block],
          ['Warn', decisions.warn],
          ['Reject malformed', decisions.reject_malformed],
          ['Filter tools', decisions.filter_tools],
          ['Set metadata', decisions.set_metadata],
        ]}
        note="Counts show the action that Wanaku applied. Pass includes audit mode results, skipped evaluations, and failures that on_failure allows. Block includes failures that on_failure denies."
      />
      <MetricGroup
        title="LLM"
        values={
          llmNotApplicable
            ? []
            : [
                ['Calls', llmCalls],
                ['Errors', llm.calls_failure],
                ['Empty results', llm.empty_results],
                ['Average latency', formatAverage(llm.duration)],
              ]
        }
        note={notApplicable ?? 'Schema correction calls are not included.'}
      />
      <MetricGroup
        title="Schema retries"
        values={
          llmNotApplicable
            ? []
            : [
                ['Corrected', schema.retries_success],
                ['Failed', schema.retries_failure],
              ]
        }
        note={notApplicable}
      />
      <MetricGroup
        title="WASM processor"
        values={[
          ['Runs', wasm.executions],
          ['Failures', wasm.failures],
          ['Module not available', wasm.not_found],
          ['Average duration', formatAverage(wasm.duration)],
        ]}
        note="Runs include requests that the processor runner rejected because it was full."
      />
      <MetricGroup
        title="Pipeline"
        values={[
          ['Requests', pipeline.count],
          ['Average duration', formatAverage(pipeline)],
        ]}
        note="The time from evaluator selection to the final decision."
      />
    </div>
  );
};
