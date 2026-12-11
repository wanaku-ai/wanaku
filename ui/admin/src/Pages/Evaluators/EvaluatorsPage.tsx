import { InlineNotification } from '@carbon/react';
import { PageSkeleton } from '../../components/PageSkeleton';
import React, { useCallback, useEffect, useRef, useState } from 'react';
import {
  evaluatorErrorKind,
  useEvaluators,
  type EvaluatorDef,
  type EvaluatorRevision,
} from '../../hooks/api/use-evaluators';
import { EvaluatorsTable } from './EvaluatorsTable';
import { EvaluatorModal, type SaveFailure } from './EvaluatorModal';
import { EvaluatorRevisions } from './EvaluatorRevisions';
import { useErrorNotification } from '../../hooks/error-notifications';
import { ErrorNotification } from '../../components/ErrorNotification';
import { DeleteConfirmationModal } from '../../components/DeleteConfirmationModal';

const messageOf = (error: unknown, fallback: string): string =>
  error instanceof Error ? error.message : fallback;

const EvaluatorsPage: React.FC = () => {
  const [active, setActive] = useState<EvaluatorRevision>();
  const [revisions, setRevisions] = useState<EvaluatorRevision[]>([]);
  const [connections, setConnections] = useState<string[]>([]);
  const [hasLoaded, setHasLoaded] = useState(false);
  const [isLoading, setIsLoading] = useState(true);
  const [isMutating, setIsMutating] = useState(false);
  const { errorMessage, setErrorMessage } = useErrorNotification();
  const [successMessage, setSuccessMessage] = useState<string | null>(null);

  const [isEvaluatorModalOpen, setIsEvaluatorModalOpen] = useState(false);
  const [openedEvaluator, setOpenedEvaluator] = useState<EvaluatorDef>();
  const [saveFailure, setSaveFailure] = useState<SaveFailure>();

  const [evaluatorDeletion, setEvaluatorDeletion] = useState<EvaluatorDef>();

  const evaluators = active?.evaluators ?? [];
  const activeRef = useRef(active);
  const historyRequest = useRef(0);
  activeRef.current = active;

  const {
    getActiveRevision,
    listRevisions,
    getRevision,
    saveEvaluators,
    activateRevision,
    listLlmConnections,
  } = useEvaluators();

  const fetchHistory = useCallback(async () => {
    const request = ++historyRequest.current;
    try {
      const metadata = await listRevisions();
      const details = await Promise.all(metadata.map(({ id }) => getRevision(id)));
      if (request === historyRequest.current) {
        setRevisions(details);
      }
    } catch (error) {
      if (request === historyRequest.current) {
        setErrorMessage(messageOf(error, 'Failed to load evaluator revision history'));
      }
    }
  }, [listRevisions, getRevision, setErrorMessage]);

  const fetchRevisions = useCallback(
    async (mode: 'all' | 'reload' = 'all') => {
      const history = fetchHistory();
      try {
        const activeState = await getActiveRevision();
        if (mode === 'reload' && activeState.state !== 'active') return false;
        const latest = activeState.state === 'active' ? activeState.revision : undefined;
        activeRef.current = latest;
        setActive(latest);
        setHasLoaded(true);
      } catch (error) {
        setErrorMessage(messageOf(error, 'Failed to load evaluators'));
        return false;
      }
      if (mode === 'all') await history;
      return true;
    },
    [getActiveRevision, fetchHistory, setErrorMessage],
  );

  const fetchConnections = useCallback(async () => {
    try {
      const result = await listLlmConnections();
      setConnections(result.status === 200 && result.data ? result.data : []);
    } catch {
      setConnections([]);
    }
  }, [listLlmConnections]);

  useEffect(() => {
    Promise.all([fetchRevisions(), fetchConnections()]).finally(() => setIsLoading(false));
  }, [fetchRevisions, fetchConnections]);

  useEffect(() => {
    if (successMessage) {
      const timer = setTimeout(() => setSuccessMessage(null), 5_000);
      return () => clearTimeout(timer);
    }
  }, [successMessage]);

  const closeEvaluatorModal = () => {
    setOpenedEvaluator(undefined);
    setSaveFailure(undefined);
    setIsEvaluatorModalOpen(false);
  };

  const handleEvaluatorSubmit = async (evaluator: EvaluatorDef) => {
    if (isMutating || !hasLoaded || saveFailure?.kind === 'conflict') return;
    setIsMutating(true);
    setSaveFailure(undefined);

    // Apply the edit to the latest evaluators, so that a reload after a conflict keeps the edit.
    const current = activeRef.current?.evaluators ?? [];
    const updated = current.some((ev) => ev.name === evaluator.name)
      ? current.map((ev) => (ev.name === evaluator.name ? evaluator : ev))
      : [...current, evaluator];

    try {
      await saveEvaluators(updated, activeRef.current?.revision.id);
      setSuccessMessage(openedEvaluator ? 'Evaluator updated' : 'Evaluator added');
      closeEvaluatorModal();
      await fetchRevisions();
    } catch (error) {
      const kind = evaluatorErrorKind(error);
      // The modal stays open so that the edits are not lost.
      setSaveFailure({
        kind: kind === 'conflict' || kind === 'validation' ? kind : 'other',
        message: messageOf(error, 'Failed to save evaluators'),
      });
      // A rejected configuration is recorded as a rejected revision.
      if (kind === 'validation') await fetchHistory();
    } finally {
      setIsMutating(false);
    }
  };

  const handleEvaluatorDelete = async (evaluator: EvaluatorDef) => {
    if (isMutating) return;
    setIsMutating(true);

    const current = activeRef.current?.evaluators ?? [];
    const updated = current.filter((ev) => ev.name !== evaluator.name);
    try {
      await saveEvaluators(updated, activeRef.current?.revision.id);
      setSuccessMessage('Evaluator deleted');
    } catch (error) {
      setErrorMessage(messageOf(error, 'Failed to delete evaluator'));
    } finally {
      await fetchRevisions();
      setIsMutating(false);
      setEvaluatorDeletion(undefined);
    }
  };

  const handleRevisionActivate = async (revision: EvaluatorRevision) => {
    if (isMutating) return;
    setIsMutating(true);
    try {
      const saved = await activateRevision(revision.revision.id, activeRef.current?.revision.id);
      setSuccessMessage(
        `Revision ${revision.revision.id} is active again as revision ${saved.revision.id}`,
      );
    } catch (error) {
      setErrorMessage(messageOf(error, 'Failed to activate revision'));
    } finally {
      await fetchRevisions();
      setIsMutating(false);
    }
  };

  const reloadLatest = async () => {
    if (isMutating) return;
    setIsMutating(true);
    const loaded = await fetchRevisions('reload');
    setIsMutating(false);
    setSaveFailure(
      loaded ? undefined : { kind: 'conflict', message: 'Could not load the latest revision' },
    );
  };

  if (isLoading) return <PageSkeleton title="Evaluators" />;

  return (
    <div>
      {errorMessage && (
        <ErrorNotification errorMessage={errorMessage} onClose={() => setErrorMessage(null)} />
      )}
      {successMessage && (
        <InlineNotification
          kind="success"
          title="Success"
          subtitle={successMessage}
          onCloseButtonClick={() => setSuccessMessage(null)}
          lowContrast
          hideCloseButton={false}
        />
      )}

      <h1 className="title">Evaluators</h1>
      <p className="description">
        Configure evaluator pipelines that trigger on MCP methods and run WASM action scripts.
      </p>

      <div id="page-content">
        <EvaluatorsTable
          evaluators={evaluators}
          onAdd={() => setIsEvaluatorModalOpen(true)}
          onEdit={(evaluator) => {
            setOpenedEvaluator(evaluator);
            setIsEvaluatorModalOpen(true);
          }}
          onDelete={setEvaluatorDeletion}
          disabled={isMutating || !hasLoaded}
        />
      </div>

      <EvaluatorRevisions
        active={active}
        revisions={revisions}
        disabled={isMutating || !hasLoaded}
        onActivate={handleRevisionActivate}
      />

      {isEvaluatorModalOpen && (
        <EvaluatorModal
          evaluator={openedEvaluator}
          latestEvaluator={evaluators.find((ev) => ev.name === openedEvaluator?.name)}
          existingNames={evaluators.map((ev) => ev.name)}
          connections={connections}
          failure={saveFailure}
          busy={isMutating}
          onReloadLatest={reloadLatest}
          onRequestClose={closeEvaluatorModal}
          onSubmit={handleEvaluatorSubmit}
        />
      )}

      {evaluatorDeletion && (
        <DeleteConfirmationModal
          heading="Delete evaluator"
          text={`Are you sure you want to delete evaluator "${evaluatorDeletion.name}"?`}
          onConfirm={() => handleEvaluatorDelete(evaluatorDeletion)}
          onCancel={() => setEvaluatorDeletion(undefined)}
        />
      )}
    </div>
  );
};

export const Component = EvaluatorsPage;
