import { stringify } from 'lossless-json';
import type { EvaluatorDef } from '../../hooks/api/use-evaluators';
import { ENGINE_LABELS } from './evaluator-detail';

/** The engine settings as label and value pairs. */
const engineFields = (engine: EvaluatorDef['engine']): [string, string][] => {
  switch (engine.type) {
    case 'llm':
      return [
        ['Operation', engine.operation],
        ['Connection', engine.connection],
      ];
    case 'typesafe-system-one':
      return [
        ['Noul', engine.noul.id],
        ['Connection', engine.connection],
      ];
    case 'opa':
      return [
        ['Decision path', engine.decision_path],
        ['Connection', engine.connection],
      ];
    case 'patronus':
      return [['Model', engine.model]];
    case 'passthrough':
      return [];
  }
};

export const EvaluatorDefinition = ({ evaluator }: { evaluator: EvaluatorDef }) => {
  const { engine, processor, trigger } = evaluator;
  const fields: [string, string][] = [
    ['Trigger method', trigger.method],
    ['Namespace', trigger.namespace || 'All namespaces'],
    ['Engine', ENGINE_LABELS[engine.type]],
    ...engineFields(engine),
    ['Processor path', processor.path],
  ];
  const schema = engine.type === 'llm' ? engine.result_schema : undefined;

  return (
    <dl className="evaluator-detail__fields">
      {fields.map(([label, value]) => (
        <div key={label}>
          <dt>{label}</dt>
          <dd>{value}</dd>
        </div>
      ))}
      {engine.type === 'llm' && (
        <div className="evaluator-detail__wide">
          <dt>Prompt</dt>
          <dd>{engine.prompt}</dd>
        </div>
      )}
      {schema != null && (
        <div className="evaluator-detail__wide">
          <dt>Result schema</dt>
          <dd>
            <pre>{stringify(schema, null, 2)}</pre>
          </dd>
        </div>
      )}
    </dl>
  );
};
