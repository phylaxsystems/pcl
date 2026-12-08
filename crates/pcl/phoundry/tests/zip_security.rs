use std::{
    fs,
    io::Write,
};
use zip::{
    ZipWriter,
    write::SimpleFileOptions,
};

#[tokio::test]
async fn dependency_zip_preserves_flat_layout_and_strips_single_root()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let archive = temp.path().join("flat.zip");
    let output = temp.path().join("flat-out");
    let mut writer = ZipWriter::new(fs::File::create(&archive)?);
    writer.start_file("contract.sol", SimpleFileOptions::default())?;
    writer.write_all(b"contract Safe {}")?;
    writer.finish()?;

    soldeer_core::download::unzip_file(&archive, &output, true).await?;

    assert_eq!(fs::read(output.join("contract.sol"))?, b"contract Safe {}");
    assert!(
        !archive.exists(),
        "successful extraction removes the archive"
    );

    let archive = temp.path().join("rooted.zip");
    let output = temp.path().join("rooted-out");
    let mut writer = ZipWriter::new(fs::File::create(&archive)?);
    let options = SimpleFileOptions::default();
    writer.start_file("dependency/contract.sol", options)?;
    writer.write_all(b"contract Safe {}")?;
    writer.start_file("dependency/src/Helper.sol", options)?;
    writer.write_all(b"contract Helper {}")?;
    writer.finish()?;

    let registry_archive = temp.path().join("registry.zip");
    let registry_output = temp.path().join("registry-out");
    fs::copy(&archive, &registry_archive)?;
    soldeer_core::download::unzip_file(&registry_archive, &registry_output, false).await?;
    assert_eq!(
        fs::read(registry_output.join("dependency/src/Helper.sol"))?,
        b"contract Helper {}"
    );
    assert!(!registry_output.join("src").exists());

    soldeer_core::download::unzip_file(&archive, &output, true).await?;

    assert_eq!(fs::read(output.join("contract.sol"))?, b"contract Safe {}");
    assert_eq!(
        fs::read(output.join("src/Helper.sol"))?,
        b"contract Helper {}"
    );
    assert!(!output.join("dependency").exists());
    assert!(
        !archive.exists(),
        "successful extraction removes the archive"
    );
    Ok(())
}

#[tokio::test]
async fn dependency_zip_keeps_the_path_of_a_single_nested_file()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let archive = temp.path().join("dependency.zip");
    let output = temp.path().join("output");
    let mut writer = ZipWriter::new(fs::File::create(&archive)?);
    writer.start_file("src/Only.sol", SimpleFileOptions::default())?;
    writer.write_all(b"contract Only {}")?;
    writer.finish()?;

    soldeer_core::download::unzip_file(&archive, &output, true).await?;

    assert_eq!(fs::read(output.join("src/Only.sol"))?, b"contract Only {}");
    assert!(!output.join("Only.sol").exists());
    assert!(
        !archive.exists(),
        "successful extraction removes the archive"
    );
    Ok(())
}

#[tokio::test]
async fn dependency_zip_keeps_the_install_path_beside_top_level_os_metadata()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let archive = temp.path().join("dependency.zip");
    let output = temp.path().join("output");
    let mut writer = ZipWriter::new(fs::File::create(&archive)?);
    let options = SimpleFileOptions::default();
    writer.start_file("dependency/src/Library.sol", options)?;
    writer.write_all(b"contract Library {}")?;
    writer.start_file(".DS_Store", options)?;
    writer.write_all(b"metadata")?;
    writer.finish()?;

    soldeer_core::download::unzip_file(&archive, &output, true).await?;

    assert_eq!(
        fs::read(output.join("dependency/src/Library.sol"))?,
        b"contract Library {}"
    );
    assert!(!output.join("src/Library.sol").exists());
    assert_eq!(fs::read(output.join(".DS_Store"))?, b"metadata");
    assert!(
        !archive.exists(),
        "successful extraction removes the archive"
    );
    Ok(())
}

#[tokio::test]
async fn dependency_zip_installs_symlink_entries_as_regular_files()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let archive = temp.path().join("dependency.zip");
    let output = temp.path().join("output");
    let mut writer = ZipWriter::new(fs::File::create(&archive)?);
    let options = SimpleFileOptions::default();
    writer.start_file("dependency/contract.sol", options)?;
    writer.write_all(b"contract Safe {}")?;
    writer.add_symlink("dependency/alias.sol", "contract.sol", options)?;
    writer.finish()?;

    soldeer_core::download::unzip_file(&archive, &output, true).await?;

    let alias = output.join("alias.sol");
    assert!(fs::symlink_metadata(&alias)?.is_file());
    assert_eq!(fs::read(alias)?, b"contract.sol");
    Ok(())
}
