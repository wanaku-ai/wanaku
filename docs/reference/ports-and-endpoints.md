---
title: Wanaku ports and endpoints
description: Default ports, listen addresses, and endpoint paths of the Wanaku management API, Admin UI, MCP, inference proxy, and A2A listeners.
---

# Wanaku ports and endpoints

Wanaku serves each kind of traffic on its own port. All listeners bind to the loopback interface by default. The container image binds them to all interfaces.

## Listeners

| Listener | Default address | Set with | Paths |
|---|---|---|---|
| Management API and Admin UI | `127.0.0.1:8080` | `WANAKU_MGMT_LISTEN` | `/api/v1/...`, `/healthz`, `/admin/` (`/` redirects to `/admin/`) |
| MCP | `127.0.0.1:8081` | `WANAKU_MCP_LISTEN`, or the `mcp` listener in `pipeline.yaml` | `/{namespace}/mcp`, for example `/default/mcp` and `/finance/mcp` |
| Inference proxy | `127.0.0.1:8083` | `WANAKU_INFERENCE_LISTEN`, or the `inference` listener in `pipeline.yaml` | OpenAI-compatible paths, for example `/v1/chat/completions` |
| A2A | `127.0.0.1:8084` | `WANAKU_A2A_LISTEN`, or the `a2a` listener in `pipeline.yaml` | Registered A2A agent proxy URLs |

The environment variables change only the embedded pipeline. When you use `--pipeline-config`, set the MCP, inference, and A2A addresses in that file.

The headless build (`--no-default-features`) does not serve the Admin UI.

The MCP listener also serves OAuth protected-resource metadata at `/.well-known/oauth-protected-resource/{namespace}/mcp`. See [Authentication](../operate/authentication.md).

## Exposure

No listener has built-in authentication. Keep all four ports private. Do not expose port 8080 outside a trusted network. Put an authenticating proxy, such as oauth2-proxy, in front of each listener that clients use. Read [Trusted-proxy boundary](../operate/authentication.md#trusted-proxy-boundary).

Wanaku does not start when a listener binds to a non-loopback address and `WANAKU_AUTH_BOUNDARY` is not set. Read [Startup listener checks](configuration.md#startup-listener-checks). The bundled Compose setup uses port 4180 for the management proxy and port 4181 for the MCP proxy.

## Next steps

- [Wanaku environment variables](environment-variables.md): change the listener addresses of the embedded pipeline.
- [Pipeline configuration file (pipeline.yaml)](pipeline-yaml.md): change the MCP and inference listeners, or add TLS.
- [Management API](management-api.md): find the routes under `/api/v1/`.
