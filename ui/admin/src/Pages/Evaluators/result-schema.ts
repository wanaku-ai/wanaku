import Ajv from 'ajv';
import Ajv2019 from 'ajv/dist/2019';
import Ajv2020 from 'ajv/dist/2020';
import draft6 from 'ajv/dist/refs/json-schema-draft-06.json';
import AjvDraft04 from 'ajv-draft-04';
import { isSafeNumber, LosslessNumber, parse } from 'lossless-json';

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

// Ajv applies the root metaschema to embedded resources. Let the server handle
// documents that declare another dialect in the schema tree.
function hasOtherDialect(value: unknown, root: string): boolean {
  if (!value || typeof value !== 'object') return false;
  if (
    '$schema' in value &&
    typeof value.$schema === 'string' &&
    value.$schema.replace(/#$/, '') !== root
  ) {
    return true;
  }
  return Object.values(value).some((child) => hasOtherDialect(child, root));
}

export function parseResultSchema(text: string): { value?: unknown; error?: string } {
  if (!text.trim()) return {};

  let value: unknown;
  let hasLossyNumbers = false;
  try {
    value = parse(text, undefined, {
      parseNumber: (source) => {
        hasLossyNumbers ||= !isSafeNumber(source);
        return new LosslessNumber(source);
      },
      onDuplicateKey: ({ newValue }) => newValue,
    });
  } catch {
    return { error: 'Invalid JSON. Check the JSON syntax.' };
  }

  if (
    typeof value !== 'boolean' &&
    (!value || typeof value !== 'object' || Array.isArray(value) || value instanceof LosslessNumber)
  ) {
    return { value, error: 'Invalid JSON Schema. Enter an object or a boolean.' };
  }

  const dialect = typeof value === 'object' && '$schema' in value ? value.$schema : undefined;
  if (dialect !== undefined && typeof dialect !== 'string') {
    return { value, error: 'Invalid JSON Schema. $schema must be a string.' };
  }
  const metaSchemaId = (dialect ?? defaultDialect).replace(/#$/, '');
  const validator = validators.get(metaSchemaId);
  // Use only bundled metaschemas. The server resolves references and validates other dialects.
  // Ajv uses JavaScript numbers. Leave validation of exact numbers to the server.
  if (validator && !hasLossyNumbers && !hasOtherDialect(value, metaSchemaId)) {
    const validate = validator.getSchema(metaSchemaId);
    if (validate && !validate(JSON.parse(text))) {
      return { value, error: `Invalid JSON Schema. ${validator.errorsText(validate.errors)}` };
    }
  }
  return { value };
}
