use clap::{
    Parser,
    ValueHint,
};
use foundry_cli::opts::{
    BuildOpts,
    ProjectPathOpts,
};
use foundry_compilers::{
    ArtifactId,
    Graph,
    Project,
    ProjectCompileOutput,
    ProjectPathsConfig,
    artifacts::sources::Source,
    error::SolcError,
    flatten::{
        Flattener,
        FlattenerError,
    },
    info::ContractInfo,
    multi::MultiCompilerParser,
    resolver::parse::SolParser,
    solc::{
        Solc,
        SolcLanguage,
    },
};
use foundry_config::{
    Config,
    SolcReq,
};

use alloy_json_abi::JsonAbi;
use alloy_primitives::keccak256;
use serde_json::Value;

use foundry_compilers::artifacts::{
    BytecodeHash,
    ConfigurableContractArtifact,
    MetadataSources,
    remappings::{
        RelativeRemapping,
        Remapping,
    },
};
use foundry_config::find_project_root;
use std::{
    borrow::Cow,
    cell::OnceCell,
    collections::{
        BTreeMap,
        BTreeSet,
        HashMap,
    },
    path::{
        Component,
        Path,
        PathBuf,
    },
    str::FromStr,
};
use tempfile::TempDir;

use crate::{
    DEFAULT_ASSERTION_CONTRACTS_DIR,
    error::PhoundryError,
};

/// Output from building and flattening a Solidity contract.
/// Contains the compiler version used and the flattened source code.
#[derive(Debug, Default)]
pub struct BuildAndFlatOutput {
    /// Full compiler version (e.g. "v0.8.28+commit.7893614a")
    pub compiler_version: String,
    /// Flattened source code of the contract
    pub flattened_source: String,
    /// Abi of the contract
    pub abi: JsonAbi,
    /// Deployment bytecode of the contract
    pub bytecode: String,
    /// Whether the optimizer was enabled during compilation
    pub optimizer_enabled: bool,
    /// Number of optimizer runs used during compilation
    pub optimizer_runs: u64,
    /// Target EVM version
    pub evm_version: String,
    /// Metadata bytecode hash strategy
    pub metadata_bytecode_hash: BytecodeHash,
    /// Solidity remappings used during compilation
    pub remappings: Vec<String>,
    /// Linked libraries keyed by fully-qualified library name
    pub libraries: HashMap<String, String>,
    /// Source path used as the compilation target
    pub compilation_target: String,
    /// Standard JSON input that reproduces `bytecode`, set by [`BuildAndFlattenArgs::run_for_release`]
    pub compiler_input: Option<String>,
}

impl BuildAndFlatOutput {
    /// Creates a new `BuildAndFlatOutput` instance.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        compiler_version: String,
        flattened_source: String,
        abi: JsonAbi,
        bytecode: String,
        optimizer_enabled: bool,
        optimizer_runs: u64,
        evm_version: String,
        metadata_bytecode_hash: BytecodeHash,
        remappings: Vec<String>,
        libraries: HashMap<String, String>,
        compilation_target: String,
    ) -> Self {
        Self {
            compiler_version,
            flattened_source,
            abi,
            bytecode,
            optimizer_enabled,
            optimizer_runs,
            evm_version,
            metadata_bytecode_hash,
            remappings,
            libraries,
            compilation_target,
            compiler_input: None,
        }
    }

    /// Validates the build output.
    ///
    /// Returns an error if any field has an unexpected format
    pub fn validate(&self) -> Result<(), Box<PhoundryError>> {
        if !self.compiler_version.contains("+commit.") {
            return Err(Box::new(PhoundryError::InvalidForgeOutput(
                "Invalid solc version format: expected 'vX.Y.Z+commit.hash'",
            )));
        }
        Ok(())
    }

    /// Returns the short compiler version (e.g. "0.8.28") by stripping
    /// the "v" prefix and "+commit.xxx" suffix from the full version.
    pub fn compiler_version_short(&self) -> Result<&str, Box<PhoundryError>> {
        let v = self
            .compiler_version
            .strip_prefix('v')
            .unwrap_or(&self.compiler_version);
        v.split_once('+').map(|(short, _)| short).ok_or_else(|| {
            Box::new(PhoundryError::InvalidForgeOutput(
                "Invalid solc version format",
            ))
        })
    }
}

/// Project builds shared by the release payloads of one command, keyed by project root and
/// contracts directory.
#[derive(Default)]
pub struct ReleaseBuilds(HashMap<(PathBuf, PathBuf), ReleaseBuild>);

struct ReleaseBuild {
    /// The normal cached project build and the config that compiled it.
    project: (ProjectCompileOutput, Config),
    /// A private whole-project build, compiled at most once and only when the project build
    /// kept no job input for a selected artifact.
    private: OnceCell<(ProjectCompileOutput, Config)>,
}

/// Command-line arguments for building and flattening Solidity contracts.
/// This is used to prepare contracts for submission to the assertion DA layer.
#[derive(Debug, Default, Parser)]
#[clap(about = "Build and flatten contracts using Phorge")]
pub struct BuildAndFlattenArgs {
    /// Root directory of the project
    #[clap(
        long,
        value_hint = ValueHint::DirPath,
        help = "Root directory of the project"
    )]
    pub root: Option<PathBuf>,

    /// Name of the assertion contract to build and flatten
    #[clap(help = "Name of the assertion contract to build and flatten")]
    pub assertion_contract: String,

    /// Directory containing assertion contracts, relative to root unless absolute
    #[clap(
        long,
        value_hint = ValueHint::DirPath,
        default_value = DEFAULT_ASSERTION_CONTRACTS_DIR,
        help = "Directory containing assertion contracts"
    )]
    pub contracts: PathBuf,
}

impl BuildAndFlattenArgs {
    /// Builds and flattens the specified contract.
    ///
    /// # Returns
    ///
    /// - `Ok(BuildAndFlatOutput)` containing the compiler version and flattened source
    /// - `Err(PhoundryError)` if any step in the process fails
    pub fn run(&self) -> Result<BuildAndFlatOutput, Box<PhoundryError>> {
        foundry_cli::utils::load_dotenv();
        let (build, config) = self.build()?;
        let (id, artifact) = self.select(&build)?;
        self.output(&build, &config, &id, artifact)
    }

    /// Like [`Self::run`], plus the original compiler input of the selected artifact's job,
    /// keeping only the sources the artifact was compiled from. `builds` shares the project
    /// builds between the assertions of one command.
    pub fn run_for_release(
        &self,
        builds: &mut ReleaseBuilds,
    ) -> Result<BuildAndFlatOutput, Box<PhoundryError>> {
        foundry_cli::utils::load_dotenv();
        let key = (self.project_root()?, self.contracts.clone());
        if !builds.0.contains_key(&key) {
            let project = crate::compile::compile_with_build_info(self.build_opts())?;
            builds.0.insert(
                key.clone(),
                ReleaseBuild {
                    project,
                    private: OnceCell::new(),
                },
            );
        }
        self.release_from(&builds.0[&key])
    }

    /// Selects the artifact and its job from one build: the project build when it compiled the
    /// job or kept it, else a private build of the whole project.
    fn release_from(&self, build: &ReleaseBuild) -> Result<BuildAndFlatOutput, Box<PhoundryError>> {
        let (project_build, config) = &build.project;
        let (id, artifact) = self.select(project_build)?;
        // Newly compiled: this build holds the job's full build info.
        if let Some(job) = compiled_job(project_build, &id.build_id) {
            return self.release_output(project_build, config, &id, artifact, &job);
        }
        // Cached: the build info retained for the job has its input when the build that
        // compiled it kept full build info. A build info ID hashes the compiler version and the
        // full input, so an input retained under the artifact's ID is exactly its job.
        let project = config.project().map_err(PhoundryError::SolcError)?;
        if let Some(job) = retained_job(&project, &id.build_id) {
            return self.release_output(project_build, config, &id, artifact, &job);
        }
        // Not retained (a build without full build info, such as `forge build` or PCL 1.8.0).
        // One private build of the whole project per command supplies both the artifact and its
        // job, and leaves the project's cache, artifacts and build info as they are.
        if build.private.get().is_none() {
            let compiled = crate::compile::compile_privately_with_build_info(self.build_opts())?;
            let _ = build.private.set(compiled);
        }
        let (private, private_config) = build
            .private
            .get()
            .ok_or_else(|| Box::new(PhoundryError::InvalidForgeOutput("missing private build")))?;
        let (id, artifact) = self.select(private)?;
        let job = compiled_job(private, &id.build_id).ok_or_else(|| {
            Box::new(PhoundryError::ReleaseInputNotReproducible {
                contract: format!("{}:{}", id.source.display(), id.name),
                reason: "the private build kept no compiler input".into(),
            })
        })?;
        self.release_output(private, private_config, &id, artifact, &job)
    }

    fn release_output(
        &self,
        build: &ProjectCompileOutput,
        config: &Config,
        id: &ArtifactId,
        artifact: &ConfigurableContractArtifact,
        job: &Value,
    ) -> Result<BuildAndFlatOutput, Box<PhoundryError>> {
        let mut output = self.output(build, config, id, artifact)?;
        output.compiler_input = Some(self.release_input(config, artifact, &output, job)?);
        Ok(output)
    }

    /// Selects the artifact for `path:Contract`, or for a bare name when exactly one
    /// built file declares it.
    fn select<'a>(
        &self,
        build: &'a ProjectCompileOutput,
    ) -> Result<(ArtifactId, &'a ConfigurableContractArtifact), Box<PhoundryError>> {
        let info = ContractInfo::new(&self.assertion_contract);
        let root = self.project_root()?;
        let contract_path = select_contract_path(build, &info.name, info.path.as_deref(), &root)?;
        let artifact = build
            .find(contract_path.as_path(), &info.name)
            .ok_or_else(|| PhoundryError::ContractNotFound(self.assertion_contract.clone()))?;
        build
            .artifact_ids()
            .find(|(_, candidate)| std::ptr::eq(*candidate, artifact))
            .ok_or_else(|| {
                Box::new(PhoundryError::InvalidForgeOutput(
                    "selected artifact has no compiler build",
                ))
            })
    }

    /// The job's original input with only the artifact's sources; the job's settings are kept
    /// as compiled. A source solc loaded through an include path is read the way Foundry and
    /// solc read it. The input must recompile alone to the same bytecode.
    fn release_input(
        &self,
        config: &Config,
        artifact: &ConfigurableContractArtifact,
        output: &BuildAndFlatOutput,
        job: &Value,
    ) -> Result<String, Box<PhoundryError>> {
        let name = ContractInfo::new(&self.assertion_contract).name;
        let not_reproducible = |reason: String| {
            Box::new(PhoundryError::ReleaseInputNotReproducible {
                contract: format!("{}:{name}", output.compilation_target),
                reason,
            })
        };
        let metadata: Value = artifact
            .raw_metadata
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|e| not_reproducible(format!("invalid contract metadata: {e}")))?
            .ok_or_else(|| not_reproducible("missing contract metadata".into()))?;
        let project = config.project().map_err(PhoundryError::SolcError)?;

        let mut sources = serde_json::Map::new();
        let mut include_paths = None;
        for (source_name, source) in metadata["sources"].as_object().into_iter().flatten() {
            let hash = source["keccak256"].as_str().unwrap_or_default();
            let content = job["sources"][source_name]["content"]
                .as_str()
                .filter(|content| source_keccak(content) == hash)
                .map(ToString::to_string)
                .or_else(|| {
                    std::iter::once(&project.paths.root)
                        .chain(
                            include_paths
                                .get_or_insert_with(|| solc_include_paths(&project))
                                .iter(),
                        )
                        .find_map(|dir| read_source(&dir.join(source_name), hash))
                })
                .ok_or_else(|| {
                    not_reproducible(format!(
                        "source {source_name} no longer matches the build; rebuild and retry"
                    ))
                })?;
            sources.insert(
                source_name.clone(),
                serde_json::json!({ "content": content }),
            );
        }
        // Drop Foundry's machine-specific CLI paths (basePath, includePaths, allowPaths).
        let input = serde_json::json!({
            "language": job["language"],
            "sources": sources,
            "settings": job["settings"],
        });

        let rebuilt = recompile_isolated(config, output, &input).map_err(not_reproducible)?;
        let rebuilt =
            rebuilt["contracts"][&output.compilation_target][&name]["evm"]["bytecode"]["object"]
                .as_str()
                .map(|bytes| format!("0x{}", bytes.trim_start_matches("0x")));
        if rebuilt.as_deref() != Some(output.bytecode.as_str()) {
            return Err(not_reproducible(
                "solc emits different bytecode from only the assertion's sources; move the \
                 assertion into its own directory and point its credible.toml file there"
                    .into(),
            ));
        }
        serde_json::to_string(&input)
            .map_err(|e| not_reproducible(format!("failed to serialize compiler input: {e}")))
    }

    /// Builds the output for the selected artifact, flattening the sources it was compiled
    /// from with the config that compiled it.
    fn output(
        &self,
        build: &ProjectCompileOutput,
        config: &Config,
        id: &ArtifactId,
        artifact: &ConfigurableContractArtifact,
    ) -> Result<BuildAndFlatOutput, Box<PhoundryError>> {
        let root = self.project_root()?;
        let abi = artifact.abi.clone().ok_or_else(|| {
            PhoundryError::InvalidForgeOutput("Failed to parse ABI from artifact")
        })?;

        // Extract metadata and compiler version
        let metadata = artifact
            .metadata
            .clone()
            .ok_or_else(|| PhoundryError::InvalidForgeOutput("Missing contract metadata"))?;
        let settings = serde_json::to_value(&metadata.settings).map_err(|_| {
            PhoundryError::InvalidForgeOutput("Failed to serialize compiler settings")
        })?;
        let bytecode = extract_bytecode(&artifact.bytecode)
            .ok_or_else(|| PhoundryError::InvalidForgeOutput("Missing contract bytecode"))?;

        let solc_version = format!("v{}", metadata.compiler.version);

        let rel_source_path = metadata
            .settings
            .compilation_target
            .iter()
            .find_map(|(path, name)| (name == &id.name).then_some(path))
            .ok_or_else(|| PhoundryError::ContractNotFound(self.assertion_contract.clone()))?;
        check_compilation_target(&root, &id.name, &id.source, Path::new(rel_source_path))?;
        let path = root.join(rel_source_path);
        let standard_json = standard_json_sources(&root, build, artifact)?;
        let flattened = Self::flatten_verified(
            &root,
            &metadata.sources,
            &path,
            &settings,
            config,
            &standard_json,
        )?;
        let output = BuildAndFlatOutput::new(
            solc_version,
            flattened,
            abi,
            bytecode,
            settings
                .pointer("/optimizer/enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            settings
                .pointer("/optimizer/runs")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            settings
                .get("evmVersion")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            settings
                .pointer("/metadata/bytecodeHash")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<BytecodeHash>().ok())
                .unwrap_or_default(),
            settings
                .get("remappings")
                .and_then(Value::as_array)
                .map(|remappings| {
                    remappings
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            flatten_libraries(&settings),
            rel_source_path.clone(),
        );
        output.validate()?;
        Ok(output)
    }

    /// Builds the project and returns the output plus the config that compiled it.
    fn build(&self) -> Result<(ProjectCompileOutput, Config), Box<PhoundryError>> {
        crate::compile::compile_with_config(self.build_opts())
    }

    fn build_opts(&self) -> BuildOpts {
        BuildOpts {
            project_paths: ProjectPathOpts {
                root: self.root.clone(),
                contracts: Some(self.contracts.clone()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// The canonical project root: Foundry reports canonical artifact paths
    /// (`/private/var` on macOS), so source paths are compared against it.
    fn project_root(&self) -> Result<PathBuf, Box<PhoundryError>> {
        let root = match &self.root {
            Some(root) => root.clone(),
            None => {
                find_project_root(None)
                    .map_err(|_| Box::new(PhoundryError::DirectoryNotFound(PathBuf::from("."))))?
            }
        };
        root.canonicalize()
            .map_err(|_| Box::new(PhoundryError::DirectoryNotFound(root)))
    }

    /// Flattens `path` only when every compiled source still matches the artifact.
    ///
    /// The verified bytes are written to a private snapshot, and the flattener
    /// reads that snapshot. A checkout file that changes and is restored while
    /// flattening therefore cannot change the uploaded source. The live checkout
    /// is checked again after flattening, so a lasting edit still fails. Resolution
    /// uses the config captured at compilation, with the artifact's remappings, so
    /// a later `foundry.toml` cannot select a different import.
    fn flatten_verified(
        root: &Path,
        sources: &MetadataSources,
        path: &Path,
        settings: &Value,
        config: &Config,
        standard_json: &BTreeSet<String>,
    ) -> Result<String, Box<PhoundryError>> {
        let verified = read_verified_sources(
            root,
            sources,
            &config.include_paths,
            &config.libs,
            standard_json,
        )?;
        let snapshot = VerifiedSnapshot::materialize(root, config, settings, sources, &verified)?;
        let snapshot_path = snapshot.target_path(root, path)?;
        let flattened = Self::flatten(&snapshot_path, settings, sources, &snapshot)?;
        check_compiled_sources(
            root,
            sources,
            &config.include_paths,
            &config.libs,
            standard_json,
        )?;
        Ok(flattened)
    }

    /// Flattens the contract with the compiler config captured for this artifact.
    fn flatten(
        path: &Path,
        settings: &Value,
        sources: &MetadataSources,
        snapshot: &VerifiedSnapshot,
    ) -> Result<String, Box<PhoundryError>> {
        let root = &snapshot.root;
        let mut config = snapshot.config.clone();
        let mut remappings =
            closure_remappings(root, sources, &config.include_paths, &config.libs)?;
        remappings.extend(snapshot.compiler_remappings(settings)?);
        config.remappings = remappings;
        config.auto_detect_remappings = false;
        let project = config
            .ephemeral_project()
            .map_err(|e| Box::new(PhoundryError::SolcError(e)))?;
        let can_path = std::fs::canonicalize(path)
            .map_err(|e| Box::new(PhoundryError::CanonicalizePathError(e)))?;
        imports_stay_in_source_closure(
            &project.paths.clone().with_language::<SolcLanguage>(),
            &can_path,
            root,
            sources,
            &config.include_paths,
            &config.libs,
        )?;

        // Try the new flattener first
        let flattener = Flattener::new(project.clone(), &can_path);
        let flattened_source = match flattener {
            Ok(flattener) => Ok(flattener.flatten()),
            Err(FlattenerError::Compilation(_)) => {
                // Fallback to the old flattening implementation for invalid syntax
                project
                    .paths
                    .with_language::<SolcLanguage>()
                    .flatten(path)
                    .map_err(|e| Box::new(PhoundryError::SolcError(e)))
            }
            Err(FlattenerError::Other(err)) => Err(Box::new(PhoundryError::SolcError(err))),
        }?;

        Ok(flattened_source)
    }
}

/// Private copy of the source bytes that matched the artifact hashes.
///
/// Files are laid out by source-unit name, not by canonical path, so a library
/// outside the project root or behind a symlink is still where the flattener
/// looks.
struct VerifiedSnapshot {
    _dir: TempDir,
    temp_root: PathBuf,
    live_root: PathBuf,
    root: PathBuf,
    config: Config,
    mapped: Vec<(PathBuf, PathBuf)>,
}

impl VerifiedSnapshot {
    fn materialize(
        live_root: &Path,
        config: &Config,
        settings: &Value,
        sources: &MetadataSources,
        verified: &BTreeMap<String, String>,
    ) -> Result<Self, Box<PhoundryError>> {
        let dir = tempfile::tempdir()?;
        let temp_root = dir
            .path()
            .canonicalize()
            .unwrap_or_else(|_| dir.path().to_path_buf());
        let depth = snapshot_nest_depth(live_root, config, settings, sources);
        let mut root = temp_root.clone();
        for index in 0..depth {
            root.push(format!("n{index}"));
        }
        root.push("project");
        std::fs::create_dir_all(&root)?;

        let mapped =
            mapped_snapshot_bases(live_root, &temp_root, &root, config, settings, sources)?;
        for (_, snap_base) in &mapped {
            std::fs::create_dir_all(snap_base)?;
        }

        for (unit, contents) in verified {
            let dest = snapshot_unit_path(live_root, &temp_root, &root, &mapped, unit)?;
            write_snapshot_file(&temp_root, &dest, contents)?;
            let logical = logical_compiled_source(
                live_root,
                Path::new(unit),
                &config.include_paths,
                &config.libs,
            );
            let located = map_to_snapshot(live_root, &temp_root, &root, &mapped, &logical)?;
            if located != dest {
                write_snapshot_file(&temp_root, &located, contents)?;
            }
        }

        let mut snap_config = config.clone();
        snap_config.root.clone_from(&root);
        snap_config.src = map_to_snapshot(live_root, &temp_root, &root, &mapped, &config.src)?;
        snap_config.test = map_to_snapshot(live_root, &temp_root, &root, &mapped, &config.test)?;
        snap_config.script =
            map_to_snapshot(live_root, &temp_root, &root, &mapped, &config.script)?;
        snap_config.out = map_to_snapshot(live_root, &temp_root, &root, &mapped, &config.out)?;
        snap_config.cache_path = root.join("cache");
        snap_config.libs = map_snapshot_paths(live_root, &temp_root, &root, &mapped, &config.libs)?;
        snap_config.include_paths =
            map_snapshot_paths(live_root, &temp_root, &root, &mapped, &config.include_paths)?;
        snap_config.allow_paths =
            map_snapshot_paths(live_root, &temp_root, &root, &mapped, &config.allow_paths)?;
        snap_config.remappings = config
            .remappings
            .iter()
            .map(|remapping| rewrite_remapping(remapping, live_root, &temp_root, &root, &mapped))
            .collect::<Result<Vec<_>, _>>()?;
        snap_config.auto_detect_remappings = false;

        Ok(Self {
            _dir: dir,
            temp_root,
            live_root: live_root.to_path_buf(),
            root,
            config: snap_config,
            mapped,
        })
    }

    fn target_path(&self, live_root: &Path, path: &Path) -> Result<PathBuf, Box<PhoundryError>> {
        let unit = path
            .strip_prefix(live_root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let dest = snapshot_unit_path(live_root, &self.temp_root, &self.root, &self.mapped, &unit)?;
        if dest.is_file() {
            Ok(dest)
        } else {
            map_to_snapshot(
                live_root,
                &self.temp_root,
                &self.root,
                &self.mapped,
                &logical_join(live_root, path),
            )
        }
    }

    fn compiler_remappings(
        &self,
        settings: &Value,
    ) -> Result<Vec<RelativeRemapping>, Box<PhoundryError>> {
        compiler_remappings(settings, &self.live_root)?
            .into_iter()
            .map(|remapping| {
                rewrite_remapping(
                    &remapping,
                    &self.live_root,
                    &self.temp_root,
                    &self.root,
                    &self.mapped,
                )
            })
            .collect()
    }
}

fn write_snapshot_file(
    temp_root: &Path,
    dest: &Path,
    contents: &str,
) -> Result<(), Box<PhoundryError>> {
    if !lexical_normalize(dest).starts_with(temp_root) {
        return Err(Box::new(PhoundryError::InvalidForgeOutput(
            "verified source snapshot left the temporary directory",
        )));
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(dest, contents)?;
    Ok(())
}

fn map_snapshot_paths(
    live_root: &Path,
    temp_root: &Path,
    snap_root: &Path,
    mapped: &[(PathBuf, PathBuf)],
    paths: &[PathBuf],
) -> Result<Vec<PathBuf>, Box<PhoundryError>> {
    paths
        .iter()
        .map(|path| map_to_snapshot(live_root, temp_root, snap_root, mapped, path))
        .collect()
}

fn rewrite_remapping(
    remapping: &RelativeRemapping,
    live_root: &Path,
    temp_root: &Path,
    snap_root: &Path,
    mapped: &[(PathBuf, PathBuf)],
) -> Result<RelativeRemapping, Box<PhoundryError>> {
    let absolute: Remapping = remapping.clone().into();
    let rewritten = map_to_snapshot(
        live_root,
        temp_root,
        snap_root,
        mapped,
        Path::new(&absolute.path),
    )?;
    Ok(RelativeRemapping::new(
        Remapping {
            context: absolute.context,
            name: absolute.name,
            path: rewritten.to_string_lossy().into_owned(),
        },
        snap_root,
    ))
}

fn snapshot_nest_depth(
    live_root: &Path,
    config: &Config,
    settings: &Value,
    sources: &MetadataSources,
) -> usize {
    let mut depth = 1;
    let mut consider = |path: &Path| {
        depth = depth.max(leading_parents(&relative_to_root(live_root, path)));
    };
    for key in sources.inner.keys() {
        consider(Path::new(key));
    }
    for path in config
        .include_paths
        .iter()
        .chain(config.libs.iter())
        .chain(config.allow_paths.iter())
        .chain([&config.src, &config.test, &config.script, &config.out])
    {
        consider(path);
    }
    for remapping in &config.remappings {
        let absolute: Remapping = remapping.clone().into();
        consider(Path::new(&absolute.path));
    }
    if let Some(values) = settings.get("remappings").and_then(Value::as_array) {
        for value in values {
            if let Some(raw) = value.as_str()
                && let Ok(parsed) = Remapping::from_str(raw)
            {
                consider(Path::new(&parsed.path));
            }
        }
    }
    depth
}

fn mapped_snapshot_bases(
    live_root: &Path,
    temp_root: &Path,
    snap_root: &Path,
    config: &Config,
    settings: &Value,
    sources: &MetadataSources,
) -> Result<Vec<(PathBuf, PathBuf)>, Box<PhoundryError>> {
    let mut bases = Vec::new();
    let mut consider = |path: &Path| {
        let logical = lexical_normalize(&logical_join(live_root, path));
        let nested = snap_root.join(relative_to_root(live_root, &logical));
        if !lexical_normalize(&nested).starts_with(temp_root)
            && !bases.iter().any(|base| base == &logical)
        {
            bases.push(logical);
        }
    };
    for key in sources.inner.keys() {
        consider(Path::new(key));
        consider(&logical_compiled_source(
            live_root,
            Path::new(key),
            &config.include_paths,
            &config.libs,
        ));
    }
    for path in config
        .include_paths
        .iter()
        .chain(config.libs.iter())
        .chain(config.allow_paths.iter())
    {
        consider(path);
    }
    for remapping in &config.remappings {
        let absolute: Remapping = remapping.clone().into();
        consider(Path::new(&absolute.path));
    }
    if let Some(values) = settings.get("remappings").and_then(Value::as_array) {
        for value in values {
            let raw = value.as_str().ok_or_else(|| {
                Box::new(PhoundryError::InvalidForgeOutput(
                    "artifact metadata remapping is not a string",
                ))
            })?;
            let parsed = Remapping::from_str(raw).map_err(|_| {
                Box::new(PhoundryError::InvalidForgeOutput(
                    "artifact metadata remapping is invalid",
                ))
            })?;
            consider(Path::new(&parsed.path));
        }
    }
    Ok(bases
        .into_iter()
        .enumerate()
        .map(|(index, live)| (live, temp_root.join("mapped").join(index.to_string())))
        .collect())
}

fn snapshot_unit_path(
    live_root: &Path,
    temp_root: &Path,
    snap_root: &Path,
    mapped: &[(PathBuf, PathBuf)],
    unit: &str,
) -> Result<PathBuf, Box<PhoundryError>> {
    map_to_snapshot(live_root, temp_root, snap_root, mapped, Path::new(unit))
}

fn map_to_snapshot(
    live_root: &Path,
    temp_root: &Path,
    snap_root: &Path,
    mapped: &[(PathBuf, PathBuf)],
    path: &Path,
) -> Result<PathBuf, Box<PhoundryError>> {
    let logical = lexical_normalize(&logical_join(live_root, path));
    let nested = snap_root.join(relative_to_root(live_root, path));
    if lexical_normalize(&nested).starts_with(temp_root) {
        return Ok(nested);
    }
    let mut best: Option<&(PathBuf, PathBuf)> = None;
    for candidate in mapped {
        if logical.strip_prefix(&candidate.0).is_ok()
            && best
                .is_none_or(|current| candidate.0.as_os_str().len() > current.0.as_os_str().len())
        {
            best = Some(candidate);
        }
    }
    if let Some((live_base, snap_base)) = best
        && let Ok(relative) = logical.strip_prefix(live_base)
    {
        return Ok(snap_base.join(relative));
    }
    Err(source_hash_mismatch(live_root, path))
}

fn logical_compiled_source(
    root: &Path,
    path: &Path,
    include_paths: &[PathBuf],
    libs: &[PathBuf],
) -> PathBuf {
    let key = path.strip_prefix(root).unwrap_or(path);
    let direct = logical_join(root, key);
    if direct.is_file() {
        return direct;
    }
    for base in include_paths.iter().chain(libs.iter()) {
        let candidate = logical_join(base, key);
        if candidate.is_file() {
            return candidate;
        }
    }
    direct
}

fn logical_join(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

fn relative_to_root(root: &Path, path: &Path) -> PathBuf {
    let logical = lexical_normalize(&logical_join(root, path));
    let root = lexical_normalize(root);
    if let Ok(relative) = logical.strip_prefix(&root) {
        return relative.to_path_buf();
    }
    let mut prefix = root.clone();
    let mut parents = 0;
    while prefix.pop() {
        parents += 1;
        if let Ok(relative) = logical.strip_prefix(&prefix) {
            let mut out = PathBuf::new();
            for _ in 0..parents {
                out.push("..");
            }
            out.push(relative);
            return out;
        }
    }
    logical
}

fn leading_parents(path: &Path) -> usize {
    path.components()
        .take_while(|component| matches!(component, Component::ParentDir))
        .count()
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Pins source-unit names that are not files under the project root to the
/// file the captured include paths and libs compiled.
fn closure_remappings(
    root: &Path,
    sources: &MetadataSources,
    include_paths: &[PathBuf],
    libs: &[PathBuf],
) -> Result<Vec<RelativeRemapping>, Box<PhoundryError>> {
    let mut pinned = Vec::new();
    for key in sources.inner.keys() {
        let direct = resolve_source(root, Path::new(key));
        if direct.is_file() {
            continue;
        }
        let located = locate_compiled_source(root, Path::new(key), include_paths, libs);
        if !located.is_file() {
            return Err(source_hash_mismatch(root, Path::new(key)));
        }
        let raw = format!("{key}={}", located.display());
        let parsed = Remapping::from_str(&raw).map_err(|_| {
            Box::new(PhoundryError::InvalidForgeOutput(
                "artifact metadata source cannot be pinned",
            ))
        })?;
        pinned.push(RelativeRemapping::new(parsed, root));
    }
    Ok(pinned)
}

/// Remappings solc used for this artifact, resolved against the project root.
///
/// An empty list means solc was given no remappings. A missing or unreadable
/// list fails closed.
fn compiler_remappings(
    settings: &Value,
    root: &Path,
) -> Result<Vec<RelativeRemapping>, Box<PhoundryError>> {
    let values = settings
        .get("remappings")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            Box::new(PhoundryError::InvalidForgeOutput(
                "artifact metadata has no remappings",
            ))
        })?;
    values
        .iter()
        .map(|value| {
            let raw = value.as_str().ok_or_else(|| {
                Box::new(PhoundryError::InvalidForgeOutput(
                    "artifact metadata remapping is not a string",
                ))
            })?;
            let parsed = Remapping::from_str(raw).map_err(|_| {
                Box::new(PhoundryError::InvalidForgeOutput(
                    "artifact metadata remapping is invalid",
                ))
            })?;
            Ok(RelativeRemapping::new(parsed, root))
        })
        .collect()
}

/// The flattener resolves imports again. Every file it would read has to be
/// one of the artifact's compiled sources.
fn imports_stay_in_source_closure(
    paths: &ProjectPathsConfig<SolcLanguage>,
    target: &Path,
    root: &Path,
    sources: &MetadataSources,
    include_paths: &[PathBuf],
    libs: &[PathBuf],
) -> Result<(), Box<PhoundryError>> {
    let closure = sources
        .inner
        .keys()
        .map(|path| locate_compiled_source(root, Path::new(path), include_paths, libs))
        .collect::<BTreeSet<_>>();
    let read = Source::read_all([target.to_path_buf()])
        .map_err(|err| Box::new(PhoundryError::SolcError(SolcError::msg(err.to_string()))))?;
    let graph = Graph::<SolParser>::resolve_sources(paths, read)
        .map_err(|err| Box::new(PhoundryError::SolcError(err)))?;
    for path in graph.files().keys() {
        let resolved = locate_compiled_source(root, path, include_paths, libs);
        if !closure.contains(&resolved) {
            return Err(source_hash_mismatch(root, &resolved));
        }
    }
    Ok(())
}

/// Metadata names are project paths, or source-unit names found through the
/// include paths and libs that compiled the artifact.
fn locate_compiled_source(
    root: &Path,
    path: &Path,
    include_paths: &[PathBuf],
    libs: &[PathBuf],
) -> PathBuf {
    let key = path.strip_prefix(root).unwrap_or(path);
    let direct = resolve_source(root, key);
    if direct.is_file() {
        return direct;
    }
    for base in include_paths.iter().chain(libs.iter()) {
        let candidate = resolve_source(root, &base.join(key));
        if candidate.is_file() {
            return candidate;
        }
    }
    direct
}

fn select_contract_path(
    build: &ProjectCompileOutput,
    contract_name: &str,
    requested_path: Option<&str>,
    root: &Path,
) -> Result<PathBuf, Box<PhoundryError>> {
    // A configured source has a path. Foundry's lookup uses that resolved path
    // and, when the artifact key is project-relative, the path under the root.
    // The walk below is for a bare name, a spelling that is not the artifact
    // key, and a miss that has to name the files that were built.
    if let Some(requested) = requested_path {
        let resolved = resolve_source(root, Path::new(requested));
        if let Some(path) = foundry_source_key(build, contract_name, &resolved, root) {
            return Ok(path);
        }
    }
    select_contract_path_from_scan(build, contract_name, requested_path, root)
}

/// Exact artifact keys for `resolved`: the canonical path, then its
/// project-relative form. `ProjectCompileOutput::find` compares those keys
/// as stored and does not canonicalize.
fn foundry_source_key(
    build: &ProjectCompileOutput,
    contract_name: &str,
    resolved: &Path,
    root: &Path,
) -> Option<PathBuf> {
    let mut candidates = Vec::with_capacity(2);
    candidates.push(resolved.to_path_buf());
    if let Ok(relative) = resolved.strip_prefix(root)
        && relative != resolved
    {
        candidates.push(relative.to_path_buf());
    }
    candidates
        .into_iter()
        .find(|candidate| build.find(candidate, contract_name).is_some())
}

fn select_contract_path_from_scan(
    build: &ProjectCompileOutput,
    contract_name: &str,
    requested_path: Option<&str>,
    root: &Path,
) -> Result<PathBuf, Box<PhoundryError>> {
    // Keyed by resolved path, so every spelling of one file is one entry.
    let mut paths: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for (path, name, _) in build.artifacts_with_files() {
        if name == contract_name {
            paths
                .entry(resolve_source(root, path))
                .or_insert_with(|| path.clone());
        }
    }

    if let Some(requested) = requested_path {
        let requested = resolve_source(root, Path::new(requested));
        return match paths.get(&requested) {
            Some(path) => Ok(path.clone()),
            None if paths.is_empty() => {
                Err(Box::new(PhoundryError::ContractNotFound(format!(
                    "{}:{contract_name}",
                    display_source(root, &requested)
                ))))
            }
            None => {
                Err(Box::new(PhoundryError::ContractNotAtPath {
                    name: contract_name.to_string(),
                    requested: display_source(root, &requested),
                    paths: display_sources(root, &paths),
                }))
            }
        };
    }

    let mut matches = paths.iter();
    match (matches.next(), matches.next()) {
        (Some((_, path)), None) => Ok(path.clone()),
        (None, _) => {
            Err(Box::new(PhoundryError::ContractNotFound(
                contract_name.to_string(),
            )))
        }
        (Some(_), Some(_)) => {
            Err(Box::new(PhoundryError::AmbiguousContract {
                name: contract_name.to_string(),
                paths: display_sources(root, &paths),
            }))
        }
    }
}

/// Fails closed unless the artifact was compiled from the requested source.
fn check_compilation_target(
    root: &Path,
    contract_name: &str,
    requested: &Path,
    target: &Path,
) -> Result<(), Box<PhoundryError>> {
    let requested = resolve_source(root, requested);
    let target = resolve_source(root, target);
    if requested == target {
        return Ok(());
    }
    Err(Box::new(PhoundryError::ArtifactTargetMismatch {
        requested: format!("{}:{contract_name}", display_source(root, &requested)),
        actual: format!("{}:{contract_name}", display_source(root, &target)),
    }))
}

/// Resolves `path` against the canonical root so `./`, `//`, `..` and symlink
/// spellings of one file compare equal. A missing file stays unresolved and so
/// matches no compiled source.
fn resolve_source(root: &Path, path: &Path) -> PathBuf {
    let joined = root.join(path);
    joined.canonicalize().unwrap_or(joined)
}

fn display_sources(root: &Path, paths: &BTreeMap<PathBuf, PathBuf>) -> String {
    paths
        .keys()
        .map(|path| display_source(root, path))
        .collect::<Vec<_>>()
        .join(", ")
}

fn display_source(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Source-unit names this artifact's compiler build placed in standard JSON.
///
/// Those names are the only ones Foundry rewrites from CRLF to LF. The same
/// disk file can also appear under a callback name in that build, and under a
/// normalized name in a different compiler version. Membership is the name,
/// not the file those names open.
fn standard_json_sources(
    root: &Path,
    build: &ProjectCompileOutput,
    artifact: &ConfigurableContractArtifact,
) -> Result<BTreeSet<String>, Box<PhoundryError>> {
    let build_id = build
        .artifact_ids()
        .find(|(_, candidate)| std::ptr::eq(*candidate, artifact))
        .map(|(id, _)| id.build_id)
        .ok_or_else(|| {
            Box::new(PhoundryError::InvalidForgeOutput(
                "selected artifact has no compiler build",
            ))
        })?;
    let context = build
        .builds()
        .find(|(id, _)| id.as_str() == build_id)
        .map(|(_, context)| context)
        .ok_or_else(|| {
            Box::new(PhoundryError::InvalidForgeOutput(
                "selected artifact build has no compiler input",
            ))
        })?;
    Ok(context
        .source_id_to_path
        .values()
        .map(|path| source_unit_name(root, path))
        .collect())
}

/// The compiler's source-unit name for a build-context path.
///
/// This stays the metadata key. It is not the path include-path lookup or
/// canonicalization would open.
fn source_unit_name(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Fails closed unless each metadata source is still the bytes solc hashed.
fn check_compiled_sources(
    root: &Path,
    sources: &MetadataSources,
    include_paths: &[PathBuf],
    libs: &[PathBuf],
    standard_json: &BTreeSet<String>,
) -> Result<(), Box<PhoundryError>> {
    verify_source_hashes(root, sources, include_paths, libs, standard_json, false).map(|_| ())
}

/// Fails closed unless each metadata source is still the bytes solc hashed.
///
/// When the artifact carries the compiler input (`content`), that snapshot is
/// the source that has to be on disk. The hash covers the import closure, not
/// only the file named in the config. `standard_json` is the set of source-unit
/// names that entered this artifact's compiler input. The metadata key is
/// compared before the file is located; everything else keeps the raw callback
/// bytes. The returned map is keyed by source-unit name.
fn read_verified_sources(
    root: &Path,
    sources: &MetadataSources,
    include_paths: &[PathBuf],
    libs: &[PathBuf],
    standard_json: &BTreeSet<String>,
) -> Result<BTreeMap<String, String>, Box<PhoundryError>> {
    verify_source_hashes(root, sources, include_paths, libs, standard_json, true)
}

fn verify_source_hashes(
    root: &Path,
    sources: &MetadataSources,
    include_paths: &[PathBuf],
    libs: &[PathBuf],
    standard_json: &BTreeSet<String>,
    collect: bool,
) -> Result<BTreeMap<String, String>, Box<PhoundryError>> {
    if sources.inner.is_empty() {
        return Err(Box::new(PhoundryError::InvalidForgeOutput(
            "artifact metadata has no source hashes",
        )));
    }
    let mut verified = BTreeMap::new();
    for (path, source) in &sources.inner {
        let unit = path.replace('\\', "/");
        let key = Path::new(path);
        let file = locate_compiled_source(root, key, include_paths, libs);
        let on_disk =
            std::fs::read_to_string(&file).map_err(|_| source_hash_mismatch(root, &file))?;
        let consumed = consumed_source(&on_disk, standard_json.contains(&unit));
        if let Some(snapshot) = source.content.as_deref()
            && consumed.as_ref() != snapshot
        {
            return Err(source_hash_mismatch(root, &file));
        }
        if !source_hashes_match(&source_keccak(&consumed), &source.keccak256) {
            return Err(source_hash_mismatch(root, &file));
        }
        if collect {
            verified.insert(unit, on_disk);
        }
    }
    Ok(verified)
}

fn source_hash_mismatch(root: &Path, path: &Path) -> Box<PhoundryError> {
    Box::new(PhoundryError::SourceHashMismatch {
        path: display_source(root, path),
    })
}

/// The text solc hashed for this metadata source unit.
///
/// Foundry rewrites CRLF to LF only for the source-unit name it put in the
/// standard-JSON input. A callback name for the same disk file, including a
/// nested import under the project root, is hashed unchanged.
fn consumed_source(on_disk: &str, in_standard_json: bool) -> Cow<'_, str> {
    if in_standard_json && on_disk.contains('\r') {
        Cow::Owned(on_disk.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(on_disk)
    }
}

fn source_keccak(content: &str) -> String {
    format!("{:#x}", keccak256(content.as_bytes()))
}

fn source_hashes_match(actual: &str, expected: &str) -> bool {
    let actual = actual.trim().trim_start_matches("0x");
    let expected = expected.trim().trim_start_matches("0x");
    !expected.is_empty() && actual.eq_ignore_ascii_case(expected)
}

/// The job input Foundry retained in `build_id`'s build info, if that build kept full build info.
fn retained_job(project: &Project, build_id: &str) -> Option<Value> {
    let path = project
        .paths
        .build_infos
        .join(build_id)
        .with_extension("json");
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|info| info["id"] == build_id)
        .and_then(|mut info| info.get_mut("input").map(Value::take))
}

/// The full input of `build_id` when this build compiled it with full build info.
fn compiled_job(build: &ProjectCompileOutput, build_id: &str) -> Option<Value> {
    build
        .output()
        .build_infos
        .iter()
        .find(|info| info.id == build_id)
        .and_then(|info| info.build_info.get("input").cloned())
}

/// Reads `path` when its content matches the hash the compiler recorded: as Foundry passes
/// sources (line endings normalized) or as solc reads an include-path import (raw).
fn read_source(path: &Path, keccak256: &str) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let normalized = Source::read(path).ok()?.content.to_string();
    [normalized, raw]
        .into_iter()
        .find(|content| source_keccak(content) == keccak256)
}

/// Configured include paths plus the library roots Foundry adds while resolving imports.
fn solc_include_paths(project: &Project) -> Vec<PathBuf> {
    let mut paths: Vec<_> = project.paths.include_paths.iter().cloned().collect();
    if let Ok(graph) = Graph::<MultiCompilerParser>::resolve(&project.paths) {
        paths.extend(graph.into_sources().1.include_paths().iter().cloned());
    }
    paths
}

/// Compiles `input` with the build's solc, rooted in an empty directory so solc cannot read
/// any file the input does not carry.
fn recompile_isolated(
    config: &Config,
    output: &BuildAndFlatOutput,
    input: &Value,
) -> Result<Value, String> {
    let version = output
        .compiler_version_short()
        .map_err(|e| e.to_string())?
        .parse()
        .map_err(|e| format!("invalid solc version: {e}"))?;
    let mut solc = match &config.solc {
        // The build ran this path from the current directory; replay runs elsewhere.
        Some(SolcReq::Local(path)) => {
            Solc::new(std::path::absolute(path).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?
        }
        _ => {
            Solc::find_svm_installed_version(&version)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("solc {version} is not installed"))?
        }
    };
    let sandbox = tempfile::tempdir().map_err(|e| e.to_string())?;
    solc.base_path = Some(sandbox.path().to_path_buf());
    let rebuilt: Value = solc.compile_as(input).map_err(|e| e.to_string())?;
    if let Some(error) = rebuilt["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|error| error["severity"] == "error")
    {
        let message = error["formattedMessage"]
            .as_str()
            .or_else(|| error["message"].as_str())
            .unwrap_or_default();
        return Err(format!("solc rejects the input on its own: {message}"));
    }
    Ok(rebuilt)
}

fn extract_bytecode<T: serde::Serialize>(bytecode: &T) -> Option<String> {
    let value = serde_json::to_value(bytecode).ok()?;
    value
        .pointer("/object")
        .and_then(Value::as_str)
        .or_else(|| value.as_str())
        .map(ToString::to_string)
}

fn flatten_libraries(settings: &Value) -> HashMap<String, String> {
    settings
        .get("libraries")
        .and_then(Value::as_object)
        .map(|files| {
            files
                .iter()
                .flat_map(|(file, libraries)| {
                    libraries
                        .as_object()
                        .into_iter()
                        .flat_map(move |libraries| {
                            libraries.iter().filter_map(move |(name, address)| {
                                address
                                    .as_str()
                                    .map(|address| (format!("{file}:{name}"), address.to_string()))
                            })
                        })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundry_compilers::artifacts::MetadataSource;
    use std::fs;

    // Helper function to create a temporary Solidity project
    fn setup_test_project() -> (TempDir, PathBuf) {
        let temp_dir = TempDir::new().unwrap();
        let project_root = temp_dir.path().join("test_project");
        fs::create_dir_all(&project_root).unwrap();

        // Create a simple test contract
        let contract_path = project_root.join("src").join("TestContract.sol");
        fs::create_dir_all(contract_path.parent().unwrap()).unwrap();
        fs::write(
            &contract_path,
            r"// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract TestContract {
    function test() public pure returns (bool) {
        return true;
    }
}",
        )
        .unwrap();

        (temp_dir, project_root)
    }

    #[test]
    fn compilation_target_must_be_the_requested_source() {
        let project = tempfile::tempdir().expect("temp project");
        let root = project.path().canonicalize().expect("canonical root");
        std::fs::create_dir_all(root.join("src")).expect("src dir");
        for file in ["src/A.a.sol", "src/B.a.sol"] {
            std::fs::write(root.join(file), "").expect("source file");
        }

        check_compilation_target(
            &root,
            "Guard",
            Path::new("./src//A.a.sol"),
            Path::new("src/A.a.sol"),
        )
        .expect("same source in another spelling");
        let err = check_compilation_target(
            &root,
            "Guard",
            Path::new("src/A.a.sol"),
            Path::new("src/B.a.sol"),
        )
        .expect_err("artifact compiled from another source");
        assert!(
            matches!(
                &*err,
                PhoundryError::ArtifactTargetMismatch { requested, actual }
                    if requested == "src/A.a.sol:Guard" && actual == "src/B.a.sol:Guard"
            ),
            "{err}"
        );
    }

    fn metadata_source(keccak: &str, snapshot: Option<&str>) -> MetadataSource {
        MetadataSource {
            keccak256: keccak.to_string(),
            urls: Vec::new(),
            content: snapshot.map(str::to_string),
            license: None,
        }
    }

    fn sources_of(entries: Vec<(&str, MetadataSource)>) -> MetadataSources {
        MetadataSources {
            inner: entries
                .into_iter()
                .map(|(path, source)| (path.to_string(), source))
                .collect(),
        }
    }

    #[test]
    fn flatten_requires_the_bytes_the_artifact_hashed() {
        let project = tempfile::tempdir().expect("temp project");
        let root = project.path().canonicalize().expect("canonical root");
        let file = root.join("src/Guard.a.sol");
        std::fs::create_dir_all(file.parent().expect("parent")).expect("src dir");
        let source =
            "contract Guard { function f() public pure returns (uint256) { return 999; } }\n";
        std::fs::write(&file, source).expect("source");

        let matching = sources_of(vec![(
            "src/Guard.a.sol",
            metadata_source(&source_keccak(source), None),
        )]);
        let standard_json = BTreeSet::from(["src/Guard.a.sol".to_string()]);
        check_compiled_sources(&root, &matching, &[], &[], &standard_json)
            .expect("hashed bytes match");

        let crlf = source.replace('\n', "\r\n");
        std::fs::write(&file, &crlf).expect("crlf source");
        check_compiled_sources(&root, &matching, &[], &[], &standard_json)
            .expect("CRLF is the same source solc hashed");

        std::fs::write(&file, source.replace("999", "1")).expect("changed source");
        let err = check_compiled_sources(&root, &matching, &[], &[], &standard_json)
            .expect_err("changed source");
        assert!(
            matches!(
                &*err,
                PhoundryError::SourceHashMismatch { path } if path == "src/Guard.a.sol"
            ),
            "{err}"
        );

        std::fs::write(&file, source).expect("restore source");
        let snapshot = sources_of(vec![(
            "src/Guard.a.sol",
            metadata_source(&source_keccak(source), Some("contract Other {}\n")),
        )]);
        let err = check_compiled_sources(&root, &snapshot, &[], &[], &standard_json)
            .expect_err("disk left the snapshot");
        assert!(
            matches!(&*err, PhoundryError::SourceHashMismatch { .. }),
            "{err}"
        );

        std::fs::remove_file(&file).expect("remove source");
        let err = check_compiled_sources(&root, &matching, &[], &[], &standard_json)
            .expect_err("missing source");
        assert!(
            matches!(&*err, PhoundryError::SourceHashMismatch { .. }),
            "{err}"
        );

        let empty = MetadataSources {
            inner: BTreeMap::new(),
        };
        let err = check_compiled_sources(&root, &empty, &[], &[], &BTreeSet::new())
            .expect_err("no hashes");
        assert!(
            matches!(&*err, PhoundryError::InvalidForgeOutput(_)),
            "{err}"
        );
    }

    #[test]
    fn include_path_crlf_keeps_callback_bytes() {
        let project = tempfile::tempdir().expect("temp project");
        let root = project.path().canonicalize().expect("canonical root");
        let include = root.join("lib/original");
        std::fs::create_dir_all(&include).expect("include dir");
        let source = "pragma solidity 0.8.28;\r\nlibrary Lib {\r\n    function value() internal pure returns (uint256) {\r\n        return 999;\r\n    }\r\n}\r\n";
        let file = include.join("Lib.sol");
        std::fs::write(&file, source).expect("crlf lib");

        let matching = sources_of(vec![(
            "Lib.sol",
            metadata_source(&source_keccak(source), Some(source)),
        )]);
        let includes = std::slice::from_ref(&include);
        check_compiled_sources(&root, &matching, includes, &[], &BTreeSet::new())
            .expect("raw CRLF is what solc hashed");

        let lf = source.replace("\r\n", "\n");
        std::fs::write(&file, &lf).expect("lf lib");
        let err = check_compiled_sources(&root, &matching, includes, &[], &BTreeSet::new())
            .expect_err("LF is not the callback bytes");
        assert!(
            matches!(&*err, PhoundryError::SourceHashMismatch { .. }),
            "{err}"
        );

        let changed = source.replace("999", "1");
        std::fs::write(&file, &changed).expect("changed lib");
        let err = check_compiled_sources(&root, &matching, includes, &[], &BTreeSet::new())
            .expect_err("changed callback source");
        assert!(
            matches!(&*err, PhoundryError::SourceHashMismatch { .. }),
            "{err}"
        );
    }

    #[test]
    fn configured_path_flattens_the_artifact_that_was_compiled() {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../cli/tests/fixtures/duplicate-guard");
        let project = tempfile::tempdir().expect("temp project");
        for file in [
            "foundry.toml",
            "assertions/src/AWeak.a.sol",
            "assertions/src/ZStrong.a.sol",
        ] {
            let target = project.path().join(file);
            std::fs::create_dir_all(target.parent().expect("fixture parent")).expect("fixture dir");
            std::fs::copy(fixture.join(file), &target).expect("copy fixture");
        }

        let built = BuildAndFlattenArgs {
            root: Some(project.path().to_path_buf()),
            assertion_contract: "./assertions/src//ZStrong.a.sol:Guard".to_string(),
            contracts: PathBuf::from(DEFAULT_ASSERTION_CONTRACTS_DIR),
        }
        .run()
        .expect("alias path builds the hashed source");
        assert!(
            built.flattened_source.contains("return 999"),
            "{}",
            built.flattened_source
        );
        assert!(
            !built.flattened_source.contains("return 1;"),
            "{}",
            built.flattened_source
        );

        let missed = BuildAndFlattenArgs {
            root: Some(project.path().to_path_buf()),
            assertion_contract: "ZStrong.a.sol:Guard".to_string(),
            contracts: PathBuf::from(DEFAULT_ASSERTION_CONTRACTS_DIR),
        }
        .run()
        .expect_err("a filename without its directory is not the artifact key");
        let message = missed.to_string();
        assert!(
            matches!(&*missed, PhoundryError::ContractNotAtPath { .. }),
            "{message}"
        );
        assert!(
            message.contains("assertions/src/AWeak.a.sol")
                && message.contains("assertions/src/ZStrong.a.sol"),
            "{message}"
        );
    }

    #[test]
    fn changed_remapping_flattens_the_compiled_import() {
        let project = tempfile::tempdir().expect("temp project");
        let root = project.path();
        let original_lib = root.join("lib/original/Lib.sol");
        let swapped_lib = root.join("lib/swapped/Lib.sol");
        for path in ["src", "lib/original", "lib/swapped"] {
            std::fs::create_dir_all(root.join(path)).expect("project dir");
        }
        std::fs::write(
            root.join("foundry.toml"),
            "[profile.default]\nsrc = \"src\"\nout = \"out\"\nlibs = [\"lib\"]\nsolc = \"0.8.28\"\nevm_version = \"cancun\"\noptimizer = false\nauto_detect_remappings = false\nremappings = [\"dep/=lib/original/\"]\n",
        )
        .expect("foundry.toml");
        std::fs::write(
            root.join("src/Guard.sol"),
            "pragma solidity 0.8.28; import \"dep/Lib.sol\"; contract Guard { function policy() external pure returns (uint256) { return Lib.value(); } }\n",
        )
        .expect("guard");
        let lib_source = |marker: &str| {
            format!(
                "pragma solidity 0.8.28; library Lib {{ function value() internal pure returns (uint256) {{ return {marker}; }} }}\n"
            )
        };
        std::fs::write(&original_lib, lib_source("999")).expect("original lib");
        std::fs::write(&swapped_lib, lib_source("1")).expect("swapped lib");
        let original_bytes = std::fs::read(&original_lib).expect("read original");
        let swapped_bytes = std::fs::read(&swapped_lib).expect("read swapped");

        let args = BuildAndFlattenArgs {
            root: Some(root.to_path_buf()),
            assertion_contract: "src/Guard.sol:Guard".to_string(),
            contracts: PathBuf::from("src"),
        };
        let (build, config) = args.build().expect("compile");
        let project_root = args.project_root().expect("root");
        let info = ContractInfo::new(&args.assertion_contract);
        let contract_path =
            select_contract_path(&build, &info.name, info.path.as_deref(), &project_root)
                .expect("artifact path");
        let artifact = build
            .find(contract_path.as_path(), &info.name)
            .expect("artifact");
        let metadata = artifact.metadata.clone().expect("metadata");
        let settings = serde_json::to_value(&metadata.settings).expect("settings");
        let rel_source_path = metadata
            .settings
            .compilation_target
            .iter()
            .find_map(|(path, name)| (name == &info.name).then_some(path.clone()))
            .expect("compilation target");
        let source_path = project_root.join(&rel_source_path);
        let standard_json =
            standard_json_sources(&project_root, &build, artifact).expect("compiler input");

        let toml_path = root.join("foundry.toml");
        let toml = std::fs::read_to_string(&toml_path).expect("read toml");
        let swapped_toml = toml.replace("dep/=lib/original/", "dep/=lib/swapped/");
        assert_ne!(toml, swapped_toml);
        std::fs::write(&toml_path, swapped_toml).expect("rewrite remapping");

        let flattened = BuildAndFlattenArgs::flatten_verified(
            &project_root,
            &metadata.sources,
            &source_path,
            &settings,
            &config,
            &standard_json,
        )
        .expect("flatten the compiled import");
        assert!(flattened.contains("return 999"), "{flattened}");
        assert!(!flattened.contains("return 1;"), "{flattened}");
        assert_eq!(
            std::fs::read(&original_lib).expect("original intact"),
            original_bytes
        );
        assert_eq!(
            std::fs::read(&swapped_lib).expect("swapped intact"),
            swapped_bytes
        );
    }

    #[test]
    fn changed_include_path_flattens_the_compiled_import() {
        let project = tempfile::tempdir().expect("temp project");
        let root = project.path();
        let original_lib = root.join("lib/original/Lib.sol");
        let swapped_lib = root.join("lib/swapped/Lib.sol");
        for path in ["src", "lib/original", "lib/swapped"] {
            std::fs::create_dir_all(root.join(path)).expect("project dir");
        }
        std::fs::write(
            root.join("foundry.toml"),
            "[profile.default]\nsrc = \"src\"\nout = \"out\"\nlibs = []\nsolc = \"0.8.28\"\nevm_version = \"cancun\"\noptimizer = false\nauto_detect_remappings = false\ninclude_paths = [\"lib/original\"]\nremappings = []\n",
        )
        .expect("foundry.toml");
        std::fs::write(
            root.join("src/Guard.sol"),
            "pragma solidity 0.8.28; import \"Lib.sol\"; contract Guard { function policy() external pure returns (uint256) { return Lib.value(); } }\n",
        )
        .expect("guard");
        let lib_source = |marker: &str| {
            format!(
                "pragma solidity 0.8.28;\r\nlibrary Lib {{\r\n    function value() internal pure returns (uint256) {{\r\n        return {marker};\r\n    }}\r\n}}\r\n"
            )
        };
        std::fs::write(&original_lib, lib_source("999")).expect("original lib");
        std::fs::write(&swapped_lib, lib_source("1")).expect("swapped lib");
        let original_bytes = std::fs::read(&original_lib).expect("read original");
        let swapped_bytes = std::fs::read(&swapped_lib).expect("read swapped");
        assert!(original_bytes.windows(2).any(|pair| pair == b"\r\n"));

        let args = BuildAndFlattenArgs {
            root: Some(root.to_path_buf()),
            assertion_contract: "src/Guard.sol:Guard".to_string(),
            contracts: PathBuf::from("src"),
        };
        let (build, config) = args.build().expect("compile");
        let project_root = args.project_root().expect("root");
        let info = ContractInfo::new(&args.assertion_contract);
        let contract_path =
            select_contract_path(&build, &info.name, info.path.as_deref(), &project_root)
                .expect("artifact path");
        let artifact = build
            .find(contract_path.as_path(), &info.name)
            .expect("artifact");
        let metadata = artifact.metadata.clone().expect("metadata");
        let settings = serde_json::to_value(&metadata.settings).expect("settings");
        let rel_source_path = metadata
            .settings
            .compilation_target
            .iter()
            .find_map(|(path, name)| (name == &info.name).then_some(path.clone()))
            .expect("compilation target");
        let source_path = project_root.join(&rel_source_path);
        let standard_json =
            standard_json_sources(&project_root, &build, artifact).expect("compiler input");
        assert!(standard_json.contains("src/Guard.sol"), "guard in input");
        assert!(!standard_json.contains("Lib.sol"), "lib was callback");

        let toml_path = root.join("foundry.toml");
        let toml = std::fs::read_to_string(&toml_path).expect("read toml");
        let swapped_toml = toml.replace(
            "include_paths = [\"lib/original\"]",
            "include_paths = [\"lib/swapped\"]",
        );
        assert_ne!(toml, swapped_toml);
        std::fs::write(&toml_path, swapped_toml).expect("rewrite include path");

        let flattened = BuildAndFlattenArgs::flatten_verified(
            &project_root,
            &metadata.sources,
            &source_path,
            &settings,
            &config,
            &standard_json,
        )
        .expect("flatten the compiled import");
        assert!(flattened.contains("return 999"), "{flattened}");
        assert!(!flattened.contains("return 1;"), "{flattened}");
        assert_eq!(
            std::fs::read(&original_lib).expect("original intact"),
            original_bytes
        );
        assert_eq!(
            std::fs::read(&swapped_lib).expect("swapped intact"),
            swapped_bytes
        );

        std::fs::write(&original_lib, lib_source("2")).expect("change compiled lib");
        let err = BuildAndFlattenArgs::flatten_verified(
            &project_root,
            &metadata.sources,
            &source_path,
            &settings,
            &config,
            &standard_json,
        )
        .expect_err("a changed include-path library is not the compiled source");
        assert!(
            matches!(&*err, PhoundryError::SourceHashMismatch { .. }),
            "{err}"
        );
    }

    #[test]
    fn flatten_reads_the_verified_snapshot_after_the_checkout_changes() {
        let project = tempfile::tempdir().expect("temp project");
        let root = project.path();
        let lib = root.join("lib/original/Lib.sol");
        for path in ["src", "lib/original"] {
            std::fs::create_dir_all(root.join(path)).expect("project dir");
        }
        std::fs::write(
            root.join("foundry.toml"),
            "[profile.default]\nsrc = \"src\"\nout = \"out\"\nlibs = []\nsolc = \"0.8.28\"\nevm_version = \"cancun\"\noptimizer = false\nauto_detect_remappings = false\ninclude_paths = [\"lib/original\"]\nremappings = []\n",
        )
        .expect("foundry.toml");
        std::fs::write(
            root.join("src/Guard.sol"),
            "pragma solidity 0.8.28; import \"Lib.sol\"; contract Guard { function policy() external pure returns (uint256) { return Lib.value(); } }\n",
        )
        .expect("guard");
        let original = "pragma solidity 0.8.28; library Lib { function value() internal pure returns (uint256) { return 999; } }\n";
        std::fs::write(&lib, original).expect("original lib");

        let args = BuildAndFlattenArgs {
            root: Some(root.to_path_buf()),
            assertion_contract: "src/Guard.sol:Guard".to_string(),
            contracts: PathBuf::from("src"),
        };
        let (build, config) = args.build().expect("compile");
        let project_root = args.project_root().expect("root");
        let info = ContractInfo::new(&args.assertion_contract);
        let contract_path =
            select_contract_path(&build, &info.name, info.path.as_deref(), &project_root)
                .expect("artifact path");
        let artifact = build
            .find(contract_path.as_path(), &info.name)
            .expect("artifact");
        let metadata = artifact.metadata.clone().expect("metadata");
        let settings = serde_json::to_value(&metadata.settings).expect("settings");
        let rel_source_path = metadata
            .settings
            .compilation_target
            .iter()
            .find_map(|(path, name)| (name == &info.name).then_some(path.clone()))
            .expect("compilation target");
        let source_path = project_root.join(&rel_source_path);
        let standard_json =
            standard_json_sources(&project_root, &build, artifact).expect("compiler input");

        let verified = read_verified_sources(
            &project_root,
            &metadata.sources,
            &config.include_paths,
            &config.libs,
            &standard_json,
        )
        .expect("compiled sources match");
        let snapshot = VerifiedSnapshot::materialize(
            &project_root,
            &config,
            &settings,
            &metadata.sources,
            &verified,
        )
        .expect("snapshot");
        std::fs::write(&lib, original.replace("999", "1")).expect("swap checkout import");

        let snapshot_path = snapshot
            .target_path(&project_root, &source_path)
            .expect("snapshot target");
        let flattened =
            BuildAndFlattenArgs::flatten(&snapshot_path, &settings, &metadata.sources, &snapshot)
                .expect("flatten the verified snapshot");
        assert!(flattened.contains("return 999"), "{flattened}");
        assert!(!flattened.contains("return 1;"), "{flattened}");
        assert_eq!(
            std::fs::read_to_string(&lib).expect("checkout import"),
            original.replace("999", "1")
        );
    }

    #[test]
    fn remapped_library_outside_the_root_still_flattens() {
        let workspace = tempfile::tempdir().expect("workspace");
        let root = workspace.path().join("project");
        let lib = workspace.path().join("shared/dep/Lib.sol");
        std::fs::create_dir_all(root.join("src")).expect("src");
        std::fs::create_dir_all(lib.parent().expect("lib parent")).expect("shared");
        std::fs::write(
            root.join("foundry.toml"),
            "[profile.default]\nsrc = \"src\"\nout = \"out\"\nlibs = [\"../shared\"]\nsolc = \"0.8.28\"\nevm_version = \"cancun\"\noptimizer = false\nauto_detect_remappings = false\nremappings = [\"dep/=../shared/dep/\"]\n",
        )
        .expect("foundry.toml");
        std::fs::write(
            root.join("src/Guard.sol"),
            "pragma solidity 0.8.28; import \"dep/Lib.sol\"; contract Guard { function policy() external pure returns (uint256) { return Lib.value(); } }\n",
        )
        .expect("guard");
        std::fs::write(
            &lib,
            "pragma solidity 0.8.28; library Lib { function value() internal pure returns (uint256) { return 999; } }\n",
        )
        .expect("lib");

        let built = BuildAndFlattenArgs {
            root: Some(root),
            assertion_contract: "src/Guard.sol:Guard".to_string(),
            contracts: PathBuf::from("src"),
        }
        .run()
        .expect("outside remapped library flattens");
        assert!(
            built.flattened_source.contains("return 999"),
            "{}",
            built.flattened_source
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_library_still_flattens() {
        let workspace = tempfile::tempdir().expect("workspace");
        let root = workspace.path().join("project");
        let outside = workspace.path().join("outside/dep");
        std::fs::create_dir_all(root.join("src")).expect("src");
        std::fs::create_dir_all(root.join("lib")).expect("lib");
        std::fs::create_dir_all(&outside).expect("outside");
        std::os::unix::fs::symlink(&outside, root.join("lib/dep")).expect("symlink");
        std::fs::write(
            root.join("foundry.toml"),
            "[profile.default]\nsrc = \"src\"\nout = \"out\"\nlibs = [\"lib\"]\nsolc = \"0.8.28\"\nevm_version = \"cancun\"\noptimizer = false\nauto_detect_remappings = false\nremappings = [\"dep/=lib/dep/\"]\n",
        )
        .expect("foundry.toml");
        std::fs::write(
            root.join("src/Guard.sol"),
            "pragma solidity 0.8.28; import \"dep/Lib.sol\"; contract Guard { function policy() external pure returns (uint256) { return Lib.value(); } }\n",
        )
        .expect("guard");
        std::fs::write(
            outside.join("Lib.sol"),
            "pragma solidity 0.8.28; library Lib { function value() internal pure returns (uint256) { return 999; } }\n",
        )
        .expect("lib");

        let built = BuildAndFlattenArgs {
            root: Some(root),
            assertion_contract: "src/Guard.sol:Guard".to_string(),
            contracts: PathBuf::from("src"),
        }
        .run()
        .expect("symlinked library flattens");
        assert!(
            built.flattened_source.contains("return 999"),
            "{}",
            built.flattened_source
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_source_directory_still_flattens() {
        let workspace = tempfile::tempdir().expect("workspace");
        let root = workspace.path().join("project");
        let outside = workspace.path().join("outside");
        std::fs::create_dir_all(root.join("src")).expect("src");
        std::fs::create_dir_all(&outside).expect("outside");
        std::os::unix::fs::symlink(&outside, root.join("src/linked")).expect("symlink");
        std::fs::write(
            root.join("foundry.toml"),
            "[profile.default]\nsrc = \"src\"\nout = \"out\"\nlibs = []\nsolc = \"0.8.28\"\nevm_version = \"cancun\"\noptimizer = false\nauto_detect_remappings = false\nremappings = []\n",
        )
        .expect("foundry.toml");
        std::fs::write(
            root.join("src/Guard.sol"),
            "pragma solidity 0.8.28; import \"./linked/Lib.sol\"; contract Guard { function policy() external pure returns (uint256) { return Lib.value(); } }\n",
        )
        .expect("guard");
        std::fs::write(
            outside.join("Lib.sol"),
            "pragma solidity 0.8.28; library Lib { function value() internal pure returns (uint256) { return 999; } }\n",
        )
        .expect("lib");

        let built = BuildAndFlattenArgs {
            root: Some(root),
            assertion_contract: "src/Guard.sol:Guard".to_string(),
            contracts: PathBuf::from("src"),
        }
        .run()
        .expect("symlinked source directory flattens");
        assert!(
            built.flattened_source.contains("return 999"),
            "{}",
            built.flattened_source
        );
    }

    #[test]
    fn nested_callback_import_keeps_crlf_under_the_project_root() {
        let project = tempfile::tempdir().expect("temp project");
        let root = project.path();
        let helper = root.join("vendor/Helper.sol");
        for path in ["src", "include", "vendor"] {
            std::fs::create_dir_all(root.join(path)).expect("project dir");
        }
        std::fs::write(
            root.join("foundry.toml"),
            "[profile.default]\nsrc = \"src\"\nout = \"out\"\nlibs = []\nsolc = \"0.8.28\"\nevm_version = \"cancun\"\noptimizer = false\nauto_detect_remappings = false\ninclude_paths = [\"include\"]\nremappings = []\n",
        )
        .expect("foundry.toml");
        std::fs::write(
            root.join("src/Guard.sol"),
            "pragma solidity 0.8.28;\nimport \"Lib.sol\";\ncontract Guard { function policy() external pure returns (uint256) { return Lib.value(); } }\n",
        )
        .expect("guard");
        std::fs::write(
            root.join("include/Lib.sol"),
            "pragma solidity 0.8.28;\nimport \"vendor/Helper.sol\";\nlibrary Lib { function value() internal pure returns (uint256) { return Helper.value(); } }\n",
        )
        .expect("lib");
        let helper_source = |marker: &str| {
            format!(
                "pragma solidity 0.8.28;\r\nlibrary Helper {{\r\n    function value() internal pure returns (uint256) {{\r\n        return {marker};\r\n    }}\r\n}}\r\n"
            )
        };
        std::fs::write(&helper, helper_source("999")).expect("helper");
        let helper_bytes = std::fs::read(&helper).expect("read helper");
        assert!(
            helper_bytes.windows(2).any(|pair| pair == b"\r\n"),
            "nested callback import is CRLF"
        );

        let args = BuildAndFlattenArgs {
            root: Some(root.to_path_buf()),
            assertion_contract: "src/Guard.sol:Guard".to_string(),
            contracts: PathBuf::from("src"),
        };
        let (build, config) = args.build().expect("compile");
        let project_root = args.project_root().expect("root");
        let info = ContractInfo::new(&args.assertion_contract);
        let contract_path =
            select_contract_path(&build, &info.name, info.path.as_deref(), &project_root)
                .expect("artifact path");
        let artifact = build
            .find(contract_path.as_path(), &info.name)
            .expect("artifact");
        let metadata = artifact.metadata.clone().expect("metadata");
        let settings = serde_json::to_value(&metadata.settings).expect("settings");
        let rel_source_path = metadata
            .settings
            .compilation_target
            .iter()
            .find_map(|(path, name)| (name == &info.name).then_some(path.clone()))
            .expect("compilation target");
        let source_path = project_root.join(&rel_source_path);
        let standard_json =
            standard_json_sources(&project_root, &build, artifact).expect("compiler input");
        assert!(
            standard_json.contains("src/Guard.sol"),
            "Guard entered standard JSON"
        );
        assert!(
            !standard_json.contains("vendor/Helper.sol"),
            "the nested import was callback-loaded even though it lives under the project root"
        );

        let flattened = BuildAndFlattenArgs::flatten_verified(
            &project_root,
            &metadata.sources,
            &source_path,
            &settings,
            &config,
            &standard_json,
        )
        .expect("unchanged CRLF callback import flattens");
        assert!(flattened.contains("return 999"), "{flattened}");
        assert_eq!(std::fs::read(&helper).expect("helper intact"), helper_bytes);

        std::fs::write(&helper, helper_source("2")).expect("change helper");
        let err = BuildAndFlattenArgs::flatten_verified(
            &project_root,
            &metadata.sources,
            &source_path,
            &settings,
            &config,
            &standard_json,
        )
        .expect_err("a changed nested callback import is not the compiled source");
        assert!(
            matches!(&*err, PhoundryError::SourceHashMismatch { .. }),
            "{err}"
        );
    }

    /// `vendor/Helper.sol` is a standard-JSON name. `Helper.sol` is the callback
    /// name solc uses for that same file.
    fn write_dual_name_project(root: &Path) -> (PathBuf, impl Fn(&str) -> String) {
        let helper = root.join("vendor/Helper.sol");
        for path in ["src", "include", "vendor"] {
            std::fs::create_dir_all(root.join(path)).expect("project dir");
        }
        let files = [
            (
                "foundry.toml",
                "[profile.default]\nsrc = \"src\"\nout = \"out\"\nlibs = []\nsolc = \"0.8.28\"\nevm_version = \"cancun\"\noptimizer = false\nauto_detect_remappings = false\ninclude_paths = [\"include\", \"vendor\"]\nremappings = []\n",
            ),
            (
                "src/Guard.sol",
                "pragma solidity 0.8.28;\nimport {Helper as DirectHelper} from \"vendor/Helper.sol\";\nimport {Lib} from \"Lib.sol\";\ncontract Guard { function policy() external pure returns (uint256) { return DirectHelper.value() + Lib.value(); } }\n",
            ),
            (
                "include/Lib.sol",
                "pragma solidity 0.8.28;\nimport {Helper} from \"Helper.sol\";\nlibrary Lib { function value() internal pure returns (uint256) { return Helper.value(); } }\n",
            ),
        ];
        for (path, body) in files {
            std::fs::write(root.join(path), body).expect(path);
        }
        let helper_source = |marker: &str| {
            format!(
                "pragma solidity 0.8.28;\r\nlibrary Helper {{\r\n    function value() internal pure returns (uint256) {{\r\n        return {marker};\r\n    }}\r\n}}\r\n"
            )
        };
        std::fs::write(&helper, helper_source("999")).expect("helper");
        (helper, helper_source)
    }

    #[test]
    fn same_file_keeps_callback_bytes_under_its_own_source_unit_name() {
        let project = tempfile::tempdir().expect("temp project");
        let root = project.path();
        let (helper, helper_source) = write_dual_name_project(root);
        let helper_bytes = std::fs::read(&helper).expect("read helper");
        assert!(helper_bytes.windows(2).any(|pair| pair == b"\r\n"));

        let args = BuildAndFlattenArgs {
            root: Some(root.to_path_buf()),
            assertion_contract: "src/Guard.sol:Guard".to_string(),
            contracts: PathBuf::from("src"),
        };
        let (build, config) = args.build().expect("compile");
        let project_root = args.project_root().expect("root");
        let info = ContractInfo::new(&args.assertion_contract);
        let contract_path =
            select_contract_path(&build, &info.name, info.path.as_deref(), &project_root)
                .expect("artifact path");
        let artifact = build
            .find(contract_path.as_path(), &info.name)
            .expect("artifact");
        let metadata = artifact.metadata.clone().expect("metadata");
        assert!(metadata.sources.inner.contains_key("vendor/Helper.sol"));
        assert!(metadata.sources.inner.contains_key("Helper.sol"));
        let settings = serde_json::to_value(&metadata.settings).expect("settings");
        let rel_source_path = metadata
            .settings
            .compilation_target
            .iter()
            .find_map(|(path, name)| (name == &info.name).then_some(path.clone()))
            .expect("compilation target");
        let source_path = project_root.join(&rel_source_path);
        let standard_json =
            standard_json_sources(&project_root, &build, artifact).expect("compiler input");
        assert!(
            standard_json.contains("vendor/Helper.sol"),
            "direct name was normalized"
        );
        assert!(
            !standard_json.contains("Helper.sol"),
            "callback name was not normalized"
        );

        let flattened = BuildAndFlattenArgs::flatten_verified(
            &project_root,
            &metadata.sources,
            &source_path,
            &settings,
            &config,
            &standard_json,
        )
        .expect("unchanged CRLF callback name flattens");
        assert!(flattened.contains("return 999"), "{flattened}");
        assert_eq!(std::fs::read(&helper).expect("helper intact"), helper_bytes);

        std::fs::write(&helper, helper_source("2")).expect("change helper");
        let err = BuildAndFlattenArgs::flatten_verified(
            &project_root,
            &metadata.sources,
            &source_path,
            &settings,
            &config,
            &standard_json,
        )
        .expect_err("a changed callback name is not the compiled source");
        assert!(
            matches!(&*err, PhoundryError::SourceHashMismatch { .. }),
            "{err}"
        );
    }

    /// Guard is exact 0.8.28 and callback-loads Helper. Legacy is exact 0.8.27
    /// and puts the same file in its standard-JSON input.
    fn write_mixed_version_project(root: &Path) -> (PathBuf, impl Fn(&str) -> String) {
        let helper = root.join("vendor/Helper.sol");
        for path in ["src", "include", "vendor"] {
            std::fs::create_dir_all(root.join(path)).expect("project dir");
        }
        let files = [
            (
                "foundry.toml",
                "[profile.default]\nsrc = \"src\"\nout = \"out\"\nlibs = []\nevm_version = \"cancun\"\noptimizer = false\nauto_detect_remappings = false\ninclude_paths = [\"include\"]\nremappings = []\n",
            ),
            (
                "src/Guard.sol",
                "pragma solidity 0.8.28;\nimport \"Lib.sol\";\ncontract Guard { function policy() external pure returns (uint256) { return Lib.value(); } }\n",
            ),
            (
                "include/Lib.sol",
                "pragma solidity 0.8.28;\nimport \"vendor/Helper.sol\";\nlibrary Lib { function value() internal pure returns (uint256) { return Helper.value(); } }\n",
            ),
            (
                "src/Legacy.sol",
                "pragma solidity 0.8.27;\nimport \"vendor/Helper.sol\";\ncontract Legacy { function policy() external pure returns (uint256) { return Helper.value(); } }\n",
            ),
        ];
        for (path, body) in files {
            std::fs::write(root.join(path), body).expect(path);
        }
        let helper_source = |marker: &str| {
            format!(
                "pragma solidity >=0.8.27 <0.9.0;\r\nlibrary Helper {{\r\n    function value() internal pure returns (uint256) {{\r\n        return {marker};\r\n    }}\r\n}}\r\n"
            )
        };
        std::fs::write(&helper, helper_source("999")).expect("helper");
        (helper, helper_source)
    }

    #[test]
    fn mixed_version_callback_keeps_raw_crlf_when_another_build_normalizes_it() {
        let project = tempfile::tempdir().expect("temp project");
        let root = project.path();
        let (helper, helper_source) = write_mixed_version_project(root);
        let helper_bytes = std::fs::read(&helper).expect("read helper");
        assert!(helper_bytes.windows(2).any(|pair| pair == b"\r\n"));

        let args = BuildAndFlattenArgs {
            root: Some(root.to_path_buf()),
            assertion_contract: "src/Guard.sol:Guard".to_string(),
            contracts: PathBuf::from("src"),
        };
        let (build, config) = args.build().expect("compile");
        let project_root = args.project_root().expect("root");
        let info = ContractInfo::new(&args.assertion_contract);
        let contract_path =
            select_contract_path(&build, &info.name, info.path.as_deref(), &project_root)
                .expect("artifact path");
        let artifact = build
            .find(contract_path.as_path(), &info.name)
            .expect("artifact");
        let metadata = artifact.metadata.clone().expect("metadata");
        let settings = serde_json::to_value(&metadata.settings).expect("settings");
        let rel_source_path = metadata
            .settings
            .compilation_target
            .iter()
            .find_map(|(path, name)| (name == &info.name).then_some(path.clone()))
            .expect("compilation target");
        let source_path = project_root.join(&rel_source_path);
        let guard_json =
            standard_json_sources(&project_root, &build, artifact).expect("guard compiler input");
        assert!(
            !guard_json.contains("vendor/Helper.sol"),
            "Guard callback-loaded Helper"
        );

        let legacy_path =
            select_contract_path(&build, "Legacy", Some("src/Legacy.sol"), &project_root)
                .expect("legacy path");
        let legacy = build
            .find(legacy_path.as_path(), "Legacy")
            .expect("legacy artifact");
        let legacy_json =
            standard_json_sources(&project_root, &build, legacy).expect("legacy compiler input");
        assert!(
            legacy_json.contains("vendor/Helper.sol"),
            "Legacy's compiler group normalized Helper"
        );

        let flattened = BuildAndFlattenArgs::flatten_verified(
            &project_root,
            &metadata.sources,
            &source_path,
            &settings,
            &config,
            &guard_json,
        )
        .expect("unchanged CRLF callback import flattens");
        assert!(flattened.contains("return 999"), "{flattened}");
        assert!(!flattened.contains("return 2;"), "{flattened}");
        assert_eq!(std::fs::read(&helper).expect("helper intact"), helper_bytes);

        std::fs::write(&helper, helper_source("2")).expect("change helper");
        let err = BuildAndFlattenArgs::flatten_verified(
            &project_root,
            &metadata.sources,
            &source_path,
            &settings,
            &config,
            &guard_json,
        )
        .expect_err("a changed callback import is not the compiled source");
        assert!(
            matches!(&*err, PhoundryError::SourceHashMismatch { .. }),
            "{err}"
        );
    }

    #[test]
    fn test_build_and_flatten_args_new() {
        let args = BuildAndFlattenArgs {
            root: None,
            assertion_contract: "TestContract".to_string(),
            contracts: PathBuf::from(DEFAULT_ASSERTION_CONTRACTS_DIR),
        };

        assert_eq!(args.assertion_contract, "TestContract");
        assert!(args.root.is_none());
        assert_eq!(
            args.contracts,
            PathBuf::from(DEFAULT_ASSERTION_CONTRACTS_DIR)
        );
    }

    #[test]
    fn test_build_and_flat_output_new() {
        let output = BuildAndFlatOutput::new(
            "0.8.0".to_string(),
            "contract Test { }".to_string(),
            JsonAbi::default(),
            "0x6000".to_string(),
            true,
            200,
            "prague".to_string(),
            BytecodeHash::Ipfs,
            vec!["@openzeppelin/=lib/openzeppelin/".to_string()],
            HashMap::new(),
            "assertions/src/TestContract.sol".to_string(),
        );

        assert_eq!(output.compiler_version, "0.8.0");
        assert_eq!(output.flattened_source, "contract Test { }");
        assert_eq!(output.bytecode, "0x6000");
    }

    #[test]
    fn test_compiler_version_short_strips_prefix_and_commit() {
        let output = BuildAndFlatOutput::new(
            "v0.8.28+commit.7893614a".to_string(),
            "contract Test { }".to_string(),
            JsonAbi::default(),
            "0x6000".to_string(),
            true,
            200,
            "prague".to_string(),
            BytecodeHash::Ipfs,
            vec![],
            HashMap::new(),
            "assertions/src/TestContract.sol".to_string(),
        );

        assert_eq!(output.compiler_version_short().unwrap(), "0.8.28");
    }

    fn release_args(root: &Path, name: &str, source: Option<&str>) -> BuildAndFlattenArgs {
        BuildAndFlattenArgs {
            root: Some(root.to_path_buf()),
            assertion_contract: source.map_or_else(|| name.to_string(), |s| format!("{s}:{name}")),
            contracts: PathBuf::from("src"),
        }
    }

    /// Compiles `input` with no readable files, as a verifier holding only the input would.
    fn recompile_alone(output: &BuildAndFlatOutput, name: &str) -> String {
        let input: Value = serde_json::from_str(output.compiler_input.as_deref().unwrap()).unwrap();
        let version = output.compiler_version_short().unwrap().parse().unwrap();
        let mut solc = Solc::find_or_install(&version).unwrap();
        let empty = TempDir::new().unwrap();
        solc.base_path = Some(empty.path().to_path_buf());
        let rebuilt: Value = solc.compile_as(&input).unwrap();
        let bytes =
            rebuilt["contracts"][&output.compilation_target][name]["evm"]["bytecode"]["object"]
                .as_str()
                .unwrap_or_else(|| panic!("no bytecode: {rebuilt}"));
        format!("0x{bytes}")
    }

    fn write(root: &Path, path: &str, content: &str) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn release_input_rebuilds_the_selected_artifact_with_only_its_imports() {
        let (_temp_dir, project_root) = setup_test_project();
        write(
            &project_root,
            "foundry.toml",
            r#"
[profile.default]
solc = "0.8.28"
offline = true
via_ir = true
optimizer = true
optimizer_runs = 731
bytecode_hash = "ipfs"
[profile.default.optimizer_details]
cse = false
"#,
        );
        write(
            &project_root,
            "src/Vault.sol",
            r#"// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;
import {TestContract} from "./TestContract.sol";
contract Vault is TestContract {}"#,
        );
        // Sorts first and shares the name, so name-only lookup would pick it.
        write(
            &project_root,
            "src/AAA.sol",
            "pragma solidity 0.8.28; contract Vault { function unrelated() external {} }",
        );
        let output = release_args(&project_root, "Vault", Some("src/Vault.sol"))
            .run_for_release(&mut ReleaseBuilds::default())
            .unwrap();
        assert_eq!(output.compilation_target, "src/Vault.sol");
        let input: Value = serde_json::from_str(output.compiler_input.as_deref().unwrap()).unwrap();
        let sources = input["sources"].as_object().unwrap();
        assert_eq!(
            sources.keys().collect::<Vec<_>>(),
            ["src/TestContract.sol", "src/Vault.sol"]
        );
        assert_eq!(input["settings"]["viaIR"], true);
        assert_eq!(input["settings"]["optimizer"]["runs"], 731);
        assert_eq!(input["settings"]["optimizer"]["details"]["cse"], false);
        assert!(input["settings"].get("compilationTarget").is_none());
        assert_eq!(recompile_alone(&output, "Vault"), output.bytecode);

        // The regular build path selects the same file, from a warm cache.
        let verified = release_args(&project_root, "Vault", Some("src/Vault.sol"))
            .run()
            .unwrap();
        assert_eq!(verified.bytecode, output.bytecode);
        let warm = release_args(&project_root, "Vault", Some("src/Vault.sol"))
            .run_for_release(&mut ReleaseBuilds::default())
            .unwrap();
        assert_eq!(warm.compiler_input, output.compiler_input);
    }

    /// Releases `source` and returns its `compilerInput`, which must recompile alone to the
    /// same bytecode.
    fn release_input_of(root: &Path, source: &str, name: &str) -> Value {
        let output = release_args(root, name, Some(source))
            .run_for_release(&mut ReleaseBuilds::default())
            .unwrap();
        assert_eq!(recompile_alone(&output, name), output.bytecode);
        let input: Value = serde_json::from_str(output.compiler_input.as_deref().unwrap()).unwrap();
        // Standard JSON fields only, without Foundry's machine-specific paths.
        assert_eq!(
            input.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["language", "sources", "settings"]
        );
        input
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn release_input_keeps_the_original_job_settings_on_every_cache_state() {
        let (_temp_dir, root) = setup_test_project();
        write(
            &root,
            "foundry.toml",
            r#"
[profile.default]
solc = "0.8.28"
offline = true
via_ir = false
optimizer = true
optimizer_runs = 321
[profile.default.model_checker]
engine = "none"
"#,
        );
        write(
            &root,
            "src/Vault.sol",
            "pragma solidity 0.8.28; import {TestContract} from \"./TestContract.sol\"; contract Vault is TestContract {}",
        );
        write(
            &root,
            "src/Other.sol",
            "pragma solidity 0.8.28; contract Other {}",
        );

        // An older warm cache: a regular build retains build info without its input.
        crate::compile::compile(release_args(&root, "Vault", None).build_opts()).unwrap();
        let older = release_input_of(&root, "src/Vault.sol", "Vault");
        // Cold: the release build keeps the full job and retains it as build info.
        fs::remove_dir_all(root.join("out")).unwrap();
        fs::remove_dir_all(root.join("assertions/cache")).unwrap();
        let cold = release_input_of(&root, "src/Vault.sol", "Vault");
        // Warm with that retained build info.
        let warm = release_input_of(&root, "src/Vault.sol", "Vault");
        assert_eq!(older, cold);
        assert_eq!(warm, cold);

        let retained: Vec<Value> = fs::read_dir(root.join("out/build-info"))
            .unwrap()
            .map(|entry| serde_json::from_slice(&fs::read(entry.unwrap().path()).unwrap()).unwrap())
            .filter(|info: &Value| info.get("input").is_some())
            .collect();
        let job = &retained
            .iter()
            .find(|info| info["input"]["sources"].get("src/Vault.sol").is_some())
            .unwrap()["input"];
        assert_eq!(cold["settings"], job["settings"]);
        assert_eq!(cold["language"], job["language"]);
        assert_eq!(cold["settings"]["viaIR"], false);
        assert_eq!(
            cold["settings"]["modelChecker"],
            serde_json::json!({ "engine": "none", "targets": ["assert"] })
        );
        // Only the artifact's sources, with the job's contents.
        let sources = cold["sources"].as_object().unwrap();
        assert_eq!(
            sources.keys().collect::<Vec<_>>(),
            ["src/TestContract.sol", "src/Vault.sol"]
        );
        for (name, source) in sources {
            assert_eq!(source, &job["sources"][name]);
        }
    }

    /// The build info Foundry's cache records for `name` in `source`: its path and contents.
    fn recorded_job(root: &Path, source: &str, name: &str) -> (PathBuf, Value) {
        let cache: Value = serde_json::from_slice(
            &fs::read(root.join("assertions/cache/solidity-files-cache.json")).unwrap(),
        )
        .unwrap();
        let mut ids = vec![];
        let mut pending = vec![&cache["files"][source]["artifacts"][name]];
        while let Some(value) = pending.pop() {
            if let Value::Object(map) = value {
                ids.extend(map.get("build_id").and_then(Value::as_str));
                pending.extend(map.values());
            }
        }
        assert_eq!(ids.len(), 1, "{cache}");
        let path = root.join("out/build-info").join(format!("{}.json", ids[0]));
        let info = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        (path, info)
    }

    /// Strips the retained input of `source`'s job, as a build without full build info leaves it.
    fn forget_job_input(root: &Path, source: &str, name: &str) {
        let (path, mut info) = recorded_job(root, source, name);
        let info = info.as_object_mut().unwrap();
        info.remove("input");
        info.remove("output");
        fs::write(path, serde_json::to_vec(info).unwrap()).unwrap();
    }

    /// Contents of the project's artifacts, cache and build info.
    fn project_outputs(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = vec![];
        let mut pending = vec![root.join("out"), root.join("assertions/cache")];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    files.push((path.clone(), fs::read(path).unwrap()));
                }
            }
        }
        files.sort();
        files
    }

    fn compiler_input(output: &BuildAndFlatOutput) -> Value {
        serde_json::from_str(output.compiler_input.as_deref().unwrap()).unwrap()
    }

    /// A project with two assertions, an unrelated contract and a test importing `Vault`.
    fn two_assertion_project() -> (TempDir, PathBuf) {
        let (temp_dir, root) = setup_test_project();
        write(
            &root,
            "foundry.toml",
            "[profile.default]\nsolc = \"0.8.28\"\noffline = true\n",
        );
        write(
            &root,
            "src/Vault.sol",
            "pragma solidity 0.8.28; import {TestContract} from \"./TestContract.sol\"; contract Vault is TestContract {}",
        );
        write(
            &root,
            "src/Other.sol",
            "pragma solidity 0.8.28; contract Other {}",
        );
        write(
            &root,
            "src/Second.sol",
            "pragma solidity 0.8.28; contract Second { function s() external {} }",
        );
        write(
            &root,
            "test/Vault.t.sol",
            "pragma solidity 0.8.28; import {Vault} from \"../src/Vault.sol\"; contract VaultTest {}",
        );
        (temp_dir, root)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn release_without_retained_input_uses_one_private_build_and_keeps_project_outputs() {
        let (_temp_dir, root) = two_assertion_project();
        release_input_of(&root, "src/Vault.sol", "Vault");
        // An incremental change compiles Vault alone while Other stays cached; then both jobs'
        // retained build info loses its input, as a build without full build info leaves it.
        write(
            &root,
            "src/Vault.sol",
            "pragma solidity 0.8.28; import {TestContract} from \"./TestContract.sol\"; contract Vault is TestContract { function v() external {} }",
        );
        let incremental = release_input_of(&root, "src/Vault.sol", "Vault");
        let (_, job) = recorded_job(&root, "src/Vault.sol", "Vault");
        assert_eq!(incremental["settings"], job["input"]["settings"]);
        forget_job_input(&root, "src/Vault.sol", "Vault");
        forget_job_input(&root, "src/Second.sol", "Second");
        let before = project_outputs(&root);

        let mut builds = ReleaseBuilds::default();
        let vault = release_args(&root, "Vault", Some("src/Vault.sol"))
            .run_for_release(&mut builds)
            .unwrap();
        let second = release_args(&root, "Second", Some("src/Second.sol"))
            .run_for_release(&mut builds)
            .unwrap();
        assert_eq!(recompile_alone(&vault, "Vault"), vault.bytecode);
        assert_eq!(recompile_alone(&second, "Second"), second.bytecode);
        // Both assertions shared one project build and one private build.
        assert_eq!(builds.0.len(), 1);
        assert!(builds.0.values().all(|build| build.private.get().is_some()));
        // The project's artifacts, cache and build info are untouched.
        assert_eq!(project_outputs(&root), before);

        // Each input is the job a full build of the same sources compiles.
        fs::remove_dir_all(root.join("out")).unwrap();
        fs::remove_dir_all(root.join("assertions/cache")).unwrap();
        assert_eq!(
            compiler_input(&vault),
            release_input_of(&root, "src/Vault.sol", "Vault")
        );
        assert_eq!(
            compiler_input(&second),
            release_input_of(&root, "src/Second.sol", "Second")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn release_pairs_artifact_and_job_from_one_build_when_another_writer_changes_evidence() {
        let (_temp_dir, root) = two_assertion_project();
        let reference = release_input_of(&root, "src/Vault.sol", "Vault");
        let (path, full) = recorded_job(&root, "src/Vault.sol", "Vault");
        let mut partial = full.clone();
        partial.as_object_mut().unwrap().remove("input");
        partial.as_object_mut().unwrap().remove("output");
        let (full, partial) = (full.to_string(), partial.to_string());
        // (retained when this build read the cache, what another writer leaves before the job
        // is looked up, whether the private build is needed)
        for (start, writer, private) in [
            (&partial, Some(&full), false),
            (&full, Some(&partial), true),
            (&partial, None, true),
            (&full, None, true),
        ] {
            fs::write(&path, start).unwrap();
            let args = release_args(&root, "Vault", Some("src/Vault.sol"));
            let build = ReleaseBuild {
                project: crate::compile::compile_with_build_info(args.build_opts()).unwrap(),
                private: OnceCell::new(),
            };
            match writer {
                Some(info) => fs::write(&path, info).unwrap(),
                None => fs::remove_file(&path).unwrap(),
            }
            let output = args.release_from(&build).unwrap();
            assert_eq!(compiler_input(&output), reference);
            assert_eq!(build.private.get().is_some(), private);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn release_input_accepts_crlf_sources_cold_and_cached() {
        let (_temp_dir, root) = setup_test_project();
        write(
            &root,
            "foundry.toml",
            "[profile.default]\nsolc = \"0.8.28\"\noffline = true\n",
        );
        write(
            &root,
            "src/TestContract.sol",
            "// SPDX-License-Identifier: MIT\r\npragma solidity 0.8.28;\r\ncontract TestContract {}\r\n",
        );
        write(
            &root,
            "src/Vault.sol",
            "pragma solidity 0.8.28;\r\nimport {TestContract} from \"./TestContract.sol\";\r\ncontract Vault is TestContract {}\r\n",
        );
        for _ in ["cold", "cached"] {
            let input = release_input_of(&root, "src/Vault.sol", "Vault");
            assert!(!input["sources"].to_string().contains("\\r"), "{input}");
        }
        // An older warm cache takes the clean-rebuild path.
        fs::remove_dir_all(root.join("out/build-info")).unwrap();
        crate::compile::compile(release_args(&root, "Vault", None).build_opts()).unwrap();
        release_input_of(&root, "src/Vault.sol", "Vault");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn release_replays_a_relative_local_solc() {
        let Some(installed) = Solc::find_svm_installed_version(&"0.8.28".parse().unwrap()).unwrap()
        else {
            return;
        };
        let (_temp_dir, root) = setup_test_project();
        fs::copy(&installed.solc, root.join("solc")).unwrap();
        // Foundry resolves a local solc from the current directory, which tests cannot change.
        let cwd = std::env::current_dir().unwrap();
        let relative = PathBuf::from("../".repeat(cwd.components().count() - 1))
            .join(root.join("solc").strip_prefix("/").unwrap());
        write(
            &root,
            "foundry.toml",
            &format!("[profile.default]\nsolc = \"{}\"\n", relative.display()),
        );
        release_input_of(&root, "src/TestContract.sol", "TestContract");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn release_keeps_the_project_build_compiler_and_errors() {
        // Offline auto-detection needs 0.8.28 installed; a newer one makes this a regression test.
        if !Solc::installed_versions()
            .iter()
            .any(|v| v.to_string() == "0.8.28")
        {
            return;
        }
        let (_temp_dir, root) = setup_test_project();
        write(&root, "foundry.toml", "[profile.default]\noffline = true\n");
        write(&root, "src/A.sol", "pragma solidity ^0.8.28; contract A {}");
        write(
            &root,
            "src/Pin.sol",
            "pragma solidity 0.8.28; contract Pin {}",
        );
        let output = release_args(&root, "A", Some("src/A.sol"))
            .run_for_release(&mut ReleaseBuilds::default())
            .unwrap();
        // The full project resolves a version every file accepts, not the newest for A alone.
        assert!(
            output.compiler_version.starts_with("v0.8.28+"),
            "{}",
            output.compiler_version
        );
        assert_eq!(recompile_alone(&output, "A"), output.bytecode);

        write(
            &root,
            "src/Invalid.sol",
            "pragma solidity ^0.8.28; invalid syntax;",
        );
        let error = release_args(&root, "A", Some("src/A.sol"))
            .run_for_release(&mut ReleaseBuilds::default())
            .unwrap_err();
        assert!(
            matches!(*error, PhoundryError::CompilationError(_)),
            "{error}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn release_input_refuses_inputs_that_do_not_reproduce_the_build() {
        let (_temp_dir, root) = setup_test_project();
        write(
            &root,
            "foundry.toml",
            "[profile.default]\nsolc = \"0.8.28\"\noffline = true\n",
        );
        let args = release_args(&root, "TestContract", Some("src/TestContract.sol"));
        let (build, config) = crate::compile::compile_with_build_info(args.build_opts()).unwrap();
        let (id, artifact) = args.select(&build).unwrap();
        let output = args.output(&build, &config, &id, artifact).unwrap();
        let job = compiled_job(&build, &id.build_id).unwrap();
        assert!(args.release_input(&config, artifact, &output, &job).is_ok());

        let other_bytes = BuildAndFlatOutput {
            bytecode: "0x00".into(),
            ..args.output(&build, &config, &id, artifact).unwrap()
        };
        let error = args
            .release_input(&config, artifact, &other_bytes, &job)
            .unwrap_err();
        assert!(error.to_string().contains("different bytecode"), "{error}");

        // Sources come from the compiler job, not from the disk after the build.
        write(
            &root,
            "src/TestContract.sol",
            "pragma solidity 0.8.28; contract TestContract {}",
        );
        let input = args.release_input(&config, artifact, &output, &job).unwrap();
        assert!(input.contains("function test()"), "{input}");
        // Without the job's copy, a source whose file changed is refused.
        let mut without_sources = job.clone();
        without_sources["sources"] = Value::Object(serde_json::Map::new());
        let error = args
            .release_input(&config, artifact, &output, &without_sources)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("src/TestContract.sol no longer matches"),
            "{error}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn release_input_carries_sources_found_through_include_paths() {
        let (_temp_dir, root) = setup_test_project();
        write(
            &root,
            "foundry.toml",
            "[profile.default]\nsolc = \"0.8.28\"\noffline = true\n",
        );
        write(
            &root,
            "lib/foo/src/Y.sol",
            "pragma solidity 0.8.28; library Y { function v() internal pure returns (uint) { return 7; } }",
        );
        write(
            &root,
            "lib/foo/src/X.sol",
            "pragma solidity 0.8.28; import {Y} from \"src/Y.sol\"; library X { function v() internal pure returns (uint) { return Y.v(); } }",
        );
        write(
            &root,
            "src/Uses.sol",
            "pragma solidity 0.8.28; import {X} from \"lib/foo/src/X.sol\"; contract Uses { function v() external pure returns (uint) { return X.v(); } }",
        );
        // Flattening does not yet locate `src/Y.sol` through the library include path, so the
        // compiler input is built here without the flattened output.
        let args = release_args(&root, "Uses", Some("src/Uses.sol"));
        let (build, config) = crate::compile::compile_with_build_info(args.build_opts()).unwrap();
        let (id, artifact) = args.select(&build).unwrap();
        let mut output = BuildAndFlatOutput {
            compiler_version: format!("v{}", artifact.metadata.as_ref().unwrap().compiler.version),
            bytecode: extract_bytecode(&artifact.bytecode).unwrap(),
            compilation_target: "src/Uses.sol".into(),
            ..Default::default()
        };
        let job = compiled_job(&build, &id.build_id).unwrap();
        output.compiler_input = Some(args.release_input(&config, artifact, &output, &job).unwrap());
        let input: Value = serde_json::from_str(output.compiler_input.as_deref().unwrap()).unwrap();
        assert!(
            input["sources"]["src/Y.sol"]["content"]
                .as_str()
                .unwrap()
                .contains("return 7")
        );
        assert!(input["sources"].get("src/TestContract.sol").is_none());
        assert_eq!(recompile_alone(&output, "Uses"), output.bytecode);
    }
}
