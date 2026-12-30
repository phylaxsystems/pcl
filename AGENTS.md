# PCL Agent Instructions

This repository ships a CLI-first interface for agents. Do not rely on MCP, browser flows, or scraped help text when the CLI can provide a structured contract.

## Start Here

Run these first:

```bash
pcl --json --llms
pcl doctor --json
pcl auth ensure --json
pcl whoami --json
pcl workflows --json
pcl schema list --json
pcl api manifest --json
```

When changing this repository, run `make ci` before handing work back. It sets `PCL_AUTH_NO_BROWSER=1` for tests so auth flows do not open a browser, and it runs `make agent-smoke` to verify the documented agent discovery path.

Use JSON as the machine interface. Default CLI output is optimized for humans, so agent examples must pass `--json`.

`pcl build` and `pcl test` are developer pass-through commands. Use human mode for their native Phorge/Foundry output. In machine mode they return a structured unsupported-pass-through error; use `pcl verify --json` and `pcl apply --dry-run --json` for structured assertion workflows.

## Output Contract

Every agent-facing command should be treated as an envelope. With `--json` this is shaped like:

```json
{
  "status": "ok",
  "data": {},
  "next_actions": [],
  "schema_version": "pcl.envelope.v1",
  "pcl_version": "..."
}
```

Errors use the same shape with `status: "error"` and an `error` object. Do not parse prose diagnostics. Check `error.code`, `error.recoverable`, `error.http.status`, `error.request_id`, and `next_actions`.

Some commands add non-fatal warnings. On successful `pcl deploy` envelopes they appear in `data.warnings`; if deploy later fails, they appear in the top-level `warnings` array alongside `status: "error"`. `pcl auth login` also reports warnings in a top-level `warnings` array. Each entry has `code` and `message`. `assertion_spec.v2_unsupported` means the target platform or chain runs the V1 assertion spec, so V2 triggers and precompiles are not supported there.

Circuit breakers (`watchCumulativeInflow`/`watchCumulativeOutflow`) are the one V2 feature `pcl deploy` rejects on a V1-only target (the Linea platform, or chains 59144/59141) instead of warning about it, because a breaker deployed there would never trip. The rejection is `error.code: "deploy.circuit_breaker_unsupported"`; `error.files` lists each offending assertion file and its markers. `--dry-run` applies the same check when the target is known.

`pcl releases calldata remove --broadcast` and `pcl protocol-manager --transfer-calldata|--accept-calldata --broadcast` sign only when the platform is exactly `https://ethereum.phylax.systems` or `https://linea.phylax.systems`, `to` is that chain's active StateOracle, and the calldata is exactly the `StateOracle.batch` of the expected calls. For a manager handover, the expected calls name exactly the contracts in the project's active releases, which must all sit on one environment, and `to` must be that environment's StateOracle; an active release with no contracts is ignored. It is refused when no active release has contracts, when the active release list fills its 100-release page, when a release detail's id or projectId is not the listed release and project, when a release detail no longer reports `active`, when the set of active release ids changes while those details are loading and still differs after one reload, or when production and staging both hold active contracts. When the transfer calldata itself is `mode: direct`, pcl still confirms that handover: it fetches a challenge for the current manager and one for the new manager, signs them with `--private-key` and `--new-manager-private-key`, and posts `nonce`, `signature`, `new_manager_nonce`, and `new_manager_signature` with `new_manager_address`. Each returned message must equal the transfer challenge rebuilt from the canonical project id, both managers, the project chain, and that response's nonce and expiry; a mismatch is refused before that wallet signs. Anything else fails before the confirm prompt and wallet signing with `error.code: "broadcast.calldata_refused"` and `recoverable: false`. Its `next_actions` give the manual route: fetch the calldata without `--broadcast`, review it and sign `{to, data}` with an external wallet, then run the confirm-only command with the landed hash (`pcl releases remove <project> <release-id> --field txHash=<hash>`, or `pcl protocol-manager --project <ref> --confirm-transfer --field mode=onchain ...` for a manager handover). Use that route for a handover pending on a platform pcl refuses. It does not finish a handover or removal pending on a retired StateOracle: the platform builds and verifies only against its current active StateOracle, so that needs platform support for the retired oracle. Likewise, neither pcl nor the manual route can finish a handover pending on a contract set that is no longer the project's active release set, because the platform builds and verifies the handover against the current active set; that also needs platform support.

`pcl releases calldata deploy --broadcast` refuses to sign when the operation list cannot be shown or does not match the reviewed release. That refusal is also `error.code: "broadcast.calldata_refused"` with `recoverable: false`. Its `next_actions` give the deploy manual route: fetch `pcl releases calldata deploy <project> <release> --signer-address <external-wallet-address> --json` without `--broadcast`, review it, sign `{to: stateOracleAddress, data: StateOracle.batch(calldata)}` with that external wallet, then run `pcl releases deploy <project> <release> --field mode=transaction --field txHash=<hash> --json`. The platform builds the deploy calldata for `--signer-address`, so that address must be the external wallet that will sign.

Output mode rules:

- default: human-readable output for people
- JSON: `--json`
- JSONL exception: fresh `pcl auth login --json` streams events and marks the final event with `terminal: true`

Fresh `pcl auth login --json` emits JSONL progress events: first `event: auth.login_instructions`, then a terminal envelope with `terminal: true`. Treat only the terminal event as the final login result. Existing valid auth still returns a single JSON envelope.

## Discovery Order

Prefer the surfaces in this order:

1. `pcl --json --llms` or `pcl llms --json` for the current agent guide.
2. `pcl workflows --json` for task recipes.
3. `pcl schema list --json` and `pcl schema get <workflow> --action <action> --json` for workflow action contracts.
4. Top-level workflow commands like `pcl incidents`, `pcl projects`, `pcl assertions`, `pcl account`, `pcl releases`, and `pcl protocol-manager`.
5. `pcl api list`, `pcl api inspect`, `pcl api call`, and `pcl api coverage` only for debugging, API parity checks, internal/service endpoints, or endpoints without `workflow_alternatives`.

## Safe Execution

For mutations:

```bash
pcl <workflow> --body-template
pcl <workflow> --body-file body.json
```

Use typed flags first. Use `--field key=value` for simple payload fields. Use `--body-file` for nested payloads. Use `--body-template` before nested mutation payloads. Avoid constructing opaque inline JSON unless the command has no typed surface yet.

## Raw API Calls

Raw calls are not the normal product path. Use them for debugging, API parity checks, service/internal endpoint investigation, browser-session bridge investigation, or new endpoint exploration before promotion to a workflow. If `pcl api list` or `pcl api inspect` returns `workflow_alternatives`, use the advertised workflow command instead of `pcl api call`.

Both query forms are valid:

```bash
pcl api call get '/views/public/invalidations?limit=5' --allow-unauthenticated --json
pcl api call get /views/public/invalidations --query limit=5 --allow-unauthenticated --json
```

For simple raw request bodies, `pcl api call` accepts repeated `--field key=value` and merges those fields into a JSON object, matching workflow command behavior. Use `--body-file` for nested payloads.

Use `pcl api inspect <operation-id> --json` before calling unfamiliar endpoints. Inspect includes `workflow_alternatives`, `raw_api_use`, auth metadata, and required header placeholders; preserve required `--header` values in generated examples. For required request bodies, inspect the operation and prefer `--body-file`.

Raw API calls persist `operation_id` in request history when the live OpenAPI manifest can resolve the method/path. After exploratory testing, run:

```bash
pcl api coverage --json
pcl api coverage --markdown api-coverage.md --json
```

Use `no_hit`, `no_2xx`, `write_no_2xx`, and `unmatched_records` to decide what still needs manual reconciliation.

## Long Jobs And Artifacts

For investigations, prefer JSONL exports and local job records:

```bash
pcl export incidents --project-id <project-id> --environment production --out incidents.jsonl --errors errors.jsonl --checkpoint checkpoint.json --resume --continue-on-error --json
pcl jobs list --json
pcl jobs status <job-id> --json
pcl jobs resume <job-id> --json
pcl artifacts list --json
```

Export commands record `job_id`, `resume_command`, checkpoint path, output path, and error path. Use those fields instead of rebuilding pagination state manually.

## Auth And Public Endpoints

Use:

```bash
pcl auth status --json
pcl auth ensure --json
pcl whoami --json
```

Do not treat a stored token as valid unless `token_valid` is true and `expired` is false. `pcl doctor --json` also checks whether the target API advertises CLI login, refresh, and remote logout/revocation endpoints. Public endpoints should be called with `--allow-unauthenticated` when using raw `pcl api call`.

Use `pcl auth ensure --json` before long workflows. It returns `status: ok` when auth is usable, or one `status: action_required` envelope with `device_url`, `code`, `session_id`, `expires_at`, and `poll_command` when user login is needed. The device secret is kept in an owner-only file and is not part of that envelope. Run `poll_command` until it returns `status: ok` or `status: error`.

Device login requires `POST /api/v1/cli/auth/status`. If polling returns `auth.secure_polling_unsupported`, the platform operator must upgrade the server before a new login can complete on that platform.

`expires_soon: true` means the access token has five minutes or less remaining. `pcl auth refresh --json` is safe to call and rotates the stored CLI refresh token when available; if the refresh token is missing or rejected, it returns the same login challenge shape. `pcl auth login --no-wait --json` also returns a single challenge envelope. Use `pcl auth login --json` only when you specifically want the JSONL streaming login contract. `pcl auth logout` attempts remote logout first, then clears local credentials; use `pcl auth logout --local` only when you explicitly want local cleanup.

Auth commands use `--auth-url`/`PCL_AUTH_URL` when set, otherwise they follow `PCL_API_URL` before falling back to the production app URL.

## Provenance

When reporting results, preserve:

- `request_id` from API errors or response metadata.
- Incident IDs, transaction hashes, trace IDs, project IDs, and artifact paths.
- The exact command used, especially for exports and mutations.

Use `pcl requests list --json` to recover recent request metadata. Invitation bearer tokens are redacted in that history. On Unix the log file itself is created mode `0600`. Do not treat `requests.jsonl` as safe to upload from CI. The first `pcl requests list` after upgrading removes invitation tokens stored in an older log and rewrites that file as `0600`. A log with no stored tokens keeps its mode until PCL records its next request, which sets it to `0600`. A bind-mounted log keeps its old bytes until `pcl requests clear`. `pcl requests clear` deletes the whole history. Freed disk blocks are not wiped. A log that can be read but not written is still listed, with tokens redacted in the output, and the file is left unchanged.

## Shell Completions

Generate completions with:

```bash
pcl completions bash
pcl completions zsh
pcl completions fish
```

Use `--json` for completions only when a downstream installer expects the script inside a JSON envelope.
