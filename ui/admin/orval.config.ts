import {defineConfig} from 'orval';

export default defineConfig({
    wanaku: {
        input: {
            target: './openapi.json',
            override: {
                // The server publishes the management response envelope. The
                // custom fetch adapter removes that envelope before it returns.
                transformer: (spec) => {
                    for (const pathItem of Object.values(spec.paths ?? {})) {
                        for (const operation of Object.values(pathItem ?? {})) {
                            if (!operation || typeof operation !== 'object' || !('tags' in operation)) continue;
                            if (!operation.tags?.some(tag => tag === 'Evaluators' || tag === 'Tool handlers' || tag === 'Action Policies' || tag === 'Plugins' || tag === 'Policy Simulations' || tag === 'Namespaces' || tag === 'Management' || tag === 'Bindings')) continue;

                            if (operation.operationId?.startsWith('activate_') && operation.requestBody) {
                                operation.requestBody.required = false;
                            }

                            const successResponse = operation.responses?.['200'] ?? operation.responses?.['201'] ?? operation.responses?.['202'];
                            const schema = successResponse?.content?.['application/json']?.schema;
                            if (!schema || !('$ref' in schema)) continue;

                            const name = schema.$ref.split('/').at(-1);
                            const envelope = name ? spec.components?.schemas?.[name] : undefined;
                            if (envelope && !('$ref' in envelope) && envelope.properties?.data) {
                                successResponse!.content!['application/json']!.schema = envelope.properties.data;
                            }
                        }
                    }
                    return spec;
                },
            },
        },
        output: {
            mode: 'single',
            target: './src/api/wanaku-router-api.ts',
            schemas: './src/models',
            client: ({fetch}) => ({
                ...fetch,
                client: (operation, options, outputClient, output) => {
                    if (options.pathRoute !== '/api/v1/bindings/{id}') {
                        return fetch.client(operation, options, outputClient, output);
                    }
                    // Keep path encoding local to the routes that decode it.
                    const context = {
                        ...options.context,
                        output: {...options.context.output, urlEncodeParameters: true},
                    };
                    return fetch.client(operation, {...options, context}, outputClient, output);
                },
            }),
            mock: false,
            override: {
                mutator: {
                  path: './src/custom-fetch.ts',
                  name: 'customFetch',
                },
              },
          },
        hooks: {
            afterAllFilesWrite: 'prettier --write --ignore-path /dev/null --no-config',
        },
    },
});
