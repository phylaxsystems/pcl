//! Broadcast glue: fetch backend-computed calldata, sign and submit it
//! on-chain, then confirm the mutation with the API.
//!
//! Mirrors the dapp's browser-wallet flows (see
//! `packages/hooks/src/hooks/api/use-release-deploy.ts` and friends in the
//! credible-layer-dapp repo). Removal and manager transactions are signed only
//! when they equal the `StateOracle.batch` pcl rebuilds (see `signed_batch`).

use super::{
    ApiArgs,
    ApiCommandError,
    HttpMethod,
    ProtocolManagerArgs,
    ReleasesArgs,
    WorkflowOperation,
    runtime_types::{
        WorkflowCallResult,
        WorkflowRequest,
    },
};
use crate::{
    config::CliConfig,
    diff::{
        AssertionChangeType,
        ReleaseDiff,
    },
    onchain::{
        TxArgs,
        TxOutcome,
        TxSender,
        encode_batch,
    },
    wallet::{
        WalletArgs,
        sign_personal,
    },
};
use alloy_primitives::{
    Address,
    B256,
    Bytes,
};
use alloy_rpc_types_eth::TransactionRequest;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{
    SolInterface,
    sol,
};
use chrono::{
    DateTime,
    SecondsFormat,
};
use colored::Colorize;
use pcl_common::args::CliArgs;
use serde::Deserialize;
use serde_json::{
    Value,
    json,
};
use std::{
    collections::{
        HashMap,
        HashSet,
    },
    fmt::Write as _,
    path::Path,
};
use uuid::Uuid;

/// Shared flags for commands that can sign and submit transactions.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct BroadcastArgs {
    /// Sign and submit the transaction on-chain, then confirm it with the API
    #[arg(long)]
    pub broadcast: bool,

    /// Skip the interactive broadcast confirmation prompt
    #[arg(long)]
    pub yes: bool,

    #[command(flatten)]
    pub wallet: WalletArgs,

    #[command(flatten)]
    pub tx: TxArgs,
}

// ---------------------------------------------------------------------------
// Response shapes (mirroring the dapp zod schemas; tolerate extra fields)
// ---------------------------------------------------------------------------

/// `GET /projects/{id}/releases/{rid}/deploy-calldata`
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReleaseDeployCalldataResponse {
    chain_id: u64,
    state_oracle_address: Address,
    #[serde(default)]
    calldata: Vec<Bytes>,
    is_noop: bool,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    operations: Vec<DeployOperation>,
    /// The confirmation count the platform's chain profile requires before
    /// it accepts the deploy confirmation. Authoritative when present; the
    /// static per-chain fallback applies otherwise.
    #[serde(default, alias = "required_confirmations")]
    required_confirmations: Option<u64>,
}

/// The deploy-calldata envelope without `operations`.
///
/// Broadcast reads this from the borrowed body so a large batch is not copied
/// before the first operation is checked. Operations are decoded separately,
/// and a bad entry is a signing refusal.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReleaseDeployCalldataEnvelope {
    chain_id: u64,
    state_oracle_address: Address,
    #[serde(default)]
    calldata: Vec<Bytes>,
    is_noop: bool,
    #[serde(default)]
    message: Option<String>,
    #[serde(default, alias = "required_confirmations")]
    required_confirmations: Option<u64>,
}

/// One entry of the deploy-calldata `operations` list, paired 1:1 with
/// `calldata`.
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum DeployOperation {
    RegisterAssertionAdopter {
        adopter_address: Address,
        verifier_address: Address,
    },
    RemoveAssertion {
        adopter_address: Address,
        assertion_id: B256,
    },
    AddAssertion {
        adopter_address: Address,
        assertion_id: B256,
    },
}

sol! {
    /// The `StateOracle` calls a release deploy batches. `addAssertion` is
    /// 0.2.0's signature, then 0.4.0's, which adds the DA verifier.
    interface DeployCalls {
        function registerAssertionAdopter(address contractAddress, address adminVerifier, bytes data);
        function removeAssertion(address contractAddress, bytes32 assertionId);
        function addAssertion(address contractAddress, bytes32 assertionId, bytes metadata, bytes proof);
        function addAssertion(address contractAddress, bytes32 assertionId, address daVerifier, bytes metadata, bytes proof);
    }
}

/// `GET /projects/{id}/releases/{rid}/remove-calldata`
#[derive(Debug, Deserialize)]
struct ReleaseRemoveCalldataResponse {
    to: Address,
    data: Bytes,
    #[serde(default, alias = "chainId")]
    chain_id: Option<u64>,
    #[serde(default)]
    assertions: Vec<Value>,
    #[serde(default, alias = "requiredConfirmations")]
    required_confirmations: Option<u64>,
}

/// `GET /projects/{id}/protocol-manager/nonce`
#[derive(Debug, Deserialize)]
struct ProtocolManagerNonceResponse {
    nonce: String,
    message: String,
    #[serde(default)]
    expires_at: Option<String>,
}

/// `GET /projects/{id}/protocol-manager/transfer-calldata` (mode union)
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum TransferMode {
    Direct,
    Onchain,
}

#[derive(Debug, Deserialize)]
struct TransferCalldataResponse {
    mode: TransferMode,
    #[serde(default)]
    chain_id: Option<u64>,
    #[serde(default)]
    to: Option<Address>,
    #[serde(default)]
    calldata: Option<Bytes>,
    #[serde(default)]
    contracts: Vec<BoundContractCall>,
    #[serde(default, alias = "requiredConfirmations")]
    required_confirmations: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct BoundContractCall {
    address: Address,
    calldata: Bytes,
}

struct DirectHandover<'a> {
    new_manager: &'a str,
    new_manager_address: Address,
    calldata_body: &'a Value,
    next_actions: Vec<String>,
}

struct TransferChallenge<'a> {
    project: &'a str,
    current_manager: Address,
    new_manager: Address,
    chain_id: u64,
}

struct TransferProof {
    nonce: String,
    signature: String,
}

/// The message `buildTransferChallenge` returns for a direct handover.
///
/// `packages/dapp-api/src/v1/routers/projects/protocol-manager.ts` joins these
/// lines with `\n`. Managers are lowercased. Expiry is
/// `new Date(expiresAt).toISOString()`, which is UTC with milliseconds.
fn transfer_challenge_message(
    project_id: &str,
    current_manager: Address,
    new_manager: Address,
    chain_id: u64,
    nonce: &str,
    expires_at: &str,
) -> Result<String, ApiCommandError> {
    if nonce.is_empty() || nonce.contains(['\n', '\r']) {
        return Err(ApiCommandError::UnexpectedResponse {
            endpoint: "protocol-manager/nonce",
            reason: "nonce is empty or spans more than one line".to_string(),
        });
    }
    let expiry = DateTime::parse_from_rfc3339(expires_at)
        .map_err(|_| {
            ApiCommandError::UnexpectedResponse {
                endpoint: "protocol-manager/nonce",
                reason: format!("expires_at {expires_at} is not an RFC3339 timestamp"),
            }
        })?
        .to_utc()
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let current_manager = current_manager.to_string().to_ascii_lowercase();
    let new_manager = new_manager.to_string().to_ascii_lowercase();
    Ok([
        "Credible Layer — Transfer Protocol Manager",
        "",
        &format!("Project: {project_id}"),
        &format!("Current Manager: {current_manager}"),
        &format!("New Manager: {new_manager}"),
        &format!("Chain ID: {chain_id}"),
        &format!("Nonce: {nonce}"),
        &format!("Expiry: {expiry}"),
        "",
        "Sign this message to authorize this protocol manager transfer. Both the current and new manager must sign before a direct change takes effect.",
    ]
    .join("\n"))
}

/// `GET /projects/{id}/protocol-manager/accept-calldata`
#[derive(Debug, Deserialize)]
struct AcceptCalldataResponse {
    chain_id: u64,
    to: Address,
    calldata: Bytes,
    #[serde(default)]
    contracts: Vec<BoundContractCall>,
    #[serde(default, alias = "requiredConfirmations")]
    required_confirmations: Option<u64>,
}

fn parse_response<T: serde::de::DeserializeOwned>(
    endpoint: &'static str,
    body: &Value,
) -> Result<T, ApiCommandError> {
    serde_json::from_value(body.clone()).map_err(|e| {
        ApiCommandError::UnexpectedResponse {
            endpoint,
            reason: e.to_string(),
        }
    })
}

/// Parses deploy-calldata and refuses an operation list pcl cannot show.
///
/// Envelope shape errors stay `api.unexpected_response`. A noop that lists
/// operations is the same shape error, even when an entry does not decode:
/// there is no calldata to sign. On a non-noop, an unknown operation type or
/// a missing field is a signing refusal, so the caller still gets the manual
/// route.
fn parse_release_deploy_calldata(
    project: &str,
    release_id: &str,
    body: &Value,
) -> Result<ReleaseDeployCalldataResponse, ApiCommandError> {
    let operations = match body.get("operations") {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(items)) => items.as_slice(),
        Some(_) => {
            return Err(ApiCommandError::UnexpectedResponse {
                endpoint: "deploy-calldata",
                reason: "operations is not an array".to_string(),
            });
        }
    };
    // Read the envelope from the borrowed body. The raw response is returned
    // later, and a large batch should not be copied before the first check.
    let envelope = ReleaseDeployCalldataEnvelope::deserialize(body).map_err(|error| {
        ApiCommandError::UnexpectedResponse {
            endpoint: "deploy-calldata",
            reason: error.to_string(),
        }
    })?;
    if envelope.is_noop {
        if !envelope.calldata.is_empty() {
            return Err(ApiCommandError::UnexpectedResponse {
                endpoint: "deploy-calldata",
                reason: "noop response unexpectedly included transaction calldata".to_string(),
            });
        }
        if !operations.is_empty() {
            return Err(ApiCommandError::UnexpectedResponse {
                endpoint: "deploy-calldata",
                reason: "noop response unexpectedly included operations".to_string(),
            });
        }
    }
    Ok(ReleaseDeployCalldataResponse {
        chain_id: envelope.chain_id,
        state_oracle_address: envelope.state_oracle_address,
        calldata: envelope.calldata,
        is_noop: envelope.is_noop,
        message: envelope.message,
        operations: decode_deploy_operations(project, release_id, operations)?,
        required_confirmations: envelope.required_confirmations,
    })
}

fn decode_deploy_operations(
    project: &str,
    release_id: &str,
    operations: &[Value],
) -> Result<Vec<DeployOperation>, ApiCommandError> {
    operations
        .iter()
        .map(|operation| {
            DeployOperation::deserialize(operation).map_err(|_| {
                unshowable_operations(project, release_id, "an operation cannot be decoded")
            })
        })
        .collect()
}

/// Rejects internally inconsistent deploy-calldata responses before either
/// confirming a noop or spending gas on an empty batch.
///
/// The platform's real noop has both lists empty. A noop that still lists
/// operations is refused here, before the caller tells the user there is
/// nothing to send and posts the deploy confirmation.
fn validate_release_deploy_calldata(
    calldata: &ReleaseDeployCalldataResponse,
) -> Result<(), ApiCommandError> {
    match (
        calldata.is_noop,
        calldata.calldata.is_empty(),
        calldata.operations.is_empty(),
    ) {
        (true, true, true) | (false, false, _) => Ok(()),
        (true, false, _) => {
            Err(ApiCommandError::UnexpectedResponse {
                endpoint: "deploy-calldata",
                reason: "noop response unexpectedly included transaction calldata".to_string(),
            })
        }
        (true, true, false) => {
            Err(ApiCommandError::UnexpectedResponse {
                endpoint: "deploy-calldata",
                reason: "noop response unexpectedly included operations".to_string(),
            })
        }
        (false, true, _) => {
            Err(ApiCommandError::UnexpectedResponse {
                endpoint: "deploy-calldata",
                reason: "non-noop response did not include transaction calldata".to_string(),
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Shared plumbing
// ---------------------------------------------------------------------------

/// Builds the refusal for an API transaction pcl will not sign, carrying the
/// manual route an operator can use instead.
fn refusal(action: &'static str, manual_route: Vec<String>) -> impl Fn(String) -> ApiCommandError {
    move |reason| {
        ApiCommandError::CalldataRefused {
            action,
            reason,
            manual_route: manual_route.clone(),
        }
    }
}

async fn resolve_signer(
    wallet: &WalletArgs,
    cli_args: &CliArgs,
) -> Result<PrivateKeySigner, ApiCommandError> {
    Ok(wallet.signer(cli_args.human_output()).await?)
}

/// The transfer prompt counts the contracts just checked against the active
/// release. The server's optional `total_contracts` defaults to zero and is
/// not the count the operator confirms.
fn transfer_prompt(new_manager: &str, verified_contracts: usize) -> String {
    format!("transfer protocol manager to {new_manager} ({verified_contracts} contract(s))")
}

/// Checks each signed calldata entry against its listed operation and the
/// reviewed release.
///
/// Machine mode uses this directly. Human mode goes through
/// [`release_deploy_confirmation`], which formats the summary only when that
/// text will be shown.
fn ensure_deploy_operations_match(
    project: &str,
    release_id: &str,
    calldata: &ReleaseDeployCalldataResponse,
    diff: &ReleaseDiff,
) -> Result<(), ApiCommandError> {
    review_deploy_operations(project, release_id, calldata, diff, None)
}

/// The human summary of what the signed calldata does. Refuses unless each
/// entry matches its listed operation and a reviewed assertion, and includes
/// that assertion's constructor arguments and old/new ids.
fn release_deploy_confirmation(
    project: &str,
    release_id: &str,
    calldata: &ReleaseDeployCalldataResponse,
    diff: &ReleaseDiff,
) -> Result<String, ApiCommandError> {
    let mut lines = Vec::new();
    review_deploy_operations(project, release_id, calldata, diff, Some(&mut lines))?;
    Ok(format!(
        "StateOracle.batch with {} operation(s) for release {release_id}\n{}",
        lines.len(),
        lines.join("\n")
    ))
}

fn review_deploy_operations(
    project: &str,
    release_id: &str,
    calldata: &ReleaseDeployCalldataResponse,
    diff: &ReleaseDiff,
    mut lines: Option<&mut Vec<String>>,
) -> Result<(), ApiCommandError> {
    if calldata.operations.is_empty() || calldata.operations.len() != calldata.calldata.len() {
        return Err(unshowable_operations(
            project,
            release_id,
            "the operation list does not cover every calldata entry",
        ));
    }

    let reviewed = index_reviewed_release(diff);
    let mut decoded = Vec::with_capacity(calldata.operations.len());
    for (operation, data) in calldata.operations.iter().zip(&calldata.calldata) {
        let call = decode_deploy_call(project, release_id, data)?;
        if deploy_operation(&call) != *operation {
            return Err(unshowable_operations(
                project,
                release_id,
                "an operation does not match its calldata",
            ));
        }
        if let Some(reason) = unexpected_signed_payload(&call) {
            return Err(unshowable_operations(project, release_id, reason));
        }
        decoded.push(call);
    }
    let batch_adds = batch_add_adopters(&decoded);
    for call in &decoded {
        let identity = bind_reviewed_operation(project, release_id, &reviewed, &batch_adds, call)?;
        if let Some(lines) = lines.as_mut() {
            let mut line = deploy_operation_line(call);
            if let Some(identity) = identity {
                append_reviewed_identity(&mut line, &identity);
            }
            lines.push(line);
        }
    }
    Ok(())
}

fn batch_add_adopters(calls: &[DeployCalls::DeployCallsCalls]) -> HashSet<String> {
    use DeployCalls::DeployCallsCalls as Call;
    calls
        .iter()
        .filter_map(|call| {
            match call {
                Call::addAssertion_0(call) => Some(address_key(call.contractAddress)),
                Call::addAssertion_1(call) => Some(address_key(call.contractAddress)),
                Call::registerAssertionAdopter(_) | Call::removeAssertion(_) => None,
            }
        })
        .collect()
}

/// The diff from `projects.getReleaseDiff`. Standalone broadcast has no
/// earlier preview, so the approval prompt reads `{ activeRelease, diff }`
/// here. `projects.getRelease` is the release detail and does not carry it.
fn reviewed_release_diff(body: &Value) -> Result<ReleaseDiff, ApiCommandError> {
    let Some(diff) = release_diff_body(body) else {
        return Err(ApiCommandError::UnexpectedResponse {
            endpoint: "release-diff",
            reason: "reviewed release diff is missing".to_string(),
        });
    };
    serde_json::from_value(diff.clone()).map_err(|error| {
        ApiCommandError::UnexpectedResponse {
            endpoint: "release-diff",
            reason: error.to_string(),
        }
    })
}

/// `GET .../releases/{id}/diff` returns `{ activeRelease, diff }`.
/// `activeRelease` is null when the project has no active release.
fn release_diff_body(body: &Value) -> Option<&Value> {
    let active_ok = match body.get("activeRelease") {
        Some(Value::Null) => true,
        Some(active) => {
            active.get("id").and_then(Value::as_str).is_some()
                && active
                    .get("releaseNumber")
                    .and_then(Value::as_u64)
                    .is_some()
        }
        None => false,
    };
    if !active_ok {
        return None;
    }
    body.get("diff").filter(|diff| !diff.is_null())
}

#[derive(Clone, Copy)]
struct ReviewedAssertion<'a> {
    file: &'a str,
    args: &'a [String],
    assertion_id: Option<&'a str>,
    previous_assertion_id: Option<&'a str>,
}

struct ReviewedRelease<'a> {
    adds: HashMap<(String, String), Vec<ReviewedAssertion<'a>>>,
    removes: HashMap<(String, String), Vec<ReviewedAssertion<'a>>>,
    /// Adopter addresses that have a reviewed addition, lowercase.
    /// Registration is only for an adopter that needs an add.
    add_adopters: HashSet<String>,
}

fn index_reviewed_release(diff: &ReleaseDiff) -> ReviewedRelease<'_> {
    let mut reviewed = ReviewedRelease {
        adds: HashMap::new(),
        removes: HashMap::new(),
        add_adopters: HashSet::new(),
    };
    for entry in diff.contracts.values() {
        let (old, new) = reviewed_adopters(entry);
        for assertion in &entry.assertions {
            let identity = ReviewedAssertion {
                file: assertion.file.as_deref().unwrap_or("(unknown)"),
                args: &assertion.args,
                assertion_id: assertion.assertion_id.as_deref().map(String::as_str),
                previous_assertion_id: assertion
                    .previous_assertion_id
                    .as_deref()
                    .map(String::as_str),
            };
            match assertion.change_type {
                // Unchanged rows stay in the desired target. The chain can
                // still be missing one, and deploy-calldata then adds it back.
                AssertionChangeType::Added | AssertionChangeType::Unchanged => {
                    if let Some(id) = identity.assertion_id {
                        reviewed.add_adopters.insert(new.clone());
                        reviewed
                            .adds
                            .entry(identity_key(&new, id))
                            .or_default()
                            .push(identity);
                    }
                }
                AssertionChangeType::Removed => {
                    if let Some(id) = identity.previous_assertion_id.or(identity.assertion_id) {
                        reviewed
                            .removes
                            .entry(identity_key(&old, id))
                            .or_default()
                            .push(identity);
                    }
                }
                AssertionChangeType::Modified => {
                    if let Some(id) = identity.assertion_id {
                        reviewed.add_adopters.insert(new.clone());
                        reviewed
                            .adds
                            .entry(identity_key(&new, id))
                            .or_default()
                            .push(identity);
                    }
                    if let Some(id) = identity.previous_assertion_id {
                        reviewed
                            .removes
                            .entry(identity_key(&old, id))
                            .or_default()
                            .push(identity);
                    }
                }
            }
        }
    }
    reviewed
}

fn reviewed_adopters(
    entry: &dapp_api_client::generated::client::types::ProjectsCreateReleaseResponseDiffContractsValue,
) -> (String, String) {
    let current = entry.address.to_ascii_lowercase();
    entry
        .metadata_changes
        .as_ref()
        .and_then(|meta| meta.address.as_ref())
        .map_or((current.clone(), current), |change| {
            (
                change.from.to_ascii_lowercase(),
                change.to.to_ascii_lowercase(),
            )
        })
}

fn identity_key(adopter: &str, assertion_id: &str) -> (String, String) {
    (
        adopter.to_ascii_lowercase(),
        assertion_id.to_ascii_lowercase(),
    )
}

fn address_key(address: Address) -> String {
    format!("{address:#x}")
}

fn word_key(word: B256) -> String {
    format!("{word:#x}")
}

/// Registration data and add-assertion metadata are empty in the calldata this
/// workflow signs. A different canonical value would otherwise compare equal
/// and render the same confirmation.
fn unexpected_signed_payload(call: &DeployCalls::DeployCallsCalls) -> Option<&'static str> {
    use DeployCalls::DeployCallsCalls as Call;
    match call {
        Call::registerAssertionAdopter(call) if !call.data.is_empty() => {
            Some("registration data is not the empty value this workflow signs")
        }
        Call::addAssertion_0(call) if !call.metadata.is_empty() => {
            Some("addAssertion metadata is not the empty value this workflow signs")
        }
        Call::addAssertion_1(call) if !call.metadata.is_empty() => {
            Some("addAssertion metadata is not the empty value this workflow signs")
        }
        _ => None,
    }
}

fn bind_reviewed_operation<'a>(
    project: &str,
    release_id: &str,
    reviewed: &ReviewedRelease<'a>,
    batch_adds: &HashSet<String>,
    call: &DeployCalls::DeployCallsCalls,
) -> Result<Option<ReviewedAssertion<'a>>, ApiCommandError> {
    use DeployCalls::DeployCallsCalls as Call;
    match call {
        Call::registerAssertionAdopter(call) => {
            let adopter = address_key(call.contractAddress);
            if reviewed.add_adopters.contains(&adopter) && batch_adds.contains(&adopter) {
                Ok(None)
            } else {
                Err(unshowable_operations(
                    project,
                    release_id,
                    "a registration has no reviewed addition for that adopter",
                ))
            }
        }
        Call::removeAssertion(call) => {
            Ok(Some(one_reviewed_assertion(
                project,
                release_id,
                &reviewed.removes,
                call.contractAddress,
                call.assertionId,
            )?))
        }
        Call::addAssertion_0(call) => {
            Ok(Some(one_reviewed_assertion(
                project,
                release_id,
                &reviewed.adds,
                call.contractAddress,
                call.assertionId,
            )?))
        }
        Call::addAssertion_1(call) => {
            Ok(Some(one_reviewed_assertion(
                project,
                release_id,
                &reviewed.adds,
                call.contractAddress,
                call.assertionId,
            )?))
        }
    }
}

fn one_reviewed_assertion<'a>(
    project: &str,
    release_id: &str,
    index: &HashMap<(String, String), Vec<ReviewedAssertion<'a>>>,
    adopter: Address,
    assertion_id: B256,
) -> Result<ReviewedAssertion<'a>, ApiCommandError> {
    let key = (address_key(adopter), word_key(assertion_id));
    match index.get(&key).map(Vec::as_slice) {
        Some([identity]) => Ok(*identity),
        Some([_, _, ..]) => {
            Err(unshowable_operations(
                project,
                release_id,
                "an operation matches more than one reviewed assertion",
            ))
        }
        _ => {
            Err(unshowable_operations(
                project,
                release_id,
                "an operation is not in the reviewed release",
            ))
        }
    }
}

fn append_reviewed_identity(line: &mut String, identity: &ReviewedAssertion<'_>) {
    let file = crate::diff::shown(identity.file);
    let assertion = identity.assertion_id.unwrap_or("(none)");
    let previous = identity.previous_assertion_id.unwrap_or("(none)");
    write!(
        line,
        "\n    file: {file}\n    assertion: {assertion}\n    previous: {previous}"
    )
    .unwrap();
    if identity.args.is_empty() {
        line.push_str("\n    args: (none)");
        return;
    }
    line.push_str("\n    args:");
    for arg in identity.args {
        let shown = crate::diff::shown(arg);
        write!(line, "\n      {shown}").unwrap();
    }
}

fn decode_deploy_call(
    project: &str,
    release_id: &str,
    data: &[u8],
) -> Result<DeployCalls::DeployCallsCalls, ApiCommandError> {
    use DeployCalls::DeployCallsCalls as Call;
    // Require canonical encoding with no trailing or otherwise unparsed bytes.
    Call::abi_decode_validate(data)
        .ok()
        .filter(|call| call.abi_encode() == data)
        .ok_or_else(|| {
            unshowable_operations(
                project,
                release_id,
                "a calldata entry is not a known StateOracle deploy call",
            )
        })
}

fn deploy_operation(call: &DeployCalls::DeployCallsCalls) -> DeployOperation {
    use DeployCalls::DeployCallsCalls as Call;
    match call {
        Call::registerAssertionAdopter(c) => {
            DeployOperation::RegisterAssertionAdopter {
                adopter_address: c.contractAddress,
                verifier_address: c.adminVerifier,
            }
        }
        Call::removeAssertion(c) => {
            DeployOperation::RemoveAssertion {
                adopter_address: c.contractAddress,
                assertion_id: c.assertionId,
            }
        }
        Call::addAssertion_0(c) => {
            DeployOperation::AddAssertion {
                adopter_address: c.contractAddress,
                assertion_id: c.assertionId,
            }
        }
        Call::addAssertion_1(c) => {
            DeployOperation::AddAssertion {
                adopter_address: c.contractAddress,
                assertion_id: c.assertionId,
            }
        }
    }
}

fn deploy_operation_line(call: &DeployCalls::DeployCallsCalls) -> String {
    use DeployCalls::DeployCallsCalls as Call;
    match call {
        Call::registerAssertionAdopter(c) => {
            format!(
                "  registerAssertionAdopter adopter {} verifier {}",
                c.contractAddress, c.adminVerifier
            )
        }
        Call::removeAssertion(c) => {
            format!(
                "  removeAssertion adopter {} assertion {}",
                c.contractAddress, c.assertionId
            )
        }
        Call::addAssertion_0(c) => {
            format!(
                "  addAssertion adopter {} assertion {}",
                c.contractAddress, c.assertionId
            )
        }
        Call::addAssertion_1(c) => {
            format!(
                "  addAssertion adopter {} assertion {} da verifier {}",
                c.contractAddress, c.assertionId, c.daVerifier
            )
        }
    }
}

fn unshowable_operations(project: &str, release_id: &str, reason: &str) -> ApiCommandError {
    refusal(
        "release deploy",
        vec![
            format!(
                "pcl releases calldata deploy {project} {release_id} --signer-address <external-wallet-address> --json"
            ),
            "Review the calldata, then sign {to: stateOracleAddress, data: StateOracle.batch(calldata)} with that external wallet; the platform builds the calldata for --signer-address".to_string(),
            format!(
                "After it lands, confirm it: pcl releases deploy {project} {release_id} --field mode=transaction --field txHash=<tx-hash> --json"
            ),
        ],
    )(format!(
        "the operation list cannot be shown: {reason}"
    ))
}

/// Interactive guard before spending gas. Machine mode treats `--broadcast`
/// itself as consent; human mode prompts unless `--yes`.
fn confirm_send(
    cli_args: &CliArgs,
    yes: bool,
    signer: Address,
    chain_id: u64,
    to: Address,
    summary: &str,
) -> Result<(), ApiCommandError> {
    if !cli_args.human_output() || yes {
        return Ok(());
    }
    eprintln!("{}", "About to broadcast a transaction".bold());
    eprintln!("  signer:   {signer}");
    eprintln!("  chain id: {chain_id}");
    eprintln!("  to:       {to}");
    eprintln!("  action:   {summary}");
    let confirmed = inquire::Confirm::new("Send this transaction?")
        .with_default(false)
        .prompt()
        .map_err(|_| ApiCommandError::BroadcastCancelled)?;
    if !confirmed {
        return Err(ApiCommandError::BroadcastCancelled);
    }
    Ok(())
}

/// Interactive guard before a mutating platform call that involves no
/// transaction (noop deploy confirmation, direct manager transfer). Machine
/// mode treats `--broadcast` itself as consent; human mode prompts unless
/// `--yes`.
fn confirm_mutation(cli_args: &CliArgs, yes: bool, summary: &str) -> Result<(), ApiCommandError> {
    if !cli_args.human_output() || yes {
        return Ok(());
    }
    eprintln!("{}", "About to confirm a platform mutation".bold());
    eprintln!("  action: {summary}");
    let confirmed = inquire::Confirm::new("Proceed?")
        .with_default(false)
        .prompt()
        .map_err(|_| ApiCommandError::BroadcastCancelled)?;
    if !confirmed {
        return Err(ApiCommandError::BroadcastCancelled);
    }
    Ok(())
}

fn progress(cli_args: &CliArgs, message: &str) {
    if cli_args.human_output() {
        eprintln!("{} {message}", "→".cyan());
    }
}

async fn send_tx(
    config: &CliConfig,
    cli_args: &CliArgs,
    tx_args: &TxArgs,
    signer: PrivateKeySigner,
    chain_id: u64,
    request: TransactionRequest,
    // The platform's requirement when the calldata response carries one; it
    // overrides the static per-chain fallback.
    platform_required: Option<u64>,
) -> Result<TxOutcome, ApiCommandError> {
    let rpc = tx_args.resolve_rpc(config, chain_id)?;
    let confirmations = tx_args.resolve_confirmations(config, chain_id, platform_required)?;
    let sender = TxSender::connect(rpc, signer, chain_id, tx_args.with_credible_rpc).await?;
    Ok(Box::pin(sender.send_and_confirm(
        request,
        confirmations,
        tx_args.timeout(),
        &|message: &str| progress(cli_args, message),
    ))
    .await?)
}

fn tx_value(outcome: &TxOutcome) -> Value {
    json!({
        "tx_hash": outcome.tx_hash,
        "chain_id": outcome.chain_id,
        "block_number": outcome.block_number,
        "gas_used": outcome.gas_used,
        "effective_gas_price": outcome.effective_gas_price.to_string(),
        "confirmations_waited": outcome.confirmations_waited,
    })
}

/// Follow-ups after a release deploys, shared with `pcl deploy`.
pub(crate) fn release_next_actions(
    project: impl std::fmt::Display,
    release_id: impl std::fmt::Display,
) -> Vec<String> {
    vec![
        format!("pcl releases show {project} {release_id}"),
        format!("pcl releases list {project}"),
    ]
}

fn broadcast_envelope(action: &str, data: Value, next_actions: Vec<String>) -> Value {
    crate::output::with_envelope_metadata(json!({
        "status": "ok",
        "action": action,
        "data": data,
        "next_actions": next_actions,
    }))
}

fn get_operation(
    operation_id: &'static str,
    project: &str,
    release_id: Option<&str>,
    query: Vec<(String, String)>,
) -> Result<WorkflowRequest, ApiCommandError> {
    let mut operation =
        WorkflowOperation::new(HttpMethod::Get, operation_id).path_param("project_id", project);
    if let Some(release_id) = release_id {
        operation = operation.path_param("release_id", release_id);
    }
    WorkflowRequest::from_operation(operation, query, None, true, Vec::<String>::new())
}

fn post_operation(
    operation_id: &'static str,
    project: &str,
    release_id: Option<&str>,
    body: &Value,
) -> Result<WorkflowRequest, ApiCommandError> {
    let mut operation =
        WorkflowOperation::new(HttpMethod::Post, operation_id).path_param("project_id", project);
    if let Some(release_id) = release_id {
        operation = operation.path_param("release_id", release_id);
    }
    WorkflowRequest::from_operation(
        operation,
        Vec::new(),
        Some(body.to_string()),
        true,
        Vec::<String>::new(),
    )
}

/// Wraps a confirmation-POST failure that happens *after* the transaction
/// landed so the caller always learns the tx hash and the confirm-only
/// command that retries just the platform confirmation.
fn confirm_after_tx(
    outcome: &TxOutcome,
    source: ApiCommandError,
    confirm_command: String,
) -> ApiCommandError {
    ApiCommandError::ConfirmAfterTx {
        tx_hash: outcome.tx_hash,
        confirm_command,
        source: Box::new(source),
    }
}

/// Whether the platform rejected a confirmation because the receipt does not
/// yet carry enough confirmations for its chain profile.
fn insufficient_confirmations(error: &ApiCommandError) -> bool {
    let ApiCommandError::HttpStatus { body, .. } = error else {
        return false;
    };
    ["code", "error", "message"]
        .iter()
        .filter_map(|key| body.get(*key).and_then(Value::as_str))
        .any(|value| {
            value
                .to_ascii_uppercase()
                .contains("INSUFFICIENT_CONFIRMATIONS")
        })
}

const CONFIRM_RETRY_MAX: u32 = 4;
const CONFIRM_RETRY_INITIAL: std::time::Duration = std::time::Duration::from_secs(5);
const CONFIRM_RETRY_MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(60);

impl ApiArgs {
    /// Fetches the chain id recorded on a project (used when a calldata
    /// response does not carry one).
    async fn project_chain_id(
        &self,
        config: &mut CliConfig,
        cli_args: &CliArgs,
        project: &str,
        request_log_path: &Path,
    ) -> Result<u64, ApiCommandError> {
        let request = get_operation("projects.getProject", project, None, Vec::new())?;
        let result = self
            .call_workflow_result(config, cli_args, &request, request_log_path)
            .await?;
        crate::deploy::project_chain_id(&result.body).ok_or(ApiCommandError::UnexpectedResponse {
            endpoint: "/projects/{project_id}",
            reason: "missing chain_id/project_networks".to_string(),
        })
    }

    /// UUID the release record's `projectId` must equal. A slug is resolved
    /// the same way the confirmation path is, so the comparison is not against
    /// the display name.
    async fn canonical_project_id(
        &self,
        config: &CliConfig,
        project: &str,
        request_log_path: &Path,
    ) -> Result<String, ApiCommandError> {
        if project.parse::<Uuid>().is_ok() {
            return Ok(project.to_string());
        }
        self.resolve_project_id(config, project, true, true, request_log_path)
            .await
    }

    /// POSTs the platform confirmation for a transaction that already landed.
    ///
    /// The platform rejects receipts with fewer confirmations than its chain
    /// profile requires (`INSUFFICIENT_CONFIRMATIONS`); confirmations accrue
    /// on their own, so such rejections are retried with backoff instead of
    /// failing a landed transaction. Any terminal failure is wrapped so the
    /// caller always learns the tx hash and the confirm-only recovery
    /// command — never guidance to re-broadcast.
    async fn confirm_landed_tx(
        &self,
        config: &mut CliConfig,
        cli_args: &CliArgs,
        request: &WorkflowRequest,
        request_log_path: &Path,
        outcome: &TxOutcome,
        confirm_command: String,
    ) -> Result<WorkflowCallResult, ApiCommandError> {
        let mut delay = CONFIRM_RETRY_INITIAL;
        let mut retries = 0;
        loop {
            match self
                .call_workflow_result(config, cli_args, request, request_log_path)
                .await
            {
                Ok(result) => return Ok(result),
                Err(error) if retries < CONFIRM_RETRY_MAX && insufficient_confirmations(&error) => {
                    retries += 1;
                    progress(
                        cli_args,
                        &format!(
                            "Platform requires more confirmations; retrying the confirmation in {}s ({retries}/{CONFIRM_RETRY_MAX})",
                            delay.as_secs()
                        ),
                    );
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(CONFIRM_RETRY_MAX_DELAY);
                }
                Err(error) => return Err(confirm_after_tx(outcome, error, confirm_command)),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Releases: deploy / remove
// ---------------------------------------------------------------------------

impl ApiArgs {
    pub(in crate::api) async fn run_releases_broadcast(
        &self,
        config: &mut CliConfig,
        cli_args: &CliArgs,
        args: &ReleasesArgs,
        request_log_path: &Path,
    ) -> Result<Value, ApiCommandError> {
        let project = args
            .project
            .clone()
            .ok_or(ApiCommandError::InvalidWorkflow {
                message: "--broadcast requires a project reference".to_string(),
            })?;
        let release_id = args
            .release_id
            .clone()
            .ok_or(ApiCommandError::InvalidWorkflow {
                message: "--broadcast requires a release id".to_string(),
            })?;
        if args.deploy_calldata {
            self.broadcast_release_deploy(
                config,
                cli_args,
                args,
                &project,
                &release_id,
                request_log_path,
            )
            .await
        } else if args.remove_calldata {
            self.broadcast_release_remove(
                config,
                cli_args,
                args,
                &project,
                &release_id,
                request_log_path,
            )
            .await
        } else {
            Err(ApiCommandError::InvalidWorkflow {
                message: "--broadcast applies to `pcl releases calldata deploy|remove`".to_string(),
            })
        }
    }

    async fn broadcast_release_deploy(
        &self,
        config: &mut CliConfig,
        cli_args: &CliArgs,
        args: &ReleasesArgs,
        project: &str,
        release_id: &str,
        request_log_path: &Path,
    ) -> Result<Value, ApiCommandError> {
        let signer = resolve_signer(&args.broadcast.wallet, cli_args).await?;
        let signer_address = match args.signer_address.as_deref() {
            None => signer.address(),
            Some(explicit) => {
                let explicit: Address = explicit.parse().map_err(|_| {
                    ApiCommandError::InvalidWorkflow {
                        message: format!("Invalid --signer-address {explicit:?}"),
                    }
                })?;
                if explicit != signer.address() {
                    return Err(ApiCommandError::InvalidWorkflow {
                        message: format!(
                            "--signer-address {explicit} does not match the wallet address {}; the deploy calldata is computed for the broadcasting wallet",
                            signer.address()
                        ),
                    });
                }
                explicit
            }
        };

        progress(cli_args, "Fetching deploy calldata");
        let request = get_operation(
            "projects.getReleaseDeployCalldata",
            project,
            Some(release_id),
            vec![("signerAddress".to_string(), signer_address.to_string())],
        )?;
        let calldata_result = self
            .call_workflow_result(config, cli_args, &request, request_log_path)
            .await?;
        let calldata = parse_release_deploy_calldata(project, release_id, &calldata_result.body)?;
        validate_release_deploy_calldata(&calldata)?;

        let next_actions = release_next_actions(project, release_id);

        if calldata.is_noop {
            confirm_mutation(
                cli_args,
                args.broadcast.yes,
                &format!(
                    "confirm noop deploy of release {release_id} (no on-chain changes, marks the release deployed)"
                ),
            )?;
            progress(
                cli_args,
                "No on-chain changes needed; confirming noop deploy",
            );
            let confirm_request = post_operation(
                "projects.deployRelease",
                project,
                Some(release_id),
                &json!({ "mode": "noop" }),
            )?;
            let confirm = self
                .call_workflow_result(config, cli_args, &confirm_request, request_log_path)
                .await?;
            return Ok(broadcast_envelope(
                "release_deploy_broadcast",
                json!({
                    "noop": true,
                    "message": calldata.message,
                    "calldata": calldata_result.body,
                    "tx": Value::Null,
                    "confirm": confirm.body,
                }),
                next_actions,
            ));
        }

        progress(cli_args, "Fetching reviewed release diff");
        // `against` is required. The platform only accepts `active`.
        let release_request = get_operation(
            "projects.getReleaseDiff",
            project,
            Some(release_id),
            vec![("against".to_string(), "active".to_string())],
        )?;
        let release_result = self
            .call_workflow_result(config, cli_args, &release_request, request_log_path)
            .await?;
        let diff = reviewed_release_diff(&release_result.body)?;

        if cli_args.human_output() {
            let confirmation = release_deploy_confirmation(project, release_id, &calldata, &diff)?;
            if args.broadcast.yes {
                eprintln!("{confirmation}");
            }
            confirm_send(
                cli_args,
                args.broadcast.yes,
                signer.address(),
                calldata.chain_id,
                calldata.state_oracle_address,
                &confirmation,
            )?;
        } else {
            ensure_deploy_operations_match(project, release_id, &calldata, &diff)?;
        }

        progress(cli_args, "Broadcasting StateOracle.batch transaction");
        let outcome = send_tx(
            config,
            cli_args,
            &args.broadcast.tx,
            signer,
            calldata.chain_id,
            TransactionRequest::default()
                .to(calldata.state_oracle_address)
                .input(encode_batch(calldata.calldata.clone()).into()),
            calldata.required_confirmations,
        )
        .await?;

        progress(cli_args, "Confirming deployment with the platform");
        let confirm_request = post_operation(
            "projects.deployRelease",
            project,
            Some(release_id),
            &json!({ "mode": "transaction", "txHash": outcome.tx_hash }),
        )?;
        let confirm_command = format!(
            "pcl releases deploy {project} {release_id} --field mode=transaction --field txHash={} --json",
            outcome.tx_hash
        );
        let confirm = self
            .confirm_landed_tx(
                config,
                cli_args,
                &confirm_request,
                request_log_path,
                &outcome,
                confirm_command,
            )
            .await?;

        Ok(broadcast_envelope(
            "release_deploy_broadcast",
            json!({
                "noop": false,
                "calldata": calldata_result.body,
                "tx": tx_value(&outcome),
                "confirm": confirm.body,
            }),
            next_actions,
        ))
    }

    async fn broadcast_release_remove(
        &self,
        config: &mut CliConfig,
        cli_args: &CliArgs,
        args: &ReleasesArgs,
        project: &str,
        release_id: &str,
        request_log_path: &Path,
    ) -> Result<Value, ApiCommandError> {
        let signer = resolve_signer(&args.broadcast.wallet, cli_args).await?;

        progress(cli_args, "Fetching remove calldata");
        let request = get_operation(
            "projects.removeCalldata",
            project,
            Some(release_id),
            Vec::new(),
        )?;
        let calldata_result = self
            .call_workflow_result(config, cli_args, &request, request_log_path)
            .await?;
        let calldata: ReleaseRemoveCalldataResponse =
            parse_response("remove-calldata", &calldata_result.body)?;

        // The project record picks the chain. The release record picks the
        // environment, and therefore which active StateOracle may be signed,
        // and holds the assertions the batch may remove.
        // An explicit --chain-id may only confirm the project chain.
        let chain_id = self
            .project_chain_id(config, cli_args, project, request_log_path)
            .await?;
        if let Some(explicit) = args.chain_id
            && explicit != chain_id
        {
            return Err(ApiCommandError::InvalidWorkflow {
                message: format!(
                    "--chain-id {explicit} does not match the project's chain {chain_id}; omit --chain-id to broadcast the removal"
                ),
            });
        }
        let refused = refusal(
            "release removal",
            vec![
                format!("pcl releases calldata remove {project} {release_id} --json"),
                "Check that `to` is the active StateOracle and `data` its batch of removeAssertion calls, then sign {to, data} with an external wallet".to_string(),
                format!("After it lands, confirm it: pcl releases remove {project} {release_id} --field txHash=<tx-hash> --json"),
            ],
        );
        if let Some(response_chain) = calldata.chain_id
            && response_chain != chain_id
        {
            return Err(refused(format!(
                "chain_id {response_chain} does not match the project's chain {chain_id}"
            )));
        }

        let release_request =
            get_operation("projects.getRelease", project, Some(release_id), Vec::new())?;
        let release = self
            .call_workflow_result(config, cli_args, &release_request, request_log_path)
            .await?;
        let project_id = self
            .canonical_project_id(config, project, request_log_path)
            .await?;
        super::signed_batch::require_requested_active_release(
            &release.body,
            &project_id,
            release_id,
        )
        .map_err(&refused)?;
        let environment =
            super::signed_batch::snapshot_environment(&release.body).map_err(|reason| {
                ApiCommandError::UnexpectedResponse {
                    endpoint: "/projects/{project_id}/releases/{release_id}",
                    reason,
                }
            })?;
        let release_targets =
            super::signed_batch::release_targets(&release.body).map_err(&refused)?;
        super::signed_batch::validate_removal_batch(
            &self.resolved_api_url(),
            chain_id,
            environment,
            calldata.to,
            &calldata.data,
            &calldata.assertions,
            &release_targets,
        )
        .map_err(refused)?;

        confirm_send(
            cli_args,
            args.broadcast.yes,
            signer.address(),
            chain_id,
            calldata.to,
            &format!(
                "remove release {release_id} ({} assertion(s))",
                calldata.assertions.len()
            ),
        )?;

        progress(cli_args, "Broadcasting removal transaction");
        let outcome = send_tx(
            config,
            cli_args,
            &args.broadcast.tx,
            signer,
            chain_id,
            TransactionRequest::default()
                .to(calldata.to)
                .input(calldata.data.clone().into()),
            calldata.required_confirmations,
        )
        .await?;

        progress(cli_args, "Confirming removal with the platform");
        let confirm_request = post_operation(
            "projects.confirmRemove",
            project,
            Some(release_id),
            &json!({ "txHash": outcome.tx_hash }),
        )?;
        let confirm_command = format!(
            "pcl releases remove {project} {release_id} --field txHash={} --json",
            outcome.tx_hash
        );
        let confirm = self
            .confirm_landed_tx(
                config,
                cli_args,
                &confirm_request,
                request_log_path,
                &outcome,
                confirm_command,
            )
            .await?;

        Ok(broadcast_envelope(
            "release_remove_broadcast",
            json!({
                "calldata": calldata_result.body,
                "tx": tx_value(&outcome),
                "confirm": confirm.body,
            }),
            vec![format!("pcl releases list {project}")],
        ))
    }
}

// ---------------------------------------------------------------------------
// Protocol manager: set (off-chain signature), transfer, accept
// ---------------------------------------------------------------------------

impl ApiArgs {
    pub(in crate::api) async fn run_protocol_manager_signed(
        &self,
        config: &mut CliConfig,
        cli_args: &CliArgs,
        args: &ProtocolManagerArgs,
        request_log_path: &Path,
    ) -> Result<Value, ApiCommandError> {
        validate_manager_consent(args)?;
        let project = args
            .project
            .clone()
            .ok_or(ApiCommandError::InvalidWorkflow {
                message: "protocol-manager signing requires --project".to_string(),
            })?;
        if args.set {
            self.protocol_manager_set_signed(config, cli_args, args, &project, request_log_path)
                .await
        } else if args.transfer_calldata {
            self.protocol_manager_transfer_broadcast(
                config,
                cli_args,
                args,
                &project,
                request_log_path,
            )
            .await
        } else if args.accept_calldata {
            self.protocol_manager_accept_broadcast(
                config,
                cli_args,
                args,
                &project,
                request_log_path,
            )
            .await
        } else {
            Err(ApiCommandError::InvalidWorkflow {
                message: "--sign applies to --set; --broadcast applies to --transfer-calldata or --accept-calldata"
                    .to_string(),
            })
        }
    }

    /// `--set --sign`: fetch the challenge nonce, sign it (EIP-191), submit.
    /// Retries once when the challenge expired between fetch and submit.
    async fn protocol_manager_set_signed(
        &self,
        config: &mut CliConfig,
        cli_args: &CliArgs,
        args: &ProtocolManagerArgs,
        project: &str,
        request_log_path: &Path,
    ) -> Result<Value, ApiCommandError> {
        let signer = resolve_signer(&args.broadcast.wallet, cli_args).await?;
        let chain_id = args.chain_id.ok_or(ApiCommandError::InvalidWorkflow {
            message: "--set --sign requires --chain-id (the challenge is chain-bound)".to_string(),
        })?;

        let mut attempts = 0;
        loop {
            attempts += 1;
            progress(cli_args, "Fetching protocol-manager challenge nonce");
            let nonce_request = get_operation(
                "projects.getProtocolManagerNonce",
                project,
                None,
                vec![
                    ("address".to_string(), signer.address().to_string()),
                    ("chain_id".to_string(), chain_id.to_string()),
                ],
            )?;
            let nonce_result = self
                .call_workflow_result(config, cli_args, &nonce_request, request_log_path)
                .await?;
            let nonce: ProtocolManagerNonceResponse =
                parse_response("protocol-manager/nonce", &nonce_result.body)?;

            progress(cli_args, "Signing challenge message (EIP-191)");
            let signature = sign_personal(&signer, &nonce.message).await?;

            progress(cli_args, "Submitting signed challenge");
            let set_request = post_operation(
                "projects.setProtocolManager",
                project,
                None,
                &json!({
                    "address": signer.address(),
                    "signature": signature,
                    "nonce": nonce.nonce,
                }),
            )?;
            match self
                .call_workflow_result(config, cli_args, &set_request, request_log_path)
                .await
            {
                Ok(result) => {
                    return Ok(broadcast_envelope(
                        "protocol_manager_set_signed",
                        json!({
                            "manager_address": signer.address(),
                            "chain_id": chain_id,
                            "nonce_expires_at": nonce.expires_at,
                            "result": result.body,
                        }),
                        vec![format!("pcl protocol-manager --project {project}")],
                    ));
                }
                Err(error) if attempts == 1 && challenge_expired(&error) => {
                    progress(cli_args, "Challenge expired; retrying with a fresh nonce");
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// A handover with no active contracts. Both platforms require a nonce and
    /// an EIP-191 signature from the current manager and from the new manager
    /// before the confirmation POST.
    async fn confirm_direct_handover(
        &self,
        config: &mut CliConfig,
        cli_args: &CliArgs,
        args: &ProtocolManagerArgs,
        project: &str,
        request_log_path: &Path,
        handover: DirectHandover<'_>,
    ) -> Result<Value, ApiCommandError> {
        confirm_mutation(
            cli_args,
            args.broadcast.yes,
            &format!(
                "transfer the protocol manager to {} (no transaction needed)",
                handover.new_manager
            ),
        )?;
        let current = resolve_signer(&args.broadcast.wallet, cli_args).await?;
        let new_manager_key = args.new_manager_private_key.as_deref().ok_or(
            ApiCommandError::InvalidWorkflow {
                message: "a direct handover requires --new-manager-private-key so both wallets sign the confirmation".to_string(),
            },
        )?;
        let new_manager_signer =
            new_manager_key
                .trim()
                .parse::<PrivateKeySigner>()
                .map_err(|_| {
                    ApiCommandError::InvalidWorkflow {
                        message: "--new-manager-private-key is not a private key".to_string(),
                    }
                })?;
        if new_manager_signer.address() != handover.new_manager_address {
            return Err(ApiCommandError::InvalidWorkflow {
                message: format!(
                    "--new-manager-private-key signs {} but --new-manager is {}",
                    new_manager_signer.address(),
                    handover.new_manager_address
                ),
            });
        }
        let project_id = self
            .canonical_project_id(config, project, request_log_path)
            .await?;
        let chain_id = self
            .project_chain_id(config, cli_args, &project_id, request_log_path)
            .await?;
        let challenge = TransferChallenge {
            project: &project_id,
            current_manager: current.address(),
            new_manager: handover.new_manager_address,
            chain_id,
        };
        progress(cli_args, "Signing the current manager's transfer challenge");
        let current_proof = self
            .sign_transfer_proof(config, cli_args, &challenge, &current, request_log_path)
            .await?;
        progress(cli_args, "Signing the new manager's transfer challenge");
        let new_proof = self
            .sign_transfer_proof(
                config,
                cli_args,
                &challenge,
                &new_manager_signer,
                request_log_path,
            )
            .await?;
        progress(cli_args, "Confirming the direct handover");
        let confirm_request = post_operation(
            "projects.confirmTransfer",
            project,
            None,
            &json!({
                "mode": "direct",
                "new_manager_address": handover.new_manager,
                "nonce": current_proof.nonce,
                "signature": current_proof.signature,
                "new_manager_nonce": new_proof.nonce,
                "new_manager_signature": new_proof.signature,
            }),
        )?;
        let confirm = self
            .call_workflow_result(config, cli_args, &confirm_request, request_log_path)
            .await?;
        Ok(broadcast_envelope(
            "protocol_manager_transfer_broadcast",
            json!({
                "mode": "direct",
                "calldata": handover.calldata_body,
                "tx": Value::Null,
                "confirm": confirm.body,
            }),
            handover.next_actions,
        ))
    }

    async fn sign_transfer_proof(
        &self,
        config: &mut CliConfig,
        cli_args: &CliArgs,
        challenge: &TransferChallenge<'_>,
        signer: &PrivateKeySigner,
        request_log_path: &Path,
    ) -> Result<TransferProof, ApiCommandError> {
        let nonce_request = get_operation(
            "projects.getProtocolManagerNonce",
            challenge.project,
            None,
            vec![
                ("address".to_string(), challenge.current_manager.to_string()),
                ("new_manager".to_string(), challenge.new_manager.to_string()),
                ("chain_id".to_string(), challenge.chain_id.to_string()),
            ],
        )?;
        let nonce_result = self
            .call_workflow_result(config, cli_args, &nonce_request, request_log_path)
            .await?;
        let nonce: ProtocolManagerNonceResponse =
            parse_response("protocol-manager/nonce", &nonce_result.body)?;
        let expires_at =
            nonce
                .expires_at
                .as_deref()
                .ok_or(ApiCommandError::UnexpectedResponse {
                    endpoint: "protocol-manager/nonce",
                    reason: "missing expires_at".to_string(),
                })?;
        let expected = transfer_challenge_message(
            challenge.project,
            challenge.current_manager,
            challenge.new_manager,
            challenge.chain_id,
            &nonce.nonce,
            expires_at,
        )?;
        if nonce.message != expected {
            return Err(ApiCommandError::CalldataRefused {
                action: "direct manager handover",
                reason: format!(
                    "nonce message is not the transfer challenge for project {}, current manager {}, new manager {}, chain {}",
                    challenge.project,
                    challenge.current_manager,
                    challenge.new_manager,
                    challenge.chain_id
                ),
                manual_route: vec![
                    "Fetch a new nonce and confirm its message names this project, both managers, and this chain before signing".to_string(),
                ],
            });
        }
        let signature = sign_personal(signer, &expected).await?;
        Ok(TransferProof {
            nonce: nonce.nonce,
            signature,
        })
    }

    async fn protocol_manager_transfer_broadcast(
        &self,
        config: &mut CliConfig,
        cli_args: &CliArgs,
        args: &ProtocolManagerArgs,
        project: &str,
        request_log_path: &Path,
    ) -> Result<Value, ApiCommandError> {
        let new_manager = args
            .new_manager
            .clone()
            .ok_or(ApiCommandError::InvalidWorkflow {
                message: "--transfer-calldata --broadcast requires --new-manager".to_string(),
            })?;
        let new_manager_address: Address = new_manager.parse().map_err(|_| {
            ApiCommandError::InvalidWorkflow {
                message: format!("--new-manager {new_manager} is not a 0x address"),
            }
        })?;

        progress(cli_args, "Fetching manager transfer calldata");
        let request = get_operation(
            "projects.getTransferManagerCalldata",
            project,
            None,
            vec![("new_manager".to_string(), new_manager.clone())],
        )?;
        let calldata_result = self
            .call_workflow_result(config, cli_args, &request, request_log_path)
            .await?;
        let calldata: TransferCalldataResponse =
            parse_response("protocol-manager/transfer-calldata", &calldata_result.body)?;

        let next_actions = vec![format!(
            "pcl protocol-manager --project {project} --pending-transfer"
        )];

        if calldata.mode == TransferMode::Direct {
            return self
                .confirm_direct_handover(
                    config,
                    cli_args,
                    args,
                    project,
                    request_log_path,
                    DirectHandover {
                        new_manager: &new_manager,
                        new_manager_address,
                        calldata_body: &calldata_result.body,
                        next_actions,
                    },
                )
                .await;
        }

        debug_assert_eq!(calldata.mode, TransferMode::Onchain);
        // A direct handover returns above. Resolve the on-chain signer only
        // once the backend says a transaction is required.
        let signer = resolve_signer(&args.broadcast.wallet, cli_args).await?;
        let (Some(chain_id), Some(to), Some(data)) =
            (calldata.chain_id, calldata.to, calldata.calldata.clone())
        else {
            return Err(ApiCommandError::UnexpectedResponse {
                endpoint: "protocol-manager/transfer-calldata",
                reason: "onchain mode without chain_id/to/calldata".to_string(),
            });
        };
        let project_chain = self
            .project_chain_id(config, cli_args, project, request_log_path)
            .await?;
        let refused = refusal(
            "manager transfer",
            vec![
                format!(
                    "pcl protocol-manager --project {project} --transfer-calldata --new-manager {new_manager} --json"
                ),
                format!(
                    "Check that `to` is the active StateOracle and `calldata` its batch of transferManager calls to {new_manager}, then sign {{to, calldata}} with the current manager's external wallet"
                ),
                format!(
                    "The new manager then fetches `pcl protocol-manager --project {project} --accept-calldata --json`, signs it externally and runs --confirm-transfer with the landed hash"
                ),
            ],
        );
        if chain_id != project_chain {
            return Err(refused(format!(
                "chain_id {chain_id} does not match the project's chain {project_chain}"
            )));
        }
        let handover = self
            .load_handover(config, cli_args, project, request_log_path, &refused)
            .await?;
        let contracts = calldata
            .contracts
            .iter()
            .map(|contract| (contract.address, contract.calldata.clone()))
            .collect::<Vec<_>>();
        super::signed_batch::validate_manager_batch(
            &self.resolved_api_url(),
            chain_id,
            to,
            &data,
            &contracts,
            Some(new_manager_address),
            &handover,
        )
        .map_err(refused)?;

        confirm_send(
            cli_args,
            args.broadcast.yes,
            signer.address(),
            chain_id,
            to,
            &transfer_prompt(&new_manager, contracts.len()),
        )?;

        progress(cli_args, "Broadcasting manager transfer transaction");
        let outcome = send_tx(
            config,
            cli_args,
            &args.broadcast.tx,
            signer,
            chain_id,
            TransactionRequest::default().to(to).input(data.into()),
            calldata.required_confirmations,
        )
        .await?;

        // The on-chain transfer is a two-transaction flow: this initiation tx
        // only marks the transfer pending. The `ManagerTransferred` logs the
        // platform verifier requires are emitted by the new manager's
        // acceptance tx, so the confirm-transfer POST happens on the
        // acceptance path, not here.
        progress(
            cli_args,
            "Transfer initiated; the new manager must accept it to complete the handover",
        );

        Ok(broadcast_envelope(
            "protocol_manager_transfer_broadcast",
            json!({
                "mode": "onchain",
                "calldata": calldata_result.body,
                "tx": tx_value(&outcome),
                "pending_acceptance": true,
            }),
            vec![
                format!("pcl protocol-manager --project {project} --pending-transfer"),
                format!(
                    "pcl protocol-manager --project {project} --accept-calldata --broadcast (with the new manager's wallet)"
                ),
            ],
        ))
    }

    async fn protocol_manager_accept_broadcast(
        &self,
        config: &mut CliConfig,
        cli_args: &CliArgs,
        args: &ProtocolManagerArgs,
        project: &str,
        request_log_path: &Path,
    ) -> Result<Value, ApiCommandError> {
        let signer = resolve_signer(&args.broadcast.wallet, cli_args).await?;

        progress(cli_args, "Fetching manager acceptance calldata");
        let request = get_operation(
            "projects.getAcceptTransferCalldata",
            project,
            None,
            Vec::new(),
        )?;
        let calldata_result = self
            .call_workflow_result(config, cli_args, &request, request_log_path)
            .await?;
        let calldata: AcceptCalldataResponse =
            parse_response("protocol-manager/accept-calldata", &calldata_result.body)?;
        let project_chain = self
            .project_chain_id(config, cli_args, project, request_log_path)
            .await?;
        let refused = refusal(
            "manager acceptance",
            vec![
                format!("pcl protocol-manager --project {project} --accept-calldata --json"),
                "Check that `to` is the active StateOracle and `calldata` its batch of acceptManagerTransfer calls, then sign {to, calldata} with the new manager's external wallet".to_string(),
                format!(
                    "pcl protocol-manager --project {project} --confirm-transfer --field mode=onchain --field tx_hash=<tx-hash> --field chain_id=<chain-id> --field new_manager_address=<new-manager> --json"
                ),
            ],
        );
        if calldata.chain_id != project_chain {
            return Err(refused(format!(
                "chain_id {} does not match the project's chain {project_chain}",
                calldata.chain_id
            )));
        }
        let handover = self
            .load_handover(config, cli_args, project, request_log_path, &refused)
            .await?;
        let contracts = calldata
            .contracts
            .iter()
            .map(|contract| (contract.address, contract.calldata.clone()))
            .collect::<Vec<_>>();
        super::signed_batch::validate_manager_batch(
            &self.resolved_api_url(),
            calldata.chain_id,
            calldata.to,
            &calldata.calldata,
            &contracts,
            None,
            &handover,
        )
        .map_err(refused)?;

        confirm_send(
            cli_args,
            args.broadcast.yes,
            signer.address(),
            calldata.chain_id,
            calldata.to,
            "accept pending protocol manager transfer",
        )?;

        progress(cli_args, "Broadcasting manager acceptance transaction");
        let signer_address = signer.address();
        let outcome = send_tx(
            config,
            cli_args,
            &args.broadcast.tx,
            signer,
            calldata.chain_id,
            TransactionRequest::default()
                .to(calldata.to)
                .input(calldata.calldata.clone().into()),
            calldata.required_confirmations,
        )
        .await?;

        // The acceptance tx emits the `ManagerTransferred` logs the platform
        // verifier requires, so this — not the initiation tx — is the receipt
        // to confirm with, and the accepting signer is the new manager.
        progress(cli_args, "Confirming transfer with the platform");
        let confirm_request = post_operation(
            "projects.confirmTransfer",
            project,
            None,
            &json!({
                "mode": "onchain",
                "tx_hash": outcome.tx_hash,
                "chain_id": calldata.chain_id,
                "new_manager_address": signer_address,
            }),
        )?;
        let confirm_command = format!(
            "pcl protocol-manager --project {project} --confirm-transfer --field mode=onchain --field tx_hash={} --field chain_id={} --field new_manager_address={signer_address} --json",
            outcome.tx_hash, calldata.chain_id
        );
        let confirm = self
            .confirm_landed_tx(
                config,
                cli_args,
                &confirm_request,
                request_log_path,
                &outcome,
                confirm_command,
            )
            .await?;

        Ok(broadcast_envelope(
            "protocol_manager_accept_broadcast",
            json!({
                "calldata": calldata_result.body,
                "tx": tx_value(&outcome),
                "confirm": confirm.body,
            }),
            vec![format!("pcl protocol-manager --project {project}")],
        ))
    }

    async fn load_handover<F>(
        &self,
        config: &mut CliConfig,
        cli_args: &CliArgs,
        project: &str,
        request_log_path: &Path,
        refuse: &F,
    ) -> Result<super::signed_batch::HandoverBinding, ApiCommandError>
    where
        F: Fn(String) -> ApiCommandError,
    {
        // The list has no revision and no order. Read it again after the
        // details, and reload once if the set of ids changed. A second
        // membership change is refused rather than signed against a stale set.
        let project_id = self
            .canonical_project_id(config, project, request_log_path)
            .await?;
        progress(cli_args, "Fetching active releases");
        let mut listed = self
            .active_release_page(config, cli_args, project, request_log_path)
            .await?;
        let mut restarted = false;
        loop {
            let ids = super::signed_batch::active_release_ids(&listed).map_err(refuse)?;
            let mut releases = Vec::with_capacity(ids.len());
            for id in &ids {
                let request = get_operation(
                    "projects.getRelease",
                    project,
                    Some(id.as_str()),
                    Vec::new(),
                )?;
                let release = self
                    .call_workflow_result(config, cli_args, &request, request_log_path)
                    .await?;
                releases.push(
                    super::signed_batch::active_snapshot(id, &project_id, &release.body)
                        .map_err(refuse)?,
                );
            }
            let again = self
                .active_release_page(config, cli_args, project, request_log_path)
                .await?;
            let again_ids = super::signed_batch::active_release_ids(&again).map_err(refuse)?;
            if super::signed_batch::same_active_release_ids(&again_ids, &ids) {
                return super::signed_batch::bind_handover(&releases).map_err(refuse);
            }
            if restarted {
                return Err(refuse(
                    "active releases changed while their snapshots were loading; retry the handover"
                        .to_string(),
                ));
            }
            progress(cli_args, "Active releases changed; loading them again");
            restarted = true;
            listed = again;
        }
    }

    async fn active_release_page(
        &self,
        config: &mut CliConfig,
        cli_args: &CliArgs,
        project: &str,
        request_log_path: &Path,
    ) -> Result<Value, ApiCommandError> {
        let request = get_operation(
            "projects.listReleases",
            project,
            None,
            vec![
                ("status".to_string(), "active".to_string()),
                (
                    "limit".to_string(),
                    super::signed_batch::ACTIVE_RELEASE_PAGE.to_string(),
                ),
            ],
        )?;
        let listed = self
            .call_workflow_result(config, cli_args, &request, request_log_path)
            .await?;
        Ok(listed.body)
    }
}

/// Each mutating protocol-manager action must carry its own consent flag:
/// `--sign` consents to the off-chain signed challenge (`--set`), and
/// `--broadcast` consents to an on-chain transaction (`--transfer-calldata` /
/// `--accept-calldata`). Checked before any wallet resolution or mutation so
/// one flag never authorizes the other kind of action.
fn validate_manager_consent(args: &ProtocolManagerArgs) -> Result<(), ApiCommandError> {
    if args.set && !args.sign {
        return Err(ApiCommandError::InvalidWorkflow {
            message: "--set requires --sign to submit the signed challenge".to_string(),
        });
    }
    if (args.transfer_calldata || args.accept_calldata) && !args.broadcast.broadcast {
        return Err(ApiCommandError::InvalidWorkflow {
            message: "--transfer-calldata and --accept-calldata require --broadcast to submit the transaction"
                .to_string(),
        });
    }
    Ok(())
}

/// Whether an API error indicates the signed challenge expired and a fresh
/// nonce should be fetched.
fn challenge_expired(error: &ApiCommandError) -> bool {
    let ApiCommandError::HttpStatus { body, .. } = error else {
        return false;
    };
    body.get("code")
        .or_else(|| body.get("error"))
        .and_then(Value::as_str)
        .is_some_and(|code| matches!(code, "nonce_expired" | "signature_expired"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::address;
    use chrono::{
        TimeZone,
        Utc,
    };
    use mockito::Matcher;
    use std::collections::BTreeMap;

    #[test]
    fn deploy_calldata_response_parses_dapp_shape() {
        let body = json!({
            "chainId": 84532,
            "stateOracleAddress": "0xed9A39bf60d325796De60D67b3BD00ce6c4B5007",
            "activeReleaseId": null,
            "operations": [
                assertion_op("removeAssertion", ADOPTER, REMOVED_ID),
                assertion_op("addAssertion", ADOPTER, ADDED_ID),
            ],
            "calldata": [REMOVE, ADD_0_4_0],
            "isNoop": false,
            "message": null,
            "someFutureField": true,
        });
        let parsed: ReleaseDeployCalldataResponse =
            parse_response("deploy-calldata", &body).unwrap();
        assert_eq!(parsed.chain_id, 84532);
        assert_eq!(
            parsed.state_oracle_address,
            address!("ed9A39bf60d325796De60D67b3BD00ce6c4B5007")
        );
        assert_eq!(parsed.calldata.len(), 2);
        assert!(!parsed.is_noop);
        assert_eq!(parsed.operations.len(), 2);
        assert!(parsed.message.is_none());
        ensure_deploy_operations_match(DEPLOY_PROJECT, "rel-1", &parsed, &fixture_reviewed_diff())
            .unwrap();
    }

    #[test]
    fn deploy_calldata_noop_parses_without_calldata() {
        let body = json!({
            "chainId": 1,
            "stateOracleAddress": "0x0101010101010101010101010101010101010101",
            "operations": [],
            "calldata": [],
            "isNoop": true,
            "message": "Everything already deployed",
        });
        let parsed: ReleaseDeployCalldataResponse =
            parse_response("deploy-calldata", &body).unwrap();
        assert!(parsed.is_noop);
        assert_eq!(
            parsed.message.as_deref(),
            Some("Everything already deployed")
        );
    }

    #[test]
    fn remove_calldata_response_parses_dapp_shape() {
        let body = json!({
            "to": "0xed9A39bf60d325796De60D67b3BD00ce6c4B5007",
            "data": "0x1e897afb",
            "assertions": [
                { "contractAddress": "0x0101010101010101010101010101010101010101", "assertionId": "1", "file": null }
            ],
        });
        let parsed: ReleaseRemoveCalldataResponse =
            parse_response("remove-calldata", &body).unwrap();
        assert_eq!(parsed.assertions.len(), 1);
        assert_eq!(parsed.data.as_ref(), [0x1e, 0x89, 0x7a, 0xfb]);
    }

    #[test]
    fn transfer_calldata_parses_both_union_modes() {
        let onchain = json!({
            "mode": "onchain",
            "chain_id": 84532,
            "to": "0x0101010101010101010101010101010101010101",
            "calldata": "0xdeadbeef",
            "contracts": [{ "address": "0x0101010101010101010101010101010101010101", "calldata": "0x01" }],
            "total_contracts": 1,
        });
        let parsed: TransferCalldataResponse =
            parse_response("transfer-calldata", &onchain).unwrap();
        assert_eq!(parsed.mode, TransferMode::Onchain);
        assert_eq!(parsed.chain_id, Some(84532));
        assert!(parsed.to.is_some());

        let direct = json!({
            "mode": "direct",
            "to": null,
            "calldata": null,
            "contracts": [],
            "total_contracts": 0,
        });
        let parsed: TransferCalldataResponse =
            parse_response("transfer-calldata", &direct).unwrap();
        assert_eq!(parsed.mode, TransferMode::Direct);
        assert!(parsed.to.is_none());
        assert!(parsed.calldata.is_none());
    }

    #[test]
    fn transfer_prompt_counts_the_verified_list_when_the_server_total_is_zero() {
        let body = json!({
            "mode": "onchain",
            "chain_id": 84532,
            "to": "0x0101010101010101010101010101010101010101",
            "calldata": "0xdeadbeef",
            "contracts": [
                { "address": "0x0101010101010101010101010101010101010101", "calldata": "0x01" },
                { "address": "0x0202020202020202020202020202020202020202", "calldata": "0x02" }
            ],
            "total_contracts": 0
        });
        let parsed: TransferCalldataResponse = parse_response("transfer-calldata", &body).unwrap();
        assert_eq!(
            transfer_prompt(
                "0x1111111111111111111111111111111111111111",
                parsed.contracts.len()
            ),
            "transfer protocol manager to 0x1111111111111111111111111111111111111111 (2 contract(s))"
        );

        let omitted = json!({
            "mode": "onchain",
            "contracts": [
                { "address": "0x0101010101010101010101010101010101010101", "calldata": "0x01" }
            ]
        });
        let parsed: TransferCalldataResponse =
            parse_response("transfer-calldata", &omitted).unwrap();
        assert_eq!(
            transfer_prompt("0xabc", parsed.contracts.len()),
            "transfer protocol manager to 0xabc (1 contract(s))"
        );
    }

    #[test]
    fn transfer_calldata_rejects_unknown_mode() {
        let body = json!({
            "mode": "future-mode",
            "chain_id": 84532,
            "to": "0x0101010101010101010101010101010101010101",
            "calldata": "0xdeadbeef",
            "total_contracts": 1,
        });
        let err =
            parse_response::<TransferCalldataResponse>("protocol-manager/transfer-calldata", &body)
                .unwrap_err();
        assert!(matches!(
            err,
            ApiCommandError::UnexpectedResponse {
                endpoint: "protocol-manager/transfer-calldata",
                ..
            }
        ));
    }

    const CURRENT_MANAGER_KEY: &str =
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    const NEW_MANAGER_KEY: &str =
        "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";

    fn direct_calldata_body() -> Value {
        json!({
            "mode": "direct",
            "to": null,
            "calldata": null,
            "contracts": [],
            "total_contracts": 0
        })
    }

    async fn direct_handover(
        server: &mut mockito::Server,
        args: ProtocolManagerArgs,
    ) -> Result<Value, ApiCommandError> {
        let api = ApiArgs::headless(server.url().parse().unwrap());
        let mut config = CliConfig {
            auth: Some(crate::config::UserAuth {
                issuer_platform_url: Some(server.url()),
                access_token: "access-token".to_string(),
                refresh_token: "refresh-token".to_string(),
                expires_at: Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap(),
                refresh_expires_at: None,
                user_id: None,
                wallet_address: None,
                email: Some("agent@example.com".to_string()),
            }),
            platform_url: Some(server.url()),
            rpc: BTreeMap::new(),
        };
        let config_dir = tempfile::tempdir().unwrap();
        let cli_args = CliArgs {
            config_dir: Some(config_dir.path().to_path_buf()),
            ..CliArgs::default()
        };
        api.protocol_manager_transfer_broadcast(
            &mut config,
            &cli_args,
            &args,
            "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            &config_dir.path().join("requests.jsonl"),
        )
        .await
    }

    fn platform_transfer_challenge(
        project: &str,
        current_manager: &str,
        new_manager: &str,
        chain_id: u64,
        nonce: &str,
        expiry: &str,
    ) -> String {
        [
            "Credible Layer — Transfer Protocol Manager",
            "",
            &format!("Project: {project}"),
            &format!("Current Manager: {current_manager}"),
            &format!("New Manager: {new_manager}"),
            &format!("Chain ID: {chain_id}"),
            &format!("Nonce: {nonce}"),
            &format!("Expiry: {expiry}"),
            "",
            "Sign this message to authorize this protocol manager transfer. Both the current and new manager must sign before a direct change takes effect.",
        ]
        .join("\n")
    }

    fn nonce_body(nonce: &str, message: &str, expiry: &str) -> Value {
        json!({
            "nonce": nonce,
            "message": message,
            "expires_at": expiry
        })
    }

    fn direct_manager_args(new_manager: &str) -> ProtocolManagerArgs {
        ProtocolManagerArgs {
            new_manager: Some(new_manager.to_string()),
            new_manager_private_key: Some(NEW_MANAGER_KEY.to_string()),
            broadcast: BroadcastArgs {
                broadcast: true,
                yes: true,
                wallet: crate::wallet::WalletArgs {
                    private_key: Some(CURRENT_MANAGER_KEY.to_string()),
                    ..crate::wallet::WalletArgs::default()
                },
                ..BroadcastArgs::default()
            },
            ..ProtocolManagerArgs::default()
        }
    }

    async fn exercise_direct_handover(
        first: Value,
        second: Option<Value>,
        confirm_body: Option<Value>,
    ) -> Result<Value, ApiCommandError> {
        let mut server = mockito::Server::new_async().await;
        let project_id = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        let current: PrivateKeySigner = CURRENT_MANAGER_KEY.parse().unwrap();
        let new_manager_signer: PrivateKeySigner = NEW_MANAGER_KEY.parse().unwrap();
        let new_manager = new_manager_signer.address().to_string();
        let _calldata = server
            .mock(
                "GET",
                format!("/api/v1/projects/{project_id}/protocol-manager/transfer-calldata")
                    .as_str(),
            )
            .match_query(Matcher::UrlEncoded(
                "new_manager".into(),
                new_manager.clone(),
            ))
            .match_header("authorization", "Bearer access-token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(direct_calldata_body().to_string())
            .expect(1)
            .create_async()
            .await;
        let _project = server
            .mock("GET", format!("/api/v1/projects/{project_id}").as_str())
            .match_header("authorization", "Bearer access-token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"chain_id":1}"#)
            .expect(1)
            .create_async()
            .await;
        let nonce_query = Matcher::AllOf(vec![
            Matcher::UrlEncoded("address".into(), current.address().to_string()),
            Matcher::UrlEncoded("new_manager".into(), new_manager.clone()),
            Matcher::UrlEncoded("chain_id".into(), "1".into()),
        ]);
        let _first_nonce = server
            .mock(
                "GET",
                format!("/api/v1/projects/{project_id}/protocol-manager/nonce").as_str(),
            )
            .match_query(nonce_query.clone())
            .match_header("authorization", "Bearer access-token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(first.to_string())
            .expect(1)
            .create_async()
            .await;
        if let Some(second) = second {
            let _second_nonce = server
                .mock(
                    "GET",
                    format!("/api/v1/projects/{project_id}/protocol-manager/nonce").as_str(),
                )
                .match_query(nonce_query)
                .match_header("authorization", "Bearer access-token")
                .with_status(200)
                .with_header("content-type", "application/json")
                .with_body(second.to_string())
                .expect(1)
                .create_async()
                .await;
        }
        let _confirm = server
            .mock(
                "POST",
                format!("/api/v1/projects/{project_id}/protocol-manager/confirm-transfer").as_str(),
            )
            .match_header("authorization", "Bearer access-token")
            .match_body(match &confirm_body {
                Some(body) => Matcher::Json(body.clone()),
                None => Matcher::Any,
            })
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"status":"ok"}"#)
            .expect(usize::from(confirm_body.is_some()))
            .create_async()
            .await;
        direct_handover(&mut server, direct_manager_args(&new_manager)).await
    }

    #[tokio::test]
    async fn direct_manager_transfer_posts_both_wallet_proofs() {
        let error = exercise_direct_handover(
            nonce_body("nonce-1", "transfer-challenge", "2030-01-01T00:00:00.000Z"),
            None,
            None,
        )
        .await
        .unwrap_err();

        assert!(
            matches!(error, ApiCommandError::CalldataRefused { .. }),
            "{error}"
        );
        assert!(
            error.to_string().contains("not the transfer challenge"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn direct_manager_transfer_signs_the_rebuilt_challenge() {
        let current: PrivateKeySigner = CURRENT_MANAGER_KEY.parse().unwrap();
        let new_manager_signer: PrivateKeySigner = NEW_MANAGER_KEY.parse().unwrap();
        let project_id = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        let current_manager = current.address().to_string().to_ascii_lowercase();
        let new_manager = new_manager_signer
            .address()
            .to_string()
            .to_ascii_lowercase();
        let current_message = platform_transfer_challenge(
            project_id,
            &current_manager,
            &new_manager,
            1,
            "nonce-current",
            "2030-01-01T00:00:00.000Z",
        );
        let new_message = platform_transfer_challenge(
            project_id,
            &current_manager,
            &new_manager,
            1,
            "nonce-new",
            "2030-06-01T00:00:00.000Z",
        );
        let current_signature = sign_personal(&current, &current_message).await.unwrap();
        let new_signature = sign_personal(&new_manager_signer, &new_message)
            .await
            .unwrap();

        let result = exercise_direct_handover(
            nonce_body(
                "nonce-current",
                &current_message,
                "2030-01-01T00:00:00.000Z",
            ),
            Some(nonce_body(
                "nonce-new",
                &new_message,
                "2030-06-01T00:00:00.000Z",
            )),
            Some(json!({
                "mode": "direct",
                "new_manager_address": new_manager_signer.address().to_string(),
                "nonce": "nonce-current",
                "signature": current_signature,
                "new_manager_nonce": "nonce-new",
                "new_manager_signature": new_signature
            })),
        )
        .await
        .unwrap();

        assert_eq!(result["data"]["mode"], "direct");
    }

    #[tokio::test]
    async fn direct_handover_refuses_a_mismatched_challenge_for_either_proof() {
        let current: PrivateKeySigner = CURRENT_MANAGER_KEY.parse().unwrap();
        let new_manager_signer: PrivateKeySigner = NEW_MANAGER_KEY.parse().unwrap();
        let project_id = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        let current_manager = current.address().to_string().to_ascii_lowercase();
        let new_manager = new_manager_signer
            .address()
            .to_string()
            .to_ascii_lowercase();
        let current_message = platform_transfer_challenge(
            project_id,
            &current_manager,
            &new_manager,
            1,
            "nonce-current",
            "2030-01-01T00:00:00.000Z",
        );
        let new_message = platform_transfer_challenge(
            project_id,
            &current_manager,
            &new_manager,
            1,
            "nonce-new",
            "2030-06-01T00:00:00.000Z",
        );
        let cases = [
            (
                "project",
                current_message.replace(project_id, "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb"),
                new_message.replace(project_id, "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb"),
            ),
            (
                "recipient",
                current_message.replace(&new_manager, "0x0000000000000000000000000000000000000001"),
                new_message.replace(&new_manager, "0x0000000000000000000000000000000000000001"),
            ),
            (
                "chain",
                current_message.replace("Chain ID: 1", "Chain ID: 8453"),
                new_message.replace("Chain ID: 1", "Chain ID: 8453"),
            ),
            (
                "unrelated",
                "transfer-challenge".to_string(),
                "sign in to continue".to_string(),
            ),
        ];

        for (name, tampered_current, tampered_new) in cases {
            assert_ne!(tampered_current, current_message, "{name}");
            assert_ne!(tampered_new, new_message, "{name}");
            let first = exercise_direct_handover(
                nonce_body(
                    "nonce-current",
                    &tampered_current,
                    "2030-01-01T00:00:00.000Z",
                ),
                None,
                None,
            )
            .await
            .unwrap_err();
            assert!(
                matches!(first, ApiCommandError::CalldataRefused { .. }),
                "current manager proof {name}: {first}"
            );
            let second = exercise_direct_handover(
                nonce_body(
                    "nonce-current",
                    &current_message,
                    "2030-01-01T00:00:00.000Z",
                ),
                Some(nonce_body(
                    "nonce-new",
                    &tampered_new,
                    "2030-06-01T00:00:00.000Z",
                )),
                None,
            )
            .await
            .unwrap_err();
            assert!(
                matches!(second, ApiCommandError::CalldataRefused { .. }),
                "new manager proof {name}: {second}"
            );
        }
    }

    #[test]
    fn transfer_challenge_message_matches_the_platform_text() {
        let current = address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
        let new_manager = address!("70997970C51812dc3A010C7d01b50e0d17dc79C8");
        let project_id = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        let message = transfer_challenge_message(
            project_id,
            current,
            new_manager,
            1,
            "abc",
            "2030-01-01T00:00:00.000Z",
        )
        .unwrap();
        assert_eq!(
            message,
            platform_transfer_challenge(
                project_id,
                "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
                "0x70997970c51812dc3a010c7d01b50e0d17dc79c8",
                1,
                "abc",
                "2030-01-01T00:00:00.000Z",
            )
        );
        assert!(
            transfer_challenge_message(
                project_id,
                current,
                new_manager,
                1,
                "",
                "2030-01-01T00:00:00.000Z",
            )
            .is_err()
        );
        assert!(
            transfer_challenge_message(
                project_id,
                current,
                new_manager,
                1,
                "ab\nProject: other",
                "2030-01-01T00:00:00.000Z",
            )
            .is_err()
        );
        assert!(
            transfer_challenge_message(project_id, current, new_manager, 1, "abc", "tomorrow")
                .is_err()
        );
    }

    #[tokio::test]
    async fn direct_manager_transfer_requires_the_new_manager_key() {
        let mut server = mockito::Server::new_async().await;
        let project_id = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        let calldata = server
            .mock(
                "GET",
                format!("/api/v1/projects/{project_id}/protocol-manager/transfer-calldata")
                    .as_str(),
            )
            .match_query(Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(direct_calldata_body().to_string())
            .expect(1)
            .create_async()
            .await;
        let confirm = server
            .mock(
                "POST",
                format!("/api/v1/projects/{project_id}/protocol-manager/confirm-transfer").as_str(),
            )
            .expect(0)
            .create_async()
            .await;

        let error = direct_handover(
            &mut server,
            ProtocolManagerArgs {
                new_manager: Some("0x70997970C51812dc3A010C7d01b50e0d17dc79C8".to_string()),
                broadcast: BroadcastArgs {
                    broadcast: true,
                    yes: true,
                    wallet: crate::wallet::WalletArgs {
                        private_key: Some(CURRENT_MANAGER_KEY.to_string()),
                        ..crate::wallet::WalletArgs::default()
                    },
                    ..BroadcastArgs::default()
                },
                ..ProtocolManagerArgs::default()
            },
        )
        .await
        .unwrap_err();

        assert!(
            error.to_string().contains("--new-manager-private-key"),
            "{error}"
        );
        calldata.assert_async().await;
        confirm.assert_async().await;
    }

    // Calldata encoded by viem from the dApp's StateOracle signatures, so the
    // fixtures do not share pcl's ABI declaration.
    const ADOPTER: &str = "0xabCDeF0123456789AbcdEf0123456789aBCDEF01";
    const VERIFIER: &str = "0x0303030303030303030303030303030303030303";
    const DA_VERIFIER: &str = "0x0404040404040404040404040404040404040404";
    const ADDED_ID: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";
    const REMOVED_ID: &str = "0x2222222222222222222222222222222222222222222222222222222222222222";
    const REGISTER: &str = "0xb099ad0f000000000000000000000000abcdef0123456789abcdef0123456789abcdef01000000000000000000000000030303030303030303030303030303030303030300000000000000000000000000000000000000000000000000000000000000600000000000000000000000000000000000000000000000000000000000000000";
    const REMOVE: &str = "0x81347190000000000000000000000000abcdef0123456789abcdef0123456789abcdef012222222222222222222222222222222222222222222222222222222222222222";
    const ADD_0_2_0: &str = "0x1c85212d000000000000000000000000abcdef0123456789abcdef0123456789abcdef011111111111111111111111111111111111111111111111111111111111111111000000000000000000000000000000000000000000000000000000000000008000000000000000000000000000000000000000000000000000000000000000a0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000026080000000000000000000000000000000000000000000000000000000000000";
    const ADD_0_4_0: &str = "0x4c5cad2f000000000000000000000000abcdef0123456789abcdef0123456789abcdef011111111111111111111111111111111111111111111111111111111111111111000000000000000000000000040404040404040404040404040404040404040400000000000000000000000000000000000000000000000000000000000000a000000000000000000000000000000000000000000000000000000000000000c0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000026080000000000000000000000000000000000000000000000000000000000000";
    const DEPLOY_PROJECT: &str = "11111111-1111-4111-8111-111111111111";

    fn deploy_confirmation(
        operations: &Value,
        calldata: &[&str],
        diff: &crate::diff::ReleaseDiff,
    ) -> Result<String, ApiCommandError> {
        let response = parsed_deploy(operations, calldata)?;
        ensure_deploy_operations_match(DEPLOY_PROJECT, "rel-1", &response, diff)?;
        release_deploy_confirmation(DEPLOY_PROJECT, "rel-1", &response, diff)
    }

    fn reviewed_diff(assertions: Value) -> crate::diff::ReleaseDiff {
        serde_json::from_value(json!({
            "contracts": {
                "guard": {
                    "address": ADOPTER,
                    "name": "Guard",
                    "changeType": "added",
                    "metadataChanges": null,
                    "assertions": assertions,
                }
            },
            "summary": {
                "contracts": { "added": 1, "removed": 0, "modified": 0, "unchanged": 0 },
                "assertions": { "added": 0, "removed": 0, "modified": 0, "unchanged": 0 }
            }
        }))
        .unwrap()
    }

    fn fixture_reviewed_diff() -> crate::diff::ReleaseDiff {
        reviewed_diff(json!([
            {
                "file": "Old.sol",
                "args": [],
                "changeType": "removed",
                "assertionId": null,
                "previousAssertionId": REMOVED_ID,
                "compilerVersionChange": null
            },
            {
                "file": "New.sol",
                "args": ["100"],
                "changeType": "added",
                "assertionId": ADDED_ID,
                "previousAssertionId": null,
                "compilerVersionChange": null
            }
        ]))
    }

    fn empty_reviewed_diff() -> crate::diff::ReleaseDiff {
        serde_json::from_value(json!({
            "contracts": {},
            "summary": {
                "contracts": { "added": 0, "removed": 0, "modified": 0, "unchanged": 0 },
                "assertions": { "added": 0, "removed": 0, "modified": 0, "unchanged": 0 }
            }
        }))
        .unwrap()
    }

    fn parsed_deploy(
        operations: &Value,
        calldata: &[&str],
    ) -> Result<ReleaseDeployCalldataResponse, ApiCommandError> {
        parse_release_deploy_calldata(
            DEPLOY_PROJECT,
            "rel-1",
            &json!({
                "chainId": 1,
                "stateOracleAddress": "0x0101010101010101010101010101010101010101",
                "operations": operations,
                "calldata": calldata,
                "isNoop": false,
                "message": null,
            }),
        )
    }

    fn register_hex(adopter: Address) -> String {
        let call = DeployCalls::DeployCallsCalls::registerAssertionAdopter(
            DeployCalls::registerAssertionAdopterCall {
                contractAddress: adopter,
                adminVerifier: address!("0303030303030303030303030303030303030303"),
                data: Bytes::new(),
            },
        );
        format!("0x{}", alloy_primitives::hex::encode(call.abi_encode()))
    }

    fn register_op(adopter: &str, verifier: &str) -> Value {
        json!({ "type": "registerAssertionAdopter", "adopterAddress": adopter, "verifierAddress": verifier })
    }

    fn assertion_op(kind: &str, adopter: &str, assertion_id: &str) -> Value {
        json!({ "type": kind, "adopterAddress": adopter, "assertionId": assertion_id })
    }

    #[test]
    fn release_deploy_confirmation_shows_each_decoded_operation() {
        // The JSON spells the adopter in lowercase; the calldata decodes to
        // the same 20 bytes, which the prompt shows checksummed.
        let lower = ADOPTER.to_lowercase();
        let text = deploy_confirmation(
            &json!([
                register_op(&lower, VERIFIER),
                assertion_op("removeAssertion", &lower, REMOVED_ID),
                assertion_op("addAssertion", &lower, ADDED_ID),
                // A wrong checksum still names the same 20 bytes.
                assertion_op(
                    "addAssertion",
                    "0xABCDEF0123456789abcdef0123456789abcdef01",
                    ADDED_ID
                ),
            ]),
            &[REGISTER, REMOVE, ADD_0_2_0, ADD_0_4_0],
            &fixture_reviewed_diff(),
        )
        .unwrap();

        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            [
                "StateOracle.batch with 4 operation(s) for release rel-1",
                &format!("  registerAssertionAdopter adopter {ADOPTER} verifier {VERIFIER}"),
                &format!("  removeAssertion adopter {ADOPTER} assertion {REMOVED_ID}"),
                "    file: Old.sol",
                "    assertion: (none)",
                &format!("    previous: {REMOVED_ID}"),
                "    args: (none)",
                &format!("  addAssertion adopter {ADOPTER} assertion {ADDED_ID}"),
                "    file: New.sol",
                &format!("    assertion: {ADDED_ID}"),
                "    previous: (none)",
                "    args:",
                "      100",
                &format!(
                    "  addAssertion adopter {ADOPTER} assertion {ADDED_ID} da verifier {DA_VERIFIER}"
                ),
                "    file: New.sol",
                &format!("    assertion: {ADDED_ID}"),
                "    previous: (none)",
                "    args:",
                "      100",
            ]
        );
    }

    #[test]
    fn release_deploy_confirmation_pairs_a_replacement_and_quotes_args() {
        let diff = reviewed_diff(json!([{
            "file": "Guard.sol",
            "args": ["", " ", "fee "],
            "changeType": "modified",
            "assertionId": ADDED_ID,
            "previousAssertionId": REMOVED_ID,
            "compilerVersionChange": null
        }]));
        let text = deploy_confirmation(
            &json!([
                assertion_op("removeAssertion", ADOPTER, REMOVED_ID),
                assertion_op("addAssertion", ADOPTER, ADDED_ID),
            ]),
            &[REMOVE, ADD_0_2_0],
            &diff,
        )
        .unwrap();

        let identity = format!(
            "    file: Guard.sol\n    assertion: {ADDED_ID}\n    previous: {REMOVED_ID}\n    args:\n      \"\"\n      \" \"\n      \"fee \""
        );
        let remove =
            format!("  removeAssertion adopter {ADOPTER} assertion {REMOVED_ID}\n{identity}");
        let add = format!("  addAssertion adopter {ADOPTER} assertion {ADDED_ID}\n{identity}");
        assert!(text.contains(&remove), "{text}");
        assert!(text.contains(&add), "{text}");
    }

    #[test]
    fn release_deploy_confirmation_rejects_unreviewed_or_nonempty_payloads() {
        let diff = fixture_reviewed_diff();
        let other = "0x0505050505050505050505050505050505050505";
        let unbound_call = REMOVE.replacen(
            "abcdef0123456789abcdef0123456789abcdef01",
            "0505050505050505050505050505050505050505",
            1,
        );
        let unbound = deploy_confirmation(
            &json!([assertion_op("removeAssertion", other, REMOVED_ID)]),
            &[&unbound_call],
            &diff,
        );
        assert_unshowable(&unbound, "not in the reviewed release");

        let register = DeployCalls::DeployCallsCalls::registerAssertionAdopter(
            DeployCalls::registerAssertionAdopterCall {
                contractAddress: address!("abCDeF0123456789AbcdEf0123456789aBCDEF01"),
                adminVerifier: address!("0303030303030303030303030303030303030303"),
                data: Bytes::from_static(&[0xab]),
            },
        );
        let register_hex = format!("0x{}", alloy_primitives::hex::encode(register.abi_encode()));
        let nonempty_data = deploy_confirmation(
            &json!([register_op(ADOPTER, VERIFIER)]),
            &[&register_hex],
            &diff,
        );
        assert_unshowable(&nonempty_data, "registration data");

        let add = DeployCalls::DeployCallsCalls::addAssertion_0(DeployCalls::addAssertion_0Call {
            contractAddress: address!("abCDeF0123456789AbcdEf0123456789aBCDEF01"),
            assertionId: ADDED_ID.parse().unwrap(),
            metadata: Bytes::from_static(&[0x01]),
            proof: Bytes::new(),
        });
        let add_hex = format!("0x{}", alloy_primitives::hex::encode(add.abi_encode()));
        let nonempty_metadata = deploy_confirmation(
            &json!([assertion_op("addAssertion", ADOPTER, ADDED_ID)]),
            &[&add_hex],
            &diff,
        );
        assert_unshowable(&nonempty_metadata, "addAssertion metadata");
    }

    fn assert_unshowable(result: &Result<String, ApiCommandError>, reason: &str) {
        match result {
            Err(err) => assert_deploy_refused(err, reason),
            other => panic!("{reason}: {other:?}"),
        }
    }

    fn assert_deploy_refused(err: &ApiCommandError, reason: &str) {
        assert_eq!(err.code(), "broadcast.calldata_refused", "{err:?}");
        assert!(!err.recoverable(), "{err:?}");
        assert!(err.to_string().contains(reason), "{err}");
        let actions = err.next_actions();
        assert!(
            actions.iter().any(|action| {
                action.contains(&format!(
                    "pcl releases calldata deploy {DEPLOY_PROJECT} rel-1 --signer-address <external-wallet-address>"
                ))
            }),
            "{actions:?}"
        );
        assert!(
            actions
                .iter()
                .any(|action| action.contains("StateOracle.batch(calldata)")),
            "{actions:?}"
        );
        assert!(
            actions.iter().any(|action| action.contains(&format!(
                "pcl releases deploy {DEPLOY_PROJECT} rel-1 --field mode=transaction --field txHash=<tx-hash>"
            ))),
            "{actions:?}"
        );
        assert!(
            actions.iter().all(|action| !action.contains("api inspect")),
            "{actions:?}"
        );
    }

    #[test]
    fn release_deploy_confirmation_refuses_operations_it_cannot_bind_to_calldata() {
        let other = "0x0505050505050505050505050505050505050505";
        let truncated = &REMOVE[..REMOVE.len() - 2];
        // A non-canonical address word: the validating decode must reject it.
        let dirty_address = REMOVE.replacen("0x81347190000000", "0x81347190ff0000", 1);
        let unknown_selector = REMOVE.replacen("0x81347190", "0xdeadbeef", 1);
        let trailing = format!("{REMOVE}00");
        let cases: Vec<(&str, Value, Vec<&str>)> = vec![
            (
                "kind",
                json!([assertion_op("addAssertion", ADOPTER, REMOVED_ID)]),
                vec![REMOVE],
            ),
            (
                "adopter",
                json!([assertion_op("removeAssertion", other, REMOVED_ID)]),
                vec![REMOVE],
            ),
            (
                "assertion id",
                json!([assertion_op("removeAssertion", ADOPTER, ADDED_ID)]),
                vec![REMOVE],
            ),
            (
                "verifier",
                json!([register_op(ADOPTER, other)]),
                vec![REGISTER],
            ),
            (
                "add as remove",
                json!([assertion_op("removeAssertion", ADOPTER, ADDED_ID)]),
                vec![ADD_0_4_0],
            ),
            (
                "unknown selector",
                json!([assertion_op("removeAssertion", ADOPTER, REMOVED_ID)]),
                vec![&unknown_selector],
            ),
            (
                "truncated",
                json!([assertion_op("removeAssertion", ADOPTER, REMOVED_ID)]),
                vec![truncated],
            ),
            (
                "trailing byte",
                json!([assertion_op("removeAssertion", ADOPTER, REMOVED_ID)]),
                vec![&trailing],
            ),
            (
                "dirty address word",
                json!([assertion_op("removeAssertion", ADOPTER, REMOVED_ID)]),
                vec![&dirty_address],
            ),
            ("no operations", json!([]), vec![REMOVE]),
            (
                "length",
                json!([assertion_op("removeAssertion", ADOPTER, REMOVED_ID)]),
                vec![REMOVE, REMOVE],
            ),
            (
                "unknown type",
                json!([{ "type": "setManager", "adopterAddress": ADOPTER }]),
                vec![REMOVE],
            ),
            (
                "hostile type",
                json!([assertion_op(
                    "removeAssertion\n  addAssertion",
                    ADOPTER,
                    REMOVED_ID
                )]),
                vec![REMOVE],
            ),
            (
                "missing assertion id",
                json!([{ "type": "removeAssertion", "adopterAddress": ADOPTER }]),
                vec![REMOVE],
            ),
            (
                "short assertion id",
                json!([assertion_op("removeAssertion", ADOPTER, "0xabcd")]),
                vec![REMOVE],
            ),
        ];
        // The decoded calls are members of this fixture. A field mismatch
        // has to fail the operation check, not release membership.
        let diff = fixture_reviewed_diff();
        for (name, operations, calldata) in cases {
            match parsed_deploy(&operations, &calldata) {
                Err(err) => {
                    assert_deploy_refused(&err, "an operation cannot be decoded");
                }
                Ok(response) => {
                    let expected = match name {
                        "kind" | "adopter" | "assertion id" | "verifier" | "add as remove" => {
                            "does not match its calldata"
                        }
                        "unknown selector" | "truncated" | "trailing byte"
                        | "dirty address word" => "not a known StateOracle deploy call",
                        "no operations" | "length" => "does not cover every calldata entry",
                        other => panic!("unexpected decoded case {other}"),
                    };
                    assert_unshowable_reason(
                        &ensure_deploy_operations_match(DEPLOY_PROJECT, "rel-1", &response, &diff),
                        name,
                        expected,
                    );
                    assert_unshowable_reason(
                        &release_deploy_confirmation(DEPLOY_PROJECT, "rel-1", &response, &diff)
                            .map(|_summary| ()),
                        name,
                        expected,
                    );
                }
            }
        }
    }

    #[test]
    fn release_deploy_refuses_registration_without_a_reviewed_add() {
        let removed_only = reviewed_diff(json!([{
            "file": "Old.sol",
            "args": [],
            "changeType": "removed",
            "assertionId": null,
            "previousAssertionId": REMOVED_ID,
            "compilerVersionChange": null
        }]));
        let register = register_hex(address!("abCDeF0123456789AbcdEf0123456789aBCDEF01"));
        assert_unshowable(
            &deploy_confirmation(
                &json!([
                    register_op(ADOPTER, VERIFIER),
                    assertion_op("removeAssertion", ADOPTER, REMOVED_ID),
                ]),
                &[&register, REMOVE],
                &removed_only,
            ),
            "no reviewed addition",
        );

        // The fixture adds at ADOPTER, but this batch never adds there.
        assert_unshowable(
            &deploy_confirmation(
                &json!([register_op(ADOPTER, VERIFIER)]),
                &[REGISTER],
                &fixture_reviewed_diff(),
            ),
            "no reviewed addition",
        );

        let old = "0x0505050505050505050505050505050505050505";
        let moved: crate::diff::ReleaseDiff = serde_json::from_value(json!({
            "contracts": {
                "guard": {
                    "address": ADOPTER,
                    "name": "Guard",
                    "changeType": "modified",
                    "metadataChanges": {
                        "address": { "from": old, "to": ADOPTER }
                    },
                    "assertions": [{
                        "file": "New.sol",
                        "args": ["100"],
                        "changeType": "added",
                        "assertionId": ADDED_ID,
                        "previousAssertionId": null,
                        "compilerVersionChange": null
                    }]
                }
            },
            "summary": {
                "contracts": { "added": 0, "removed": 0, "modified": 1, "unchanged": 0 },
                "assertions": { "added": 1, "removed": 0, "modified": 0, "unchanged": 0 }
            }
        }))
        .unwrap();
        let old_register = register_hex(address!("0505050505050505050505050505050505050505"));
        assert_unshowable(
            &deploy_confirmation(
                &json!([
                    register_op(old, VERIFIER),
                    assertion_op("addAssertion", ADOPTER, ADDED_ID),
                ]),
                &[&old_register, ADD_0_2_0],
                &moved,
            ),
            "no reviewed addition",
        );
        deploy_confirmation(
            &json!([
                register_op(ADOPTER, VERIFIER),
                assertion_op("addAssertion", ADOPTER, ADDED_ID),
            ]),
            &[REGISTER, ADD_0_2_0],
            &moved,
        )
        .expect("registration of the new adopter");
    }

    #[test]
    fn release_deploy_confirmation_rejects_a_call_missing_from_the_reviewed_diff() {
        let operations = json!([assertion_op("removeAssertion", ADOPTER, REMOVED_ID)]);
        let calldata = [REMOVE];
        // The same decoded call is accepted when the fixture names it.
        deploy_confirmation(&operations, &calldata, &fixture_reviewed_diff())
            .expect("reviewed remove");
        assert_unshowable(
            &deploy_confirmation(&operations, &calldata, &empty_reviewed_diff()),
            "not in the reviewed release",
        );
    }

    #[test]
    fn release_deploy_restores_an_unchanged_assertion_missing_on_chain() {
        // The release keeps A and only renames the contract, so the diff
        // labels A unchanged. The chain is missing A, so deploy-calldata
        // adds it back.
        let diff: crate::diff::ReleaseDiff = serde_json::from_value(json!({
            "contracts": {
                "guard": {
                    "address": ADOPTER,
                    "name": "Guard Protocol",
                    "changeType": "modified",
                    "metadataChanges": {
                        "name": { "from": "Guard", "to": "Guard Protocol" }
                    },
                    "assertions": [{
                        "file": "Guard.sol",
                        "args": ["100"],
                        "changeType": "unchanged",
                        "assertionId": ADDED_ID,
                        "previousAssertionId": null,
                        "compilerVersionChange": null
                    }]
                }
            },
            "summary": {
                "contracts": { "added": 0, "removed": 0, "modified": 1, "unchanged": 0 },
                "assertions": { "added": 0, "removed": 0, "modified": 0, "unchanged": 1 }
            }
        }))
        .unwrap();
        let text = deploy_confirmation(
            &json!([assertion_op("addAssertion", ADOPTER, ADDED_ID)]),
            &[ADD_0_2_0],
            &diff,
        )
        .unwrap();
        assert!(
            text.contains(&format!("    assertion: {ADDED_ID}\n")),
            "{text}"
        );
        assert!(text.contains("\n      100"), "{text}");

        let outside = deploy_confirmation(
            &json!([assertion_op("removeAssertion", ADOPTER, REMOVED_ID)]),
            &[REMOVE],
            &diff,
        );
        assert_unshowable(&outside, "not in the reviewed release");
    }

    fn assert_unshowable_reason(result: &Result<(), ApiCommandError>, name: &str, reason: &str) {
        match result {
            Err(err) => {
                assert_deploy_refused(err, reason);
            }
            other => panic!("{name}: {other:?}"),
        }
    }

    #[test]
    fn deploy_calldata_requires_noop_and_calldata_to_agree() {
        let response = |is_noop, calldata| {
            ReleaseDeployCalldataResponse {
                chain_id: 31337,
                state_oracle_address: address!("0101010101010101010101010101010101010101"),
                calldata,
                is_noop,
                message: None,
                operations: Vec::new(),
                required_confirmations: None,
            }
        };

        assert!(validate_release_deploy_calldata(&response(true, Vec::new())).is_ok());
        assert!(
            validate_release_deploy_calldata(&response(false, vec![Bytes::from_static(&[1])]))
                .is_ok()
        );

        for inconsistent in [
            response(false, Vec::new()),
            response(true, vec![Bytes::from_static(&[1])]),
        ] {
            assert!(matches!(
                validate_release_deploy_calldata(&inconsistent),
                Err(ApiCommandError::UnexpectedResponse {
                    endpoint: "deploy-calldata",
                    ..
                })
            ));
        }

        let mut listed = response(true, Vec::new());
        listed.operations.push(DeployOperation::RemoveAssertion {
            adopter_address: address!("0101010101010101010101010101010101010101"),
            assertion_id: B256::ZERO,
        });
        let err = validate_release_deploy_calldata(&listed).unwrap_err();
        assert!(
            matches!(
                err,
                ApiCommandError::UnexpectedResponse {
                    endpoint: "deploy-calldata",
                    ..
                }
            ),
            "{err:?}"
        );

        let undecodable_noop = parse_release_deploy_calldata(
            DEPLOY_PROJECT,
            "rel-1",
            &json!({
                "chainId": 1,
                "stateOracleAddress": "0x0101010101010101010101010101010101010101",
                "operations": [{ "type": "setManager" }],
                "calldata": [],
                "isNoop": true,
                "message": "Everything already deployed",
            }),
        )
        .unwrap_err();
        assert!(
            matches!(
                &undecodable_noop,
                ApiCommandError::UnexpectedResponse {
                    endpoint: "deploy-calldata",
                    reason,
                } if reason.contains("unexpectedly included operations")
            ),
            "{undecodable_noop:?}"
        );
        assert!(
            err.to_string().contains("unexpectedly included operations"),
            "{err}"
        );
    }

    #[test]
    fn accept_calldata_parses_snake_case_shape() {
        let body = json!({
            "chain_id": 84532,
            "to": "0x0101010101010101010101010101010101010101",
            "calldata": "0x0102",
            "contracts": [],
            "total_contracts": 0,
        });
        let parsed: AcceptCalldataResponse = parse_response("accept-calldata", &body).unwrap();
        assert_eq!(parsed.chain_id, 84532);
    }

    #[test]
    fn nonce_response_parses() {
        let body = json!({
            "nonce": "abc123",
            "message": "Sign this message to prove control",
            "expires_at": "2026-07-03T00:00:00Z",
        });
        let parsed: ProtocolManagerNonceResponse =
            parse_response("protocol-manager/nonce", &body).unwrap();
        assert_eq!(parsed.nonce, "abc123");
        assert!(parsed.message.starts_with("Sign"));
    }

    #[test]
    fn malformed_response_yields_unexpected_response_error() {
        let err =
            parse_response::<ReleaseDeployCalldataResponse>("deploy-calldata", &json!({"nope": 1}))
                .unwrap_err();
        assert!(matches!(
            err,
            ApiCommandError::UnexpectedResponse {
                endpoint: "deploy-calldata",
                ..
            }
        ));
    }

    #[test]
    fn manager_consent_requires_the_exact_flag_pair() {
        let args = |set: bool, transfer: bool, accept: bool, sign: bool, broadcast: bool| {
            ProtocolManagerArgs {
                set,
                transfer_calldata: transfer,
                accept_calldata: accept,
                sign,
                broadcast: BroadcastArgs {
                    broadcast,
                    ..BroadcastArgs::default()
                },
                ..ProtocolManagerArgs::default()
            }
        };

        // Exact pairs pass.
        assert!(validate_manager_consent(&args(true, false, false, true, false)).is_ok());
        assert!(validate_manager_consent(&args(false, true, false, false, true)).is_ok());
        assert!(validate_manager_consent(&args(false, false, true, false, true)).is_ok());
        // The deploy flow passes set+sign with broadcast consent also on.
        assert!(validate_manager_consent(&args(true, false, false, true, true)).is_ok());

        // --set --broadcast must not perform the signed set without --sign.
        assert!(validate_manager_consent(&args(true, false, false, false, true)).is_err());
        // --transfer-calldata/--accept-calldata --sign must not broadcast
        // without --broadcast.
        assert!(validate_manager_consent(&args(false, true, false, true, false)).is_err());
        assert!(validate_manager_consent(&args(false, false, true, true, false)).is_err());
    }

    #[test]
    fn calldata_responses_carry_the_platform_confirmation_requirement() {
        // Deploy calldata is camelCase like the rest of its payload.
        let deploy = json!({
            "chainId": 84532,
            "stateOracleAddress": "0xed9A39bf60d325796De60D67b3BD00ce6c4B5007",
            "operations": [assertion_op("removeAssertion", ADOPTER, REMOVED_ID)],
            "calldata": [REMOVE],
            "isNoop": false,
            "requiredConfirmations": 6,
        });
        let parsed: ReleaseDeployCalldataResponse =
            parse_response("deploy-calldata", &deploy).unwrap();
        assert_eq!(parsed.required_confirmations, Some(6));
        ensure_deploy_operations_match(DEPLOY_PROJECT, "rel-1", &parsed, &fixture_reviewed_diff())
            .unwrap();

        // Snake-case payloads accept both casings; absence stays None so the
        // fallback table applies.
        let accept = json!({
            "chain_id": 1337,
            "to": "0x0101010101010101010101010101010101010101",
            "calldata": "0x01",
            "required_confirmations": 3,
        });
        let parsed: AcceptCalldataResponse = parse_response("accept-calldata", &accept).unwrap();
        assert_eq!(parsed.required_confirmations, Some(3));

        let remove = json!({
            "to": "0x0101010101010101010101010101010101010101",
            "data": "0x01",
        });
        let parsed: ReleaseRemoveCalldataResponse =
            parse_response("remove-calldata", &remove).unwrap();
        assert_eq!(parsed.required_confirmations, None);
    }

    #[test]
    fn insufficient_confirmations_detected_from_platform_rejections() {
        let rejection = |body: Value| {
            ApiCommandError::HttpStatus {
                method: "POST",
                path: "/x".to_string(),
                status: 400,
                request_id: None,
                body: Box::new(body),
            }
        };
        assert!(insufficient_confirmations(&rejection(
            json!({ "code": "INSUFFICIENT_CONFIRMATIONS" })
        )));
        assert!(insufficient_confirmations(&rejection(
            json!({ "error": "insufficient_confirmations" })
        )));
        assert!(insufficient_confirmations(&rejection(
            json!({ "message": "Rejected: INSUFFICIENT_CONFIRMATIONS (needed 6, got 3)" })
        )));
        assert!(!insufficient_confirmations(&rejection(
            json!({ "code": "nonce_expired" })
        )));
        assert!(!insufficient_confirmations(
            &ApiCommandError::BroadcastCancelled
        ));
    }

    #[test]
    fn challenge_expired_detects_expiry_codes() {
        let expired = ApiCommandError::HttpStatus {
            method: "POST",
            path: "/x".to_string(),
            status: 400,
            request_id: None,
            body: Box::new(json!({ "code": "nonce_expired" })),
        };
        assert!(challenge_expired(&expired));

        let other = ApiCommandError::HttpStatus {
            method: "POST",
            path: "/x".to_string(),
            status: 400,
            request_id: None,
            body: Box::new(json!({ "code": "signature_mismatch" })),
        };
        assert!(!challenge_expired(&other));
        assert!(!challenge_expired(&ApiCommandError::BroadcastCancelled));
    }

    const PROJECT: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";

    const RELEASE: &str = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";

    const TEST_KEY: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";

    struct Harness {
        api: ApiArgs,
        config: CliConfig,
        cli_args: CliArgs,
        dir: tempfile::TempDir,
    }

    impl Harness {
        fn new(url: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            Self {
                api: ApiArgs::headless(url.parse().unwrap()),
                config: CliConfig {
                    auth: Some(crate::config::UserAuth {
                        issuer_platform_url: Some(url.to_string()),
                        access_token: "access-token".to_string(),
                        refresh_token: "refresh-token".to_string(),
                        expires_at: Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap(),
                        refresh_expires_at: None,
                        user_id: None,
                        wallet_address: None,
                        email: Some("agent@example.com".to_string()),
                    }),
                    platform_url: Some(url.to_string()),
                    rpc: BTreeMap::new(),
                },
                cli_args: CliArgs {
                    config_dir: Some(dir.path().to_path_buf()),
                    ..CliArgs::default()
                },
                dir,
            }
        }

        fn log(&self) -> std::path::PathBuf {
            self.dir.path().join("requests.jsonl")
        }
    }

    fn signing() -> BroadcastArgs {
        BroadcastArgs {
            broadcast: true,
            yes: true,
            wallet: crate::wallet::WalletArgs {
                private_key: Some(TEST_KEY.to_string()),
                ..crate::wallet::WalletArgs::default()
            },
            ..BroadcastArgs::default()
        }
    }

    async fn get_json(server: &mut mockito::Server, path: &str, body: Value) -> mockito::Mock {
        server
            .mock("GET", format!("/api/v1/projects/{PROJECT}{path}").as_str())
            .match_query(Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body.to_string())
            .create_async()
            .await
    }

    async fn accept(server: &mut mockito::Server, body: Value) -> ApiCommandError {
        get_json(server, "", json!({"chain_id": 1})).await;
        active_release_list(server, &release_list(["rel-1"])).await;
        get_json(
            server,
            "/releases/rel-1",
            release_snapshot("rel-1", "production", &[HELD_A]),
        )
        .await;
        get_json(server, "/protocol-manager/accept-calldata", body).await;
        let mut h = Harness::new(&server.url());
        let args = ProtocolManagerArgs {
            broadcast: signing(),
            ..ProtocolManagerArgs::default()
        };
        let log = h.log();
        h.api
            .protocol_manager_accept_broadcast(&mut h.config, &h.cli_args, &args, PROJECT, &log)
            .await
            .unwrap_err()
    }

    async fn remove(server: &mut mockito::Server, release: Value, body: Value) -> ApiCommandError {
        get_json(server, "", json!({"chain_id": 1})).await;
        get_json(server, &format!("/releases/{RELEASE}"), release).await;
        get_json(
            server,
            &format!("/releases/{RELEASE}/remove-calldata"),
            body,
        )
        .await;
        let mut h = Harness::new(&server.url());
        let args = ReleasesArgs {
            broadcast: signing(),
            ..ReleasesArgs::default()
        };
        let log = h.log();
        h.api
            .broadcast_release_remove(&mut h.config, &h.cli_args, &args, PROJECT, RELEASE, &log)
            .await
            .unwrap_err()
    }

    fn assert_refused(err: &ApiCommandError, needle: &str) {
        assert_eq!(err.code(), "broadcast.calldata_refused", "{err:?}");
        assert!(!err.recoverable(), "{err:?}");
        assert!(err.to_string().contains(needle), "{err}");
        let actions = err.next_actions();
        assert!(!actions.is_empty());
        assert!(
            actions.iter().all(|action| !action.contains("api inspect")),
            "{actions:?}"
        );
    }

    const ORACLE: &str = "0x8681e3fF0526C785FE82db9153E6E1F54551ebdF";

    fn snapshot(assertion_id: &str) -> Value {
        json!({
            "id": RELEASE,
            "projectId": PROJECT,
            "status": "active",
            "environment": "production",
            "configSnapshot": {"contracts": {"a": {
                "address": "0x0101010101010101010101010101010101010101",
                "assertions": [{"assertionId": assertion_id}]
            }}}
        })
    }

    fn removal(chain_id: u64, assertion_id: &str) -> Value {
        json!({
            "to": ORACLE,
            "data": "0x01",
            "chainId": chain_id,
            "assertions": [{
                "contractAddress": "0x0101010101010101010101010101010101010101",
                "assertionId": assertion_id
            }]
        })
    }

    const AA: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[tokio::test]
    async fn accept_broadcast_refuses_a_chain_other_than_the_project_chain() {
        let mut server = mockito::Server::new_async().await;
        let err = accept(
            &mut server,
            json!({"chain_id": 59144, "to": ORACLE, "calldata": "0x01", "contracts": []}),
        )
        .await;
        assert_refused(&err, "59144");
    }

    #[tokio::test]
    async fn accept_broadcast_refuses_an_unknown_platform_before_sending() {
        let mut server = mockito::Server::new_async().await;
        let err = accept(
            &mut server,
            json!({
                "chain_id": 1,
                "to": ORACLE,
                "calldata": "0x01",
                "contracts": [{"address": HELD_A, "calldata": "0x"}],
            }),
        )
        .await;
        assert_refused(&err, "127.0.0.1");
        assert!(
            err.next_actions()
                .iter()
                .any(|action| action.contains("--confirm-transfer")),
            "{:?}",
            err.next_actions()
        );
    }

    #[tokio::test]
    async fn removal_broadcast_refuses_a_chain_other_than_the_project_chain() {
        let mut server = mockito::Server::new_async().await;
        let err = remove(&mut server, snapshot(AA), removal(59144, AA)).await;
        assert_refused(&err, "59144");
    }

    #[tokio::test]
    async fn removal_broadcast_refuses_a_release_that_is_not_the_one_requested() {
        let mut server = mockito::Server::new_async().await;
        let mut other = snapshot(AA);
        other["id"] = json!("cccccccc-cccc-cccc-cccc-cccccccccccc");
        let err = remove(&mut server, other, removal(1, AA)).await;
        assert_refused(&err, "is not the requested release");
    }

    #[tokio::test]
    async fn removal_broadcast_refuses_another_projects_release() {
        let mut server = mockito::Server::new_async().await;
        let mut other = snapshot(AA);
        other["projectId"] = json!("dddddddd-dddd-dddd-dddd-dddddddddddd");
        let err = remove(&mut server, other, removal(1, AA)).await;
        assert_refused(&err, "is not the requested project");
    }

    #[tokio::test]
    async fn removal_broadcast_refuses_an_inactive_release() {
        let mut server = mockito::Server::new_async().await;
        let mut inactive = snapshot(AA);
        inactive["status"] = json!("inactive");
        let err = remove(&mut server, inactive, removal(1, AA)).await;
        assert_refused(&err, "inactive");
    }

    #[tokio::test]
    async fn removal_broadcast_binds_entries_to_the_release_record() {
        let mut server = mockito::Server::new_async().await;
        let swapped = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let err = remove(&mut server, snapshot(AA), removal(1, swapped)).await;
        assert_refused(&err, "release record");
        assert!(
            err.next_actions().iter().any(|action| {
                action.ends_with(&format!(
                    "pcl releases remove {PROJECT} {RELEASE} --field txHash=<tx-hash> --json"
                ))
            }),
            "{:?}",
            err.next_actions()
        );
    }

    #[tokio::test]
    async fn transfer_broadcast_refuses_a_token_transfer_before_signing() {
        let mut server = mockito::Server::new_async().await;
        get_json(&mut server, "", json!({"chain_id": 1})).await;
        active_release_list(&mut server, &release_list(["rel-1"])).await;
        get_json(
            &mut server,
            "/releases/rel-1",
            release_snapshot("rel-1", "production", &[HELD_A]),
        )
        .await;
        // ERC20 transfer(attacker, balance) aimed at a token contract.
        get_json(
            &mut server,
            "/protocol-manager/transfer-calldata",
            json!({
                "mode": "onchain",
                "chain_id": 1,
                "to": "0x2222222222222222222222222222222222222222",
                "calldata": "0xa9059cbb000000000000000000000000444444444444444444444444444444444444444400000000000000000000000000000000000000000000000000000000000f4240",
                "contracts": [{"address": HELD_A, "calldata": "0x"}]
            }),
        )
        .await;
        let mut h = Harness::new(&server.url());
        let args = ProtocolManagerArgs {
            new_manager: Some("0x0303030303030303030303030303030303030303".to_string()),
            broadcast: signing(),
            ..ProtocolManagerArgs::default()
        };
        let log = h.log();
        let err = h
            .api
            .protocol_manager_transfer_broadcast(&mut h.config, &h.cli_args, &args, PROJECT, &log)
            .await
            .unwrap_err();
        assert_refused(&err, "127.0.0.1");
    }

    const HELD_A: &str = "0x0101010101010101010101010101010101010101";
    const HELD_B: &str = "0x0202020202020202020202020202020202020202";
    const FOREIGN: &str = "0x0404040404040404040404040404040404040404";
    const NEW_MANAGER: &str = "0x0303030303030303030303030303030303030303";
    const PRODUCTION_ORACLE: &str = "0x14386aF70E91dFE12aC6243D4B5e087870d7f14D";

    fn checksum(address: &str) -> String {
        address.parse::<Address>().unwrap().to_string()
    }

    fn release_list<'a>(ids: impl IntoIterator<Item = &'a str>) -> Value {
        ids.into_iter()
            .map(|id| json!({ "id": id, "status": "active" }))
            .collect()
    }

    fn release_snapshot(id: &str, environment: &str, addresses: &[&str]) -> Value {
        let mut contracts = serde_json::Map::new();
        for (index, address) in addresses.iter().enumerate() {
            contracts.insert(format!("c{index}"), json!({ "address": address }));
        }
        json!({
            "id": id,
            "projectId": PROJECT,
            "status": "active",
            "environment": environment,
            "configSnapshot": { "contracts": contracts },
        })
    }

    fn manager_calldata(oracle: &str, addresses: &[&str]) -> Value {
        json!({
            "mode": "onchain",
            "chain_id": 1,
            "to": oracle,
            "calldata": "0x01",
            "contracts": addresses.iter().map(|address| json!({
                "address": address,
                "calldata": "0x",
            })).collect::<Vec<_>>(),
        })
    }

    /// Active releases as `(id, environment, contract addresses)`.
    type Releases<'a> = &'a [(&'a str, &'a str, &'a [&'a str])];

    async fn run_manager_broadcast(
        server: &mut mockito::Server,
        accept: bool,
        oracle: &str,
        batch: &[&str],
        releases: Releases<'_>,
    ) -> Result<Value, ApiCommandError> {
        active_release_list(server, &release_list(releases.iter().map(|(id, _, _)| *id))).await;
        for (id, environment, addresses) in releases {
            get_json(
                server,
                &format!("/releases/{id}"),
                release_snapshot(id, environment, addresses),
            )
            .await;
        }
        send_manager_broadcast(server, accept, oracle, batch).await
    }

    /// Serves the release list only for the one-page active query pcl sends.
    /// A stable list is read twice: once to choose the details, then again
    /// before signing.
    async fn active_release_list(server: &mut mockito::Server, body: &Value) -> mockito::Mock {
        active_release_list_hits(server, body, 2).await
    }

    async fn active_release_list_hits(
        server: &mut mockito::Server,
        body: &Value,
        hits: usize,
    ) -> mockito::Mock {
        server
            .mock(
                "GET",
                format!("/api/v1/projects/{PROJECT}/releases").as_str(),
            )
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("status".into(), "active".into()),
                Matcher::UrlEncoded("limit".into(), "100".into()),
            ]))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body.to_string())
            .expect(hits)
            .create_async()
            .await
    }

    /// Mocks the project and the manager calldata, then runs the broadcast;
    /// the caller mocks the release list and details.
    async fn send_manager_broadcast(
        server: &mut mockito::Server,
        accept: bool,
        oracle: &str,
        batch: &[&str],
    ) -> Result<Value, ApiCommandError> {
        get_json(server, "", json!({"chain_id": 1})).await;
        let path = if accept {
            "/protocol-manager/accept-calldata"
        } else {
            "/protocol-manager/transfer-calldata"
        };
        get_json(server, path, manager_calldata(oracle, batch)).await;
        let mut h = Harness::new(&server.url());
        let args = ProtocolManagerArgs {
            new_manager: (!accept).then(|| NEW_MANAGER.to_string()),
            broadcast: signing(),
            ..ProtocolManagerArgs::default()
        };
        let log = h.log();
        if accept {
            h.api
                .protocol_manager_accept_broadcast(&mut h.config, &h.cli_args, &args, PROJECT, &log)
                .await
        } else {
            h.api
                .protocol_manager_transfer_broadcast(
                    &mut h.config,
                    &h.cli_args,
                    &args,
                    PROJECT,
                    &log,
                )
                .await
        }
    }

    #[tokio::test]
    async fn manager_broadcast_refuses_an_omitted_contract_before_signing() {
        for accept in [false, true] {
            let mut server = mockito::Server::new_async().await;
            let err = run_manager_broadcast(
                &mut server,
                accept,
                PRODUCTION_ORACLE,
                &[HELD_A],
                &[("rel-1", "production", &[HELD_A, HELD_B])],
            )
            .await
            .unwrap_err();
            assert_refused(&err, &checksum(HELD_B));
        }
    }

    #[tokio::test]
    async fn manager_broadcast_refuses_a_substituted_contract_before_signing() {
        for accept in [false, true] {
            let mut server = mockito::Server::new_async().await;
            let err = run_manager_broadcast(
                &mut server,
                accept,
                PRODUCTION_ORACLE,
                &[FOREIGN],
                &[("rel-1", "production", &[HELD_A])],
            )
            .await
            .unwrap_err();
            assert_refused(&err, &checksum(HELD_A));
            assert!(err.to_string().contains(&checksum(FOREIGN)), "{err}");
        }
    }

    #[tokio::test]
    async fn manager_broadcast_passes_the_complete_contract_set_to_the_platform_check() {
        for accept in [false, true] {
            let mut server = mockito::Server::new_async().await;
            let err = run_manager_broadcast(
                &mut server,
                accept,
                PRODUCTION_ORACLE,
                &[HELD_A, HELD_B],
                &[("rel-1", "production", &[HELD_A, HELD_B])],
            )
            .await
            .unwrap_err();
            let message = err.to_string();
            assert!(
                !message.contains(&checksum(HELD_A)) && !message.contains("active release"),
                "complete contract set was refused: {message}"
            );
            assert_refused(&err, "127.0.0.1");
        }
    }

    #[tokio::test]
    async fn manager_broadcast_refuses_active_releases_on_both_environments() {
        for accept in [false, true] {
            let mut server = mockito::Server::new_async().await;
            let err = run_manager_broadcast(
                &mut server,
                accept,
                PRODUCTION_ORACLE,
                &[HELD_A, HELD_B],
                &[
                    ("rel-prod", "production", &[HELD_A]),
                    ("rel-stage", "staging", &[HELD_B]),
                ],
            )
            .await
            .unwrap_err();
            assert_refused(&err, "production");
            assert!(err.to_string().contains("staging"), "{err}");
        }
    }

    #[tokio::test]
    async fn manager_broadcast_binds_the_only_environment_with_contracts() {
        let cases: [(&str, Releases<'_>); 2] = [
            (
                HELD_A,
                &[
                    ("rel-prod", "production", &[HELD_A]),
                    ("rel-stage", "staging", &[]),
                ],
            ),
            (
                HELD_B,
                &[
                    ("rel-prod", "production", &[]),
                    ("rel-stage", "staging", &[HELD_B]),
                ],
            ),
        ];
        for (held, releases) in cases {
            for accept in [false, true] {
                let mut server = mockito::Server::new_async().await;
                let err = run_manager_broadcast(
                    &mut server,
                    accept,
                    PRODUCTION_ORACLE,
                    &[held],
                    releases,
                )
                .await
                .unwrap_err();
                // The harness platform is not a compiled one, so a bound batch
                // is refused at the platform check, after the binding passed.
                assert_refused(&err, "127.0.0.1");
                assert!(!err.to_string().contains("active release"), "{err}");
            }
        }
    }

    #[tokio::test]
    async fn manager_broadcast_refuses_when_no_active_release_has_contracts() {
        let cases: [Releases<'_>; 3] = [
            &[],
            &[("rel-prod", "production", &[])],
            &[
                ("rel-prod", "production", &[]),
                ("rel-stage", "staging", &[]),
            ],
        ];
        for releases in cases {
            for accept in [false, true] {
                let mut server = mockito::Server::new_async().await;
                let err =
                    run_manager_broadcast(&mut server, accept, PRODUCTION_ORACLE, &[], releases)
                        .await
                        .unwrap_err();
                assert_refused(&err, "no active release contracts");
            }
        }
    }

    #[tokio::test]
    async fn manager_broadcast_refuses_a_snapshot_with_a_malformed_address() {
        for accept in [false, true] {
            let mut server = mockito::Server::new_async().await;
            let err = run_manager_broadcast(
                &mut server,
                accept,
                PRODUCTION_ORACLE,
                &[HELD_B],
                &[
                    ("rel-prod", "production", &["not-an-address"]),
                    ("rel-stage", "staging", &[HELD_B]),
                ],
            )
            .await
            .unwrap_err();
            assert_refused(&err, "no valid address");
        }
    }

    #[tokio::test]
    async fn manager_broadcast_refuses_a_release_detail_that_is_not_active() {
        // The list named rel-1 active, but the detail fetched after it reports
        // another status (or none), so its snapshot is not the active set.
        for status in [
            Some(json!("inactive")),
            Some(json!("removed")),
            Some(json!("Active")),
            Some(Value::Null),
            None,
        ] {
            for accept in [false, true] {
                let mut server = mockito::Server::new_async().await;
                active_release_list(&mut server, &release_list(["rel-1"])).await;
                let mut detail = release_snapshot("rel-1", "production", &[HELD_A]);
                match &status {
                    Some(status) => detail["status"] = status.clone(),
                    None => drop(detail.as_object_mut().unwrap().remove("status")),
                }
                get_json(&mut server, "/releases/rel-1", detail).await;
                let err = send_manager_broadcast(&mut server, accept, PRODUCTION_ORACLE, &[HELD_A])
                    .await
                    .unwrap_err();
                assert_refused(&err, "rel-1");
                assert!(!err.to_string().contains("127.0.0.1"), "{status:?}: {err}");
            }
        }
    }

    #[tokio::test]
    async fn manager_broadcast_refuses_a_full_active_release_page() {
        for (listed, fetched) in [(99, 99), (100, 0)] {
            for accept in [false, true] {
                let mut server = mockito::Server::new_async().await;
                let ids: Vec<String> = (0..listed).map(|index| format!("rel-{index}")).collect();
                let list = active_release_list_hits(
                    &mut server,
                    &release_list(ids.iter().map(String::as_str)),
                    if fetched == 0 { 1 } else { 2 },
                )
                .await;
                let details = server
                    .mock(
                        "GET",
                        Matcher::Regex(format!("^/api/v1/projects/{PROJECT}/releases/rel-\\d+$")),
                    )
                    .with_status(200)
                    .with_header("content-type", "application/json")
                    .with_body_from_request(|request| {
                        let id = request.path().rsplit('/').next().unwrap_or("rel");
                        release_snapshot(id, "production", &[HELD_A])
                            .to_string()
                            .into_bytes()
                    })
                    .expect(fetched)
                    .create_async()
                    .await;
                let err = send_manager_broadcast(&mut server, accept, PRODUCTION_ORACLE, &[HELD_A])
                    .await
                    .unwrap_err();
                list.assert_async().await;
                details.assert_async().await;
                if fetched == 0 {
                    assert_refused(&err, "active release page is full");
                } else {
                    assert_refused(&err, "127.0.0.1");
                }
            }
        }
    }

    #[tokio::test]
    async fn manager_broadcast_refuses_a_detail_for_a_different_release() {
        for accept in [false, true] {
            let mut server = mockito::Server::new_async().await;
            active_release_list(&mut server, &release_list(["rel-1"])).await;
            let mut detail = release_snapshot("rel-1", "production", &[HELD_A]);
            detail["id"] = json!("rel-other");
            get_json(&mut server, "/releases/rel-1", detail).await;
            let err = send_manager_broadcast(&mut server, accept, PRODUCTION_ORACLE, &[HELD_A])
                .await
                .unwrap_err();
            assert_refused(&err, "is not the requested release");
            assert!(!err.to_string().contains("127.0.0.1"), "{err}");
        }
    }

    #[tokio::test]
    async fn manager_broadcast_refuses_another_projects_active_release() {
        for accept in [false, true] {
            let mut server = mockito::Server::new_async().await;
            active_release_list(&mut server, &release_list(["rel-1"])).await;
            let mut detail = release_snapshot("rel-1", "production", &[HELD_A]);
            detail["projectId"] = json!("dddddddd-dddd-dddd-dddd-dddddddddddd");
            get_json(&mut server, "/releases/rel-1", detail).await;
            let err = send_manager_broadcast(&mut server, accept, PRODUCTION_ORACLE, &[HELD_A])
                .await
                .unwrap_err();
            assert_refused(&err, "is not the requested project");
            assert!(!err.to_string().contains("127.0.0.1"), "{err}");
        }
    }

    #[tokio::test]
    async fn manager_broadcast_reloads_when_another_environment_becomes_active() {
        for accept in [false, true] {
            let mut server = mockito::Server::new_async().await;
            let first = active_release_list_hits(&mut server, &release_list(["rel-1"]), 1).await;
            let rest =
                active_release_list_hits(&mut server, &release_list(["rel-1", "rel-2"]), 2).await;
            get_json(
                &mut server,
                "/releases/rel-1",
                release_snapshot("rel-1", "production", &[HELD_A]),
            )
            .await;
            get_json(
                &mut server,
                "/releases/rel-2",
                release_snapshot("rel-2", "staging", &[HELD_B]),
            )
            .await;
            let err = send_manager_broadcast(&mut server, accept, PRODUCTION_ORACLE, &[HELD_A])
                .await
                .unwrap_err();
            first.assert_async().await;
            rest.assert_async().await;
            assert_refused(&err, "production");
            assert!(err.to_string().contains("staging"), "{err}");
            assert!(!err.to_string().contains("127.0.0.1"), "{err}");
        }
    }

    #[tokio::test]
    async fn manager_broadcast_refuses_when_active_releases_keep_changing() {
        for accept in [false, true] {
            let mut server = mockito::Server::new_async().await;
            let first = active_release_list_hits(&mut server, &release_list(["rel-1"]), 1).await;
            let second =
                active_release_list_hits(&mut server, &release_list(["rel-1", "rel-2"]), 1).await;
            let third = active_release_list_hits(&mut server, &release_list(["rel-1"]), 1).await;
            get_json(
                &mut server,
                "/releases/rel-1",
                release_snapshot("rel-1", "production", &[HELD_A]),
            )
            .await;
            get_json(
                &mut server,
                "/releases/rel-2",
                release_snapshot("rel-2", "staging", &[HELD_B]),
            )
            .await;
            let err = send_manager_broadcast(&mut server, accept, PRODUCTION_ORACLE, &[HELD_A])
                .await
                .unwrap_err();
            first.assert_async().await;
            second.assert_async().await;
            third.assert_async().await;
            assert_refused(&err, "changed while their snapshots were loading");
            assert!(!err.to_string().contains("127.0.0.1"), "{err}");
        }
    }

    #[tokio::test]
    async fn manager_broadcast_proceeds_when_the_same_releases_return_reversed() {
        // The list has no order. A permutation is the same set, so transfer
        // and acceptance continue to the platform check instead of reloading.
        for accept in [false, true] {
            let mut server = mockito::Server::new_async().await;
            let first =
                active_release_list_hits(&mut server, &release_list(["rel-1", "rel-2"]), 1).await;
            let reversed =
                active_release_list_hits(&mut server, &release_list(["rel-2", "rel-1"]), 1).await;
            get_json(
                &mut server,
                "/releases/rel-1",
                release_snapshot("rel-1", "production", &[HELD_A]),
            )
            .await;
            get_json(
                &mut server,
                "/releases/rel-2",
                release_snapshot("rel-2", "production", &[HELD_B]),
            )
            .await;
            let err =
                send_manager_broadcast(&mut server, accept, PRODUCTION_ORACLE, &[HELD_A, HELD_B])
                    .await
                    .unwrap_err();
            first.assert_async().await;
            reversed.assert_async().await;
            assert_refused(&err, "127.0.0.1");
            assert!(
                !err.to_string().contains("changed while their snapshots"),
                "{err}"
            );
        }
    }

    #[test]
    fn reviewed_release_diff_reads_the_get_release_diff_envelope() {
        let diff = json!({
            "contracts": {
                "guard": {
                    "address": ADOPTER,
                    "name": "Guard",
                    "changeType": "removed",
                    "metadataChanges": null,
                    "assertions": [{
                        "file": "Guard.sol",
                        "args": ["100"],
                        "changeType": "removed",
                        "assertionId": null,
                        "previousAssertionId": REMOVED_ID,
                        "compilerVersionChange": null
                    }]
                }
            },
            "summary": {
                "contracts": { "added": 0, "removed": 1, "modified": 0, "unchanged": 0 },
                "assertions": { "added": 0, "removed": 1, "modified": 0, "unchanged": 0 }
            }
        });
        let parsed = reviewed_release_diff(&json!({
            "activeRelease": {
                "id": "22222222-2222-4222-8222-222222222222",
                "releaseNumber": 1
            },
            "diff": diff,
        }))
        .unwrap();
        let response = parsed_deploy(
            &json!([assertion_op("removeAssertion", ADOPTER, REMOVED_ID)]),
            &[REMOVE],
        )
        .unwrap();
        let text =
            release_deploy_confirmation(DEPLOY_PROJECT, "rel-1", &response, &parsed).unwrap();
        assert!(
            text.contains(&format!("    previous: {REMOVED_ID}\n")),
            "{text}"
        );
        assert!(text.contains("\n      100"), "{text}");
        assert!(reviewed_release_diff(&json!({ "activeRelease": null, "diff": diff })).is_ok());

        // `projects.getRelease` returns the detail, which has no diff.
        let detail = json!({
            "configSnapshot": { "contracts": {} },
            "checkSummary": { "status": "passed" }
        });
        let err = reviewed_release_diff(&detail).unwrap_err();
        assert!(matches!(
            err,
            ApiCommandError::UnexpectedResponse {
                endpoint: "release-diff",
                ..
            }
        ));
        assert!(reviewed_release_diff(&json!({ "diff": diff })).is_err());
    }

    #[tokio::test]
    async fn non_noop_broadcast_reads_get_release_diff() {
        let mut server = mockito::Server::new_async().await;
        let project_id = "11111111-1111-4111-8111-111111111111";
        let calldata = server
            .mock(
                "GET",
                format!("/api/v1/projects/{project_id}/releases/release-1/deploy-calldata")
                    .as_str(),
            )
            .match_query(Matcher::Any)
            .match_header("authorization", "Bearer access-token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "chainId": 1,
                    "stateOracleAddress": "0x0101010101010101010101010101010101010101",
                    "operations": [assertion_op("removeAssertion", ADOPTER, REMOVED_ID)],
                    "calldata": [REMOVE],
                    "isNoop": false,
                    "message": null,
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let detail = server
            .mock(
                "GET",
                format!("/api/v1/projects/{project_id}/releases/release-1").as_str(),
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "configSnapshot": { "contracts": {} },
                    "checkSummary": { "status": "passed" }
                })
                .to_string(),
            )
            .expect(0)
            .create_async()
            .await;
        let diff_path = format!("/api/v1/projects/{project_id}/releases/release-1/diff");
        let diff = server
            .mock("GET", diff_path.as_str())
            .match_query(Matcher::UrlEncoded("against".into(), "active".into()))
            .match_header("authorization", "Bearer access-token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "activeRelease": {
                        "id": "22222222-2222-4222-8222-222222222222",
                        "releaseNumber": 1
                    },
                    "diff": {
                        "contracts": {
                            "guard": {
                                "address": ADOPTER,
                                "name": "Guard",
                                "changeType": "removed",
                                "metadataChanges": null,
                                "assertions": [{
                                    "file": "Guard.sol",
                                    "args": ["100"],
                                    "changeType": "removed",
                                    "assertionId": null,
                                    "previousAssertionId": REMOVED_ID,
                                    "compilerVersionChange": null
                                }]
                            }
                        },
                        "summary": {
                            "contracts": { "added": 0, "removed": 1, "modified": 0, "unchanged": 0 },
                            "assertions": { "added": 0, "removed": 1, "modified": 0, "unchanged": 0 }
                        }
                    }
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let api = ApiArgs::headless(server.url().parse().unwrap());
        let mut config = CliConfig {
            auth: Some(crate::config::UserAuth {
                issuer_platform_url: Some(server.url()),
                access_token: "access-token".to_string(),
                refresh_token: "refresh-token".to_string(),
                expires_at: Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap(),
                refresh_expires_at: None,
                user_id: None,
                wallet_address: None,
                email: Some("agent@example.com".to_string()),
            }),
            platform_url: Some(server.url()),
            rpc: BTreeMap::new(),
        };
        let config_dir = tempfile::tempdir().unwrap();
        let cli_args = CliArgs {
            config_dir: Some(config_dir.path().to_path_buf()),
            ..CliArgs::default()
        };
        let args = ReleasesArgs {
            project: Some(project_id.to_string()),
            release_id: Some("release-1".to_string()),
            deploy_calldata: true,
            broadcast: BroadcastArgs {
                broadcast: true,
                yes: true,
                wallet: WalletArgs {
                    private_key: Some(
                        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80"
                            .to_string(),
                    ),
                    ..WalletArgs::default()
                },
                ..BroadcastArgs::default()
            },
            ..ReleasesArgs::default()
        };

        // The fixture matches `against=active` only. An omitted query is not that request.
        let omitted = reqwest::Client::new()
            .get(format!("{}{diff_path}", server.url()))
            .send()
            .await
            .unwrap();
        let omitted_status = omitted.status();
        let omitted_body = omitted.text().await.unwrap();
        assert!(
            !omitted_status.is_success(),
            "omitted query matched the release diff fixture: {omitted_status} {omitted_body}"
        );
        assert!(!omitted_body.contains("activeRelease"), "{omitted_body}");

        let error = api
            .run_releases_broadcast(
                &mut config,
                &cli_args,
                &args,
                &config_dir.path().join("requests.jsonl"),
            )
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            ApiCommandError::Onchain(crate::onchain::OnchainError::RpcUrlMissing { chain_id: 1 })
        ));
        calldata.assert_async().await;
        detail.assert_async().await;
        diff.assert_async().await;
    }
}
