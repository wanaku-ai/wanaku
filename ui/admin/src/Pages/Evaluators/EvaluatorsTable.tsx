import { stringify } from 'lossless-json';
import {
  Accordion,
  AccordionItem,
  Button,
  DataTable,
  Table,
  TableBody,
  TableCell,
  TableContainer,
  TableHead,
  TableHeader,
  TableRow,
  TableToolbar,
  TableToolbarContent,
} from '@carbon/react';
import { Add, Edit, TrashCan } from '@carbon/icons-react';
import React from 'react';
import { EvaluatorDef } from '../../hooks/api/use-evaluators';
import type { EvaluationEngine, LlmDef, SystemOneDef } from '../../models';
import { TableEmptyState } from '../EmptyTableState';

const ENGINE_LABELS: Record<EvaluationEngine['type'], string> = {
  llm: 'LLM',
  'typesafe-system-one': 'TypeSafe System One',
  opa: 'Open Policy Agent',
  patronus: 'Patronus Protect',
  passthrough: 'Passthrough',
};

interface EvaluatorsTableProps {
  evaluators: EvaluatorDef[];
  onAdd: () => void;
  onEdit: (evaluator: EvaluatorDef) => void;
  onDelete: (evaluator: EvaluatorDef) => void;
  disabled?: boolean;
}

export const EvaluatorsTable: React.FC<EvaluatorsTableProps> = ({
  evaluators,
  onAdd,
  onEdit,
  onDelete,
  disabled,
}) => {
  const headers = [
    { key: 'name', header: 'Name' },
    { key: 'method', header: 'Trigger Method' },
    { key: 'namespace', header: 'Namespace' },
    { key: 'engine', header: 'Engine' },
    { key: 'operation', header: 'Operation / Primitive' },
    { key: 'connection', header: 'Connection' },
  ];

  const getLlmConfiguration = (evaluator: EvaluatorDef): LlmDef | undefined =>
    evaluator.engine?.type === 'llm' ? evaluator.engine : undefined;

  const getSystemOneConfiguration = (evaluator: EvaluatorDef): SystemOneDef | undefined =>
    evaluator.engine?.type === 'typesafe-system-one' ? evaluator.engine : undefined;

  function evaluatorsToRows() {
    return evaluators.map((ev) => {
      const llmConfiguration = getLlmConfiguration(ev);
      const systemOneConfiguration = getSystemOneConfiguration(ev);
      const opaConfiguration = ev.engine?.type === 'opa' ? ev.engine : undefined;
      const patronusConfiguration = ev.engine?.type === 'patronus' ? ev.engine : undefined;
      return {
        id: ev.name,
        name: ev.name,
        method: ev.trigger.method,
        namespace: ev.trigger.namespace || '—',
        engine: ev.engine ? (ENGINE_LABELS[ev.engine.type] ?? '—') : '—',
        operation:
          llmConfiguration?.operation ||
          (systemOneConfiguration ? `Noul: ${systemOneConfiguration.noul.id}` : '') ||
          (opaConfiguration ? `Decision: ${opaConfiguration.decision_path}` : '') ||
          patronusConfiguration?.model ||
          '—',
        connection:
          llmConfiguration?.connection ||
          systemOneConfiguration?.connection ||
          opaConfiguration?.connection ||
          '—',
      };
    });
  }

  return (
    <DataTable rows={evaluatorsToRows()} headers={headers}>
      {({ rows, headers, getToolbarProps, getTableProps, getHeaderProps, getRowProps }) => (
        <TableContainer>
          <TableToolbar {...getToolbarProps()}>
            <TableToolbarContent>
              <Button renderIcon={Add} onClick={onAdd} disabled={disabled}>
                Add Evaluator
              </Button>
            </TableToolbarContent>
          </TableToolbar>
          <Table {...getTableProps()}>
            <TableHead>
              <TableRow>
                {headers.map((header) => (
                  <TableHeader {...getHeaderProps({ header })} key={header.key}>
                    {header.header}
                  </TableHeader>
                ))}
                <TableHeader>Details</TableHeader>
                <TableHeader>Actions</TableHeader>
              </TableRow>
            </TableHead>
            <TableBody>
              {rows.map((row) => {
                const evaluator = evaluators.find((ev) => ev.name === row.id);
                if (evaluator) {
                  const schema = getLlmConfiguration(evaluator)?.result_schema;
                  return (
                    <TableRow {...getRowProps({ row })}>
                      {row.cells.map((cell) => (
                        <TableCell key={cell.id}>{cell.value}</TableCell>
                      ))}
                      <TableCell>
                        <Accordion>
                          <AccordionItem title="View details">
                            <dl>
                              <dt>Processor Path</dt>
                              <dd>{evaluator.processor.path}</dd>
                              {schema != null && (
                                <>
                                  <dt>Result Schema</dt>
                                  <dd>
                                    <pre
                                      style={{ whiteSpace: 'pre-wrap', overflowWrap: 'anywhere' }}
                                    >
                                      {stringify(schema, null, 2)}
                                    </pre>
                                  </dd>
                                </>
                              )}
                            </dl>
                          </AccordionItem>
                        </Accordion>
                      </TableCell>
                      <TableCell>
                        <Button
                          kind="ghost"
                          renderIcon={Edit}
                          iconDescription="Edit"
                          hasIconOnly
                          onClick={() => onEdit(evaluator)}
                          disabled={disabled}
                        />
                        <Button
                          kind="ghost"
                          renderIcon={TrashCan}
                          iconDescription="Delete"
                          hasIconOnly
                          onClick={() => onDelete(evaluator)}
                          disabled={disabled}
                        />
                      </TableCell>
                    </TableRow>
                  );
                }
              })}
              {evaluators.length === 0 && (
                <TableEmptyState
                  colSpan={headers.length + 2}
                  title="No evaluators configured"
                  body="Click Add Evaluator to create your first evaluator definition."
                />
              )}
            </TableBody>
          </Table>
        </TableContainer>
      )}
    </DataTable>
  );
};
