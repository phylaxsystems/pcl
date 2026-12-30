#![allow(clippy::missing_errors_doc)]
#![allow(clippy::must_use_candidate)]
pub mod build;
pub mod build_and_flatten;
pub mod compile;
pub mod error;
pub mod phorge_test;

pub const DEFAULT_ASSERTION_CONTRACTS_DIR: &str = "assertions/src";

/// Returns the svm-managed solc binary for `version`, installing it if needed.
pub fn find_or_install_solc(version: &str) -> Result<std::path::PathBuf, String> {
    let parsed = version
        .parse()
        .map_err(|e| format!("invalid solc version {version}: {e}"))?;
    foundry_compilers::solc::Solc::find_or_install(&parsed)
        .map(|solc| solc.solc)
        .map_err(|e| format!("could not obtain solc {version}: {e}"))
}
