import { useCallback } from 'react';
import {
  createBinding as createBindingRequest,
  deleteBinding as deleteBindingRequest,
  listBindings as listBindingsRequest,
  updateBinding as updateBindingRequest,
} from '../../api/wanaku-router-api';
import type { CredentialBinding } from '../../models';

/** Lists, creates, updates, and deletes credential bindings for the admin UI. */
export const useBindings = () => {
  const listBindings = useCallback((options?: RequestInit) => listBindingsRequest(options), []);
  const createBinding = useCallback(
    (binding: CredentialBinding, options?: RequestInit) => createBindingRequest(binding, options),
    [],
  );
  const updateBinding = useCallback(
    (binding: CredentialBinding, options?: RequestInit) =>
      updateBindingRequest(binding.id, binding, options),
    [],
  );
  const deleteBinding = useCallback(
    (id: string, options?: RequestInit) => deleteBindingRequest(id, options),
    [],
  );

  return { listBindings, createBinding, updateBinding, deleteBinding };
};
