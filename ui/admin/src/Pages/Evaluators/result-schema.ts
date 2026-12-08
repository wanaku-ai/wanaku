import Ajv from 'ajv';
import Ajv2019 from 'ajv/dist/2019';
import Ajv2020 from 'ajv/dist/2020';
import draft6 from 'ajv/dist/refs/json-schema-draft-06.json';
import AjvDraft04 from 'ajv-draft-04';

const draft7Validator = new Ajv().addMetaSchema(draft6);
const draft2020Validator = new Ajv2020();
const defaultDialect = 'https://json-schema.org/draft/2020-12/schema';
const validators = new Map([
  ['http://json-schema.org/draft-04/schema', new AjvDraft04()],
  ['http://json-schema.org/draft-06/schema', draft7Validator],
  ['http://json-schema.org/draft-07/schema', draft7Validator],
  ['https://json-schema.org/draft/2019-09/schema', new Ajv2019()],
  [defaultDialect, draft2020Validator],
]);

export function parseResultSchema(text: string): { value?: unknown; error?: string } {
  if (!text.trim()) return {};

  let value: unknown;
  try {
    value = JSON.parse(text);
  } catch {
    return { error: 'Invalid JSON. Check the JSON syntax.' };
  }

  if (typeof value !== 'boolean' && (!value || typeof value !== 'object' || Array.isArray(value))) {
    return { value, error: 'Invalid JSON Schema. Enter an object or a boolean.' };
  }

  const dialect = typeof value === 'object' && '$schema' in value ? value.$schema : undefined;
  if (dialect !== undefined && typeof dialect !== 'string') {
    return { value, error: 'Invalid JSON Schema. $schema must be a string.' };
  }
  const metaSchemaId = (dialect ?? defaultDialect).replace(/#$/, '');
  const validator = validators.get(metaSchemaId);
  // Use only bundled metaschemas. The server resolves references and validates other dialects.
  if (validator) {
    const validate = validator.getSchema(metaSchemaId);
    if (validate && !validate(value)) {
      return { value, error: `Invalid JSON Schema. ${validator.errorsText(validate.errors)}` };
    }
  }
  return { value };
}
