---
title: "Configure the proxy: files, variables and precedence"
description: How Wanaku reads its configuration from environment variables, pipeline.yaml, and wanaku.yaml, which source wins, and which file to change.
---

# Configure the proxy: files, variables and precedence

Wanaku uses environment variables and two optional YAML files. It does not use a properties file. Set environment variables in the container orchestrator or systemd unit. Specify configuration files only when you need custom settings.

## Configuration Sources (Precedence Order)

1. **Environment variables** — configure Wanaku settings and override selected embedded pipeline settings
2. **Runtime YAML files** — loaded from CLI args (e.g., `wanaku-server --pipeline-config pipeline.yaml --wanaku-config wanaku.yaml`)
3. **Embedded defaults** — compiled into the binary

This order applies to settings. For registry entries, an entry in `wanaku.yaml` replaces a persisted entry with the same name at each startup. See [Registry data at startup](../operate/persistence.md#registry-data-at-startup).

## Which source to change

- [Wanaku environment variables](environment-variables.md): listen addresses, persistence, the Admin UI override, header forwarding, and feature limits.
- [Pipeline configuration file (pipeline.yaml)](pipeline-yaml.md): listeners, TLS, filter chains, and filter options.
- [Wanaku configuration file (wanaku.yaml)](wanaku-yaml.md): forwards, credential bindings, connections, evaluators, action policies, and governance.

## Startup listener checks

Wanaku checks the management listener and every HTTP listener in the effective pipeline configuration, including custom pipeline YAML. The default management, MCP, inference, and A2A listeners bind to `127.0.0.1` on ports 8080, 8081, 8083, and 8084, respectively. The default CORS origin is `*`. With a custom pipeline, its CORS filters supply the pipeline origins. Management and applicable Wanaku-generated responses still use `WANAKU_CORS_ORIGIN`.

Set `WANAKU_AUTH_BOUNDARY` to declare how the deployment protects its listeners.

- Leave the setting unset for loopback development. Wanaku then refuses to start with a non-loopback IP address or a hostname bind. It does not resolve hostnames during the check, so use `127.0.0.1` instead of `localhost`.
- Use `trusted_proxy` when an external proxy authenticates requests and network controls restrict every non-loopback Wanaku listener to its designated proxy. Wanaku warns if a pipeline CORS filter, a static response, or an applicable Wanaku-generated response allows every origin. Use an explicit browser origin for an authenticated deployment.
- Use `public_unauthenticated_dev` to acknowledge non-loopback exposure without an authentication proxy in a development environment.

Wanaku treats unrecognized values as undeclared. Before it stops, Wanaku logs a warning for each affected listener. Startup diagnostics include a reason code and listener name. Praxis rejects invalid pipeline bind addresses during configuration loading. An invalid management bind address produces a warning in any mode. Without a declaration, it also stops the server, because Wanaku cannot confirm that the address is a loopback address. With a declaration, the address diagnostics are advisory. The CORS diagnostics are always advisory.

The container image binds the listeners to all interfaces, because published ports cannot reach the container loopback interface. The image does not set `WANAKU_AUTH_BOUNDARY`. Set it when you start the container.

For an authenticated deployment, set an explicit browser origin with the declaration:

```bash
export WANAKU_AUTH_BOUNDARY=trusted_proxy
export WANAKU_CORS_ORIGIN=https://wanaku-admin.example.com
```

The proxy declaration records the operator's intent. It does not verify proxy reachability, authenticate a request, or grant trust to caller-supplied identity headers. Configure the authentication proxy and network controls separately. See [Authentication](../operate/authentication.md).

### Upgrade from a version with wildcard defaults

Earlier versions bound all listeners to `0.0.0.0` and only logged a warning. After the upgrade:

- A server without listen settings accepts only local connections. To accept remote connections, set the `WANAKU_*_LISTEN` variables and `WANAKU_AUTH_BOUNDARY`.
- A container, or a custom pipeline with non-loopback addresses, does not start until you set `WANAKU_AUTH_BOUNDARY`.

## Local persistence

Set `WANAKU_PERSIST_PATH` to a writable local directory. The default is `$HOME/.wanaku/server`.

| `WANAKU_PERSIST_BACKEND` | Storage |
|---|---|
| `file` (default) | JSON files for compatibility with existing installations |
| `redb` | Embedded `wanaku.redb` database with immediate commits |
| `none` | Volatile memory. All runtime changes are lost at restart. |

Set `WANAKU_AUDIT_MAX_RECORDS` to bound the retained audit window. See [Persistence](../operate/persistence.md) for scope and recovery. [Import existing JSON data](../operate/import-redb.md) before you start a new database.

## Development (Local Machine)

```bash
# No persistence, embedded UI, inference backend for LLMs
export WANAKU_PERSIST_BACKEND=none
export WANAKU_INFERENCE_UPSTREAM=http://localhost:11434
wanaku-server
```

## Next steps

- [Ports and endpoints](ports-and-endpoints.md): find the default addresses of each listener.
- [Persist registry and revision state](../operate/persistence.md): keep the registry across restarts.
- [Deploy Wanaku on Kubernetes and OpenShift](../operate/kubernetes.md): use the configuration in a cluster.
