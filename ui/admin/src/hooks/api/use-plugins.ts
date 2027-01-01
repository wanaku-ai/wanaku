import { useCallback } from 'react';
import {
  configurePlugin,
  getPluginConfig,
  installPlugin,
  listPlugins as apiListPlugins,
} from '../../api/wanaku-router-api';
import type { ConfigurePluginRequest, InstallPluginRequest } from '../../models';

const PLUGIN_CONFIG_TIMEOUT_MS = 10_000;

const withTimeout = <T>(promise: Promise<T>, timeoutMs: number): Promise<T> => {
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('Request timed out')), timeoutMs);
    promise.then(
      (value) => {
        clearTimeout(timer);
        resolve(value);
      },
      (error) => {
        clearTimeout(timer);
        reject(error);
      },
    );
  });
};

export const usePlugins = () => {
  const listPlugins = useCallback((options?: RequestInit) => {
    return apiListPlugins(options);
  }, []);

  const install = useCallback((request: InstallPluginRequest, options?: RequestInit) => {
    return installPlugin(request, options);
  }, []);

  const configure = useCallback(
    (id: string, request: ConfigurePluginRequest, options?: RequestInit) => {
      return configurePlugin(id, request, options);
    },
    [],
  );

  const getConfig = useCallback((id: string, options?: RequestInit) => {
    return withTimeout(getPluginConfig(id, options), PLUGIN_CONFIG_TIMEOUT_MS);
  }, []);

  return {
    listPlugins,
    installPlugin: install,
    configurePlugin: configure,
    getPluginConfig: getConfig,
  };
};
