import { useCallback, useEffect, useState } from 'react';
import { DeleteConfirmationModal } from '../../components/DeleteConfirmationModal';
import { ErrorNotification } from '../../components/ErrorNotification';
import { PageSkeleton } from '../../components/PageSkeleton';
import { useBindings } from '../../hooks/api/use-bindings';
import type { CredentialBinding } from '../../models';
import { BindingDetailModal } from './BindingDetailModal';
import { BindingModal } from './BindingModal';
import { BindingsTable } from './BindingsTable';
import { sortedBindings } from './bindings';

type BindingsState =
  | { status: 'loading' }
  | { status: 'error'; message: string }
  | { status: 'success'; data: CredentialBinding[] };

const errorMessage = (error: unknown, fallback: string): string =>
  error instanceof Error ? error.message : fallback;

export const BindingsPage = () => {
  const { listBindings, createBinding, updateBinding, deleteBinding } = useBindings();
  const [bindingsState, setBindingsState] = useState<BindingsState>({ status: 'loading' });
  const [selectedBinding, setSelectedBinding] = useState<CredentialBinding>();
  // `null` opens the modal for a new binding. A binding opens it for an edit.
  const [editedBinding, setEditedBinding] = useState<CredentialBinding | null>();
  const [saveError, setSaveError] = useState<string | null>(null);
  const [deletedBinding, setDeletedBinding] = useState<CredentialBinding>();
  const [deleteError, setDeleteError] = useState<string | null>(null);

  const loadBindings = useCallback(async () => {
    setBindingsState({ status: 'loading' });
    try {
      const response = await listBindings();
      setBindingsState({ status: 'success', data: sortedBindings(response.data) });
    } catch (error) {
      setBindingsState({
        status: 'error',
        message: errorMessage(error, 'Failed to load credential bindings'),
      });
    }
  }, [listBindings]);

  useEffect(() => {
    void loadBindings();
  }, [loadBindings]);

  const closeModal = () => {
    setEditedBinding(undefined);
    setSaveError(null);
  };

  // Keep the modal open on a failed save, so that the operator can correct the input.
  const handleSave = async (binding: CredentialBinding) => {
    try {
      if (editedBinding) {
        await updateBinding(binding);
      } else {
        await createBinding(binding);
      }
      closeModal();
      await loadBindings();
    } catch (error) {
      setSaveError(errorMessage(error, 'Failed to save the credential binding'));
    }
  };

  const handleDelete = async (binding: CredentialBinding) => {
    setDeletedBinding(undefined);
    setDeleteError(null);
    try {
      await deleteBinding(binding.id);
      await loadBindings();
    } catch (error) {
      setDeleteError(errorMessage(error, 'Failed to delete the credential binding'));
    }
  };

  if (bindingsState.status === 'loading') return <PageSkeleton title="Credential Bindings" />;

  return (
    <div>
      <h1 className="title" data-testid="bindings-page-title">
        Credential Bindings
      </h1>
      <p className="description">
        Credential bindings connect a forward to the credentials it is allowed to use for outbound
        requests. A binding holds opaque secret references, never secret values.
      </p>
      {deleteError && (
        <ErrorNotification errorMessage={deleteError} onClose={() => setDeleteError(null)} />
      )}
      <div id="page-content">
        {bindingsState.status === 'error' ? (
          <ErrorNotification
            errorMessage={bindingsState.message}
            onClose={() => void loadBindings()}
          />
        ) : (
          <BindingsTable
            bindings={bindingsState.data}
            onAdd={() => setEditedBinding(null)}
            onViewDetails={setSelectedBinding}
            onEdit={setEditedBinding}
            onDelete={setDeletedBinding}
          />
        )}
      </div>
      {selectedBinding && (
        <BindingDetailModal
          binding={selectedBinding}
          onRequestClose={() => setSelectedBinding(undefined)}
        />
      )}
      {editedBinding !== undefined && (
        <BindingModal
          binding={editedBinding ?? undefined}
          errorMessage={saveError}
          onRequestClose={closeModal}
          onSubmit={(binding) => void handleSave(binding)}
        />
      )}
      {deletedBinding && (
        <DeleteConfirmationModal
          heading="Delete credential binding"
          text={`Delete binding "${deletedBinding.id}"? Forwards that reference it keep the reference, and their requests fail until you add the binding again. A binding defined in wanaku.yaml comes back at the next startup.`}
          onConfirm={() => void handleDelete(deletedBinding)}
          onCancel={() => setDeletedBinding(undefined)}
        />
      )}
    </div>
  );
};
