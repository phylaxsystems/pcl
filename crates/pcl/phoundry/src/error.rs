use color_eyre::{
    Report,
    eyre,
};
use foundry_compilers::{
    error::SolcError,
    flatten::FlattenerError,
};
use std::{
    fmt::Debug,
    path::PathBuf,
};
use thiserror::Error;

use foundry_config::error::ExtractConfigError;

#[derive(Error, Debug)]
pub enum PhoundryError {
    #[error("forge is not installed or not available in PATH")]
    ForgeNotInstalled,
    #[error("forge command failed")]
    ForgeCommandFailed(#[source] color_eyre::Report),
    #[error("invalid forge output: {0}")]
    InvalidForgeOutput(&'static str),
    #[error("invalid forge command: {0}")]
    InvalidForgeCommand(String),
    #[error("Phoundry profile {0} was not found in config {1}")]
    InvalidFoundryProfile(String, PathBuf),
    #[error("Phoundry failed to extract the config: {0}")]
    FoundryConfigError(#[source] foundry_config::error::ExtractConfigError),
    #[error("Contract {0} was not found in the build output")]
    ContractNotFound(String),
    #[error(
        "ambiguous contract {name}. Found {paths}. Pass a project-root-relative path such as <path>:{name}"
    )]
    AmbiguousContract { name: String, paths: String },
    #[error(
        "contract {name} was not found at {requested}. Contracts named {name} were built from {paths}. Pass a project-root-relative path such as <path>:{name}"
    )]
    ContractNotAtPath {
        name: String,
        requested: String,
        paths: String,
    },
    #[error("compiled artifact target {actual} does not match requested {requested}")]
    ArtifactTargetMismatch { requested: String, actual: String },
    #[error("compiled source {path} does not match the artifact that was just built")]
    SourceHashMismatch { path: String },
    #[error("Compiler input for {contract} cannot reproduce the project build: {reason}")]
    ReleaseInputNotReproducible { contract: String, reason: String },
    #[error("Invalid path: {0:?}")]
    InvalidPath(PathBuf),
    #[error("Directory not found: {0:?}")]
    DirectoryNotFound(PathBuf),
    #[error("Solc error: {0}")]
    SolcError(#[source] SolcError),
    #[error("Failed to canonicalize path: {0:?}")]
    CanonicalizePathError(#[source] std::io::Error),
    #[error("Flattener error: {0}")]
    FlattenerError(#[source] FlattenerError),
    #[error("No source files found in specified build paths.")]
    NoSourceFilesFound,
    #[error("Compilation failed:\n{0}")]
    CompilationError(eyre::Report),
}

impl From<ExtractConfigError> for Box<PhoundryError> {
    fn from(error: ExtractConfigError) -> Self {
        Box::new(PhoundryError::FoundryConfigError(error))
    }
}

impl From<std::io::Error> for Box<PhoundryError> {
    fn from(error: std::io::Error) -> Self {
        Box::new(PhoundryError::CanonicalizePathError(error))
    }
}

impl From<Report> for Box<PhoundryError> {
    fn from(error: Report) -> Self {
        Box::new(PhoundryError::ForgeCommandFailed(error))
    }
}
