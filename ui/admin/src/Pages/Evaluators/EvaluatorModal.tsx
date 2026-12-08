import {
  ActionableNotification,
  Button,
  InlineNotification,
  Modal,
  Select,
  SelectItem,
  Stack,
  TextArea,
  TextInput,
  Toggle,
} from '@carbon/react';
import { ApiError } from '../../custom-fetch';
import { installModel, type EvaluatorDef } from '../../hooks/api/use-evaluators';
import { stringify } from 'lossless-json';
import React, { useMemo, useState } from 'react';
import type {
  EvaluationEngine,
  LlmDef,
  LlmOperation,
  OpaDef,
  PatronusModel,
  SystemOneDef,
  SystemOneState,
} from '../../models';
import { usePatronusDownloads } from './use-patronus-downloads';
import { parseResultSchema } from './result-schema';

type EngineType = EvaluationEngine['type'];

type InstallStatus = 'installing' | 'installed' | { error: string };

const errorMessage = (error: unknown, fallback: string) =>
  error instanceof Error ? error.message : fallback;
const getLlmConfiguration = (evaluator?: EvaluatorDef): LlmDef | undefined =>
  evaluator?.engine?.type === 'llm' ? evaluator.engine : undefined;

const getSystemOneConfiguration = (evaluator?: EvaluatorDef): SystemOneDef | undefined =>
  evaluator?.engine?.type === 'typesafe-system-one' ? evaluator.engine : undefined;

const getOpaConfiguration = (evaluator?: EvaluatorDef): OpaDef | undefined =>
  evaluator?.engine?.type === 'opa' ? evaluator.engine : undefined;

const DECISION_PATH_PATTERN = /^[A-Za-z0-9_]+(\/[A-Za-z0-9_]+)*$/;

const LLM_OPERATION_HELP: Record<LlmOperation, string> = {
  classify: 'Ask the LLM to choose a label for the request.',
  filter: 'Ask the LLM to return structured data from the available tools.',
  augment: 'Ask the LLM to enrich the prompt with additional information.',
};

/** Why the last save failed. `conflict` is a stale revision and `validation` is a rejection. */
export interface SaveFailure {
  kind: 'conflict' | 'validation' | 'other';
  message: string;
}

interface EvaluatorModalProps {
  evaluator?: EvaluatorDef;
  latestEvaluator?: EvaluatorDef;
  existingNames: string[];
  connections: string[];
  /** The failure of the last save. The modal keeps the edits when a save fails. */
  failure?: SaveFailure;
  /** Loads the latest active revision. The edits in this modal stay in place. */
  onReloadLatest: () => void;
  onRequestClose: () => void;
  onSubmit: (evaluator: EvaluatorDef) => void;
}

interface SystemOneFieldsProps {
  connection: string;
  state: SystemOneState;
  noulId: string;
  instructions: string;
  trueCriteria: string;
  falseCriteria: string;
  onConnectionChange: (value: string) => void;
  onStateChange: (value: SystemOneState) => void;
  onNoulIdChange: (value: string) => void;
  onInstructionsChange: (value: string) => void;
  onTrueCriteriaChange: (value: string) => void;
  onFalseCriteriaChange: (value: string) => void;
}

interface ResultSchemaFieldProps {
  text: string;
  value: unknown;
  error?: string;
  onChange: (text: string) => void;
}

const ResultSchemaField: React.FC<ResultSchemaFieldProps> = ({ text, value, error, onChange }) => (
  <Stack gap={3}>
    <TextArea
      id="llm-result-schema"
      labelText="Result Schema (optional)"
      helperText="Validate the LLM output against this JSON Schema. Clear the field to remove the schema."
      value={text}
      onChange={(e: React.ChangeEvent<HTMLTextAreaElement>) => onChange(e.target.value)}
      invalid={Boolean(error)}
      invalidText={error}
      spellCheck={false}
      rows={6}
    />
    <div>
      <Button
        kind="tertiary"
        size="sm"
        type="button"
        disabled={value === undefined}
        onClick={() => {
          const formatted = stringify(value, null, 2);
          if (formatted !== undefined && formatted !== text) onChange(formatted);
        }}
      >
        Format JSON
      </Button>
    </div>
  </Stack>
);

const SystemOneFields: React.FC<SystemOneFieldsProps> = ({
  connection,
  state,
  noulId,
  instructions,
  trueCriteria,
  falseCriteria,
  onConnectionChange,
  onStateChange,
  onNoulIdChange,
  onInstructionsChange,
  onTrueCriteriaChange,
  onFalseCriteriaChange,
}) => (
  <>
    <TextInput
      id="system-one-connection"
      labelText="TypeSafe Connection"
      placeholder="Name from typesafe_system_one_connections"
      value={connection}
      onChange={(e: React.ChangeEvent<HTMLInputElement>) => onConnectionChange(e.target.value)}
      helperText="Connections and credentials are configured in wanaku.yaml"
      required
    />
    <Select
      id="system-one-state"
      labelText="State Mapping"
      value={state}
      onChange={(e: React.ChangeEvent<HTMLSelectElement>) =>
        onStateChange(e.target.value as SystemOneState)
      }
    >
      <SelectItem value="context" text="Full MCP context" />
      <SelectItem value="arguments" text="Tool arguments only" />
    </Select>
    <TextInput
      id="system-one-noul-id"
      labelText="Noul Primitive ID"
      value={noulId}
      onChange={(e: React.ChangeEvent<HTMLInputElement>) => onNoulIdChange(e.target.value)}
      required
    />
    <TextArea
      id="system-one-noul-instructions"
      labelText="Noul Instructions"
      placeholder="Is this request safe to run?"
      value={instructions}
      onChange={(e: React.ChangeEvent<HTMLTextAreaElement>) => onInstructionsChange(e.target.value)}
      rows={3}
      required
    />
    <TextInput
      id="system-one-noul-true"
      labelText="True Criteria (optional)"
      value={trueCriteria}
      onChange={(e: React.ChangeEvent<HTMLInputElement>) => onTrueCriteriaChange(e.target.value)}
      invalid={Boolean(trueCriteria.trim()) !== Boolean(falseCriteria.trim())}
      invalidText="Set both true and false criteria, or leave both empty"
    />
    <TextInput
      id="system-one-noul-false"
      labelText="False Criteria (optional)"
      value={falseCriteria}
      onChange={(e: React.ChangeEvent<HTMLInputElement>) => onFalseCriteriaChange(e.target.value)}
      invalid={Boolean(trueCriteria.trim()) !== Boolean(falseCriteria.trim())}
      invalidText="Set both true and false criteria, or leave both empty"
    />
  </>
);

export const EvaluatorModal: React.FC<EvaluatorModalProps> = ({
  evaluator,
  latestEvaluator,
  existingNames,
  connections,
  failure,
  onReloadLatest,
  onRequestClose,
  onSubmit,
}) => {
  const llmConfiguration = getLlmConfiguration(latestEvaluator) ?? getLlmConfiguration(evaluator);
  const systemOneConfiguration = getSystemOneConfiguration(evaluator);
  const opaConfiguration = getOpaConfiguration(evaluator);
  const patronusConfiguration =
    evaluator?.engine?.type === 'patronus' ? evaluator.engine : undefined;
  const [name, setName] = useState(evaluator?.name || '');
  const [triggerMethod, setTriggerMethod] = useState(evaluator?.trigger.method || 'tools/call');
  const [triggerNamespace, setTriggerNamespace] = useState(evaluator?.trigger.namespace || '');
  const [engineType, setEngineType] = useState<EngineType>(evaluator?.engine?.type ?? 'llm');
  const [operationDraft, setLlmOperation] = useState<LlmOperation>();
  const [promptDraft, setLlmPrompt] = useState<string>();
  const [schemaDraft, setSchemaDraft] = useState<string>();
  const [submittedSchemaText, setSubmittedSchemaText] = useState<string>();
  const [connectionDraft, setLlmConnection] = useState<string>();
  const [systemOneConnection, setSystemOneConnection] = useState(
    systemOneConfiguration?.connection || '',
  );
  const [systemOneState, setSystemOneState] = useState(systemOneConfiguration?.state || 'context');
  const [noulId, setNoulId] = useState(systemOneConfiguration?.noul.id || 'is_safe');
  const [noulInstructions, setNoulInstructions] = useState(
    typeof systemOneConfiguration?.noul.instructions === 'string'
      ? systemOneConfiguration.noul.instructions
      : '',
  );
  const [noulTrueCriteria, setNoulTrueCriteria] = useState(
    typeof systemOneConfiguration?.noul.criteria?.true === 'string'
      ? systemOneConfiguration.noul.criteria.true
      : '',
  );
  const [noulFalseCriteria, setNoulFalseCriteria] = useState(
    typeof systemOneConfiguration?.noul.criteria?.false === 'string'
      ? systemOneConfiguration.noul.criteria.false
      : '',
  );
  const [opaConnection, setOpaConnection] = useState(opaConfiguration?.connection || '');
  const [opaDecisionPath, setOpaDecisionPath] = useState(opaConfiguration?.decision_path || '');
  const [patronusModel, setPatronusModel] = useState<PatronusModel>(
    patronusConfiguration?.model ?? 'wolf-defender',
  );
  const [patronusModelDir, setPatronusModelDir] = useState(patronusConfiguration?.model_dir ?? '');
  const [installStatus, setInstallStatus] = useState<InstallStatus>();
  const installing = installStatus === 'installing';
  const downloads = usePatronusDownloads(engineType === 'patronus');
  const [patronusThreshold, setPatronusThreshold] = useState(
    patronusConfiguration?.threshold?.toString() ?? '',
  );
  const [processorPath, setProcessorPath] = useState(evaluator?.processor.path || '');

  const trimmedName = name.trim();
  const isDuplicate = !evaluator && existingNames.includes(trimmedName);
  const hasNoulCriteria = Boolean(noulTrueCriteria.trim() && noulFalseCriteria.trim());
  const hasIncompleteNoulCriteria =
    Boolean(noulTrueCriteria.trim()) !== Boolean(noulFalseCriteria.trim());
  const isDecisionPathValid = DECISION_PATH_PATTERN.test(opaDecisionPath.trim());
  const threshold = patronusThreshold === '' ? undefined : Number(patronusThreshold);
  const isThresholdValid = threshold === undefined || (threshold >= 0 && threshold <= 1);

  const handleInstallModel = async () => {
    setInstallStatus('installing');
    try {
      setPatronusModelDir(await installModel(patronusModel));
      setInstallStatus('installed');
    } catch (error) {
      if (error instanceof ApiError && error.status === 403) {
        downloads.disable();
      }
      setInstallStatus({ error: errorMessage(error, 'Installation failed') });
    }
  };
  const llmOperation = operationDraft ?? llmConfiguration?.operation ?? 'classify';
  const llmPrompt = promptDraft ?? llmConfiguration?.prompt ?? '';
  const llmConnection = connectionDraft ?? llmConfiguration?.connection ?? '';
  const savedSchema = llmConfiguration?.result_schema;
  const schemaText =
    schemaDraft ?? (savedSchema == null ? '' : (stringify(savedSchema, null, 2) ?? ''));
  const parsedSchema = useMemo(
    () => (engineType === 'llm' ? parseResultSchema(schemaText) : {}),
    [engineType, schemaText],
  );
  const validationMessage = failure?.kind === 'validation' ? failure.message : '';
  const schemaCompilationError = `evaluator '${trimmedName}': result schema compilation failed`;
  const schemaError = engineType === 'llm' && validationMessage.includes(schemaCompilationError);
  const isOnlySchemaError =
    schemaError && validationMessage === `configuration rejected: ${schemaCompilationError}`;
  const serverSchemaError =
    schemaError && schemaText === submittedSchemaText
      ? 'Invalid JSON Schema. The server could not compile this schema. Check its keywords and references.'
      : undefined;

  const handleSubmit = () => {
    if (engineType === 'llm' && parsedSchema.error) return;
    setSubmittedSchemaText(schemaText);
    const engine: EvaluationEngine =
      engineType === 'llm'
        ? {
            type: 'llm',
            operation: llmOperation,
            prompt: llmPrompt,
            connection: llmConnection,
            result_schema: schemaDraft === undefined ? savedSchema : parsedSchema.value,
          }
        : engineType === 'typesafe-system-one'
          ? {
              type: 'typesafe-system-one',
              connection: systemOneConnection.trim(),
              state: systemOneState,
              noul: {
                id: noulId.trim(),
                instructions: noulInstructions.trim(),
                criteria: hasNoulCriteria
                  ? { true: noulTrueCriteria.trim(), false: noulFalseCriteria.trim() }
                  : undefined,
              },
            }
          : engineType === 'opa'
            ? {
                type: 'opa',
                connection: opaConnection.trim(),
                decision_path: opaDecisionPath.trim(),
              }
            : engineType === 'patronus'
              ? {
                  type: 'patronus',
                  model: patronusModel,
                  model_dir: patronusModelDir.trim(),
                  threshold,
                }
              : { type: 'passthrough' };

    onSubmit({
      name: trimmedName,
      trigger: {
        method: triggerMethod,
        namespace: triggerNamespace.trim() || undefined,
      },
      engine,
      processor: {
        path: processorPath.trim(),
      },
    });
  };

  const connectionHelperText =
    connections.length === 0
      ? "Add at least one entry under llm_connections in the server's wanaku.yaml file before you can create an evaluator."
      : undefined;

  const isValid =
    trimmedName &&
    !isDuplicate &&
    triggerMethod &&
    (engineType === 'passthrough' ||
      (engineType === 'llm' && llmPrompt.trim() && llmConnection && !parsedSchema.error) ||
      (engineType === 'typesafe-system-one' &&
        systemOneConnection.trim() &&
        noulId.trim() &&
        noulInstructions.trim() &&
        !hasIncompleteNoulCriteria) ||
      (engineType === 'opa' && opaConnection.trim() && isDecisionPathValid) ||
      (engineType === 'patronus' && patronusModelDir.trim() && isThresholdValid)) &&
    processorPath.trim();

  return (
    <Modal
      open={true}
      modalHeading={evaluator ? 'Edit Evaluator' : 'Add Evaluator'}
      primaryButtonText={evaluator ? 'Save' : 'Add'}
      secondaryButtonText="Cancel"
      onRequestClose={onRequestClose}
      onRequestSubmit={handleSubmit}
      primaryButtonDisabled={!isValid || installing}
      size="lg"
    >
      <Stack gap={5}>
        {failure?.kind === 'conflict' && (
          <ActionableNotification
            kind="error"
            title="Another change was activated first"
            subtitle={`${failure.message}. Your edits are kept. Load the latest revision, then save again to apply your edits on top of it.`}
            lowContrast
            hideCloseButton
            inline
            actionButtonLabel="Load latest revision"
            onActionButtonClick={onReloadLatest}
          />
        )}
        {failure?.kind === 'validation' && !isOnlySchemaError && (
          <InlineNotification
            kind="error"
            title="The server rejected the configuration"
            subtitle={`${failure.message}. Your edits are kept. Fix the problem and save again.`}
            lowContrast
            hideCloseButton
          />
        )}
        {failure?.kind === 'other' && (
          <InlineNotification
            kind="error"
            title="The evaluator was not saved"
            subtitle={failure.message}
            lowContrast
            hideCloseButton
          />
        )}
        <TextInput
          id="evaluator-name"
          labelText="Name"
          placeholder="e.g. safety-gate"
          value={name}
          onChange={(e: React.ChangeEvent<HTMLInputElement>) => setName(e.target.value)}
          disabled={!!evaluator}
          invalid={isDuplicate}
          invalidText="An evaluator with this name already exists"
          required
        />

        <Select
          id="trigger-method"
          labelText="Trigger Method"
          value={triggerMethod}
          onChange={(e: React.ChangeEvent<HTMLSelectElement>) => setTriggerMethod(e.target.value)}
        >
          <SelectItem value="tools/call" text="tools/call" />
          <SelectItem value="tools/list" text="tools/list" />
          <SelectItem value="resources/read" text="resources/read" />
          <SelectItem value="prompts/get" text="prompts/get" />
        </Select>

        <TextInput
          id="trigger-namespace"
          labelText="Trigger Namespace (optional)"
          placeholder="Leave empty for all namespaces"
          value={triggerNamespace}
          onChange={(e: React.ChangeEvent<HTMLInputElement>) => setTriggerNamespace(e.target.value)}
        />

        <Select
          id="evaluator-engine"
          labelText="Evaluation Engine"
          value={engineType}
          disabled={installing || downloads.changing}
          onChange={(e: React.ChangeEvent<HTMLSelectElement>) => {
            setEngineType(e.target.value as EngineType);
            downloads.reset();
          }}
          helperText="Select how the evaluator produces input for the processor"
        >
          <SelectItem value="llm" text="LLM" />
          <SelectItem value="typesafe-system-one" text="TypeSafe System One" />
          <SelectItem value="opa" text="Open Policy Agent" />
          <SelectItem value="patronus" text="Patronus Protect" />
          <SelectItem value="passthrough" text="Passthrough" />
        </Select>

        {engineType === 'llm' && (
          <>
            <Select
              id="llm-operation"
              labelText="LLM Operation"
              value={llmOperation}
              onChange={(e: React.ChangeEvent<HTMLSelectElement>) =>
                setLlmOperation(e.target.value as LlmOperation)
              }
              helperText={`${LLM_OPERATION_HELP[llmOperation]} The WASM processor decides what action to take.`}
            >
              <SelectItem value="classify" text="Classify" />
              <SelectItem value="filter" text="Filter" />
              <SelectItem value="augment" text="Augment" />
            </Select>

            <TextArea
              id="llm-prompt"
              labelText="LLM Prompt"
              placeholder="System prompt for the LLM"
              value={llmPrompt}
              onChange={(e: React.ChangeEvent<HTMLTextAreaElement>) => setLlmPrompt(e.target.value)}
              rows={4}
              required
            />

            <Select
              id="llm-connection"
              labelText="LLM Connection"
              value={llmConnection}
              onChange={(e: React.ChangeEvent<HTMLSelectElement>) =>
                setLlmConnection(e.target.value)
              }
              disabled={connections.length === 0}
              helperText={connectionHelperText}
            >
              {connections.length === 0 ? (
                <SelectItem disabled hidden text="No connections configured" value="" />
              ) : (
                <>
                  <SelectItem disabled hidden text="Select a connection..." value="" />
                  {connections.map((name) => (
                    <SelectItem key={name} value={name} text={name} />
                  ))}
                </>
              )}
            </Select>

            <ResultSchemaField
              text={schemaText}
              value={parsedSchema.value}
              error={parsedSchema.error ?? serverSchemaError}
              onChange={setSchemaDraft}
            />
          </>
        )}

        {engineType === 'typesafe-system-one' && (
          <SystemOneFields
            connection={systemOneConnection}
            state={systemOneState}
            noulId={noulId}
            instructions={noulInstructions}
            trueCriteria={noulTrueCriteria}
            falseCriteria={noulFalseCriteria}
            onConnectionChange={setSystemOneConnection}
            onStateChange={setSystemOneState}
            onNoulIdChange={setNoulId}
            onInstructionsChange={setNoulInstructions}
            onTrueCriteriaChange={setNoulTrueCriteria}
            onFalseCriteriaChange={setNoulFalseCriteria}
          />
        )}

        {engineType === 'opa' && (
          <>
            <TextInput
              id="opa-connection"
              labelText="OPA Connection"
              placeholder="Name from opa_connections"
              value={opaConnection}
              onChange={(e: React.ChangeEvent<HTMLInputElement>) =>
                setOpaConnection(e.target.value)
              }
              helperText="Connections and credentials are configured in wanaku.yaml"
              required
            />
            <TextInput
              id="opa-decision-path"
              labelText="Decision Path"
              placeholder="wanaku/tool_call/allow"
              value={opaDecisionPath}
              onChange={(e: React.ChangeEvent<HTMLInputElement>) =>
                setOpaDecisionPath(e.target.value)
              }
              invalid={Boolean(opaDecisionPath.trim()) && !isDecisionPathValid}
              invalidText="Use path segments of letters, digits, and underscores separated by /"
              helperText="Wanaku queries POST /v1/data/<decision path>"
              required
            />
          </>
        )}

        {engineType === 'patronus' && (
          <>
            <Select
              id="patronus-model"
              labelText="Model"
              value={patronusModel}
              disabled={installing}
              onChange={(e: React.ChangeEvent<HTMLSelectElement>) => {
                setPatronusModel(e.target.value as PatronusModel);
                setPatronusModelDir('');
                setInstallStatus(undefined);
              }}
            >
              <SelectItem value="wolf-defender" text="Wolf Defender Small" />
              <SelectItem value="tiger-guard" text="Tiger Guard Small" />
            </Select>
            <Toggle
              id="patronus-downloads"
              labelText="Allow router model downloads"
              toggled={downloads.enabled === true}
              disabled={downloads.enabled === undefined || downloads.changing}
              onToggle={(enabled) => {
                if (!installing) setInstallStatus(undefined);
                void downloads.update(enabled);
              }}
            />
            {downloads.error && (
              <>
                <InlineNotification
                  kind="error"
                  title="Download setting unavailable"
                  subtitle={downloads.error}
                  hideCloseButton
                />
                <Button kind="ghost" size="sm" onClick={downloads.reload}>
                  Reload download setting
                </Button>
              </>
            )}
            <Button
              kind="tertiary"
              size="sm"
              onClick={handleInstallModel}
              disabled={!downloads.enabled || downloads.changing || installing}
            >
              {installing ? 'Installing model…' : 'Install model on router'}
            </Button>
            {installStatus === 'installed' && (
              <InlineNotification kind="success" title="Model installed" hideCloseButton />
            )}
            {typeof installStatus === 'object' && (
              <InlineNotification
                kind="error"
                title="Model installation failed"
                subtitle={installStatus.error}
                hideCloseButton
              />
            )}
            <TextInput
              id="patronus-model-dir"
              labelText="Model Directory"
              value={patronusModelDir}
              disabled={installing}
              onChange={(e: React.ChangeEvent<HTMLInputElement>) =>
                setPatronusModelDir(e.target.value)
              }
              helperText="Install the model or enter a router directory with model.onnx and tokenizer.json"
              required
            />
            <TextInput
              id="patronus-threshold"
              type="number"
              min={0}
              max={1}
              step="any"
              labelText="Threshold (optional)"
              value={patronusThreshold}
              onChange={(e: React.ChangeEvent<HTMLInputElement>) =>
                setPatronusThreshold(e.target.value)
              }
              invalid={!isThresholdValid}
              invalidText="Enter a number between 0 and 1"
              helperText="Defaults to 0.5"
            />
          </>
        )}

        <TextInput
          id="processor-path"
          labelText="Processor Path"
          placeholder="/path/to/action.wasm"
          value={processorPath}
          onChange={(e: React.ChangeEvent<HTMLInputElement>) => setProcessorPath(e.target.value)}
          helperText="Path to the WASM action script"
          required
        />
        <p>
          In enforce mode, the effective global or namespace governance posture controls evaluation
          failures. Set <code>on_failure: allow</code> to continue the request (formerly{' '}
          <code>on_error=continue</code>). Set <code>on_failure: deny</code> to block the request
          (formerly <code>on_error=block</code>). The default is <code>deny</code>.
        </p>
      </Stack>
    </Modal>
  );
};
