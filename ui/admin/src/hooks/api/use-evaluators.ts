import {
  getActivateEvaluatorRevisionUrl,
  getGetActiveEvaluatorRevisionUrl,
  getGetEvaluatorRevisionUrl,
  getPatronusDownloads,
  getPatronusInstallProgress,
  installPatronusModel,
  updatePatronusDownloads,
  listEvaluatorLlmConnections,
  listEvaluatorRevisions,
  getUpdateEvaluatorsUrl,
} from '../../api/wanaku-router-api';
import { parse, stringify } from 'lossless-json';
import { ApiError, customFetch } from '../../custom-fetch';
import type {
  ActivateRevisionRequest,
  EvaluatorRevisionResponse,
  PatronusInstallProgress,
  PatronusModel,
  RevisionMetadata,
  UpdateEvaluatorsRequest,
} from '../../models';
import { revisionErrorKind, type RevisionErrorKind } from '../../utils/revision-error';

export type {
  EvaluatorDef,
  EvaluatorRevisionResponse as EvaluatorRevision,
  RevisionMetadata,
} from '../../models';

/** The active-revision state. `absent` means that no evaluator revision is active. */
export type ActiveEvaluatorRevision =
  { state: 'active'; revision: EvaluatorRevisionResponse } | { state: 'absent' };

export type EvaluatorErrorKind = RevisionErrorKind;

export const evaluatorErrorKind = revisionErrorKind;

async function fetchEvaluatorRevision(
  url: string,
  options: RequestInit,
): Promise<EvaluatorRevisionResponse> {
  const response = await customFetch<{ data: EvaluatorRevisionResponse }>(url, options, (text) =>
    parse(text),
  );
  // Convert only typed numeric fields. Schemas and Noul payloads contain arbitrary JSON.
  const { revision, evaluators } = response.data;
  revision.id = Number(revision.id);
  for (const { engine } of evaluators) {
    if (engine.type === 'patronus' && engine.threshold !== undefined) {
      engine.threshold = Number(engine.threshold);
    }
  }
  return response.data;
}

/** Loads the active revision. Only a 404 from the active-revision endpoint means `absent`. */
export const getActiveRevision = async (): Promise<ActiveEvaluatorRevision> => {
  try {
    const revision = await fetchEvaluatorRevision(getGetActiveEvaluatorRevisionUrl(), {
      method: 'GET',
    });
    return { state: 'active', revision };
  } catch (error) {
    if (error instanceof ApiError && error.status === 404) return { state: 'absent' };
    throw error;
  }
};

/** Lists the metadata of every kept revision, including superseded and rejected revisions. */
export const listRevisions = async (): Promise<RevisionMetadata[]> => {
  const response = await listEvaluatorRevisions();
  return response.data;
};

/** Loads one revision. A missing revision rejects with an `ApiError` with status 404. */
export const getRevision = async (id: number): Promise<EvaluatorRevisionResponse> => {
  return fetchEvaluatorRevision(getGetEvaluatorRevisionUrl(id), { method: 'GET' });
};

/**
 * Activates `evaluators` as a new revision. `expectedRevision` is the revision that the
 * evaluators are based on. The server rejects the update with an `ApiError` with status 409 when
 * another revision is active, and with status 422 when it rejects the configuration.
 */
export const saveEvaluators = async (
  evaluators: EvaluatorRevisionResponse['evaluators'],
  expectedRevision?: number,
): Promise<EvaluatorRevisionResponse> => {
  const body: UpdateEvaluatorsRequest = {
    evaluators,
    expected_revision: expectedRevision ?? null,
  };
  return fetchEvaluatorRevision(getUpdateEvaluatorsUrl(), {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: stringify(body),
  });
};

/** Activates the configuration of a historical revision as a new revision. */
export const activateRevision = async (
  id: number,
  expectedRevision?: number,
): Promise<EvaluatorRevisionResponse> => {
  const body: ActivateRevisionRequest = { expected_revision: expectedRevision ?? null };
  return fetchEvaluatorRevision(getActivateEvaluatorRevisionUrl(id), {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  });
};

export const listLlmConnections = () => listEvaluatorLlmConnections();

export const installModel = async (model: PatronusModel): Promise<string> => {
  const response = await installPatronusModel(model);
  if (response.status !== 200) throw new Error('Model installation failed');
  return response.data.model_dir;
};

/** Reads the current or most recent installation that the router reports. */
export const getInstallProgress = async (signal: AbortSignal): Promise<PatronusInstallProgress> => {
  const { data } = await getPatronusInstallProgress({ signal, cache: 'no-store' });
  return data as PatronusInstallProgress;
};

const modelDownloadsEnabled = async (
  request: ReturnType<typeof getPatronusDownloads> | ReturnType<typeof updatePatronusDownloads>,
): Promise<boolean> => {
  const { status, data } = await request;
  if (status === 200) return data.enabled;
  throw new Error('Download setting unavailable');
};

export const getModelDownloads = (signal: AbortSignal) =>
  modelDownloadsEnabled(getPatronusDownloads({ signal, cache: 'no-store' }));

export const setModelDownloads = (enabled: boolean) =>
  modelDownloadsEnabled(updatePatronusDownloads({ enabled }));

export const useEvaluators = () => ({
  listLlmConnections,
  getActiveRevision,
  listRevisions,
  getRevision,
  saveEvaluators,
  activateRevision,
});
