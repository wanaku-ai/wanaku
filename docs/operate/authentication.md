---
title: Authenticate MCP clients with oauth2-proxy and Keycloak
description: Authenticate MCP clients and Admin UI users for Wanaku with oauth2-proxy and Keycloak, set the issuer addresses, and log out of the CLI.
---

# Authenticate MCP clients with oauth2-proxy and Keycloak

Wanaku uses Keycloak to issue tokens. oauth2-proxy validates browser sessions and bearer tokens before it forwards requests to Wanaku.

```text
Browser/CLI ──► oauth2-proxy-mgmt (:4180) ──► Wanaku Management API (:8080)
            └─► oauth2-proxy-mcp (:4181) ──► Wanaku MCP (:8081)
```

Both proxies share a cookie secret. A browser login through either proxy then works on both ports. CLI requests use a Keycloak access token.

## Local Docker Compose setup

Follow the [authenticated local deployment guide](https://github.com/wanaku-ai/wanaku/blob/main/deploy/auth/README.md). It starts Keycloak, Wanaku, and both proxies. It also creates a test user and demonstrates the `wanaku` and `wanaku-keycloak-admin` commands.

The bundled realm has three separate clients:

- `admin-cli` lets `wanaku-keycloak-admin` manage Keycloak. Its token does not authorize Wanaku API requests.
- `mcp-client` lets `wanaku` log in as a user. Its default scope adds the audience accepted by the proxies.
- `wanaku-mcp-router` lets oauth2-proxy authenticate browser sessions. It is a confidential client with a generated secret.

The CLI logs in with the public `mcp-client`, which does not need a client secret. The `wanaku-mcp-router` secret belongs to the oauth2-proxy instances.

The local realm enables the password grant for `mcp-client`. Use this grant only for local development. Production deployments should use an interactive OAuth flow and production Keycloak clients.

## Log in with the CLI

After setup, log in with the local CLI client and use one token with both APIs:

```bash
wanaku auth login --auth-server http://localhost:8543 --realm wanaku \
  --client-id mcp-client --username alice --password
TOKEN=$(wanaku auth token --get --plain --unmask)
wanaku mcp tool list --verbose --uri http://localhost:4181/default/mcp --token "$TOKEN"
wanaku tools list --verbose --host http://localhost:4180 --token "$TOKEN"
```

Set the namespace in the MCP endpoint path. Replace `default` with the namespace that contains the tools you want to access. The login command prompts for the user's password.

## Issuer addresses

Set `WANAKU_AUTH_ISSUER` to the issuer URL that clients can reach. Set `WANAKU_AUTH_UPSTREAM_ISSUER` when the server must use a different URL to reach Keycloak. The upstream variable defaults to `WANAKU_AUTH_ISSUER`.

| Variable | Default | Purpose |
|---|---|---|
| `WANAKU_AUTH_ISSUER` | _(unset = disabled)_ | Public OIDC issuer URL (for example, `http://localhost:8543/realms/wanaku`) |
| `WANAKU_AUTH_UPSTREAM_ISSUER` | `WANAKU_AUTH_ISSUER` | Internal OIDC issuer URL for token requests (for example, `http://keycloak:8080/realms/wanaku`) |

The public issuer URL must be accessible to clients and browsers. Wanaku uses this URL in discovery metadata, authorization redirects, registration redirects, and the JWKS URL. Set `WANAKU_AUTH_UPSTREAM_ISSUER` when Wanaku must use a different address to reach the same issuer. Only the `/token` proxy uses this internal address. An unset or empty upstream issuer uses the public issuer URL.

For the Compose setup, clients use `http://localhost:8543/realms/wanaku`; the server container uses `http://keycloak:8080/realms/wanaku` for token requests. This keeps public discovery metadata and browser redirects usable from the host.

Wanaku always serves OAuth protected-resource metadata for MCP endpoints at `/.well-known/oauth-protected-resource/{namespace}/mcp`. When `WANAKU_AUTH_ISSUER` is set, the `authorization_servers` list contains the `WANAKU_AUTH_ISSUER` value. When it is unset, the route returns HTTP 200 with an empty `authorization_servers` list. The OpenID discovery, `/authorize`, `/token`, and `/register` routes are active only when `WANAKU_AUTH_ISSUER` is set.

## OAuth discovery flow

An MCP client discovers the authorization server in these steps:

1. The client sends a request to the MCP endpoint without a token. The proxy returns HTTP 401.
2. The client gets the protected-resource metadata from `/.well-known/oauth-protected-resource/{namespace}/mcp`.
3. The client reads the issuer URL from the `authorization_servers` list.
4. The client gets the authorization server metadata from the issuer. Keycloak serves it at `{issuer}/.well-known/openid-configuration`.
5. The client uses the authorization, token, and registration endpoints of the issuer.

The `issuer` value in the Keycloak metadata is the same URL as the `authorization_servers` entry. Clients that validate this match (RFC 8414, section 3.3) accept the metadata.

A browser-based MCP client sends the token request to Keycloak directly. Keycloak adds CORS headers only for the origins in the **Web Origins** setting of the client. Add the origin of the browser client to the Keycloak client. A client that Keycloak creates through dynamic registration has no web origins, so set them on that client after registration. Native and command-line clients do not need CORS.

Wanaku still serves `/.well-known/openid-configuration`. The `wanaku auth login --auth-server <mcp-origin> --realm ""` command reads the issuer from this document.

## Discovery base URL

The `resource` value in the protected-resource metadata must be the URL that the client uses to connect (RFC 9728, section 3.3). The Wanaku OpenID discovery document also contains `/authorize`, `/token`, and `/register` URLs. Wanaku selects the base URL of these values in this order:

1. `WANAKU_MCP_PUBLIC_URL`, when it is set.
2. The `X-Forwarded-Proto` and `X-Forwarded-Host` headers, when the request contains them.
3. `http://` and the `Host` header.

A TLS-terminating proxy, such as an OpenShift Route, an Ingress, or a load balancer, usually sets the `X-Forwarded-*` headers. Wanaku uses the first value of each header. Wanaku accepts only `http` and `https` in `X-Forwarded-Proto`. Wanaku ignores an `X-Forwarded-Host` value that contains `/`, `\`, `@`, `?`, `#`, or a space. The responses contain `Vary: x-forwarded-proto, x-forwarded-host`, so that caches keep a separate copy for each header value.

Wanaku does not check the source of the `X-Forwarded-*` headers. A client can set them, but the values change only the response to that client. Set `WANAKU_MCP_PUBLIC_URL` when the proxy does not set these headers, or when you do not want Wanaku to use them.

## Protected-resource challenge

When oauth2-proxy rejects an MCP request without a token, it returns HTTP 401 without a `WWW-Authenticate` header. MCP clients that follow the MCP authorization specification then request the well-known address for the endpoint. For `/default/mcp`, this address is `/.well-known/oauth-protected-resource/default/mcp`. Wanaku serves the metadata at this address, and the proxy permits it without a token.

Some MCP clients find the metadata only from a `resource_metadata` value in the `WWW-Authenticate` header. For these clients, add the header in a reverse proxy in front of oauth2-proxy. The NGINX example below adds the header only to 401 responses. Replace `https://wanaku.example.com` with the public address of the MCP proxy.

```nginx
map $status $wanaku_mcp_challenge {
    401     'Bearer resource_metadata="https://wanaku.example.com/.well-known/oauth-protected-resource$uri"';
    default "";
}

server {
    listen 443 ssl;
    server_name wanaku.example.com;

    location / {
        proxy_pass http://oauth2-proxy-mcp:4181;
        add_header WWW-Authenticate $wanaku_mcp_challenge always;
    }
}
```

NGINX does not send a header with an empty value. Thus, other responses do not get the header.

## Proxy behavior

The MCP proxy accepts bearer tokens with the configured Wanaku MCP audience. MCP endpoints use `/{namespace}/mcp`, such as `/default/mcp`. Pass the full endpoint to the CLI. The CLI does not infer or select a namespace from a bare server origin.

The management proxy accepts the same bearer tokens for `/api/` requests. It protects the admin UI with a browser session. Set the proxy's allowed roles only when the realm maps the selected administrator role into access tokens.

Every namespace endpoint requires a token. Wanaku has no unauthenticated `public` namespace. A namespace named `public` requires a token, like all other namespaces. The proxy permits requests without a token only for OAuth discovery (`/.well-known/`), `/authorize`, `/token`, `/register`, and CORS preflight (`OPTIONS`) requests.

## Request identity

oauth2-proxy verifies each caller. Wanaku can read the result and use it as the identity of the request. Wanaku does not validate tokens, and it does not become an identity provider.

The identity states who made the request. It does not grant access by itself. Wanaku uses it to attribute audit events and revisions, to supply the actor to the policy engine, and to deny requests that have no identity where you require one.

### Configure the identity boundary

1. Restrict each Wanaku listener to its proxy with network controls. See [Secure a Wanaku deployment](secure-a-deployment.md#identity-boundary).
2. Set `WANAKU_AUTH_BOUNDARY=trusted_proxy`.
3. Add an `identity` section to `wanaku.yaml`:

```yaml
identity:
  issuer: "http://localhost:8543/realms/wanaku"
  trusted_proxies: ["127.0.0.1/32"]
  required_listeners: [management]
  tenant_claim: "organization_id"
  workload_claim: "azp"
  claims: ["department"]
```

| Key | Required | Description |
|---|---|---|
| `issuer` | Yes | Issuer URL of the identity provider that the proxy trusts. Use the same value as `OAUTH2_PROXY_OIDC_ISSUER_URL`. |
| `trusted_proxies` | Yes | IP addresses or CIDR ranges of the proxies. A range that contains every address is invalid. Hostnames are invalid. |
| `required_listeners` | No | Names of the HTTP listeners that reject each request without an identity. Use `management` for the management API, and the pipeline listener names, for example `mcp`, `inference`, and `a2a`, for the other listeners. |
| `tenant_claim` | No | Token claim that holds the tenant or organization. The claim value must be a string. |
| `workload_claim` | No | Token claim that holds the agent or workload identifier. The claim value must be a string. |
| `claims` | No | Names of a maximum of 16 more token claims to copy. Each value must be a string, a number, a boolean, or a list of strings. |

Wanaku stops at startup when the section is invalid, when a listener name is unknown, or when `WANAKU_AUTH_BOUNDARY` is not `trusted_proxy`. Without the section, no request has an identity.

### Identity fields

| Field | Source |
|---|---|
| Issuer | `identity.issuer`. The proxy sends no issuer header, so each proxy must trust one issuer only. |
| Subject | `X-Forwarded-User`. oauth2-proxy sets it to the `sub` claim. |
| Roles | `X-Forwarded-Groups`, without changes. Keycloak roles have the `role:` prefix, and client roles have the `role:<client>:` prefix. Commas separate the values, so do not use a comma in a role name or a group name. |
| Tenant | The `tenant_claim` claim of the token in `Authorization`. |
| Agent or workload | The `workload_claim` claim of the token in `Authorization`. |
| Authentication method | `trusted_proxy`. |
| Projected claims | The `claims` names, from the token in `Authorization`. |

Wanaku never stores the token in the identity.

The same headers apply to the two types of caller:

- **User session.** `X-Forwarded-User` is the subject of the user. With `OAUTH2_PROXY_PASS_AUTHORIZATION_HEADER=true`, `Authorization` contains the ID token of the session.
- **Service-account bearer token.** `OAUTH2_PROXY_SKIP_JWT_BEARER_TOKENS=true` lets the proxy accept the token. `X-Forwarded-User` is the subject of the service account. In Keycloak, this is the ID of its service-account user. `Authorization` contains the token of the caller. The token must have an audience that the proxy accepts.

An ID token and an access token can contain different claims. Map each claim that you configure into both tokens.

### Proxy requirements

- Keep `OAUTH2_PROXY_PASS_USER_HEADERS=true`. The proxy then replaces the `X-Forwarded-User` and `X-Forwarded-Groups` values that a caller sends.
- Keep `OAUTH2_PROXY_SKIP_AUTH_STRIP_HEADERS` at its default value, `true`. The proxy then removes these headers on routes that skip authentication.
- Do not set `OAUTH2_PROXY_PREFER_EMAIL_TO_USER`. An email address is not a stable subject.
- Set `tenant_claim`, `workload_claim`, or `claims` only when `OAUTH2_PROXY_PASS_AUTHORIZATION_HEADER=true`. Wanaku does not check the token signature. If the proxy passes the `Authorization` value of the caller without verification, a caller can forge the claims.

### When Wanaku ignores identity headers

Wanaku compares the TCP peer address with `trusted_proxies`. It does not use `X-Forwarded-For`. If the address is not in the list, Wanaku ignores the identity headers.

Wanaku also supplies no identity, and logs `trusted proxy identity rejected` with a reason, in these conditions:

- An identity header or `Authorization` occurs more than one time.
- A value is not valid text or is longer than 256 bytes, or a projected claim is larger than 1024 bytes.
- The request has more than 128 roles.
- The `iss` or `sub` claim of the token does not agree with the issuer or with `X-Forwarded-User`.
- A configured claim has an unsupported type.

Wanaku never reads `X-Auth-Request-*`, `X-Forwarded-Email`, `X-Forwarded-Preferred-Username`, or `X-Forwarded-Access-Token`. oauth2-proxy does not remove `X-Auth-Request-*` headers from a request, so a caller can forge them.

After it reads the identity, Wanaku removes all of these headers from every request, also from a trusted proxy. An upstream cannot receive them, and `WANAKU_FORWARD_HEADERS` cannot forward them.

### Require an identity

Set `authRequired: true` on a namespace through the management API, or `auth_required: true` in the `namespaces` section of `wanaku.yaml`. Wanaku then denies each MCP and A2A request to the namespace that has no identity:

- MCP requests get the JSON-RPC error `-32001` with the message `authentication required`.
- A2A requests, which include agent cards, get HTTP 401.

A virtual namespace requires an identity when its own entry or one of its members requires it.

Use `required_listeners` for the management and inference listeners, which have no namespaces. A request without an identity gets HTTP 401. CORS preflight requests, the management health checks, and the OAuth discovery and login routes of the MCP listener stay public.

Each denial on a pipeline listener creates an audit event with the reason code `identity_required`.

> **Upgrade note:** earlier versions stored `authRequired` and did not enforce it. A namespace that has `authRequired: true` now denies all requests until you configure the `identity` section.

### Audit events and revisions

Wanaku sets `actor` to `<issuer>#<subject>` and `workload` to the workload identifier. The actor occurs in policy, evaluator, integrity, routing, credential, simulation, and administrative audit events, and in the action-policy and evaluator revisions that the requester creates or restores. Wanaku applies the [audit redaction rules](../govern/redaction.md) before it stores the value. Startup revisions have no actor.

### Inference listener

The inference listener sends the `Authorization` header of the request to the model provider. With `OAUTH2_PROXY_PASS_AUTHORIZATION_HEADER=true`, the proxy replaces the provider key with the token of the user, and the provider receives that token. Use a separate oauth2-proxy instance without this option for port 8083. Requests through that instance have a subject and roles, but the token must not supply claims. Thus, do not configure the claim keys on a Wanaku instance that receives inference requests through such a proxy.

## Logging out

`wanaku auth logout` clears the CLI's saved credentials. It does not end a browser session or revoke a token that was already issued.

The admin UI **Logout** button opens `/oauth2/sign_out?rd=/admin/`. An oauth2-proxy in front of the management API must serve this path. Set `OAUTH2_PROXY_BACKEND_LOGOUT_URL` to the identity provider logout endpoint to also end the provider session. Without it, the next login can complete without a password prompt.
