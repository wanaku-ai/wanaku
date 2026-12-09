import { useEffect, useRef, useState } from 'react';
import { getModelDownloads, setModelDownloads } from '../../hooks/api/use-evaluators';

const DOWNLOADS_REFRESH_INTERVAL_MS = 15_000;

export const usePatronusDownloads = (active: boolean) => {
  const [downloadsEnabled, setDownloadsEnabled] = useState<boolean>();
  const [changingDownloads, setChangingDownloads] = useState(false);
  const [downloadError, setDownloadError] = useState<string>();
  const [reloadDownloads, setReloadDownloads] = useState(0);
  const downloadRequest = useRef<AbortController>(undefined);
  const downloadUpdatePending = useRef(false);
  useEffect(() => {
    if (!active) return;
    const refreshDownloads = async () => {
      if (downloadUpdatePending.current || downloadRequest.current?.signal.aborted === false)
        return;
      const controller = new AbortController();
      downloadRequest.current = controller;
      try {
        const enabled = await getModelDownloads(controller.signal);
        if (controller.signal.aborted) return;
        setDownloadsEnabled(enabled);
        setDownloadError(undefined);
      } catch (error) {
        if (!controller.signal.aborted) {
          setDownloadsEnabled(undefined);
          setDownloadError(
            error instanceof Error ? error.message : 'Could not load download settings',
          );
        }
      } finally {
        if (downloadRequest.current === controller) downloadRequest.current = undefined;
      }
    };
    void refreshDownloads();
    window.addEventListener('focus', refreshDownloads);
    const timer = window.setInterval(refreshDownloads, DOWNLOADS_REFRESH_INTERVAL_MS);
    return () => {
      window.clearInterval(timer);
      window.removeEventListener('focus', refreshDownloads);
      downloadRequest.current?.abort();
    };
  }, [active, reloadDownloads]);

  const updateDownloads = async (enabled: boolean) => {
    downloadUpdatePending.current = true;
    downloadRequest.current?.abort();
    setChangingDownloads(true);
    setDownloadError(undefined);
    try {
      setDownloadsEnabled(await setModelDownloads(enabled));
    } catch (error) {
      setDownloadsEnabled(undefined);
      setDownloadError(
        error instanceof Error ? error.message : 'Could not update download settings',
      );
    } finally {
      downloadUpdatePending.current = false;
      setChangingDownloads(false);
    }
  };

  return {
    enabled: downloadsEnabled,
    changing: changingDownloads,
    error: downloadError,
    update: updateDownloads,
    reload: () => {
      setDownloadError(undefined);
      setReloadDownloads((previous) => previous + 1);
    },
    reset: () => {
      setDownloadsEnabled(undefined);
      setDownloadError(undefined);
    },
    disable: () => {
      downloadRequest.current?.abort();
      setDownloadsEnabled(false);
    },
  };
};
