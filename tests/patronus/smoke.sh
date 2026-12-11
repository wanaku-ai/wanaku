#!/usr/bin/env bash
# Run against a fresh Wanaku instance with model downloads enabled.
set -euo pipefail

management_url=$1
mcp_url=$2
processor=$3
evaluators="$management_url/api/v1/evaluators"

for attempt in {1..60}; do
    if curl --fail --silent --max-time 2 "$management_url/healthz" >/dev/null; then
        break
    fi
    sleep 1
done
curl --fail --silent --show-error --max-time 2 "$management_url/healthz" >/dev/null

model_dir=$(curl --fail-with-body --silent --show-error --max-time 1250 \
    -X POST "$evaluators/patronus/models/wolf-defender/install" \
    | jq -er '.data.model_dir')

jq -n --arg model_dir "$model_dir" --arg processor "$processor" '{
    evaluators: [{
        name: "patronus-smoke",
        trigger: {method: "tools/list"},
        engine: {type: "patronus", model: "wolf-defender", model_dir: $model_dir},
        processor: {path: $processor}
    }]
}' | curl --fail-with-body --silent --show-error --max-time 60 \
    -X PUT -H 'Content-Type: application/json' --data-binary @- "$evaluators"

curl --fail-with-body --silent --show-error --max-time 10 \
    -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' \
    --data '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}' "$mcp_url" \
    | jq -e 'if (.result.tools | type == "array") then true else error(tostring) end'

# A successful MCP response alone can also come from an unmatched evaluator.
curl --fail-with-body --silent --show-error --max-time 10 \
    "$management_url/api/v1/audit/events" | jq -e '
      .data.events | any(
        .reason_code == "evaluator_evaluated" and
        .attributes.engine == "patronus" and
        .attributes.failure == false
      )
    '
