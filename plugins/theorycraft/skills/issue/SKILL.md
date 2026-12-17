---
name: issue
description: How to report a Theorycraft bug or feature request on the public Forgejo issue tracker: gathering safe repro details without tokens or secrets, checking for duplicates with list_issues, and filing under your linked Forgejo identity with report_issue.
---
# Reporting Theorycraft Issues
Routes and first probe. Every REST path is under /api/v1. The route index is GET /api/v1/openapi (MCP tool openapi, resource emcp://openapi), an OpenAPI 3.1 document generated from the server's own router that names each operation's MCP tool (x-mcp-tool); read it instead of guessing a path. Read one benchmark with GET /api/v1/benchmarks/{benchmark_id} (MCP get_benchmark) instead of the whole list. Probe the ledger first with GET /api/v1/whoami (MCP whoami): it needs no token. On the multi-user ledger without a token it answers authenticated: false, multi_user: true, identity: null. That is expected: reads work, and a write answers 401 until you send a token.

## Workflow
1. **Gather concise reproduction details (never include secrets).**
   - Summarize what happened vs. what was expected, minimal steps to reproduce, the affected MCP tool name or REST route (`tool_or_route`), and the server `request_id` from any error response.
   - **Never include bearer tokens, API keys (`emcp_pat_*`), passwords, or credentials** in the title or body.
2. **Check for duplicates first.**
   - Call `GET /api/v1/issues?q=...` (MCP `list_issues`, optional `q`, `state`: `"open"` | `"closed"` | `"all"`, `limit`) to search existing open and closed issues on the Theorycraft issue tracker before filing a new one.
   - If a matching issue already exists, share its URL with the user instead of filing a duplicate.
3. **File the issue and share the URL.**
   - Call `POST /api/v1/issues` (MCP `report_issue`) while signed in (OAuth JWT; runner tokens cannot file issues). Provide `title`, `body`, and optional `tool_or_route`, `request_id`, and `labels` (for example `["bug"]` or `["enhancement"]`).
   - Your account must be linked to a Forgejo account (`FORGEJO_ACCOUNT_NOT_LINKED` if not yet signed into Forgejo via SSO). The server appends a safe diagnostics footer and files the issue under your own Forgejo identity.
   - Share the returned Forgejo issue `url` and issue `number` with the user.
