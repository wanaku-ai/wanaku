---
title: Audit trail for AI agent tool calls
description: Record Wanaku governance decisions in the audit store, configure retention and redaction, enable persistence, and query events through the API.
---

# Audit trail for AI agent tool calls

Wanaku records governance decisions in a dedicated audit store. Audit events are separate from interaction records and metrics. The stable event schema lets operators correlate a request with the controls that evaluated it and the result of the evaluation.

The current schema version is `1.0`. Each event contains an event ID, a stream ID, a sequence number, an ISO 8601 UTC timestamp, a correlation ID, a decision, and a reason code. An event can also contain the namespace, operation, normalized target, actor, evaluator or filter, policy revision, response status, and duration. Administrative events use a separate category.

Wanaku records action-policy and evaluator decisions. Wanaku also records evaluator configuration updates and revision activations. Action-policy events retain all matched rule IDs and deny reason codes. The response to the caller still contains only the selected safe reason.

Wanaku also records credential brokerage decisions. Each brokerage attempt that reaches the broker records one event. Each fail-closed denial that happens before the broker runs also records one event with the `block` decision. The `filter` field is `wanaku_credentials`. The `operation` field is `credential/discovery` or `credential/invocation`. The `target` field is the forward id and the `target_type` field is `forward`. A resolved or cached credential maps to the `allow` decision. A denied credential maps to the `block` decision. A failed resolution maps to the `error` decision. The event carries only non-secret metadata. See [Credential Brokerage](credential-brokerage.md).

Wanaku uses the HTTP `x-request-id` header as the request, correlation, and stream ID when the header is present. For MCP requests without this header, Wanaku uses the `x-request-id` tool argument or the JSON-RPC request ID. The tool argument also supplies the conversation ID. Administrative events use the HTTP `x-request-id` header. Actor and workload fields remain empty until a trusted identity source supplies these values.

## Configure audit storage

Add an `audit` section to `wanaku.yaml`:

```yaml
audit:
  max_records: 10000
  capture_payloads: false
  payload_max_bytes: 16384
  include_default_redaction_rules: true
  sensitive_fields:
    - private_value
  sensitive_json_pointers:
    - /params/arguments/customer/token
  credential_markers:
    - "credential="
  token_prefixes:
    - custom_
```

`max_records` sets the retention limit. The default is `10000`. When the store reaches the limit, Wanaku removes the oldest external record. If the store has no external records, Wanaku removes the oldest event. Startup uses the same order.

`capture_payloads` controls request payload capture. The default is `false`. Wanaku stores normalized metadata without a request or response body when capture is disabled.

`payload_max_bytes` sets the maximum serialized payload size. The default is `16384`. Wanaku replaces a payload that exceeds this limit with `[REDACTED]`.

`include_default_redaction_rules` controls the built-in redaction rules. The default is `true`. Set this value to `false` only when you must replace or disable the built-in rules.

`sensitive_fields` adds case-insensitive JSON field names. The built-in list contains `authorization`, `cookie`, `api_key`, `apikey`, `client_secret`, `password`, and `token`.

`sensitive_json_pointers` sets exact JSON Pointer paths that Wanaku redacts. The default list is empty.

`credential_markers` adds case-insensitive text markers. Wanaku matches each custom marker as a substring. The built-in rules match `bearer` and `basic`, each followed by a space, only at a non-alphanumeric boundary. The built-in rules match `client_secret=` as a substring.

`token_prefixes` adds case-insensitive token prefixes. Wanaku uses prefix matching for each custom value. The built-in rules match `sk-`, `ghp_`, `github_pat_`, and `xoxb-` prefixes. The built-in rules match a 20-character `AKIA` value. The built-in rules match an `eyJ` value that contains two periods.

Wanaku ignores empty custom rule entries. Custom lists extend the built-in rules when `include_default_redaction_rules` is `true`. Custom lists replace the built-in rules when this value is `false`. Empty custom lists disable field, marker, and prefix redaction only when this value is `false`. Review all replacement rules before you enable audit payload capture.

You can use these environment variables to override the YAML values:

- `WANAKU_AUDIT_MAX_RECORDS`
- `WANAKU_AUDIT_CAPTURE_PAYLOADS`
- `WANAKU_AUDIT_PAYLOAD_MAX_BYTES`

With the default settings, Wanaku removes authorization data, cookies, API keys, client secrets, passwords, tokens, and credential-shaped string values before it stores an event. Wanaku applies the configured redaction rules to event fields, structured attributes, and captured payloads. Redaction occurs before retention and file persistence.

Wanaku uses the same redaction engine for tool-call logs, retained interactions, and audit events. See [Redaction boundary](./redaction.md) for the full boundary and its limitations.

## Enable persistence

Audit persistence uses the configured Wanaku file persistence directory. Wanaku writes `audit-events.json` in that directory. Wanaku loads the file at startup.

With `WANAKU_PERSIST_BACKEND=redb`, Wanaku writes audit events to the embedded database `wanaku.redb` instead. Each commit adds only the new events and removes the events outside the retention. See [Embedded redb Persistence](../operate/persistence.md#embedded-redb-persistence).

Wanaku sends bounded snapshots to one background persistence worker. The worker keeps only the newest pending snapshot when events arrive faster than storage can write them. The worker writes each selected snapshot atomically. Wanaku flushes the final pending snapshot when the last audit-store handle closes.

When persistence is disabled, Wanaku keeps the bounded audit history in memory only.

Audit is an observation mechanism. An audit storage failure does not change or block the governance decision. Wanaku logs the storage error on the server. It returns only a fixed, content-free error through the health API. It increments the dropped-event count and reports degraded audit health.

The metrics snapshot reports audit persistence failures in `audit.storage_failures`. This metric uses no high-cardinality event fields.

## Query events

Use the management API to list events, get one event, inspect the schema version, or inspect store health. The list endpoint accepts time, namespace, actor, operation, target, decision, reason-code, correlation-ID, evaluator, and failure filters. It also accepts offset and limit pagination parameters.

The `failure` filter compares the `failure` attribute of evaluator events. Use `failure=true` to find evaluator failures. Do not use `decision=error`, because an evaluator failure has the decision `allow` or `block`.

To open one event in the Admin UI, use the address `/admin/#/audit?event=<event-id>`.

Wanaku does not provide cryptographic verification in schema version `1.0`. Issue #1970 tracks canonical encoding, hash chaining, signatures, checkpoints, and offline verification.

## Camel semantic audit ingestion

Wanaku can also store semantic audit records from Camel runtimes, such as the Wanaku Semantic Router (WSR). This endpoint is disabled by default. Read [Ingest Camel semantic audit records](../connect/semantic-audit-ingestion.md) for the envelope, the limits, and the deduplication rules.

## Next steps

- [Redaction boundary](redaction.md): read what Wanaku removes before it stores an event.
- [Ingest Camel semantic audit records](../connect/semantic-audit-ingestion.md): send external records to the audit store.
- [Management API](../reference/management-api.md): read the audit routes.

## MCP request timeline

Open a request event on the admin UI Audit page to see its timeline. The
timeline shows the most recent 100 matching retained events in sequence order.

Use `GET /api/v1/audit/events?correlation_id=<id>` to query the same evidence.
The API returns the newest event first. Sort the events by `sequence` in
ascending order to reconstruct the retained timeline. Use `offset` and `limit`
to page through the results. Use the correlation ID reported by Wanaku.
Wanaku generates a correlation ID for each MCP pipeline execution. Repeated
client request IDs and JSON-RPC IDs have separate execution timelines.

The `correlation_id` and `stream_id` identify the execution. The `request_id`
contains the inbound request ID when one is available. Otherwise it contains
the execution ID. The body can supply a separate `conversation_id`.
For a timeline, select events with `attributes.execution_correlated` set to
`true`. Events from earlier versions can use a client-supplied correlation ID.
`namespace`, `operation`, and `target` identify the action when those values
are available. For a resolved resource, `target` is the registered resource name.
Read `decision` and `reason_code` together with these
stage-specific attributes.

| Stage | Evidence |
| --- | --- |
| Action policy | `policy_decision` distinguishes `no_match`, `explicit_allow`, and `explicit_deny`. `enforcement_action` shows the action taken. `matched_rules` lists the rule ID and reason code for each match when there are matches. |
| Evaluator | `evaluator` identifies the selected evaluator when a trigger matches. `evaluation_status` distinguishes `not_evaluated`, `no_match`, `evaluated`, and `error`. `schema_retries` counts schema correction attempts. `processor_outcome` contains the processor action, `error`, or null if the processor did not run. `effective_action` shows the action after enforcement posture applies. |
| Content integrity | `action` records the effect, such as `redact` or `block`. `findings` lists the rule and check that led to the action. |
| Routing | Events have category `routing`. `destination_kind` is `mcp_forward`, `wasm`, `local_prompt`, or `unresolved` for terminal rejections before dispatch. `upstream_id` contains the registered forward ID for remote dispatch. `duration_ms` measures routing and dispatch time. `dispatch_succeeded` indicates a result. `upstream_failure` or `local_dispatch_failure` includes `error_category`. The category is a host error kind or `application_error` for MCP tool results with `isError: true`. `routing_rejected` identifies failures during dispatch preparation. Its error categories include `missing_target`, `target_not_found`, `unsupported_target_type`, `missing_forward_provenance`, `registry_unavailable`, `forward_unavailable`, `invoker_unavailable`, `forward_preflight_failed`, and `invalid_arguments`. |

Routing events record dispatch before response integrity checks.
A request can stop before routing. Review earlier decision events for that
request. Retention and audit configuration control which events are available.

Routing evidence contains no request or response payload, credential headers,
upstream addresses, or raw error messages. The audit store redacts resource
targets that contain URI parameters, fragments, or user information. It applies its
configured redaction rules to evidence strings and attributes. Optional
decision payload capture uses the audit store's separate capture and redaction
settings.
