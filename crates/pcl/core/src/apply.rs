#[cfg(feature = "credible")]
use crate::verify::{
    VerificationSummary,
    build_deployment_bytecode,
    format_display_name,
    print_verification_summary,
    run_verification,
};
use crate::{
    abi,
    api::generated_operation_path,
    client::{
        ClientBuildError,
        authenticated_client,
        ensure_fresh_auth,
    },
    config::CliConfig,
    credible_config::{
        AssertionIdentity,
        CredibleToml,
    },
    diff::PreviewResponse,
    error::{
        ApplyError,
        ReleaseBodyLargestEntry,
    },
    output::{
        OutputStream,
        ok_envelope,
        print_envelope,
        shell_word,
    },
};
use alloy_primitives::Bytes;
use clap::ValueHint;
use dapp_api_client::generated::client::{
    Client as GeneratedClient,
    Error as GeneratedError,
    types::{
        ProjectsCreateReleaseBody,
        ProjectsCreateReleaseBodyContractsValue,
        ProjectsCreateReleaseBodyContractsValueAssertionsItem,
        ProjectsCreateReleaseResponse,
        ProjectsGetProjectsResponseItem,
        ProjectsPreviewReleaseBody,
    },
};
use inquire::Select;
use pcl_common::args::{
    CliArgs,
    OutputMode,
};
use pcl_phoundry::build_and_flatten::{
    BuildAndFlattenArgs,
    ReleaseBuilds,
};
use serde_json::{
    Value,
    json,
};
use std::{
    collections::HashMap,
    io::{
        Write,
        stderr,
        stdin,
    },
    path::{
        Path,
        PathBuf,
    },
};
use url::Url;
use uuid::Uuid;

/// Hosted preview and create requests run on Vercel Functions, which reject
/// request bodies above 4.5 MB. Stay below that ceiling so PCL fails locally
/// with a typed error instead of an opaque HTTP 413.
pub const RELEASE_BODY_MAX_BYTES: usize = 4_400_000;

/// Replaces [`RELEASE_BODY_MAX_BYTES`] for a platform that accepts larger
/// bodies, such as a local devstack that does not run on Vercel Functions.
const RELEASE_BODY_MAX_BYTES_ENV: &str = "PCL_RELEASE_BODY_MAX_BYTES";

/// A release body whose serialized size is within the release body limit.
/// [`ApplyArgs::build_payload`] is its only constructor, so preview and create
/// send it without measuring it again.
#[derive(Debug, serde::Serialize)]
#[serde(transparent)]
pub(crate) struct CheckedReleaseBody(ProjectsCreateReleaseBody);

impl std::ops::Deref for CheckedReleaseBody {
    type Target = ProjectsCreateReleaseBody;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// How many of the largest assertion entries to name when the body is too big.
const RELEASE_BODY_LARGEST_ENTRIES: usize = 5;

#[derive(clap::Parser, Debug)]
#[command(
    name = "apply",
    about = "Preview and apply declarative deployment changes from credible.toml"
)]
pub struct ApplyArgs {
    #[arg(
        long,
        value_hint = ValueHint::DirPath,
        default_value = ".",
        help = "Project root directory"
    )]
    pub root: PathBuf,

    #[arg(
        short = 'c',
        long = "config",
        value_hint = ValueHint::FilePath,
        default_value = "assertions/credible.toml",
        help = "Path to credible.toml, relative to root or absolute"
    )]
    pub config: PathBuf,

    #[arg(
        long = "yes",
        visible_alias = "auto-approve",
        help = "Apply without interactive confirmation"
    )]
    pub yes: bool,

    #[arg(
        long,
        help = "Build and verify the release payload without calling the API"
    )]
    pub dry_run: bool,

    #[arg(
        short = 'u',
        long = "api-url",
        env = "PCL_API_URL",
        value_hint = ValueHint::Url,
        help = "Base URL for the platform API. Defaults to the platform remembered from the last login or network selection"
    )]
    pub api_url: Option<url::Url>,
}

impl ApplyArgs {
    /// Platform URL for this run: the explicit `-u`/`PCL_API_URL` value when
    /// given, otherwise the platform resolved during startup.
    fn resolved_api_url(&self) -> url::Url {
        crate::platform::platform_url_or_active(self.api_url.as_ref())
    }

    /// Whether this run reaches the platform. `--dry-run` builds and verifies
    /// locally, so validating assertions must not require choosing a network.
    ///
    /// A dry run still needs a platform in one case — selecting a project when
    /// `credible.toml` records none — which depends on file contents rather
    /// than the command line, so that path resolves the platform as a
    /// recoverable error instead.
    pub fn needs_platform_url(&self) -> bool {
        !self.dry_run
    }

    /// Platform URL for a path a dry run may reach, as a recoverable error
    /// when no platform was resolved at startup.
    fn try_resolved_api_url(&self) -> Result<url::Url, ApplyError> {
        match &self.api_url {
            Some(api_url) => Ok(api_url.clone()),
            None => Ok(crate::platform::require_active_platform()?),
        }
    }

    #[allow(clippy::too_many_lines)]
    pub async fn run(&self, cli_args: &CliArgs, config: &mut CliConfig) -> Result<(), ApplyError> {
        let output_mode = cli_args.output_mode();
        let root = canonicalize_root(&self.root)?;
        let config_path = root.join(&self.config);
        let credible = CredibleToml::from_path(&config_path)?;
        let project_id = match credible.project_id {
            Some(project_id) => project_id,
            None if output_mode != OutputMode::Human => {
                return Err(ApplyError::InvalidConfig(
                    "`project_id` is required in credible.toml when using machine output"
                        .to_string(),
                ));
            }
            None => {
                let api_url = self.try_resolved_api_url()?;
                Self::ensure_fresh_auth(config, cli_args, &api_url).await?;
                self.select_project(config).await?
            }
        };
        let (payload, verification_inputs) = Self::build_payload(&credible, &root)?;
        #[cfg(feature = "credible")]
        let verification = Self::verify_all_assertions(&verification_inputs, output_mode)?;
        #[cfg(not(feature = "credible"))]
        let _ = verification_inputs;

        if self.dry_run {
            #[cfg(feature = "credible")]
            self.print_dry_run_output(output_mode, &root, project_id, &payload, &verification)?;
            #[cfg(not(feature = "credible"))]
            self.print_dry_run_output(output_mode, &root, project_id, &payload)?;
            return Ok(());
        }

        Self::ensure_fresh_auth(config, cli_args, &self.resolved_api_url()).await?;
        let client = self.build_client(config)?;
        let preview = Self::call_preview(&client, &project_id, &payload).await?;

        if !preview.has_changes() {
            if output_mode == OutputMode::Human {
                println!("{}", crate::diff::NO_CHANGES_MESSAGE);
            } else {
                let envelope = ok_envelope(
                    apply_data(
                        "no_changes",
                        project_id,
                        #[cfg(feature = "credible")]
                        Some(&verification),
                        None,
                        Some(&preview),
                        false,
                        None,
                    ),
                    vec!["pcl projects mine".to_string()],
                );
                print_envelope(&envelope, output_mode, OutputStream::Stdout)?;
            }
            return Ok(());
        }

        if output_mode == OutputMode::Human {
            print!("{}", preview.render_plan());
        }

        if !self.yes {
            if output_mode != OutputMode::Human {
                return Err(ApplyError::JsonConfirmationRequiresYes);
            }
            if !confirm_apply(&self.resolved_api_url())? {
                return Err(ApplyError::ApplyCancelled);
            }
        }

        let release = Self::call_create_release(&client, &project_id, &payload).await?;

        if output_mode != OutputMode::Human {
            let envelope = ok_envelope(
                apply_data(
                    "applied",
                    project_id,
                    #[cfg(feature = "credible")]
                    Some(&verification),
                    None,
                    Some(&preview),
                    true,
                    Some(&release),
                ),
                vec![
                    format!("pcl releases list {project_id}"),
                    format!("pcl projects show {project_id}"),
                ],
            );
            print_envelope(&envelope, output_mode, OutputStream::Stdout)?;
            return Ok(());
        }

        Self::print_release_success(self.resolved_api_url().as_str(), &project_id, &release);
        Ok(())
    }

    fn apply_command(&self, root: &Path, yes: bool, dry_run: bool) -> String {
        let mut parts = vec![
            "pcl".to_string(),
            "apply".to_string(),
            "--root".to_string(),
            shell_word(root.display().to_string()),
            "--config".to_string(),
            shell_word(self.config.display().to_string()),
        ];
        if yes {
            parts.push("--yes".to_string());
        }
        if dry_run {
            parts.push("--dry-run".to_string());
        }
        // Only an explicit override needs reproducing: without a flag the
        // re-run resolves the same remembered platform.
        if let Some(api_url) = &self.api_url {
            parts.push("--api-url".to_string());
            parts.push(shell_word(api_url.as_str()));
        }
        parts.join(" ")
    }

    pub(crate) fn build_client(&self, config: &CliConfig) -> Result<GeneratedClient, ApplyError> {
        authenticated_client(config, &self.resolved_api_url()).map_err(client_error_to_apply)
    }

    pub(crate) async fn ensure_fresh_auth(
        config: &mut CliConfig,
        cli_args: &CliArgs,
        api_url: &Url,
    ) -> Result<(), ApplyError> {
        ensure_fresh_auth(config, api_url, cli_args)
            .await
            .map_err(client_error_to_apply)
    }

    #[cfg(feature = "credible")]
    fn print_dry_run_output(
        &self,
        output_mode: OutputMode,
        root: &Path,
        project_id: Uuid,
        payload: &ProjectsCreateReleaseBody,
        verification: &VerificationSummary,
    ) -> Result<(), ApplyError> {
        if output_mode == OutputMode::Human {
            println!(
                "Dry run complete. Built and verified release payload for project {project_id}."
            );
        } else {
            let envelope = ok_envelope(
                apply_data(
                    "dry_run",
                    project_id,
                    Some(verification),
                    Some(payload),
                    None,
                    false,
                    None,
                ),
                vec![self.apply_command(root, true, false)],
            );
            print_envelope(&envelope, output_mode, OutputStream::Stdout)?;
        }
        Ok(())
    }

    #[cfg(not(feature = "credible"))]
    fn print_dry_run_output(
        &self,
        output_mode: OutputMode,
        root: &Path,
        project_id: Uuid,
        payload: &ProjectsCreateReleaseBody,
    ) -> Result<(), ApplyError> {
        if output_mode == OutputMode::Human {
            println!("Dry run complete. Built release payload for project {project_id}.");
        } else {
            let envelope = ok_envelope(
                apply_data("dry_run", project_id, Some(payload), None, false, None),
                vec![self.apply_command(root, true, false)],
            );
            print_envelope(&envelope, output_mode, OutputStream::Stdout)?;
        }
        Ok(())
    }

    pub(crate) async fn call_preview(
        client: &GeneratedClient,
        project_id: &Uuid,
        payload: &CheckedReleaseBody,
    ) -> Result<PreviewResponse, ApplyError> {
        let project_id_string = project_id.to_string();
        let endpoint = generated_operation_path(
            "projects.previewRelease",
            &[("project_id", project_id_string.as_str())],
        )
        .unwrap_or_else(|| "projects.previewRelease".to_string());
        let body: ProjectsPreviewReleaseBody =
            serde_json::from_value(serde_json::to_value(payload)?)?;
        let response = match client
            .projects_preview_release(project_id, None, &body)
            .await
        {
            Ok(response) => response.into_inner(),
            Err(error) => {
                return Err(generated_apply_api_error(endpoint.clone(), error).await);
            }
        };

        serde_json::from_value(serde_json::to_value(response)?).map_err(|e| {
            ApplyError::Api {
                endpoint,
                status: None,
                body: format!("Failed to parse preview response: {e}"),
            }
        })
    }

    pub(crate) async fn call_create_release(
        client: &GeneratedClient,
        project_id: &Uuid,
        payload: &CheckedReleaseBody,
    ) -> Result<ProjectsCreateReleaseResponse, ApplyError> {
        let project_id_string = project_id.to_string();
        let endpoint = generated_operation_path(
            "projects.createRelease",
            &[("project_id", project_id_string.as_str())],
        )
        .unwrap_or_else(|| "projects.createRelease".to_string());
        match client
            .projects_create_release(project_id, None, &payload.0)
            .await
        {
            Ok(response) => Ok(response.into_inner()),
            Err(error) => Err(generated_apply_api_error(endpoint, error).await),
        }
    }

    pub(crate) fn build_payload(
        credible: &CredibleToml,
        root: &Path,
    ) -> Result<(CheckedReleaseBody, Vec<(String, Bytes)>), ApplyError> {
        // Read before building, so a bad override fails without a project build.
        let limit = release_body_limit(std::env::var_os(RELEASE_BODY_MAX_BYTES_ENV).as_deref())?;
        let mut built_assertions = HashMap::new();
        let mut release_builds = ReleaseBuilds::default();
        let mut payload_contracts = HashMap::new();
        #[allow(unused_mut)]
        let mut verification_inputs: Vec<(String, Bytes)> = Vec::new();

        for (contract_key, contract) in &credible.contracts {
            let mut assertions = Vec::with_capacity(contract.assertions.len());

            for assertion in &contract.assertions {
                let identity = AssertionIdentity::from_config(&assertion.file)?;
                let contract_name = identity.contract_name.clone();
                let build_key = assertion.file.clone();
                if !built_assertions.contains_key(&build_key) {
                    let output = BuildAndFlattenArgs {
                        root: Some(root.to_path_buf()),
                        assertion_contract: identity.lookup_key(),
                        contracts: identity.contracts_dir(),
                    }
                    .run_for_release(&mut release_builds)
                    .map_err(ApplyError::BuildFailed)?;
                    built_assertions.insert(build_key.clone(), output);
                }

                let built = built_assertions.get(&build_key).ok_or_else(|| {
                    ApplyError::InvalidConfig(format!(
                        "Missing build output for assertion file {}",
                        assertion.file
                    ))
                })?;

                #[cfg(feature = "credible")]
                {
                    let deployment_bytecode =
                        build_deployment_bytecode(&built.bytecode, &built.abi, &assertion.args)
                            .map_err(|e| ApplyError::InvalidConfig(e.to_string()))?;
                    let display_name = format_display_name(&contract_name, &assertion.args);
                    verification_inputs.push((display_name, deployment_bytecode));
                }

                assertions.push(build_assertion_item(assertion, built, &contract_name)?);
            }

            let contract_value = build_contract_value(contract, assertions)?;
            payload_contracts.insert(contract_key.clone(), contract_value);
        }

        let environment = parse_field(&credible.environment, "environment")?;
        let assertions_dir = parse_field("assertions", "assertions dir")?;

        let payload = ProjectsCreateReleaseBody {
            environment,
            assertions_dir,
            contracts: payload_contracts,
            compiler_args: vec![],
        };
        Ok((check_release_body(payload, limit)?, verification_inputs))
    }

    #[cfg(feature = "credible")]
    pub(crate) fn verify_all_assertions(
        inputs: &[(String, Bytes)],
        output_mode: OutputMode,
    ) -> Result<VerificationSummary, ApplyError> {
        let refs: Vec<(&str, Bytes)> = inputs
            .iter()
            .map(|(name, bytecode)| (name.as_str(), bytecode.clone()))
            .collect();

        let summary = run_verification(&refs);

        if output_mode == OutputMode::Human {
            println!("pcl apply \u{2014} Verifying assertions...\n");
            print_verification_summary(&summary);
        }

        if summary.failed > 0 {
            return Err(ApplyError::AssertionsFailed(Box::new(summary)));
        }

        Ok(summary)
    }

    async fn select_project(&self, config: &CliConfig) -> Result<Uuid, ApplyError> {
        let auth = config.auth.as_ref().ok_or(ApplyError::NoAuthToken)?;
        let user_id = auth.user_id.as_ref().ok_or_else(|| {
            ApplyError::InvalidConfig(
                "Missing user_id in auth config. Please run `pcl auth logout` then `pcl auth login` to refresh."
                    .to_string(),
            )
        })?;

        let client = self.build_client(config)?;
        let projects: Vec<ProjectsGetProjectsResponseItem> = match client
            .projects_get_projects(None, Some(user_id), None)
            .await
        {
            Ok(response) => response.into_inner(),
            Err(error) => {
                return Err(generated_apply_api_error(
                    generated_operation_path("projects.getProjects", &[])
                        .unwrap_or_else(|| "projects.getProjects".to_string()),
                    error,
                )
                .await);
            }
        };

        if projects.is_empty() {
            return Err(ApplyError::NoProjectsFound);
        }

        let options: Vec<String> = projects
            .iter()
            .map(|project| format!("{} ({})", *project.project_name, project.project_id))
            .collect();
        let selected = Select::new("Select a project to apply to:", options)
            .prompt()
            .map_err(ApplyError::ProjectSelectionFailed)?;

        projects
            .into_iter()
            .find(|project| selected.ends_with(&format!("({})", project.project_id)))
            .map(|project| project.project_id)
            .ok_or_else(|| ApplyError::InvalidConfig("Selected project was not found".to_string()))
    }

    fn print_release_success(
        platform_url: &str,
        project_id: &Uuid,
        release: &ProjectsCreateReleaseResponse,
    ) {
        let review_url = Url::parse(platform_url).map(|mut url| {
            url.set_path(&format!(
                "/dashboard/projects/{project_id}/releases/{}",
                release.id
            ));
            url
        });
        println!(
            "Release #{} created.\nReview at: {}",
            release.release_number,
            review_url.as_ref().map_or_else(
                |_| {
                    format!(
                        "{}/dashboard/projects/{project_id}/releases/{}",
                        platform_url.trim_end_matches('/'),
                        release.id
                    )
                },
                ToString::to_string
            )
        );
    }
}

#[cfg(feature = "credible")]
fn apply_data(
    outcome: &'static str,
    project_id: Uuid,
    verification: Option<&VerificationSummary>,
    payload: Option<&ProjectsCreateReleaseBody>,
    preview: Option<&PreviewResponse>,
    applied: bool,
    release: Option<&ProjectsCreateReleaseResponse>,
) -> Value {
    json!({
        "outcome": outcome,
        "project_id": project_id,
        "verification": verification,
        "payload": payload,
        "preview": preview,
        "applied": applied,
        "release": release,
    })
}

#[cfg(not(feature = "credible"))]
fn apply_data(
    outcome: &'static str,
    project_id: Uuid,
    payload: Option<&ProjectsCreateReleaseBody>,
    preview: Option<&PreviewResponse>,
    applied: bool,
    release: Option<&ProjectsCreateReleaseResponse>,
) -> Value {
    json!({
        "outcome": outcome,
        "project_id": project_id,
        "payload": payload,
        "preview": preview,
        "applied": applied,
        "release": release,
    })
}

/// Parse a string into a generated newtype, mapping the error to `ApplyError`.
fn parse_field<T>(value: &str, field: &str) -> Result<T, ApplyError>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    value
        .parse()
        .map_err(|e| ApplyError::InvalidConfig(format!("Invalid {field}: {e}")))
}

fn build_assertion_item(
    assertion: &crate::credible_config::CredibleAssertion,
    built: &pcl_phoundry::build_and_flatten::BuildAndFlatOutput,
    contract_name: &str,
) -> Result<ProjectsCreateReleaseBodyContractsValueAssertionsItem, ApplyError> {
    let constructor_abi_signature = abi::build_signature(&built.abi, &assertion.args)?;

    Ok(ProjectsCreateReleaseBodyContractsValueAssertionsItem {
        file: parse_field(&assertion.file, "assertion file")?,
        args: assertion.args.clone(),
        constructor_abi_signature: Some(parse_field(
            &constructor_abi_signature,
            "constructor abi signature",
        )?),
        bytecode: parse_field(&built.bytecode, "bytecode")?,
        flattened_source: parse_field(&built.flattened_source, "flattened source")?,
        compiler_input: built
            .compiler_input
            .as_deref()
            .map(|input| parse_field(input, "compiler input"))
            .transpose()?,
        compiler_source_path: Some(parse_field(
            &built.compilation_target,
            "compiler source path",
        )?),
        compiler_version: parse_field(&built.compiler_version, "compiler version")?,
        contract_name: parse_field(contract_name, "contract name")?,
        evm_version: parse_field(&built.evm_version, "evm version")?,
        optimizer_runs: built.optimizer_runs,
        optimizer_enabled: built.optimizer_enabled,
        metadata_bytecode_hash: parse_field(
            &built.metadata_bytecode_hash.to_string(),
            "metadata bytecode hash",
        )?,
        libraries: built.libraries.clone(),
    })
}

fn build_contract_value(
    contract: &crate::credible_config::CredibleContract,
    assertions: Vec<ProjectsCreateReleaseBodyContractsValueAssertionsItem>,
) -> Result<ProjectsCreateReleaseBodyContractsValue, ApplyError> {
    Ok(ProjectsCreateReleaseBodyContractsValue {
        address: parse_field(&contract.address, "contract address")?,
        name: Some(parse_field(&contract.name, "contract name")?),
        assertions,
    })
}

pub(crate) fn canonicalize_root(root: &Path) -> Result<PathBuf, ApplyError> {
    std::fs::canonicalize(root).map_err(|e| {
        ApplyError::Io {
            message: format!("Project root not found: {}", root.display()),
            source: e,
        }
    })
}

/// Confirmation header naming the platform the release lands on, so a wrong
/// network is caught by eye before the change is applied.
pub(crate) fn apply_target_summary(platform_url: &Url) -> String {
    format!(
        "Applying to {}",
        crate::platform::describe_platform(platform_url)
    )
}

pub(crate) fn confirm_apply(platform_url: &Url) -> Result<bool, ApplyError> {
    eprintln!("{}", apply_target_summary(platform_url));
    eprint!("Do you want to apply these changes? [Y/n]: ");
    stderr().flush().map_err(|e| {
        ApplyError::Io {
            message: "Failed to flush stderr".to_string(),
            source: e,
        }
    })?;
    let mut input = String::new();
    stdin().read_line(&mut input).map_err(|e| {
        ApplyError::Io {
            message: "Failed to read from stdin".to_string(),
            source: e,
        }
    })?;
    let trimmed = input.trim();
    Ok(trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("y")
        || trimmed.eq_ignore_ascii_case("yes"))
}

pub(crate) fn client_error_to_apply(error: ClientBuildError) -> ApplyError {
    match error {
        ClientBuildError::NoAuthToken => ApplyError::NoAuthToken,
        ClientBuildError::ExpiredAuthToken(expires_at) => ApplyError::ExpiredAuthToken(expires_at),
        ClientBuildError::AuthRefresh(error) => ApplyError::AuthRefresh(error),
        ClientBuildError::PlatformMismatch(error) => ApplyError::PlatformMismatch(error),
        ClientBuildError::InvalidConfig(message) => ApplyError::InvalidConfig(message),
    }
}

async fn generated_apply_api_error<E>(endpoint: String, error: GeneratedError<E>) -> ApplyError
where
    E: serde::Serialize + std::fmt::Debug,
{
    let details = crate::api::generated_error_details(error).await;
    ApplyError::Api {
        endpoint,
        status: details.status,
        body: generated_error_body_string(&details.body),
    }
}

fn generated_error_body_string(body: &Value) -> String {
    body.as_str()
        .map_or_else(|| body.to_string(), ToString::to_string)
}

/// Fails when the serialized release body is larger than `limit` bytes.
fn check_release_body(
    payload: ProjectsCreateReleaseBody,
    limit: usize,
) -> Result<CheckedReleaseBody, ApplyError> {
    let size = serialized_len(&payload)?;
    if size > limit {
        return Err(ApplyError::ReleaseBodyTooLarge {
            size,
            limit,
            largest: largest_release_body_entries(&payload)?,
        });
    }
    Ok(CheckedReleaseBody(payload))
}

/// The compact JSON size the generated client sends, counted without a buffer.
fn serialized_len(value: &impl serde::Serialize) -> Result<usize, serde_json::Error> {
    struct ByteCounter(usize);

    impl Write for ByteCounter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}

/// The `PCL_RELEASE_BODY_MAX_BYTES` byte count when set, else the hosted limit.
fn release_body_limit(override_value: Option<&std::ffi::OsStr>) -> Result<usize, ApplyError> {
    let Some(value) = override_value else {
        return Ok(RELEASE_BODY_MAX_BYTES);
    };
    value
        .to_str()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|limit| *limit > 0)
        .ok_or_else(|| ApplyError::InvalidReleaseBodyLimit(value.to_string_lossy().into_owned()))
}

fn largest_release_body_entries(
    payload: &ProjectsCreateReleaseBody,
) -> Result<Vec<ReleaseBodyLargestEntry>, ApplyError> {
    let mut entries = Vec::new();
    for (contract, value) in &payload.contracts {
        for assertion in &value.assertions {
            entries.push(ReleaseBodyLargestEntry {
                contract: contract.clone(),
                file: assertion.file.to_string(),
                contract_name: assertion.contract_name.to_string(),
                bytes: serialized_len(assertion)?,
            });
        }
    }
    entries.sort_by(|left, right| {
        right
            .bytes
            .cmp(&left.bytes)
            .then_with(|| left.contract.cmp(&right.contract))
            .then_with(|| left.file.cmp(&right.file))
            .then_with(|| left.contract_name.cmp(&right.contract_name))
    });
    entries.truncate(RELEASE_BODY_LARGEST_ENTRIES);
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credible_config::CredibleAssertion;
    use alloy_json_abi::{
        Constructor,
        JsonAbi,
        Param,
        StateMutability,
    };
    use dapp_api_client::generated::client::types::ProjectsPreviewReleaseBodyContractsValueAssertionsItem;
    use pcl_phoundry::build_and_flatten::BuildAndFlatOutput;

    fn apply_args_with_url(api_url: Option<&str>) -> ApplyArgs {
        ApplyArgs {
            root: PathBuf::from("."),
            config: PathBuf::from("assertions/credible.toml"),
            yes: false,
            dry_run: false,
            api_url: api_url.map(|url| url.parse().expect("test URL parses")),
        }
    }

    #[test]
    fn apply_confirmation_names_the_target_network() {
        assert_eq!(
            apply_target_summary(&"https://linea.phylax.systems".parse().expect("test URL")),
            "Applying to Linea Mainnet (linea.phylax.systems)"
        );
        assert_eq!(
            apply_target_summary(&"https://ethereum.phylax.systems".parse().expect("test URL")),
            "Applying to Ethereum Mainnet (ethereum.phylax.systems)"
        );
        // A shadow or staging target has no network name; show it verbatim
        // rather than mislabelling it.
        assert_eq!(
            apply_target_summary(&"https://shadow.phylax.example/".parse().expect("test URL")),
            "Applying to https://shadow.phylax.example"
        );
    }

    #[test]
    fn reproduced_command_includes_only_an_explicit_platform() {
        let root = Path::new("/tmp/project");

        // An explicit override has to be reproduced or the re-run would target
        // a different platform.
        let explicit = apply_args_with_url(Some("https://shadow.phylax.example"));
        let command = explicit.apply_command(root, true, false);
        assert!(
            command.contains("--api-url https://shadow.phylax.example"),
            "{command}"
        );

        // Without a flag the re-run resolves the same remembered platform, so
        // there is nothing to pin.
        let resolved = apply_args_with_url(None);
        let command = resolved.apply_command(root, true, false);
        assert!(!command.contains("--api-url"), "{command}");
    }

    #[test]
    fn dry_run_needs_no_platform_but_a_real_apply_does() {
        let mut args = apply_args_with_url(None);
        assert!(args.needs_platform_url());
        args.dry_run = true;
        assert!(!args.needs_platform_url());
    }

    fn make_built(abi: JsonAbi) -> BuildAndFlatOutput {
        BuildAndFlatOutput {
            compiler_version: "v0.8.28+commit.7893614a".to_string(),
            compilation_target: "src/A.a.sol".into(),
            flattened_source: "// SPDX\ncontract A {}".to_string(),
            abi,
            bytecode: "0x6080".to_string(),
            evm_version: "paris".to_string(),
            compiler_input: Some(r#"{"language":"Solidity"}"#.into()),
            ..Default::default()
        }
    }

    /// Regression guard: `build_assertion_item` must forward the typed
    /// constructor signature so the dApp doesn't fall back to guessing
    /// `constructor(string,…)`.
    #[test]
    fn build_assertion_item_forwards_constructor_signature() {
        let abi = JsonAbi {
            constructor: Some(Constructor {
                inputs: vec![Param {
                    ty: "address".to_string(),
                    name: "owner".to_string(),
                    components: vec![],
                    internal_type: None,
                }],
                state_mutability: StateMutability::NonPayable,
            }),
            ..Default::default()
        };
        let built = make_built(abi);
        let assertion = CredibleAssertion {
            file: "src/A.a.sol:A".to_string(),
            args: vec!["0xF31b02F47596AcC7328E9fb04aFc52Fe91Da6071".to_string()],
        };

        let item = build_assertion_item(&assertion, &built, "A").expect("builds item");

        let sig = item
            .constructor_abi_signature
            .as_ref()
            .expect("signature is forwarded");
        assert_eq!(sig.as_str(), "constructor(address)");
        assert_eq!(item.args, assertion.args);
        let wire = serde_json::to_value(item).expect("item serializes");
        assert_eq!(wire["compilerInput"], r#"{"language":"Solidity"}"#);
        assert_eq!(wire["compilerSourcePath"], "src/A.a.sol");
        let preview: ProjectsPreviewReleaseBodyContractsValueAssertionsItem =
            serde_json::from_value(wire.clone()).expect("preview accepts the create item");
        assert_eq!(
            serde_json::to_value(preview).expect("preview serializes"),
            wire
        );
    }

    #[test]
    fn build_assertion_item_forwards_signature_with_no_constructor() {
        let built = make_built(JsonAbi::default());
        let assertion = CredibleAssertion {
            file: "src/A.a.sol:A".to_string(),
            args: vec![],
        };

        let item = build_assertion_item(&assertion, &built, "A").expect("builds item");

        let sig = item
            .constructor_abi_signature
            .as_ref()
            .expect("signature is forwarded");
        assert_eq!(sig.as_str(), "constructor()");
        assert!(item.args.is_empty());
    }

    #[test]
    fn duplicate_contract_name_releases_the_configured_source() {
        let project = duplicate_guard_project();
        let (file, flattened) = released_source(&project).expect("duplicate Guard project builds");

        assert!(file.contains("ZStrong.a.sol"), "release file was {file}");
        assert!(
            flattened.contains("return 999"),
            "configured ZStrong.a.sol:Guard was replaced by another Guard\n{flattened}"
        );
        assert!(
            !flattened.contains("return 1;"),
            "release source is the weak duplicate\n{flattened}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn equivalent_source_spellings_release_the_configured_source() {
        let project = duplicate_guard_project();
        let canonical = project.path().canonicalize().expect("canonical root");
        let links = tempfile::tempdir().expect("symlink dir");
        let alias = links.path().join("alias");
        std::os::unix::fs::symlink(&canonical, &alias).expect("symlink project");

        for file in [
            "./assertions/src/ZStrong.a.sol:Guard".to_string(),
            "assertions//src/ZStrong.a.sol:Guard".to_string(),
            "assertions/src/./ZStrong.a.sol:Guard".to_string(),
            "assertions/src/../src/ZStrong.a.sol:Guard".to_string(),
            r"assertions\src\ZStrong.a.sol:Guard".to_string(),
            format!(
                "{}/assertions/src/ZStrong.a.sol:Guard",
                project.path().display()
            ),
            format!("{}/assertions/src/ZStrong.a.sol:Guard", canonical.display()),
            format!("{}/assertions/src/ZStrong.a.sol:Guard", alias.display()),
        ] {
            configure_assertion(&project, &file);
            let (_, flattened) =
                released_source(&project).unwrap_or_else(|err| panic!("{file}: {err}"));
            assert!(
                flattened.contains("return 999"),
                "{file} released\n{flattened}"
            );
        }
    }

    #[test]
    fn a_path_to_a_different_file_fails_closed() {
        let project = duplicate_guard_project();
        for file in [
            "assertions/ZStrong.a.sol:Guard",
            "assertions/src/../ZStrong.a.sol:Guard",
            "src/ZStrong.a.sol:Guard",
            "assertions/src/Missing.a.sol:Guard",
        ] {
            configure_assertion(&project, file);
            let err = released_source(&project).expect_err(file);
            assert!(matches!(err, ApplyError::BuildFailed(_)), "{file}: {err}");
        }

        configure_assertion(&project, "assertions/src/AWeak.a.sol:Guard");
        let (_, flattened) = released_source(&project).expect("AWeak builds");
        assert!(flattened.contains("return 1;"), "{flattened}");
    }

    #[test]
    fn padded_identity_releases_the_trimmed_contract_name() {
        let project = duplicate_guard_project();
        for file in [
            " assertions/src/ZStrong.a.sol:Guard ",
            "assertions/src/ZStrong.a.sol : Guard",
        ] {
            configure_assertion(&project, file);
            let credible =
                CredibleToml::from_path(&project.path().join("assertions/credible.toml"))
                    .expect("credible.toml parses");
            let (payload, _) = ApplyArgs::build_payload(&credible, project.path())
                .unwrap_or_else(|err| panic!("{file}: {err}"));
            let assertion = &payload.contracts.get("target").expect("target").assertions[0];
            assert_eq!(assertion.contract_name.as_str(), "Guard", "{file}");
            assert!(
                assertion.flattened_source.as_str().contains("return 999"),
                "{file}"
            );
        }
    }

    #[test]
    fn malformed_identity_is_rejected_before_building() {
        let project = duplicate_guard_project();
        for file in [
            "assertions/src/AWeak.a.sol:Ignored:Guard",
            "assertions/src/ZStrong.a.sol:",
            "assertions/src/ZStrong.a.sol: ",
        ] {
            configure_assertion(&project, file);
            let err = released_source(&project).expect_err(file);
            assert!(matches!(err, ApplyError::InvalidConfig(_)), "{file}: {err}");
        }
    }

    #[test]
    fn config_entry_must_name_its_source_file() {
        let project = duplicate_guard_project();
        for file in ["Guard", " Guard ", ":Guard", " : Guard"] {
            configure_assertion(&project, file);
            let err = released_source(&project).expect_err(file);
            assert!(
                matches!(&err, ApplyError::InvalidConfig(message) if message.contains("source")),
                "{file}: {err}"
            );
        }
    }

    #[test]
    fn config_path_without_its_directory_lists_the_built_sources() {
        let project = duplicate_guard_project();
        configure_assertion(&project, "ZStrong.a.sol:Guard");

        let err = released_source(&project).expect_err("dir-less path must not resolve");

        let message = err.to_string();
        assert!(
            message.contains("assertions/src/AWeak.a.sol")
                && message.contains("assertions/src/ZStrong.a.sol"),
            "{message}"
        );
    }

    #[test]
    fn config_error_names_credible_toml_once() {
        let project = duplicate_guard_project();
        configure_assertion(&project, "Guard");

        let err = released_source(&project).expect_err("bare config entry");

        assert_eq!(
            err.to_string(),
            "Invalid credible.toml: assertion `Guard` must name its source file, such as \
             assertions/src/Guard.a.sol:Guard"
        );
    }

    /// Copies the two-`Guard` fixture (`AWeak` returns 1, `ZStrong` returns 999)
    /// into a temp project whose credible.toml names ZStrong.a.sol:Guard.
    fn duplicate_guard_project() -> tempfile::TempDir {
        let fixture = duplicate_guard_fixture();
        let project = tempfile::tempdir().expect("temp project");
        for file in [
            "foundry.toml",
            "assertions/credible.toml",
            "assertions/src/AWeak.a.sol",
            "assertions/src/ZStrong.a.sol",
        ] {
            let target = project.path().join(file);
            std::fs::create_dir_all(target.parent().expect("fixture file has a parent"))
                .expect("fixture dir");
            std::fs::copy(fixture.join(file), target).expect("copy fixture file");
        }
        project
    }

    fn duplicate_guard_fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../cli/tests/fixtures/duplicate-guard")
    }

    /// Points the fixture's only assertion at `file`.
    fn configure_assertion(project: &tempfile::TempDir, file: &str) {
        let toml =
            std::fs::read_to_string(duplicate_guard_fixture().join("assertions/credible.toml"))
                .expect("fixture credible.toml")
                .replace(
                    "\"assertions/src/ZStrong.a.sol:Guard\"",
                    &format!("'{file}'"),
                );
        std::fs::write(project.path().join("assertions/credible.toml"), toml)
            .expect("write credible.toml");
    }

    /// Builds the release payload and returns the file and flattened source it would upload.
    fn released_source(project: &tempfile::TempDir) -> Result<(String, String), ApplyError> {
        let credible = CredibleToml::from_path(&project.path().join("assertions/credible.toml"))?;
        let (payload, _) = ApplyArgs::build_payload(&credible, project.path())?;
        let assertion = &payload
            .contracts
            .get("target")
            .expect("target contract")
            .assertions[0];
        Ok((
            assertion.file.as_str().to_string(),
            assertion.flattened_source.as_str().to_string(),
        ))
    }

    fn release_body_with_inputs(large_input: &str, small_input: &str) -> ProjectsCreateReleaseBody {
        serde_json::from_value(json!({
            "assertionsDir": "assertions",
            "environment": "production",
            "contracts": {
                "vault": {
                    "address": "0x0000000000000000000000000000000000000001",
                    "name": "Vault",
                    "assertions": [{
                        "file": "src/Large.a.sol",
                        "args": [],
                        "bytecode": "0x6080",
                        "flattenedSource": "contract Large {}",
                        "compilerInput": large_input,
                        "compilerSourcePath": "src/Large.a.sol",
                        "compilerVersion": "0.8.28",
                        "contractName": "Large",
                        "evmVersion": "paris",
                        "optimizerRuns": 200
                    }]
                },
                "other": {
                    "address": "0x0000000000000000000000000000000000000002",
                    "name": "Other",
                    "assertions": [{
                        "file": "src/Small.a.sol",
                        "args": [],
                        "bytecode": "0x6080",
                        "flattenedSource": "contract Small {}",
                        "compilerInput": small_input,
                        "compilerSourcePath": "src/Small.a.sol",
                        "compilerVersion": "0.8.28",
                        "contractName": "Small",
                        "evmVersion": "paris",
                        "optimizerRuns": 200
                    }]
                }
            }
        }))
        .expect("release body")
    }

    /// Builds a body whose serialized size is exactly `target` bytes.
    ///
    /// The large entry's `compilerInput` is ASCII, so each extra character
    /// adds one serialized byte.
    fn payload_of_serialized_size(target: usize) -> ProjectsCreateReleaseBody {
        let payload = release_body_with_inputs("x", "{}");
        let size = serde_json::to_vec(&payload).expect("serialize").len();
        assert!(size < target, "base payload is already {size} bytes");
        let payload = release_body_with_inputs(&format!("x{}", "a".repeat(target - size)), "{}");
        let size = serde_json::to_vec(&payload).expect("serialize").len();
        assert_eq!(size, target);
        payload
    }

    #[test]
    fn release_body_at_the_hosted_limit_is_accepted() {
        let payload = payload_of_serialized_size(RELEASE_BODY_MAX_BYTES);
        check_release_body(payload, RELEASE_BODY_MAX_BYTES).expect("limit is inclusive");
    }

    #[test]
    fn release_body_limit_takes_a_positive_override_and_rejects_others() {
        use std::ffi::OsStr;

        assert_eq!(release_body_limit(None).expect("default"), 4_400_000);
        assert_eq!(
            release_body_limit(Some(OsStr::new("20000000"))).expect("override"),
            20_000_000
        );
        for bad in ["", "0", "-1", "4.5MB", " 20000000"] {
            assert!(
                matches!(
                    release_body_limit(Some(OsStr::new(bad))),
                    Err(ApplyError::InvalidReleaseBodyLimit(ref value)) if value == bad
                ),
                "{bad:?} was accepted"
            );
        }
    }

    #[test]
    fn release_body_just_over_the_hosted_limit_is_rejected() {
        let payload = payload_of_serialized_size(RELEASE_BODY_MAX_BYTES + 1);
        let size = RELEASE_BODY_MAX_BYTES + 1;

        let err = check_release_body(payload, RELEASE_BODY_MAX_BYTES).expect_err("over limit");
        match err {
            ApplyError::ReleaseBodyTooLarge {
                size: reported,
                limit,
                largest,
            } => {
                assert_eq!(reported, size);
                assert_eq!(limit, RELEASE_BODY_MAX_BYTES);
                assert_eq!(largest[0].contract, "vault");
                assert_eq!(largest[0].file, "src/Large.a.sol");
                assert_eq!(largest[0].contract_name, "Large");
                assert!(largest[0].bytes > largest[1].bytes);
                assert_eq!(largest[1].file, "src/Small.a.sol");
                let message = ApplyError::ReleaseBodyTooLarge {
                    size: reported,
                    limit,
                    largest,
                }
                .to_string();
                assert!(message.contains(&reported.to_string()), "{message}");
                assert!(message.contains(&limit.to_string()), "{message}");
                assert!(message.contains("src/Large.a.sol"), "{message}");
            }
            other => panic!("unexpected error: {other}"),
        }
    }
}
