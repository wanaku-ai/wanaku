import type { CredentialBinding, CredentialPurpose, InjectionMechanism } from '../../models';
import { isHttpUrl } from '../../utils/url';

export function sortedBindings(bindings: readonly CredentialBinding[]): CredentialBinding[] {
  const result = [...bindings];
  result.sort((a, b) => {
    const byForward = a.forwardId.localeCompare(b.forwardId);
    if (byForward !== 0) return byForward;
    return a.id.localeCompare(b.id);
  });
  return result;
}

export function formatMechanism(mechanism: InjectionMechanism | undefined): string {
  if (!mechanism) return 'Unknown';
  switch (mechanism.type) {
    case 'bearer':
      return 'Bearer token';
    case 'named_header':
      return mechanism.header ? `Named header (${mechanism.header})` : 'Named header';
    case 'basic':
      return 'Basic auth';
    default:
      return 'Unknown';
  }
}

export type MechanismType = InjectionMechanism['type'];

/** The editable fields of a binding, as the form holds them. */
export interface BindingForm {
  id: string;
  forwardId: string;
  origin: string;
  mechanismType: MechanismType;
  header: string;
  secretRefs: string[];
  allowedPurposes: CredentialPurpose[];
  /** Comma-separated restriction lists. Empty means no restriction. */
  namespaces: string;
  governedItems: string;
  operations: string;
  identities: string;
  maxTtlSeconds: string;
}

const BINDING_ID = /^[A-Za-z0-9._~-]+$/;

/** Basic auth takes a username and a password reference. Other mechanisms take one. */
export function secretRefCount(type: MechanismType): number {
  return type === 'basic' ? 2 : 1;
}

/** Resizes the secret reference list to the count that the mechanism needs. */
export function fitSecretRefs(refs: readonly string[], type: MechanismType): string[] {
  const count = secretRefCount(type);
  return Array.from({ length: count }, (_, index) => refs[index] ?? '');
}

function splitList(value: string): string[] {
  return value
    .split(',')
    .map((item) => item.trim())
    .filter((item) => item.length > 0);
}

export function bindingToForm(binding?: CredentialBinding): BindingForm {
  const mechanismType = binding?.mechanism.type ?? 'bearer';
  const restrictions = binding?.restrictions;
  const maxTtl = binding?.cache?.maxTtlSeconds;
  return {
    id: binding?.id ?? '',
    forwardId: binding?.forwardId ?? '',
    origin: binding?.origin ?? '',
    mechanismType,
    header: binding?.mechanism.type === 'named_header' ? binding.mechanism.header : '',
    secretRefs: fitSecretRefs(binding?.secretRefs ?? [], mechanismType),
    allowedPurposes: [...(binding?.allowedPurposes ?? [])],
    namespaces: (restrictions?.namespaces ?? []).join(', '),
    governedItems: (restrictions?.governed_items ?? []).join(', '),
    operations: (restrictions?.operations ?? []).join(', '),
    identities: (restrictions?.identities ?? []).join(', '),
    maxTtlSeconds: maxTtl === undefined || maxTtl === null ? '' : String(maxTtl),
  };
}

/**
 * Builds the complete binding definition for POST and PUT. The server assigns
 * the revision, so the form never sends it.
 */
export function formToBinding(form: BindingForm): CredentialBinding {
  const mechanism: InjectionMechanism =
    form.mechanismType === 'named_header'
      ? { type: 'named_header', header: form.header.trim() }
      : { type: form.mechanismType };
  const binding: CredentialBinding = {
    id: form.id.trim(),
    forwardId: form.forwardId.trim(),
    origin: form.origin.trim(),
    mechanism,
    secretRefs: fitSecretRefs(form.secretRefs, form.mechanismType).map((ref) => ref.trim()),
    allowedPurposes: [...form.allowedPurposes],
  };
  const restrictions = {
    namespaces: splitList(form.namespaces),
    governed_items: splitList(form.governedItems),
    operations: splitList(form.operations),
    identities: splitList(form.identities),
  };
  if (Object.values(restrictions).some((list) => list.length > 0)) {
    binding.restrictions = Object.fromEntries(
      Object.entries(restrictions).filter(([, list]) => list.length > 0),
    );
  }
  if (form.maxTtlSeconds.trim() !== '') {
    binding.cache = { maxTtlSeconds: Number(form.maxTtlSeconds.trim()) };
  }
  return binding;
}

/** Field errors that the form can detect before it sends the binding. */
export interface BindingFormErrors {
  id?: string;
  forwardId?: string;
  origin?: string;
  header?: string;
  secretRefs?: string;
  allowedPurposes?: string;
  maxTtlSeconds?: string;
}

export function validateBindingForm(form: BindingForm): BindingFormErrors {
  const errors: BindingFormErrors = {};
  const id = form.id.trim();
  if (!BINDING_ID.test(id) || id === '.' || id === '..') {
    errors.id = 'Use ASCII letters, digits, hyphens, underscores, periods, or tildes.';
  }
  if (form.forwardId.trim() === '') {
    errors.forwardId = 'Enter the name of the forward that owns this binding.';
  }
  if (!isHttpUrl(form.origin.trim())) {
    errors.origin = 'Enter an HTTP or HTTPS origin, for example https://api.example.com:443.';
  }
  if (form.mechanismType === 'named_header' && form.header.trim() === '') {
    errors.header = 'Enter the header name.';
  }
  if (fitSecretRefs(form.secretRefs, form.mechanismType).some((ref) => ref.trim() === '')) {
    errors.secretRefs = 'Enter every secret reference.';
  }
  if (form.allowedPurposes.length === 0) {
    errors.allowedPurposes = 'Select at least one purpose.';
  }
  if (form.maxTtlSeconds.trim() !== '' && !/^\d+$/.test(form.maxTtlSeconds.trim())) {
    errors.maxTtlSeconds = 'Enter a whole number of seconds, or leave it empty.';
  }
  return errors;
}
