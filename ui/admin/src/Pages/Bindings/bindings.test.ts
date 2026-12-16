import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { CredentialBinding } from '../../models';
import { bindingToForm, fitSecretRefs, formToBinding, validateBindingForm } from './bindings';

const binding: CredentialBinding = {
  id: 'upstream-auth',
  forwardId: 'upstream-mcp',
  origin: 'https://api.example.com:443',
  mechanism: { type: 'named_header', header: 'X-API-Key' },
  secretRefs: ['env:API_KEY'],
  allowedPurposes: ['discovery', 'invocation'],
  restrictions: { namespaces: ['finance', 'hr'], governed_items: ['get_report'] },
  cache: { maxTtlSeconds: 300 },
  revision: 4,
};

test('keeps every field of a binding through the form, except the revision', () => {
  const expected: CredentialBinding = { ...binding };
  delete expected.revision;
  assert.deepEqual(formToBinding(bindingToForm(binding)), expected);
});

test('omits empty restrictions and cache rules', () => {
  const form = {
    ...bindingToForm(),
    id: 'b',
    forwardId: 'f',
    origin: 'https://h',
    secretRefs: ['env:T'],
    allowedPurposes: ['invocation' as const],
    namespaces: ' , ',
  };
  assert.deepEqual(formToBinding(form), {
    id: 'b',
    forwardId: 'f',
    origin: 'https://h',
    mechanism: { type: 'bearer' },
    secretRefs: ['env:T'],
    allowedPurposes: ['invocation'],
  });
});

test('trims comma-separated restriction lists', () => {
  const form = { ...bindingToForm(binding), operations: ' tools/call ,, prompts/get ' };
  assert.deepEqual(formToBinding(form).restrictions?.operations, ['tools/call', 'prompts/get']);
});

test('basic auth takes a username and a password reference', () => {
  assert.deepEqual(fitSecretRefs(['env:USER'], 'basic'), ['env:USER', '']);
  assert.deepEqual(fitSecretRefs(['env:USER', 'env:PASS'], 'bearer'), ['env:USER']);
});

test('accepts a complete form', () => {
  assert.deepEqual(validateBindingForm(bindingToForm(binding)), {});
});

test('reports the fields that the server would reject', () => {
  const errors = validateBindingForm({
    ...bindingToForm(binding),
    id: 'a/b',
    forwardId: ' ',
    origin: 'ftp://h',
    header: '',
    secretRefs: [''],
    allowedPurposes: [],
    maxTtlSeconds: '-1',
  });
  assert.deepEqual(Object.keys(errors).sort(), [
    'allowedPurposes',
    'forwardId',
    'header',
    'id',
    'maxTtlSeconds',
    'origin',
    'secretRefs',
  ]);
});

test('rejects the dot IDs', () => {
  assert.ok(validateBindingForm({ ...bindingToForm(binding), id: '..' }).id);
});
