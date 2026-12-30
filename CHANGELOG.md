# Changelog

All notable user-facing changes should be recorded here.

## Unreleased

## 3.0.0 - 2026-12-30

### Breaking changes

- `credible.toml` `file` entries and `pcl verify` paths must be project-root-relative. Bare names in `credible.toml` fail at config load. Paths without their directory fail and list where the contract was built. New error codes: `build.ambiguous_contract`, `build.artifact_target_mismatch`, and `build.source_hash_mismatch`.
- Security: login envelopes (`pcl auth ensure`, `pcl auth refresh`, `pcl auth login --no-wait`, and the JSONL `auth.login_instructions` event) no longer include `data.device_secret`, and `data.poll_command` no longer carries `--device-secret`. The pending secret is stored in an owner-only (`0600`) file in the config directory and `pcl auth poll` reads it from there; the file is removed after a successful claim, a terminal session failure, or `pcl auth logout`. `poll_command` names `--config-dir` when one was given. `pcl auth poll --device-secret` is still accepted (hidden) so poll commands printed by earlier versions keep working. Device login requires `POST /api/v1/cli/auth/status`. If polling returns `auth.secure_polling_unsupported`, ask the platform operator to upgrade the server, then start a new login on the same platform.
- Security: `pcl releases calldata remove --broadcast` and `pcl protocol-manager --transfer-calldata|--accept-calldata --broadcast` rebuild the expected `StateOracle.batch` call before signing and sign only on `https://ethereum.phylax.systems` or `https://linea.phylax.systems` when `to` is that chain's active StateOracle. A manager handover must name exactly the contracts in the project's active releases on one environment. Any other platform, including a custom `-u`/`PCL_API_URL` host, and any other calldata fail before signing with `broadcast.calldata_refused` (not recoverable), whose `next_actions` give the manual route.
- Security: `pcl releases calldata deploy --broadcast` decodes every operation it signs, lists it at approval, and refuses with `broadcast.calldata_refused` when the list cannot be shown or does not match the reviewed release.

### Added

- `pcl apply` and `pcl deploy` send each assertion's `compilerInput` (solc standard JSON) and `compilerSourcePath` with release previews and creates, so the platform can verify the bytecode. No new flag is needed and older platforms ignore both fields. The input is the original solc input of the compiler job that built the artifact in the regular project build: its language and settings unchanged (including `outputSelection`, `modelChecker` and `viaIR`), with only the sources the artifact was compiled from, including those found through include paths. Foundry's local `basePath`, `includePaths` and `allowPaths` are left out. When the release build compiles, Foundry keeps that job's full build info, including the input, in the project's `build-info` directory. A freshly compiled artifact uses that job, and a cached artifact uses the full build info retained for it. A cached artifact whose build info has no input (built by `pcl build`, `forge build` or PCL 1.8.0) is handled differently: PCL compiles the whole project once per command in memory, and that private build supplies both the artifact and its job for each assertion whose retained build info has no input. Assertions whose jobs were compiled or retained with full build info still use that job. The private build leaves the project's cache, artifacts and build info untouched. The regular Foundry build still needs a writable cache index. Projects that still lack retained job input therefore pay one extra project compile on every release until a release compiles the affected files again. Before sending, PCL recompiles the input with nothing else readable and requires the same bytecode. Otherwise the release fails with `build.failed` and the reason. The payload is larger, since it carries those sources next to `flattenedSource`. Hosted preview and create run on Vercel Functions, which reject request bodies above 4.5 MB. PCL measures the serialized release body and refuses one larger than 4,400,000 bytes with `apply.release_body_too_large`, reporting the size, the limit, and the largest assertion entries. The limit applies to every platform, including custom `-u`/`PCL_API_URL` hosts; set `PCL_RELEASE_BODY_MAX_BYTES` to a byte count to change it for a platform that accepts larger bodies, such as a local devstack. `pcl releases preview/create --body-template` lists both fields; `--body-file` and raw API calls send them only if the body contains them.
- Regenerated the API client from credible-layer-dapp revision `33378ec06ce680baafba8ba20d5b65a7cc3916b7` (OpenAPI 27.3.0). It adds the two release fields and these raw API operations: `apiTokens.create`, `apiTokens.list`, `apiTokens.current`, `apiTokens.revoke`, `cli.auth.statusPost`, `getAuditLogNotifications`, `updateAuditLogNotification`, `deleteAuditLogNotification` and `indexerProgress`. Public invalidation exports still accept an older platform's incident `id` and free-form `title`.

### Fixed

- `pcl apply` and `pcl deploy` now release, and `pcl verify` now checks, the artifact compiled from the configured file rather than one matched by contract name alone.
- Flattening now reads the source bytes that matched the artifact hashes, so a file that changes and is restored while flattening cannot change the uploaded source.
- `pcl deploy` refuses to check, sign or confirm a release whose contents do not match the payload built from `credible.toml`. The platform's preview, and the created or resumed release's stored snapshot, must list the same contract labels, addresses and names and the same assertion files and constructor args. Every release detail deploy reads, including each one polled for checks, must have `id`, `projectId` and `environment` equal to the release, project and `credible.toml` environment, and its snapshot must still match. A created release's response must repeat the previewed diff exactly, including removals, previous assertion ids and change types. Otherwise deploy stops with `deploy.release_intent_mismatch` and points at `pcl releases show` and `pcl releases list`. If a matching inactive release's detail is no longer inactive, deploy reads the release list once more and stops with `deploy.unexpected_response` if it is still stale. Assertion ids are still assigned by the platform and are not checked against the locally built bytecode. If the platform's confirmation names a different release than the one deployed, `deploy.confirmed_release_mismatch` (not recoverable) names both releases and keeps the transaction hash and deploy data. A confirmation without a string `releaseId` is `deploy.confirmation_unverified`, also not recoverable and with the transaction hash and deploy data.
- Security: request history no longer keeps invitation tokens. PCL redacts them before it records a request, the first `pcl requests list` after upgrading removes tokens an older `requests.jsonl` already holds and rewrites it as `0600`, and new logs are created owner-only. `pcl requests clear` deletes the whole history.
- The release plan shows each changed assertion's adopter, current and previous assertion ids, and full constructor arguments. Text that is not plain is printed as a quoted escape, so control or bidi characters cannot redraw the plan.
- Each release publishes a `SHA256SUMS` manifest for its archives, and the Homebrew formula takes its hashes from that verified manifest, so a release can no longer ship empty formula hashes.

## 2.0.1 - 2026-11-26

### Fixed

- `pcl test` accepts assertion execution up to 3,000,000 gas instead of 300,000 by updating its pinned Phoundry revision. The active network budget remains operator-configured; this local test cap does not establish production protection.

## 2.0.0 - 2026-11-26

### Breaking changes

- Removed `pcl deployments`, including project deployment listing and `--confirm`. Inspect releases with `pcl releases list` and `pcl releases show`. Confirm a release deployment with `pcl releases deploy`.
- Removed `pcl assertions --remove-info` and `--remove-calldata`. Assertion listing, detail, registered lookup, and adopter lookup remain.
- Removed `pcl contracts --remove-calldata` and the `--aa-address`, `--assertion-id`, `--network`, and `--environment` options that existed only for adopter-removal calldata. Contract listing and detail remain. Use `pcl releases calldata remove` for release removal calldata and `pcl releases remove` to confirm removal.
- Regenerated the API client from credible-layer-dapp revision `e87c2ae3c57028fcf40e0866b5ddea832812d1ca` (OpenAPI 24.0.0), which removes those endpoints.

## 1.9.0 - 2026-10-23

### Breaking changes

- Removed manual contract assignment: `pcl contracts --assign-project`, `--unassigned`, and `--remove`, along with their dedicated body and manager flags. Project membership now follows active releases; use `pcl releases create`, `preview`, and `deploy`. Contract listing/detail, release removal, release removal calldata, and generic raw API debugging remain supported.

### Fixed

- Regeneration supports OpenAPI 22.0.0 operation IDs and fails explicitly if required typed methods disappear. Existing `pcl incidents` commands and exports use the API's invalidation routes. Raw API scripts must use the new operation IDs and `/invalidations` routes; JSON responses retain the server's invalidation field names. The unsupported `--dev-mode` filter returns a local error with migration guidance.

## 1.8.1 - 2026-10-02

### Fixed

- Broadcasting no longer fails on a brief `assertions are unavailable` refusal. The transaction is signed once and resubmitted byte for byte, so a retry is deduplicated by hash rather than becoming a second transaction on the same nonce. `--with-credible-rpc` waits out a Credible RPC's full alignment window; without it an unavailable endpoint still gets a short retry. If the retries run out, `onchain.assertions_unavailable` means nothing was submitted, while `onchain.tx_submission_unconfirmed` carries the signed hash to check first.

## 1.7.0 - 2026-07-29

### Added

- `pcl deploy` warns when the assertions it is about to release use the V2 spec but the target does not support it (the `app.phylax.systems` platform, or a Linea chain). The warning names the files and the V2 triggers/precompiles found in them, prints before the protocol-manager step and again at the end, and appears in `--json` output as `data.warnings`. It never blocks a deploy.
- `pcl auth login` warns when logging in to `app.phylax.systems` that the platform runs the V1 assertion spec and assertions must not be written against V2. Machine output carries it as a `warnings` array on the login envelope.

## 1.6.0 - 2026-07-21

### Breaking changes

- Removed TOON output entirely: the `--toon` flag, the `--format toon` alias, and the TOON envelope renderer are gone. `--json` is the only machine output mode; agent guidance, manifest examples, and `next_actions` hints now use `--json`.

## 1.5.0 - 2026-05-29

### Breaking changes

- Removed the top-level `pcl transfers` command. Use the per-project workflow commands instead.
- Removed the hidden legacy `--format json` / `--format toon` parser aliases. Use `--json` or `--toon` directly.

### Added

- Routed projects, releases, incidents, and outer workflows through generated OpenAPI operations instead of hand-built request paths, so workflow definitions stay tied to operation IDs.
- Split per-surface workflow modules (incidents, projects, releases, access, integrations, protocol-manager, events, search, and related surfaces) so adding a new API-backed workflow now has an obvious file and pattern.
- Added a build-time OpenAPI spec transform that prunes the generated client surface before progenitor runs.

### Changed

- Improved default human-mode CLI output without changing the `--toon` / `--json` machine contracts; help, parse, auth, workflow, and destructive-command output now stay mode-aware.
- Split the raw `pcl api` command internals by concern (list, inspect, call, coverage, manifest) and refactored CLI output contracts and workflow subcommands on top of the human-output work.
- Refactored workflow/action metadata into clearer contract definitions, keeping schema and manifest output aligned with top-level workflow commands.
- Preserved structured `ErrorResponse` / `UnexpectedResponse` payloads from the generated client in `apply` preview, release, and download paths instead of stringifying errors.

### Removed

- Removed stale raw API aliases, the old manual workflow request constructors, and workflow surface that no longer belongs in the product path.

## 1.4.4 - 2026-05-12

- Fixed expired-auth recovery guidance so human output recommends `pcl auth refresh` before forcing a new login, while TOON/JSON next actions keep their explicit output modes.
- Moved shared envelope rendering into a top-level output module and made `apply`, `download`, and `verify` honor `--toon`/`--json` envelopes consistently.
- Added preferred subcommand forms for the highest-traffic workflow groups: `pcl projects ...`, `pcl access ...`, and `pcl releases ...`, while keeping legacy flag forms working.
- Kept root help clap-native while ordering common workflow commands first, and documented `pcl build`/`pcl test` as human pass-through developer commands in machine modes.

## 1.4.3 - 2026-05-10

- Made default CLI output human-first across command surfaces, including auth, config, workflow, schema, API discovery, dry-run, export, job, artifact, request log, collection, incident, and raw API response views.
- Added `--toon` as the compact agent-readable output mode while preserving `--json` and hidden legacy `--format` compatibility.
- Updated agent-facing docs and smoke checks to use `--toon`.

## 1.4.2 - 2026-05-09

- Updated Credible SDK assertion dependencies to the latest 1.4 assertion runtime graph.
- Fixed CI private dependency handling for the reusable Rust workflow and documented the remaining upstream-pinned advisory exceptions.

## 1.4.1 - 2026-05-08

- Added `pcl apply --dry-run` to build and verify release payloads from `credible.toml` without calling the API.
- Fixed full-feature release builds for local assertion verification.
- Reduced dependency advisory exposure by replacing the `vergen-gix` build dependency and refreshing patched transitive dependencies.

## 1.4.0 - 2026-05-06

- Added agent-oriented CLI discovery, schemas, JSON/TOON envelopes, resumable jobs, and artifact surfaces.
- Added first-class platform workflow commands for common project, assertion, incident, account, release, deployment, access, integration, protocol-manager, transfer, event, and search operations.
- Added formatted generated dApp API client output for reviewable OpenAPI regeneration diffs.
- Added repository-local CI, advisory audit, contributor, and security documentation.
