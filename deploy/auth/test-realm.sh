#!/usr/bin/env bash

set -euo pipefail

realm_file="$(dirname "$0")/wanaku-realm.json"

jq -e '
  .clients[]
  | select(.clientId == "wanaku-mcp-router")
  | .directAccessGrantsEnabled == true
    and .secret == "${WANAKU_MCPROUTER_SECRET}"
    and any(
      .protocolMappers[]?;
      .protocolMapper == "oidc-audience-mapper"
        and .config["included.custom.audience"] == "wanaku-mcp-router"
        and .config["access.token.claim"] == "true"
    )
' "$realm_file" >/dev/null

# The CLI uses the public client, without a client secret or an explicit scope.
jq -e '
  . as $realm
  | (.clients[] | select(.clientId == "mcp-client")) as $client
  | $client.publicClient == true
    and $client.directAccessGrantsEnabled == true
    and ($client.defaultClientScopes | index("wanaku-mcp-client") != null)
    and any($realm.clientScopes[];
      .name == "wanaku-mcp-client" and any(.protocolMappers[]?;
        .protocolMapper == "oidc-audience-mapper"
        and .config["included.custom.audience"] == "wanaku-mcp-client"
        and .config["access.token.claim"] == "true"))
' "$realm_file" >/dev/null

# Keycloak administration must not grant access to Wanaku by itself.
jq -e '
  .clients[] | select(.clientId == "admin-cli")
  | (.defaultClientScopes | index("wanaku-mcp-client") == null)
    and all(.protocolMappers[]?;
      .config["included.custom.audience"] != "wanaku-mcp-client")
' "$realm_file" >/dev/null

# The management proxy must require a role that the realm defines and puts in access tokens.
# The MCP proxy must stay open to all realm users.
admin_role=$(sed -n 's/^OAUTH2_PROXY_ALLOWED_ROLES=//p' "$(dirname "$0")/oauth2-proxy-mgmt.env")
jq -e --arg role "$admin_role" '
  any(.roles.realm[]; .name == $role)
  and (.roles.realm[] | select(.name == "default-roles-wanaku")
    | .composites.realm | index($role) == null)
  and any(.clientScopes[] | select(.name == "roles") | .protocolMappers[];
    .config["claim.name"] == "realm_access.roles"
    and .config["access.token.claim"] == "true")
' "$realm_file" >/dev/null
if grep -q '^OAUTH2_PROXY_ALLOWED_ROLES=' "$(dirname "$0")/oauth2-proxy-mcp.env"; then
  echo "the MCP proxy must not require the administrator role" >&2
  exit 1
fi

# The proxy client must accept only the two proxy callbacks.
jq -e '
  .clients[] | select(.clientId == "wanaku-mcp-router")
  | all((.redirectUris + .webOrigins)[], .attributes["post.logout.redirect.uris"];
      contains("*") | not)
' "$realm_file" >/dev/null
