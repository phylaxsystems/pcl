//! Download and/or extract dependencies
use crate::{
    config::{Dependency, GitIdentifier},
    errors::DownloadError,
    utils::{path_matches, run_git_command, sanitize_filename},
};
use log::{debug, trace, warn};
use reqwest::{IntoUrl, Url};
use std::{
    fs,
    io::{Read, Seek},
    path::{Path, PathBuf},
    str,
};
use tokio::io::AsyncWriteExt as _;
use zip::ZipArchive;

pub type Result<T> = std::result::Result<T, DownloadError>;

/// Download a zip file into the provided folder.
///
/// Depending on the platform, the folder path must exist prior to calling this function.
/// The filename for the zip file will be the provided base name with the ".zip" extension
pub async fn download_file(
    url: impl IntoUrl,
    folder_path: impl AsRef<Path>,
    base_name: &str,
) -> Result<PathBuf> {
    let url: Url = url.into_url()?;
    debug!(name = base_name, url:% = url; "downloading file");
    let resp = reqwest::get(url).await?;
    let mut resp = resp.error_for_status()?;

    let zip_path = folder_path.as_ref().join(sanitize_filename(&format!("{base_name}.zip")));
    let mut file = tokio::fs::File::create(&zip_path)
        .await
        .map_err(|e| DownloadError::IOError { path: zip_path.clone(), source: e })?;
    while let Some(mut chunk) = resp.chunk().await? {
        file.write_all_buf(&mut chunk)
            .await
            .map_err(|e| DownloadError::IOError { path: zip_path.clone(), source: e })?;
    }
    file.flush().await.map_err(|e| DownloadError::IOError { path: zip_path.clone(), source: e })?;
    debug!(path:? = zip_path; "saved downloaded file");
    Ok(zip_path)
}

/// Unzip a file into a directory and then delete it.
///
/// If `strip_root` is `true` and two or more archive entries share a single top-level
/// directory, that directory is stripped during extraction. This is desirable for source archives
/// which wrap the contents in a root folder (e.g. GitHub-generated zips for custom URL
/// dependencies), but must not be done for registry packages, where any top-level directory is
/// part of the published package's layout.
///
/// Git repository metadata contained in the archive is never extracted. Symlink entries are written
/// as regular files holding their target path, and any entry whose path would land outside of
/// `into` or which names an alternate data stream is rejected.
pub async fn unzip_file(
    path: impl AsRef<Path>,
    into: impl AsRef<Path>,
    strip_root: bool,
) -> Result<()> {
    let path = path.as_ref().to_path_buf();
    tokio::task::spawn_blocking({
        let path = path.clone();
        let out_dir = into.as_ref().to_path_buf();
        move || {
            let file = fs::File::open(&path)
                .map_err(|e| DownloadError::IOError { path: path.clone(), source: e })?;
            extract_dependency_archive(file, &out_dir, strip_root)
        }
    })
    .await??;
    debug!(file:? = path, dest:? = into.as_ref(); "unzipped file");

    tokio::fs::remove_file(&path)
        .await
        .map_err(|e| DownloadError::IOError { path: path.clone(), source: e })?;
    debug!(path:?; "removed zip file");
    Ok(())
}

/// Clone a git repo into the given path, optionally checking out a reference.
///
/// The repository is cloned without trees, which can speed up cloning when the full history is not
/// needed. Contrary to a shallow clone, it's possible to checkout any ref and the missing trees
/// will be retrieved as they are needed.
///
/// This function returns the commit hash corresponding to  the checked out reference (branch, tag,
/// commit).
pub async fn clone_repo(
    url: &str,
    identifier: Option<&GitIdentifier>,
    path: impl AsRef<Path>,
) -> Result<String> {
    let path = path.as_ref().to_path_buf();
    run_git_command(
        &["clone", "--tags", "--filter=tree:0", url, path.to_string_lossy().as_ref()],
        None,
    )
    .await?;
    debug!(repo:? = path; "git repo cloned");
    if let Some(identifier) = identifier {
        match identifier {
            GitIdentifier::Tag(tag) => {
                run_git_command(&["checkout", &format!("refs/tags/{tag}")], Some(&path)).await?;
            }
            GitIdentifier::Branch(branch) => {
                // a tag with the same name would shadow the branch during a plain checkout, so
                // the local branch is created explicitly from the remote-tracking ref
                run_git_command(
                    &[
                        "checkout",
                        "--track",
                        "-B",
                        branch,
                        &format!("refs/remotes/origin/{branch}"),
                    ],
                    Some(&path),
                )
                .await?;
            }
            GitIdentifier::Rev(rev) => {
                run_git_command(&["checkout", rev], Some(&path)).await?;
            }
        }
        debug!(ref:? = identifier, repo:? = path; "checked out ref");
    }
    let commit =
        run_git_command(&["rev-parse", "--verify", "HEAD"], Some(&path)).await?.trim().to_string();
    debug!(repo:? = path; "checked out commit is {commit}");
    Ok(commit)
}

/// Remove the files for a dependency (synchronous).
///
/// This function should only be called in sync contexts. For a version that is safe to run in
/// multithreaded async contexts, see [`delete_dependency_files`].
pub fn delete_dependency_files_sync(dependency: &Dependency, deps: impl AsRef<Path>) -> Result<()> {
    let Some(path) = find_install_path_sync(dependency, deps) else {
        return Err(DownloadError::DependencyNotFound(dependency.to_string()));
    };
    fs::remove_dir_all(&path).map_err(|e| DownloadError::IOError { path, source: e })?;
    debug!(dep:% = dependency; "removed all files for dependency (sync)");
    Ok(())
}

/// Find the install path of a dependency by reading the dependencies directory and matching on the
/// folder name.
///
/// If a dependency version requirement string is a semver requirement, any folder which version
/// matches the requirements is returned.
pub fn find_install_path_sync(dependency: &Dependency, deps: impl AsRef<Path>) -> Option<PathBuf> {
    let res = fs::read_dir(deps.as_ref())
        .map(|read_dir| {
            read_dir.into_iter().find_map(|e| {
                e.ok().filter(|e| install_path_matches(dependency, e.path())).map(|e| e.path())
            })
        })
        .ok()
        .flatten()
        .inspect(|res| debug!(path:? = res, dep:% = dependency; "folder name matches dependency"));
    if res.is_none() {
        debug!(dep:% = dependency; "could not find install path of dependency");
    }
    res
}

/// Find the install path of a dependency by reading the dependencies directory and matching on the
/// folder name (async version).
///
/// If a dependency version requirement string is a semver requirement, any folder which version
/// matches the requirements is returned.
pub async fn find_install_path(dependency: &Dependency, deps: impl AsRef<Path>) -> Option<PathBuf> {
    let Ok(mut read_dir) = tokio::fs::read_dir(deps.as_ref()).await else {
        warn!(path:? = deps.as_ref(); "could not list files in deps folder");
        return None;
    };

    while let Ok(Some(entry)) = read_dir.next_entry().await {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        trace!(path:?; "found folder in deps");
        if install_path_matches(dependency, &path) {
            debug!(path:?, dep:% = dependency; "folder name matches dependency");
            return Some(path);
        }
    }
    debug!(dep:% = dependency; "could not find install path of dependency");
    None
}

/// Remove the files for a dependency from the dependencies folder.
///
/// A folder must exist for the dependency.
pub async fn delete_dependency_files(
    dependency: &Dependency,
    deps: impl AsRef<Path>,
) -> Result<()> {
    let Some(path) = find_install_path(dependency, deps).await else {
        return Err(DownloadError::DependencyNotFound(dependency.to_string()));
    };
    tokio::fs::remove_dir_all(&path)
        .await
        .map_err(|e| DownloadError::IOError { path, source: e })?;
    debug!(dep:% = dependency; "removed all files for dependency (async)");
    Ok(())
}

/// Check if a path corresponds to the provided dependency.
///
/// The path must exist and be a folder, and the folder name must start with the dependency name
/// (sanitized). For dependencies with a semver-compliant version requirement, any folder with a
/// version that matches will give a result of `true`. Otherwise, the folder name must contain the
/// version requirement string after the dependency name.
fn install_path_matches(dependency: &Dependency, path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    if !path.is_dir() {
        trace!(path:?; "path is not a directory");
        return false;
    }
    path_matches(dependency, path)
}

/// Extract a downloaded dependency archive into `dir`, which is created if it does not exist.
///
/// Git repository metadata is skipped, we never need the publisher's metadata and it's dangerous
/// since we then run git commands in that folder. Other dotfiles such as `.gitmodules`,
/// `.gitignore` and `.gitattributes` are part of the package and are extracted as usual.
///
/// Symlink entries are written as regular files holding their target path. Entries whose path would
/// land outside of `dir` or which name an alternate data stream are rejected, and on unix the file
/// permissions recorded in the archive are preserved minus the setuid/setgid/sticky and
/// group/other write bits.
///
/// Registry packages keep their published top-level directory.
fn extract_dependency_archive(
    source: impl Read + Seek,
    dir: &Path,
    strip_root: bool,
) -> Result<()> {
    let mut archive = ZipArchive::new(source)?;
    // Count top-level metadata and keep the paths of single-entry archives.
    let root = if strip_root && archive.len() >= 2 {
        archive.root_dir(|_: &Path| true)?
    } else {
        None
    };
    let mut skipped = 0usize;
    fs::create_dir_all(dir)
        .map_err(|e| DownloadError::IOError { path: dir.to_path_buf(), source: e })?;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let entry_name = String::from_utf8_lossy(entry.name_raw());
        let Some(name) = entry.enclosed_name() else {
            // entry cannot be placed inside the destination safely
            return Err(DownloadError::InvalidArchivePath(entry_name.into_owned()));
        };
        let name = root.as_ref().map_or(name.as_path(), |r| name.strip_prefix(r).unwrap_or(&name));
        if name.as_os_str().is_empty() {
            continue; // the stripped top-level directory itself
        }
        let mut is_git_metadata = false;
        for component in name.components() {
            let Some(component) = component.as_os_str().to_str() else {
                continue; // a non-unicode name cannot be `.git` and cannot name a stream
            };
            if component.contains(':') {
                // `foo:bar` writes to an alternate data stream of `foo` on windows
                return Err(DownloadError::InvalidArchivePath(entry_name.into_owned()));
            }
            // the win32 path parser strips trailing dots and spaces from each component, so we need
            // to trim on every platform to have the same integrity checksum
            is_git_metadata |= component.trim_end_matches(['.', ' ']).eq_ignore_ascii_case(".git");
        }
        if is_git_metadata {
            trace!(entry = &*entry_name; "skipping git metadata found in archive");
            skipped += 1;
            continue;
        }
        let out_path = dir.join(name);
        trace!(entry = &*entry_name, path:? = out_path; "extracting archive entry");
        if entry.is_dir() {
            fs::create_dir_all(&out_path)
                .map_err(|e| DownloadError::IOError { path: out_path.clone(), source: e })?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| DownloadError::IOError { path: parent.to_path_buf(), source: e })?;
        }
        let mut out_file = fs::File::create(&out_path)
            .map_err(|e| DownloadError::IOError { path: out_path.clone(), source: e })?;
        std::io::copy(&mut entry, &mut out_file)
            .map_err(|e| DownloadError::IOError { path: out_path.clone(), source: e })?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode().filter(|_| !entry.is_symlink()) {
            use std::os::unix::fs::PermissionsExt as _;
            // the recorded mode is cleaned up to remove setuid/setgid/sticky, and also the `group`
            // + `other` write bits which don't really make a lot of sense for dependencies
            fs::set_permissions(&out_path, fs::Permissions::from_mode(mode & 0o777 & !0o022))
                .map_err(|e| DownloadError::IOError { path: out_path.clone(), source: e })?;
        }
    }
    if skipped > 0 {
        warn!(skipped, dir:?; "skipped git metadata entries found in archive");
    }
    debug!(dir:?; "extracted archive");
    Ok(())
}
