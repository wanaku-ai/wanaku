#!/usr/bin/env bash
# Check the access rules of a running deploy/auth Compose stack.
# Creates two temporary users in the wanaku realm and removes them at the end.

set -euo pipefail

keycloak=${KEYCLOAK_URL:-http://localhost:8543}
mgmt=${WANAKU_MGMT_PROXY_URL:-http://localhost:4180}
mcp=${WANAKU_MCP_PROXY_URL:-http://localhost:4181}
# Ports that must refuse connections from the host. Set to an empty value to skip this check.
private_ports=${WANAKU_PRIVATE_PORTS-8080 8081 8083 8084}

random_hex() {
  od -An -N"$1" -tx1 /dev/urandom | tr -d " \n"
}

password=$(random_hex 16)
work=$(mktemp -d)
user_ids=()
failures=0

admin_api() {
  # The master realm tokens are short-lived, so get a new one for each call.
  local token
  token=$(curl -fsS "$keycloak/realms/master/protocol/openid-connect/token" \
    -d grant_type=password -d client_id=admin-cli \
    --data-urlencode "username=${KEYCLOAK_ADMIN:-admin}" \
    --data-urlencode "password=${KEYCLOAK_ADMIN_PASSWORD:-admin}" | jq -er .access_token)
  curl -fsS -H "Authorization: Bearer $token" -H 'Content-Type: application/json' \
    "$keycloak/admin/realms/wanaku/$1" "${@:2}"
}

cleanup() {
  for id in "${user_ids[@]}"; do
    admin_api "users/$id" -X DELETE || echo "could not delete test user $id" >&2
  done
  rm -rf "$work"
}
trap cleanup EXIT

create_user() {
  jq -n --arg name "$1" --arg password "$password" '{
    username: $name, enabled: true, email: "\($name)@example.com", emailVerified: true,
    firstName: "Test", lastName: "User",
    credentials: [{type: "password", value: $password, temporary: false}]
  }' | admin_api users -X POST --data-binary @-
  user_id=$(admin_api "users?exact=true&username=$1" | jq -er '.[0].id')
  user_ids+=("$user_id")
}

user_token() {
  curl -fsS "$keycloak/realms/wanaku/protocol/openid-connect/token" \
    -d grant_type=password -d client_id=mcp-client -d scope=openid \
    --data-urlencode "username=$1" --data-urlencode "password=$password" | jq -er .access_token
}

# expect DESCRIPTION STATUS CURL_ARGUMENTS...
expect() {
  local actual
  actual=$(curl -sS -o /dev/null -w '%{http_code}' --max-time 20 "${@:3}") || true
  if [[ "$actual" == "$2" ]]; then
    echo "ok: $1 ($actual)"
  else
    echo "FAILED: $1: expected $2, got $actual" >&2
    failures=$((failures + 1))
  fi
}

# Log in through the browser flow. The cookie jar then holds the proxy session, if any.
# Prints the status of the page that follows the login.
browser_login() {
  local jar="$work/$1.cookies" action
  action=$(curl -fsSL -c "$jar" -b "$jar" "$mgmt/oauth2/start?rd=/api/v1/tools" \
    | sed -n 's/.*action="\([^"]*\)".*/\1/p' | head -n 1 | sed 's/&amp;/\&/g')
  curl -sSL -c "$jar" -b "$jar" -o /dev/null -w '%{http_code}' "$action" \
    --data-urlencode "username=$1" --data-urlencode "password=$password"
}

expect_login() {
  local actual
  actual=$(browser_login "$2") || true
  if [[ "$actual" == "$3" ]]; then
    echo "ok: $1 ($actual)"
  else
    echo "FAILED: $1: expected $3, got $actual" >&2
    failures=$((failures + 1))
  fi
}

suffix=$(random_hex 4)
administrator="test-administrator-$suffix"
regular="test-regular-$suffix"
create_user "$administrator"
admin_api roles/wanaku-admin | jq '[.]' \
  | admin_api "users/$user_id/role-mappings/realm" -X POST --data-binary @-
create_user "$regular"
administrator_token=$(user_token "$administrator")
regular_token=$(user_token "$regular")

api="$mgmt/api/v1/tools"
expect "management denies a request without credentials" 401 "$api"
expect "management accepts an administrator token" 200 \
  -H "Authorization: Bearer $administrator_token" "$api"
expect "management denies a regular user token" 403 \
  -H "Authorization: Bearer $regular_token" "$api"
expect "management ignores caller-supplied identity headers" 403 \
  -H "Authorization: Bearer $regular_token" \
  -H 'X-Forwarded-User: administrator' -H 'X-Forwarded-Groups: role:wanaku-admin' \
  -H 'X-Auth-Request-Groups: role:wanaku-admin' "$api"
expect "identity headers do not replace credentials" 401 \
  -H 'X-Forwarded-User: administrator' -H 'X-Forwarded-Groups: role:wanaku-admin' "$api"
expect_login "management accepts an administrator browser session" "$administrator" 200
expect_login "management denies a regular user browser session" "$regular" 403

mcp_request=(-H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream'
  --data '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}' "$mcp/default/mcp")
expect "MCP denies a request without credentials" 401 "${mcp_request[@]}"
expect "MCP accepts a regular user token" 200 \
  -H "Authorization: Bearer $regular_token" "${mcp_request[@]}"

for port in $private_ports; do
  if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
    echo "FAILED: private port $port accepts connections from the host" >&2
    failures=$((failures + 1))
  else
    echo "ok: private port $port refuses connections from the host"
  fi
done

if ((failures > 0)); then
  echo "$failures checks failed" >&2
  exit 1
fi
