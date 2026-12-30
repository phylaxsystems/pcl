use mockito::Matcher;
use std::{
    fs,
    process::Command,
};

fn write_valid_auth_config(config_dir: &std::path::Path) {
    fs::write(
        config_dir.join("config.toml"),
        r#"[auth]
access_token = "test-token"
refresh_token = "refresh-token"
expires_at = 4102444800
email = "agent@example.com"
"#,
    )
    .expect("write test config");
}

/// Like [`write_valid_auth_config`], but records the platform that issued the
/// credentials so authenticated requests to that URL pass the
/// platform-boundary check.
///
/// `issuer_platform_url` under `[auth]` is the value that check reads — the
/// top-level `platform_url` only says which platform is remembered. A fixture for
/// "logged in to this platform" sets both, because that is what a real login
/// writes.
fn write_valid_auth_config_for_platform(config_dir: &std::path::Path, platform_url: &str) {
    let platform_url = platform_url.trim_end_matches('/');
    fs::write(
        config_dir.join("config.toml"),
        format!(
            r#"platform_url = "{platform_url}"

[auth]
access_token = "test-token"
refresh_token = "refresh-token"
expires_at = 4102444800
email = "agent@example.com"
issuer_platform_url = "{platform_url}"
"#
        ),
    )
    .expect("write test config");
}

fn run_pcl(config_dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_pcl"))
        .arg("--config-dir")
        .arg(config_dir)
        .arg("--json")
        .args(args)
        .output()
        .expect("run pcl")
}

fn assert_json_success(output: &std::process::Output, command: &str) -> serde_json::Value {
    assert!(
        output.status.success(),
        "{command} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "{command} wrote stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("json envelope")
}

fn assert_body_template_fields(
    config_dir: &std::path::Path,
    name: &str,
    args: &[&str],
    fields: &[&str],
) {
    let output = run_pcl(config_dir, args);
    let envelope = assert_json_success(&output, name);
    assert_eq!(envelope["status"], "ok", "{name}: {envelope}");
    assert_eq!(envelope["schema_version"], "pcl.envelope.v1", "{name}");
    assert!(
        envelope["next_actions"]
            .as_array()
            .is_some_and(|actions| !actions.is_empty()),
        "{name}: {envelope}"
    );
    for field in fields {
        assert!(
            envelope["data"].get(field).is_some(),
            "{name} missing template field {field}: {envelope}"
        );
    }
}

fn mock_incident_export_page(
    server: &mut mockito::Server,
    project_id: &str,
    page: &str,
    status: usize,
    request_id: &str,
    body: &str,
) -> mockito::Mock {
    server
        .mock(
            "GET",
            format!("/api/v1/views/projects/{project_id}/invalidations").as_str(),
        )
        .match_query(Matcher::AllOf(vec![
            Matcher::UrlEncoded("environment".into(), "production".into()),
            Matcher::UrlEncoded("page".into(), page.into()),
            Matcher::UrlEncoded("limit".into(), "2".into()),
        ]))
        .with_status(status)
        .with_header("content-type", "application/json")
        .with_header("x-request-id", request_id)
        .with_body(body)
        .expect(1)
        .create()
}

fn project_incidents_body(ids: &[&str], page: u64, limit: u64) -> String {
    serde_json::json!({
        "data": {
            "items": ids.iter().map(|id| serde_json::json!({
                "assertionAdopterId": "adopter-1",
                "assertionId": "assertion-1",
                "assertionTitle": null,
                "chainId": 1,
                "contractAddress": "0x0000000000000000000000000000000000000001",
                "contractName": null,
                "createdAt": "2026-01-01T00:00:00Z",
                "environment": "production",
                "invalidationId": id,
                "outcome": "prevented",
                "id": id,
                "tracesCompleted": 0,
                "tracesPending": 0,
                "transactionCount": 1,
                "windowStart": "2026-01-01T00:00:00Z",
            })).collect::<Vec<_>>(),
            "pagination": {
                "hasNext": false,
                "hasPrev": false,
                "limit": limit,
                "page": page,
                "total": ids.len(),
                "totalPages": 1,
            },
        },
        "_meta": {
            "fetchedAt": "2026-01-01T00:00:00Z",
            "sources": ["offchain"],
        },
    })
    .to_string()
}

#[test]
fn workflow_body_templates_cover_project_release_families() {
    let temp_dir = tempfile::tempdir().expect("create temp config dir");
    write_valid_auth_config(temp_dir.path());
    let api = "http://127.0.0.1:9";
    assert_body_template_fields(
        temp_dir.path(),
        "projects",
        &["projects", "--api-url", api, "create", "--body-template"],
        &["project_name", "chain_id"],
    );
    assert_body_template_fields(
        temp_dir.path(),
        "releases",
        &[
            "releases",
            "--api-url",
            api,
            "preview",
            "project-1",
            "--body-template",
        ],
        &["environment", "assertionsDir", "contracts"],
    );
    assert_body_template_fields(
        temp_dir.path(),
        "releases-deploy",
        &[
            "releases",
            "--api-url",
            api,
            "deploy",
            "project-1",
            "release-1",
            "--body-template",
        ],
        &["chainId", "txHash"],
    );
}

#[test]
fn workflow_body_templates_cover_access_manager_families() {
    let temp_dir = tempfile::tempdir().expect("create temp config dir");
    write_valid_auth_config(temp_dir.path());
    let api = "http://127.0.0.1:9";
    assert_body_template_fields(
        temp_dir.path(),
        "access",
        &[
            "access",
            "--api-url",
            api,
            "invite",
            "project-1",
            "--body-template",
        ],
        &["identifier", "identifier_type", "role"],
    );
    assert_body_template_fields(
        temp_dir.path(),
        "integrations",
        &[
            "integrations",
            "--api-url",
            api,
            "--project",
            "project-1",
            "--provider",
            "slack",
            "--configure",
            "--body-template",
        ],
        &["webhook_url", "enabled"],
    );
    assert_body_template_fields(
        temp_dir.path(),
        "protocol-manager",
        &[
            "protocol-manager",
            "--api-url",
            api,
            "--project",
            "project-1",
            "--set",
            "--body-template",
        ],
        &["address", "signature", "nonce"],
    );
}

#[test]
fn workflow_body_template_json_flag_emits_json_envelope() {
    let temp_dir = tempfile::tempdir().expect("create temp config dir");
    write_valid_auth_config(temp_dir.path());

    let output = Command::new(env!("CARGO_BIN_EXE_pcl"))
        .arg("--config-dir")
        .arg(temp_dir.path())
        .arg("--json")
        .args([
            "projects",
            "--api-url",
            "http://127.0.0.1:9",
            "create",
            "--body-template",
        ])
        .output()
        .expect("run pcl projects body-template");

    assert!(
        output.status.success(),
        "body template failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("utf-8 stdout");
    let envelope: serde_json::Value = serde_json::from_str(&stdout).expect("json envelope");
    assert_eq!(envelope["status"], "ok", "{envelope}");
    assert_eq!(envelope["schema_version"], "pcl.envelope.v1");
    assert!(stdout.contains("project_name"), "{stdout}");
}

#[test]
fn workflow_mutating_server_error_preserves_request_provenance() {
    let temp_dir = tempfile::tempdir().expect("create temp config dir");
    let mut server = mockito::Server::new();
    write_valid_auth_config_for_platform(temp_dir.path(), &server.url());
    let create = server
        .mock("POST", "/api/v1/projects")
        .match_header("authorization", "Bearer test-token")
        .match_header(
            "content-type",
            Matcher::Regex("application/json.*".to_string()),
        )
        .match_body(Matcher::Json(serde_json::json!({
            "project_name": "demo",
            "chain_id": 1
        })))
        .with_status(500)
        .with_header("content-type", "application/json")
        .with_header("x-request-id", "req-project-500")
        .with_body(r#"{"message":"created project but failed after commit"}"#)
        .expect(1)
        .create();

    let output = run_pcl(
        temp_dir.path(),
        &[
            "projects",
            "--api-url",
            &server.url(),
            "create",
            "--project-name",
            "demo",
            "--chain-id",
            "1",
        ],
    );

    assert!(
        !output.status.success(),
        "expected server error, got stdout:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stdout.is_empty(),
        "unexpected stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let envelope: serde_json::Value =
        serde_json::from_slice(&output.stderr).expect("json error envelope");
    assert_eq!(envelope["status"], "error");
    assert_eq!(envelope["error"]["code"], "api.server_error");
    assert_eq!(envelope["error"]["http"]["method"], "POST");
    assert_eq!(envelope["error"]["http"]["path"], "/projects");
    assert_eq!(envelope["error"]["http"]["status"], 500);
    assert_eq!(envelope["error"]["http"]["request_id"], "req-project-500");
    assert_eq!(envelope["error"]["request_id"], "req-project-500");
    assert_eq!(envelope["request_id"], "req-project-500");
    assert_eq!(envelope["outcome_ambiguous"], true);
    assert_eq!(envelope["error"]["mutation"]["side_effecting"], true);
    assert_eq!(envelope["error"]["mutation"]["outcome_ambiguous"], true);
    assert!(
        envelope["suggested_next_actions"]
            .as_array()
            .is_some_and(|actions| actions.iter().any(|action| action == "reconcile_mutation")),
        "{envelope}"
    );
    assert!(
        envelope["next_actions"].as_array().is_some_and(|actions| {
            actions.iter().any(|action| {
                action
                    .as_str()
                    .is_some_and(|value| value.contains("Do not retry immediately"))
            })
        }),
        "{envelope}"
    );
    create.assert();
}

#[test]
fn export_incidents_cli_writes_checkpoint_errors_and_resume_command() {
    let temp_dir = tempfile::tempdir().expect("create temp config dir");
    let mut server = mockito::Server::new();
    let project_id = "11111111-1111-4111-8111-111111111111";
    let page_1 = mock_incident_export_page(
        &mut server,
        project_id,
        "1",
        200,
        "req-export-1",
        &project_incidents_body(&["i1", "i2"], 1, 2),
    );
    let page_2 = mock_incident_export_page(
        &mut server,
        project_id,
        "2",
        500,
        "req-export-500",
        r#"{"error":"temporary page failure"}"#,
    );
    let page_3 = mock_incident_export_page(
        &mut server,
        project_id,
        "3",
        200,
        "req-export-3",
        &project_incidents_body(&["i3"], 3, 2),
    );

    let out = temp_dir.path().join("incidents.jsonl");
    let errors = temp_dir.path().join("errors.jsonl");
    let checkpoint = temp_dir.path().join("checkpoint.json");
    let output = Command::new(env!("CARGO_BIN_EXE_pcl"))
        .arg("--config-dir")
        .arg(temp_dir.path())
        .arg("--json")
        .args([
            "export",
            "incidents",
            "--api-url",
            &server.url(),
            "--allow-unauthenticated",
            "--project-id",
            project_id,
            "--environment",
            "production",
            "--limit",
            "2",
            "--max-pages",
            "3",
            "--max-retries",
            "0",
            "--continue-on-error",
            "--out",
        ])
        .arg(&out)
        .arg("--errors")
        .arg(&errors)
        .arg("--checkpoint")
        .arg(&checkpoint)
        .output()
        .expect("run pcl export incidents");

    let envelope = assert_json_success(&output, "pcl export incidents");
    assert_eq!(envelope["data"]["pages_fetched"], 2);
    assert_eq!(envelope["data"]["incidents_written"], 3);
    assert_eq!(envelope["data"]["errors_written"], 1);
    assert!(
        envelope["data"]["resume_command"]
            .as_str()
            .is_some_and(|command| {
                command.contains("pcl export incidents")
                    && command.contains("--resume")
                    && command.contains("--continue-on-error")
            }),
        "{envelope}"
    );

    let out_lines = fs::read_to_string(&out).expect("read export output");
    assert!(
        out_lines.contains(r#""invalidationId":"i1""#),
        "{out_lines}"
    );
    assert!(
        out_lines.contains(r#""invalidationId":"i2""#),
        "{out_lines}"
    );
    assert!(
        out_lines.contains(r#""invalidationId":"i3""#),
        "{out_lines}"
    );

    let error_lines = fs::read_to_string(&errors).expect("read export errors");
    assert!(error_lines.contains(r#""page":2"#), "{error_lines}");
    assert!(error_lines.contains(r#""status":500"#), "{error_lines}");
    assert!(error_lines.contains("req-export-500"), "{error_lines}");

    let checkpoint: serde_json::Value =
        serde_json::from_slice(&fs::read(&checkpoint).expect("read checkpoint"))
            .expect("checkpoint json");
    assert_eq!(checkpoint["next_page"], 4);
    assert_eq!(checkpoint["items_written"], 3);

    page_1.assert();
    page_2.assert();
    page_3.assert();
}

#[test]
fn contract_views_keep_envelopes_and_detail_guidance() {
    let config_dir = tempfile::tempdir().expect("config dir");
    let mut server = mockito::Server::new();
    write_valid_auth_config_for_platform(config_dir.path(), &server.url());
    let project = "11111111-1111-4111-8111-111111111111";
    let body = serde_json::json!({"data": {"contracts": [{"adopterId": "adopter-1"}]}});
    for (suffix, detail) in [("", false), ("/adopter-1", true)] {
        let path = format!("/api/v1/views/projects/{project}/contracts{suffix}");
        let request = server
            .mock("GET", path.as_str())
            .match_header("authorization", "Bearer test-token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body.to_string())
            .expect(1)
            .create();
        let url = server.url();
        let mut args = vec!["contracts", "--api-url", &url, "--project", project];
        if detail {
            args.extend(["--adopter-id", "adopter-1"]);
        }
        let envelope = assert_json_success(&run_pcl(config_dir.path(), &args), "contracts");
        assert_eq!(envelope["status"], "ok");
        assert_eq!(envelope["schema_version"], "pcl.envelope.v1");
        assert_eq!(envelope["data"], body);
        let expected = if detail {
            format!("pcl contracts --project {project}")
        } else {
            format!("pcl contracts --project {project} --adopter-id adopter-1")
        };
        assert_eq!(
            envelope["next_actions"],
            serde_json::json!([format!("{expected} --json")])
        );
        request.assert();
    }
}

fn assert_local_parse_error(config_dir: &std::path::Path, args: &[&str], code: &str) {
    let output = run_pcl(config_dir, args);
    assert!(
        !output.status.success(),
        "{args:?} succeeded:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let envelope: serde_json::Value =
        serde_json::from_slice(&output.stderr).unwrap_or_else(|error| {
            panic!(
                "{args:?} did not return JSON ({error}):\n{}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
    assert_eq!(envelope["error"]["code"], code, "{args:?}: {envelope}");
}

#[test]
fn retired_commands_fail_before_any_request() {
    let config_dir = tempfile::tempdir().expect("config dir");
    let mut server = mockito::Server::new();
    let unexpected_get = server.mock("GET", mockito::Matcher::Any).expect(0).create();
    let unexpected_post = server
        .mock("POST", mockito::Matcher::Any)
        .expect(0)
        .create();
    // Requests would reach the mock: the config's platform URL is the server.
    write_valid_auth_config_for_platform(config_dir.path(), &server.url());
    let rejected: &[(&str, &[&str])] = &[
        ("cli.invalid_subcommand", &["deployments", "--project", "p"]),
        (
            "cli.invalid_subcommand",
            &["deployments", "--project", "p", "--confirm"],
        ),
        (
            "cli.unknown_argument",
            &["assertions", "--project-id", "p", "--remove-info"],
        ),
        (
            "cli.unknown_argument",
            &["assertions", "--project-id", "p", "--remove-calldata"],
        ),
        (
            "cli.unknown_argument",
            &["contracts", "--project", "p", "--remove-calldata"],
        ),
        (
            "cli.unknown_argument",
            &["contracts", "--project", "p", "--aa-address", "0xabc"],
        ),
        (
            "cli.unknown_argument",
            &["contracts", "--project", "p", "--assertion-id", "a"],
        ),
        (
            "cli.unknown_argument",
            &["contracts", "--project", "p", "--assertion-ids", "a"],
        ),
        (
            "cli.unknown_argument",
            &["contracts", "--project", "p", "--network", "1"],
        ),
        (
            "cli.unknown_argument",
            &["contracts", "--project", "p", "--environment", "production"],
        ),
    ];
    for (code, args) in rejected {
        assert_local_parse_error(config_dir.path(), args, code);
    }
    unexpected_get.assert();
    unexpected_post.assert();
}

#[test]
fn discovery_omits_retired_workflows() {
    let config_dir = tempfile::tempdir().expect("config dir");
    let forbidden = [
        "deployments",
        "--remove-info",
        "--remove-calldata",
        "removeAssertionsInfo",
        "removeAssertionsCalldata",
        "confirmDeployment",
        "getProjectDeployments",
    ];
    let contracts_only: &[&str] = &[
        "--aa-address",
        "--assertion-id",
        "--network",
        "--environment",
    ];
    let surfaces: &[(&[&str], &[&str])] = &[
        (&["schema", "list"], &[]),
        (&["workflows"], &[]),
        (&["api", "manifest"], &[]),
        (&["--llms"], &[]),
        (&["llms"], &[]),
        (&["completions", "bash"], &[]),
        (&["completions", "zsh"], &[]),
        (&["completions", "fish"], &[]),
        (&["assertions", "--help"], &[]),
        (&["contracts", "--help"], contracts_only),
        (&["--help"], &[]),
    ];
    for (args, extra) in surfaces {
        let output = run_pcl(config_dir.path(), args);
        assert!(
            output.status.success(),
            "{args:?} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8_lossy(&output.stdout);
        for needle in forbidden.iter().chain(extra.iter()) {
            assert!(
                !text.contains(needle),
                "{args:?} still advertises {needle:?}:\n{text}"
            );
        }
    }
}

#[test]
fn retired_deployments_points_at_releases_not_deploy() {
    let config_dir = tempfile::tempdir().expect("config dir");
    let mut server = mockito::Server::new();
    let unexpected_get = server.mock("GET", mockito::Matcher::Any).expect(0).create();
    let unexpected_post = server
        .mock("POST", mockito::Matcher::Any)
        .expect(0)
        .create();
    write_valid_auth_config_for_platform(config_dir.path(), &server.url());
    let args = ["deployments", "--project", "p"];

    let output = run_pcl(config_dir.path(), &args);
    assert_eq!(output.status.code(), Some(2));
    let envelope: serde_json::Value = serde_json::from_slice(&output.stderr).expect("json error");
    assert_eq!(envelope["error"]["code"], "cli.invalid_subcommand");
    assert!(
        !envelope["error"]["message"]
            .as_str()
            .unwrap()
            .contains("'deploy'")
    );
    assert_eq!(
        envelope["next_actions"],
        serde_json::json!([
            "pcl releases list <project-ref> --json",
            "pcl releases show <project-ref> <release-id> --json"
        ])
    );

    let human = Command::new(env!("CARGO_BIN_EXE_pcl"))
        .arg("--config-dir")
        .arg(config_dir.path())
        .args(args)
        .output()
        .expect("run pcl");
    assert_eq!(human.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(!stderr.contains("'deploy'"), "{stderr}");
    assert!(
        stderr.contains("pcl releases list <project-ref>"),
        "{stderr}"
    );
    assert!(
        stderr.contains("pcl releases show <project-ref> <release-id>"),
        "{stderr}"
    );
    unexpected_get.assert();
    unexpected_post.assert();
}

#[test]
fn release_deploy_broadcast_next_actions_use_releases_commands() {
    let config_dir = tempfile::tempdir().expect("config dir");
    let mut server = mockito::Server::new();
    write_valid_auth_config_for_platform(config_dir.path(), &server.url());
    let project = "11111111-1111-4111-8111-111111111111";
    let calldata = server
        .mock(
            "GET",
            format!("/api/v1/projects/{project}/releases/release-1/deploy-calldata").as_str(),
        )
        .match_query(Matcher::Any)
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "chainId": 1,
                "stateOracleAddress": "0x0101010101010101010101010101010101010101",
                "operations": [],
                "calldata": [],
                "isNoop": true,
                "message": "Everything already deployed",
            })
            .to_string(),
        )
        .expect(1)
        .create();
    let confirm = server
        .mock(
            "POST",
            format!("/api/v1/projects/{project}/releases/release-1/deploy").as_str(),
        )
        .match_body(Matcher::PartialJson(serde_json::json!({"mode": "noop"})))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body("{}")
        .expect(1)
        .create();

    let output = run_pcl(
        config_dir.path(),
        &[
            "releases",
            "calldata",
            "deploy",
            project,
            "release-1",
            "--broadcast",
            "--private-key",
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            "--yes",
        ],
    );
    let envelope = assert_json_success(&output, "release deploy broadcast");
    assert_eq!(envelope["data"]["noop"], true, "{envelope}");
    assert_eq!(
        envelope["next_actions"],
        serde_json::json!([
            format!("pcl releases show {project} release-1 --json"),
            format!("pcl releases list {project} --json")
        ])
    );
    calldata.assert();
    confirm.assert();
}

#[test]
fn release_deploy_broadcast_refuses_a_noop_that_lists_operations() {
    let project = "11111111-1111-4111-8111-111111111111";
    for operations in [
        serde_json::json!([{
            "type": "removeAssertion",
            "adopterAddress": "0xabCDeF0123456789AbcdEf0123456789aBCDEF01",
            "assertionId": "0x2222222222222222222222222222222222222222222222222222222222222222",
        }]),
        serde_json::json!([{ "type": "setManager" }]),
    ] {
        let config_dir = tempfile::tempdir().expect("config dir");
        let mut server = mockito::Server::new();
        write_valid_auth_config_for_platform(config_dir.path(), &server.url());
        let calldata = server
            .mock(
                "GET",
                format!("/api/v1/projects/{project}/releases/release-1/deploy-calldata").as_str(),
            )
            .match_query(Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                serde_json::json!({
                    "chainId": 1,
                    "stateOracleAddress": "0x0101010101010101010101010101010101010101",
                    "operations": operations,
                    "calldata": [],
                    "isNoop": true,
                    "message": "Everything already deployed",
                })
                .to_string(),
            )
            .expect(1)
            .create();
        let confirm = server.mock("POST", Matcher::Any).expect(0).create();

        let output = run_pcl(
            config_dir.path(),
            &[
                "releases",
                "calldata",
                "deploy",
                project,
                "release-1",
                "--broadcast",
                "--private-key",
                "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
                "--yes",
            ],
        );
        assert!(!output.status.success());
        let envelope: serde_json::Value =
            serde_json::from_slice(&output.stderr).expect("json error");
        assert_eq!(
            envelope["error"]["code"], "api.unexpected_response",
            "{envelope}"
        );
        assert!(
            envelope["error"]["message"]
                .as_str()
                .unwrap()
                .contains("unexpectedly included operations"),
            "{envelope}"
        );
        calldata.assert();
        confirm.assert();
    }
}

const DEPLOY_ADOPTER: &str = "0xabCDeF0123456789AbcdEf0123456789aBCDEF01";
const DEPLOY_REMOVED_ID: &str =
    "0x2222222222222222222222222222222222222222222222222222222222222222";
// viem-encoded removeAssertion(DEPLOY_ADOPTER, DEPLOY_REMOVED_ID).
const DEPLOY_REMOVE_CALLDATA: &str = "0x81347190000000000000000000000000abcdef0123456789abcdef0123456789abcdef012222222222222222222222222222222222222222222222222222222222222222";
const ANVIL_KEY: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";

/// Mocks a non-noop deploy-calldata response and a platform that must not be
/// asked to confirm a deploy.
fn mock_deploy_calldata(
    server: &mut mockito::ServerGuard,
    project: &str,
    operations: &serde_json::Value,
) -> (mockito::Mock, mockito::Mock) {
    let calldata = server
        .mock(
            "GET",
            format!("/api/v1/projects/{project}/releases/release-1/deploy-calldata").as_str(),
        )
        .match_query(Matcher::Any)
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "chainId": 1,
                "stateOracleAddress": "0x0101010101010101010101010101010101010101",
                "operations": operations,
                "calldata": [DEPLOY_REMOVE_CALLDATA],
                "isNoop": false,
                "message": null,
            })
            .to_string(),
        )
        .expect(1)
        .create();
    let deploy = server.mock("POST", Matcher::Any).expect(0).create();
    (calldata, deploy)
}

#[test]
fn release_deploy_broadcast_refuses_an_unshowable_batch_before_any_send() {
    let config_dir = tempfile::tempdir().expect("config dir");
    let mut server = mockito::Server::new();
    let mut rpc = mockito::Server::new();
    let rpc_calls = rpc.mock("POST", Matcher::Any).expect(0).create();
    write_valid_auth_config_for_platform(config_dir.path(), &server.url());
    let project = "11111111-1111-4111-8111-111111111111";
    // The operation claims an add; the calldata removes.
    let (calldata, deploy) = mock_deploy_calldata(
        &mut server,
        project,
        &serde_json::json!([{
            "type": "addAssertion",
            "adopterAddress": DEPLOY_ADOPTER,
            "assertionId": DEPLOY_REMOVED_ID,
        }]),
    );
    let release = mock_release_diff(&mut server, project);

    let rpc_url = rpc.url();
    let output = run_pcl(
        config_dir.path(),
        &[
            "releases",
            "calldata",
            "deploy",
            project,
            "release-1",
            "--broadcast",
            "--private-key",
            ANVIL_KEY,
            "--yes",
            "--rpc-url",
            &rpc_url,
        ],
    );
    assert_deploy_broadcast_refused(&output, project);
    calldata.assert();
    deploy.assert();
    release.assert();
    rpc_calls.assert();
}

#[test]
fn release_deploy_broadcast_refuses_an_undecodable_operation_before_any_send() {
    let project = "11111111-1111-4111-8111-111111111111";
    for operations in [
        serde_json::json!([{
            "type": "setManager",
            "adopterAddress": DEPLOY_ADOPTER,
        }]),
        serde_json::json!([{
            "type": "removeAssertion",
            "adopterAddress": DEPLOY_ADOPTER,
        }]),
    ] {
        let config_dir = tempfile::tempdir().expect("config dir");
        let mut server = mockito::Server::new();
        let mut rpc = mockito::Server::new();
        let rpc_calls = rpc.mock("POST", Matcher::Any).expect(0).create();
        write_valid_auth_config_for_platform(config_dir.path(), &server.url());
        let (calldata, deploy) = mock_deploy_calldata(&mut server, project, &operations);
        let release = server
            .mock(
                "GET",
                format!("/api/v1/projects/{project}/releases/release-1/diff").as_str(),
            )
            .expect(0)
            .create();

        let output = run_pcl(
            config_dir.path(),
            &[
                "releases",
                "calldata",
                "deploy",
                project,
                "release-1",
                "--broadcast",
                "--private-key",
                ANVIL_KEY,
                "--yes",
                "--rpc-url",
                &rpc.url(),
            ],
        );
        assert_deploy_broadcast_refused(&output, project);
        calldata.assert();
        deploy.assert();
        release.assert();
        rpc_calls.assert();
    }
}

fn assert_deploy_broadcast_refused(output: &std::process::Output, project: &str) {
    assert!(!output.status.success());
    let envelope: serde_json::Value = serde_json::from_slice(&output.stderr).expect("json error");
    assert_eq!(
        envelope["error"]["code"], "broadcast.calldata_refused",
        "{envelope}"
    );
    assert_eq!(envelope["error"]["recoverable"], false, "{envelope}");
    let next_actions = envelope["next_actions"]
        .as_array()
        .expect("next_actions")
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect::<Vec<_>>();
    assert!(
        next_actions.iter().any(|action| {
            action.contains(&format!(
                "pcl releases calldata deploy {project} release-1 --signer-address <external-wallet-address>"
            ))
        }),
        "{envelope}"
    );
    assert!(
        next_actions
            .iter()
            .any(|action| action.contains("StateOracle.batch(calldata)")),
        "{envelope}"
    );
    assert!(
        next_actions.iter().any(|action| action.contains(&format!(
            "pcl releases deploy {project} release-1 --field mode=transaction --field txHash=<tx-hash>"
        ))),
        "{envelope}"
    );
}

#[test]
fn release_deploy_broadcast_yes_prints_the_operations_before_sending() {
    let config_dir = tempfile::tempdir().expect("config dir");
    let mut server = mockito::Server::new();
    let mut rpc = mockito::Server::new();
    // Fails the first RPC call, so reaching it proves the send started.
    let rpc_calls = rpc
        .mock("POST", Matcher::Any)
        .with_status(500)
        .expect_at_least(1)
        .create();
    write_valid_auth_config_for_platform(config_dir.path(), &server.url());
    let project = "11111111-1111-4111-8111-111111111111";
    let (calldata, deploy) = mock_deploy_calldata(
        &mut server,
        project,
        &serde_json::json!([{
            "type": "removeAssertion",
            "adopterAddress": DEPLOY_ADOPTER,
            "assertionId": DEPLOY_REMOVED_ID,
        }]),
    );
    let release = mock_release_diff(&mut server, project);

    let output = Command::new(env!("CARGO_BIN_EXE_pcl"))
        .arg("--config-dir")
        .arg(config_dir.path())
        .args([
            "releases",
            "calldata",
            "deploy",
            project,
            "release-1",
            "--broadcast",
            "--private-key",
            ANVIL_KEY,
            "--yes",
            "--rpc-url",
            &rpc.url(),
        ])
        .output()
        .expect("run pcl");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    let listed = stderr
        .find(&format!(
            "StateOracle.batch with 1 operation(s) for release release-1\n  removeAssertion adopter {DEPLOY_ADOPTER} assertion {DEPLOY_REMOVED_ID}\n"
        ))
        .unwrap_or_else(|| panic!("operation list missing:\n{stderr}"));
    let sending = stderr
        .find("Broadcasting StateOracle.batch transaction")
        .unwrap_or_else(|| panic!("send never started:\n{stderr}"));
    let identity = stderr
        .find(&format!(
            "    previous: {DEPLOY_REMOVED_ID}\n    args:\n      100\n"
        ))
        .unwrap_or_else(|| panic!("reviewed identity missing:\n{stderr}"));
    assert!(listed < identity && identity < sending, "{stderr}");
    calldata.assert();
    deploy.assert();
    release.assert();
    rpc_calls.assert();
}

fn mock_release_diff(server: &mut mockito::ServerGuard, project: &str) -> mockito::Mock {
    // `projects.getRelease` returns the release detail and has no `diff`.
    server
        .mock(
            "GET",
            format!("/api/v1/projects/{project}/releases/release-1").as_str(),
        )
        .expect(0)
        .create();
    server
        .mock(
            "GET",
            format!("/api/v1/projects/{project}/releases/release-1/diff").as_str(),
        )
        .match_query(Matcher::UrlEncoded("against".into(), "active".into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "activeRelease": {
                    "id": "22222222-2222-4222-8222-222222222222",
                    "releaseNumber": 1
                },
                "diff": {
                    "contracts": {
                        "guard": {
                            "address": DEPLOY_ADOPTER,
                            "name": "Guard",
                            "changeType": "modified",
                            "metadataChanges": null,
                            "assertions": [{
                                "file": "Guard.sol",
                                "args": ["100"],
                                "changeType": "removed",
                                "assertionId": null,
                                "previousAssertionId": DEPLOY_REMOVED_ID,
                                "compilerVersionChange": null
                            }]
                        }
                    },
                    "summary": {
                        "contracts": { "added": 0, "removed": 0, "modified": 1, "unchanged": 0 },
                        "assertions": { "added": 0, "removed": 1, "modified": 0, "unchanged": 0 }
                    }
                }
            })
            .to_string(),
        )
        .expect(1)
        .create()
}
