import { useCallback, useEffect, useRef, useState } from 'react';
import { getErrorMessage } from '../utils/error';

export type LoadState<T> =
  { status: 'loading' } | { status: 'error'; message: string } | { status: 'success'; data: T };

/**
 * Runs `load` on mount, when `load` changes, and on `reload`. Only the latest request sets the
 * state. Keep the same `load` reference across renders.
 */
export const useLoadState = <T>(load: () => Promise<T>) => {
  const [state, setState] = useState<LoadState<T>>({ status: 'loading' });
  const latestRequest = useRef(0);

  const reload = useCallback(async () => {
    const request = ++latestRequest.current;
    setState({ status: 'loading' });
    let next: LoadState<T>;
    try {
      next = { status: 'success', data: await load() };
    } catch (error) {
      next = { status: 'error', message: getErrorMessage(error) };
    }
    if (request === latestRequest.current) setState(next);
  }, [load]);

  useEffect(() => {
    void reload();
  }, [reload]);

  return { state, reload };
};
