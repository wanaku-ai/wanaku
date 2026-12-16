import {
  Checkbox,
  CheckboxGroup,
  InlineNotification,
  Modal,
  Select,
  SelectItem,
  Stack,
  TextInput,
} from '@carbon/react';
import React, { useState } from 'react';
import { CredentialPurpose, type CredentialBinding } from '../../models';
import {
  type BindingForm,
  type MechanismType,
  bindingToForm,
  fitSecretRefs,
  formToBinding,
  validateBindingForm,
} from './bindings';

interface BindingModalProps {
  /** The binding to edit. Leave it out to create a binding. */
  binding?: CredentialBinding;
  /** The message of the last failed save, shown inside the modal. */
  errorMessage?: string | null;
  onRequestClose: () => void;
  onSubmit: (binding: CredentialBinding) => void;
}

const purposes = [CredentialPurpose.discovery, CredentialPurpose.invocation];

const secretRefLabels: Record<MechanismType, string[]> = {
  bearer: ['Token secret reference'],
  named_header: ['Header value secret reference'],
  basic: ['Username secret reference', 'Password secret reference'],
};

export const BindingModal: React.FC<BindingModalProps> = ({
  binding,
  errorMessage,
  onRequestClose,
  onSubmit,
}) => {
  const editing = binding !== undefined;
  const [form, setForm] = useState<BindingForm>(() => bindingToForm(binding));
  const errors = validateBindingForm(form);
  const valid = Object.keys(errors).length === 0;
  // Empty required fields only disable the save button. Show a field error once the field has a value.
  const shown = (error: string | undefined, value: string) =>
    value.length > 0 ? error : undefined;

  const update = (changes: Partial<BindingForm>) =>
    setForm((current) => ({ ...current, ...changes }));

  const togglePurpose = (purpose: CredentialPurpose, checked: boolean) =>
    update({
      allowedPurposes: checked
        ? purposes.filter((p) => p === purpose || form.allowedPurposes.includes(p))
        : form.allowedPurposes.filter((p) => p !== purpose),
    });

  const handleSubmit = () => {
    if (!valid) return;
    onSubmit(formToBinding(form));
  };

  return (
    <Modal
      open
      data-testid="binding-modal"
      modalHeading={editing ? 'Edit credential binding' : 'Add a credential binding'}
      primaryButtonText={editing ? 'Save' : 'Add'}
      secondaryButtonText="Cancel"
      onRequestClose={onRequestClose}
      onRequestSubmit={handleSubmit}
      primaryButtonDisabled={!valid}
    >
      <Stack gap={5}>
        {errorMessage && (
          <InlineNotification
            kind="error"
            title="Could not save the binding"
            subtitle={errorMessage}
            hideCloseButton
            lowContrast
          />
        )}
        <TextInput
          id="binding-id"
          labelText="Binding ID"
          placeholder="e.g. upstream-auth"
          value={form.id}
          disabled={editing}
          invalid={!editing && !!shown(errors.id, form.id)}
          invalidText={errors.id}
          onChange={(event) => update({ id: event.target.value })}
          required
        />
        <TextInput
          id="binding-forward-id"
          labelText="Forward"
          placeholder="e.g. upstream-mcp"
          helperText={
            editing
              ? 'The owning forward cannot change. Delete the binding and add it again to move it.'
              : 'The name of the forward that owns this binding. The forward can be added later.'
          }
          value={form.forwardId}
          disabled={editing}
          invalid={!editing && !!shown(errors.forwardId, form.forwardId)}
          invalidText={errors.forwardId}
          onChange={(event) => update({ forwardId: event.target.value })}
          required
        />
        <TextInput
          id="binding-origin"
          labelText="Origin"
          placeholder="https://api.example.com:443"
          helperText="The upstream scheme, host, and port. Wanaku sends the credential only to this origin."
          value={form.origin}
          invalid={!!shown(errors.origin, form.origin)}
          invalidText={errors.origin}
          onChange={(event) => update({ origin: event.target.value })}
          required
        />
        <Select
          id="binding-mechanism"
          labelText="Injection mechanism"
          value={form.mechanismType}
          onChange={(event) => {
            const mechanismType = event.target.value as MechanismType;
            update({ mechanismType, secretRefs: fitSecretRefs(form.secretRefs, mechanismType) });
          }}
        >
          <SelectItem value="bearer" text="Bearer token" />
          <SelectItem value="named_header" text="Named header" />
          <SelectItem value="basic" text="Basic auth" />
        </Select>
        {form.mechanismType === 'named_header' && (
          <TextInput
            id="binding-header"
            labelText="Header name"
            placeholder="e.g. X-API-Key"
            value={form.header}
            invalid={!!shown(errors.header, form.header)}
            invalidText={errors.header}
            onChange={(event) => update({ header: event.target.value })}
            required
          />
        )}
        {secretRefLabels[form.mechanismType].map((label, index) => (
          <TextInput
            key={`${form.mechanismType}-${index}`}
            id={`binding-secret-ref-${index}`}
            labelText={label}
            placeholder="e.g. env:API_TOKEN"
            helperText={
              index === 0
                ? 'An opaque reference. Wanaku resolves it when it uses the binding.'
                : undefined
            }
            value={form.secretRefs[index] ?? ''}
            onChange={(event) =>
              update({
                secretRefs: form.secretRefs.map((ref, i) =>
                  i === index ? event.target.value : ref,
                ),
              })
            }
            required
          />
        ))}
        <CheckboxGroup legendText="Allowed purposes" helperText="Select at least one purpose.">
          {purposes.map((purpose) => (
            <Checkbox
              key={purpose}
              id={`binding-purpose-${purpose}`}
              labelText={purpose}
              checked={form.allowedPurposes.includes(purpose)}
              onChange={(_, { checked }) => togglePurpose(purpose, checked)}
            />
          ))}
        </CheckboxGroup>
        <TextInput
          id="binding-namespaces"
          labelText="Restrict to namespaces (optional)"
          helperText="Comma-separated. Leave empty to allow every namespace."
          value={form.namespaces}
          onChange={(event) => update({ namespaces: event.target.value })}
        />
        <TextInput
          id="binding-governed-items"
          labelText="Restrict to governed items (optional)"
          helperText="Comma-separated. Leave empty to allow every item."
          value={form.governedItems}
          onChange={(event) => update({ governedItems: event.target.value })}
        />
        <TextInput
          id="binding-operations"
          labelText="Restrict to operations (optional)"
          helperText="Comma-separated MCP operations. Leave empty to allow every operation."
          value={form.operations}
          onChange={(event) => update({ operations: event.target.value })}
        />
        <TextInput
          id="binding-identities"
          labelText="Restrict to identities (optional)"
          helperText="Comma-separated. Leave empty to allow every identity."
          value={form.identities}
          onChange={(event) => update({ identities: event.target.value })}
        />
        <TextInput
          id="binding-max-ttl"
          labelText="Cache max TTL in seconds (optional)"
          helperText="Leave empty to cache only when the resolver supplies an expiry."
          inputMode="numeric"
          value={form.maxTtlSeconds}
          invalid={!!shown(errors.maxTtlSeconds, form.maxTtlSeconds)}
          invalidText={errors.maxTtlSeconds}
          onChange={(event) => update({ maxTtlSeconds: event.target.value })}
        />
      </Stack>
    </Modal>
  );
};
