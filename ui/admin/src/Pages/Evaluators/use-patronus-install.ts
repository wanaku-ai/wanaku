import { useEffect, useRef, useState } from 'react';
import { getInstallProgress, installModel } from '../../hooks/api/use-evaluators';
import type { PatronusInstallProgress, PatronusModel } from '../../models';

const PROGRESS_REFRESH_INTERVAL_MS = 1_000;

/** `requested` is true while this form waits for its own install request. */
export type InstallState =
  | { status: 'installing'; requested: boolean; progress?: PatronusInstallProgress }
  | { status: 'installed'; modelDir: string }
  | { status: 'failed'; error: string };

const isFinished = ({ stage }: PatronusInstallProgress) =>
  stage === 'idle' || stage === 'succeeded' || stage === 'failed';

/**
 * Installs `model` and follows the progress that the router reports. It also follows an
 * installation of `model` that another request started, for example before a page reload.
 * `onInstalled` receives the model directory, and whether this form requested the installation.
 */
export const usePatronusInstall = (
  active: boolean,
  model: PatronusModel,
  onInstalled: (modelDir: string, requested: boolean) => void,
) => {
  const [install, setInstall] = useState<{ model: PatronusModel; state: InstallState }>();
  const state = install?.model === model ? install.state : undefined;
  const installing = state?.status === 'installing';
  const requested = state?.status === 'installing' && state.requested;
  const pollRequest = useRef<AbortController>(undefined);
  const latestOnInstalled = useRef(onInstalled);
  useEffect(() => {
    latestOnInstalled.current = onInstalled;
  });

  useEffect(() => {
    if (!active) return;
    const controller = new AbortController();
    pollRequest.current = controller;
    let timer: number | undefined;

    const apply = (progress: PatronusInstallProgress) => {
      const sameModel = progress.model === model;
      if (sameModel && !isFinished(progress)) {
        setInstall({ model, state: { status: 'installing', requested, progress } });
        return;
      }
      // The install response decides the result of a requested installation: this progress
      // can still describe the previous one.
      if (!installing || requested) return;
      if (sameModel && progress.stage === 'succeeded' && progress.model_dir) {
        setInstall({ model, state: { status: 'installed', modelDir: progress.model_dir } });
        latestOnInstalled.current(progress.model_dir, false);
        return;
      }
      const error =
        sameModel && progress.stage === 'failed'
          ? 'Check the router logs.'
          : 'The router no longer reports this installation. Check the router logs.';
      setInstall({ model, state: { status: 'failed', error } });
    };

    const poll = async () => {
      try {
        const progress = await getInstallProgress(controller.signal);
        if (!controller.signal.aborted) apply(progress);
      } catch {
        // A failed poll says nothing about the installation. The next poll tries again.
      }
      if (installing && !controller.signal.aborted) {
        timer = window.setTimeout(poll, PROGRESS_REFRESH_INTERVAL_MS);
      }
    };
    void poll();
    return () => {
      controller.abort();
      window.clearTimeout(timer);
    };
  }, [active, model, installing, requested]);

  /** Rejects with the request error after it records the failure. */
  const start = async () => {
    setInstall({ model, state: { status: 'installing', requested: true } });
    try {
      const modelDir = await installModel(model);
      // A late poll must not replace the result before the next render stops the polling.
      pollRequest.current?.abort();
      setInstall({ model, state: { status: 'installed', modelDir } });
      latestOnInstalled.current(modelDir, true);
    } catch (error) {
      pollRequest.current?.abort();
      const message = error instanceof Error ? error.message : 'Installation failed';
      setInstall({ model, state: { status: 'failed', error: message } });
      throw error;
    }
  };

  return {
    state,
    installing,
    requested,
    start,
    /** Clears the result of a finished installation. */
    reset: () => {
      if (!installing) setInstall(undefined);
    },
  };
};
