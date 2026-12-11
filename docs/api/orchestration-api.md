# Orchestration API

All endpoints are under `/api/v1`.

## Authentication

Interactive users may use the existing 24-hour JWT. Automation should use an API key:

```http
Authorization: Bearer chaos_sk_<secret>
```

An administrator creates a key with `POST /api/v1/auth/api-keys`. The complete secret is returned once; Chaos stores only a SHA-256 hash. The default key is read/validate/simulate/plan only. Add `orchestration:publish` only for a controlled deployment agent.

## Safe workflow

1. `GET /api/v1/orchestration/capabilities`
2. `POST /api/v1/orchestration/validate` with the document.
3. `POST /api/v1/orchestration/plan` with `{ "document": <document>, "allow_degraded_groups": false }`.
4. `POST /api/v1/orchestration/simulate` with `{ "document": <document>, "probe": { "domain": "example.com" } }`.

   The `document` value must carry the graph. `{}` — bare or wrapped, e.g.
   `{"document":{}}` — is rejected with `400 empty_document` on all four
   endpoints, and so is a graph key that is present but empty
   (`{"nodes":[]}`, `{"edges":[]}`, `{"document":{"nodes":[]}}`): an empty body
   normalizes into the start/end/direct skeleton, and publishing that would
   silently route everything direct.

   `probe` must be an object; anything else is `400 invalid_probe`. Sending it
   alongside a bare graph (`{"nodes":[…],"probe":{…}}`) is supported and behaves
   identically to the wrapped form. `allow_degraded_groups` likewise works in the
   bare shape on `plan`.

   Documents older than the server's schema are migrated up. A document that
   declares a **newer** `version` is rejected with `400 unsupported_version`
   instead of being migrated down and judged by older rules.
5. Save a draft with `PUT /api/v1/orchestration` (administrator only).
6. Publish only after inspecting the plan. Publishing also applies the runtime and rolls back on failed dataplane verification.

`plan` expands node, subscription and nested-group sources and reports member health, redundancy, dead-only groups, and the effective fallback. A group with zero known healthy members is rejected during publish. A group with one healthy member is publishable but reported as degraded.

## Limits

| limit | value | error |
| --- | --- | --- |
| nodes | 500 | `413 document_too_large` |
| edges | 1500 | `413 document_too_large` |
| sources + hops | 10000 | `413 document_too_large` |
| id length | 128 | `413 document_too_large` |
| matcher pattern | 4096 | `413 document_too_large` |
| matchers per rule | 16 | `413 document_too_large` |

A malformed JSON body is rejected by the transport with `400` and a `text/plain`
body; every body that parses gets the JSON `{"error":{"code","message"}}`
envelope.

## API key administration

```bash
curl -X POST http://host:2030/api/v1/auth/api-keys \
  -H "Authorization: Bearer <admin-jwt>" -H 'Content-Type: application/json' \
  -d '{"name":"orchestration-agent"}'
curl http://host:2030/api/v1/auth/api-keys -H "Authorization: Bearer <admin-jwt>"
curl -X DELETE http://host:2030/api/v1/auth/api-keys/<id> -H "Authorization: Bearer <admin-jwt>"
```

## External orchestration examples

```bash
curl http://host:2030/api/v1/orchestration/capabilities -H "Authorization: Bearer $CHAOS_API_KEY"
curl -X POST http://host:2030/api/v1/orchestration/validate \
  -H "Authorization: Bearer $CHAOS_API_KEY" -H 'Content-Type: application/json' --data @document.json
curl -X POST http://host:2030/api/v1/orchestration/plan \
  -H "Authorization: Bearer $CHAOS_API_KEY" -H 'Content-Type: application/json' \
  -d @plan.json   # {"document": <document>, "allow_degraded_groups": false}
```

The existing `/orchestration`, `/orchestration/validate`, `/orchestration/simulate`, and `/orchestration/publish` routes remain compatible. API keys are accepted there with the corresponding scope; publish still requires an administrator-owned key and the explicit publish scope.
