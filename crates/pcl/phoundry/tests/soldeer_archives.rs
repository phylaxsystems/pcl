use soldeer_core::download::unzip_file;
use std::{
    fs::{
        self,
        File,
    },
    io::Write,
};
use zip::{
    ZipWriter,
    write::SimpleFileOptions,
};

#[tokio::test]
async fn extracts_dependency_archives() -> Result<(), Box<dyn std::error::Error>> {
    let cases = [
        ("flat", "", true, ""),
        ("wrapped source", "package/", true, ""),
        ("registry package", "package/", false, "package/"),
    ];
    let contents = b"contract Example {}";

    for (layout, prefix, strip_root, installed_prefix) in cases {
        let dir = tempfile::tempdir()?;
        let archive_path = dir.path().join("dependency.zip");
        let destination = dir.path().join("installed");
        fs::create_dir(&destination)?;

        let mut archive = ZipWriter::new(File::create(&archive_path)?);
        let options = SimpleFileOptions::default();
        archive.start_file(format!("{prefix}Example.sol"), options)?;
        archive.write_all(contents)?;
        archive.add_symlink(format!("{prefix}Alias.sol"), "Example.sol", options)?;
        drop(archive.finish()?);

        unzip_file(&archive_path, &destination, strip_root).await?;

        let contract = destination.join(format!("{installed_prefix}Example.sol"));
        let alias = destination.join(format!("{installed_prefix}Alias.sol"));
        assert_eq!(fs::read(contract)?, contents, "{layout}");
        assert!(fs::symlink_metadata(&alias)?.is_file(), "{layout}");
        assert_eq!(fs::read(alias)?, b"Example.sol", "{layout}");
        assert!(!archive_path.try_exists()?, "{layout}");
    }

    Ok(())
}
