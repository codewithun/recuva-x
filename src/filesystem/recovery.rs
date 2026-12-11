use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::filesystem::directory::entries::DirectoryEntry;
use crate::filesystem::directory::fat32::Fat32ClusterReader;
use crate::recovery::{RecoveryMethod, RecoveryRecord};

/// Recover one FAT32 file into a separate output directory.
pub fn recover_file(
    reader: &mut Fat32ClusterReader<'_>,
    entry: &DirectoryEntry,
    output_dir: impl AsRef<Path>,
) -> Result<PathBuf> {
    if entry.is_directory() {
        bail!("Cannot recover a directory as a regular file");
    }

    let filename = entry.name.trim();

    if filename.is_empty()
        || filename == "."
        || filename == ".."
        || filename.contains('/')
        || filename.contains('\\')
        || filename.chars().any(char::is_control)
    {
        bail!("Invalid filename in FAT32 directory entry");
    }

    let output_dir = output_dir.as_ref();

    fs::create_dir_all(output_dir).context("Failed to create recovery directory")?;

    let output_path = output_dir.join(filename);

    let cluster_chain = if entry.size == 0 {
        Vec::new()
    } else {
        if entry.first_cluster < 2 {
            bail!("Invalid first cluster for non-empty file");
        }

        reader.read_cluster_chain(entry.first_cluster)?
    };

    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&output_path)
        .context("Cannot create output file; it may already exist")?;

    let result = (|| -> Result<()> {
        let mut remaining = u64::from(entry.size);

        for cluster in cluster_chain {
            if remaining == 0 {
                break;
            }

            let data = reader.read_cluster(cluster)?;
            let bytes_to_write = remaining.min(data.len() as u64) as usize;

            output
                .write_all(&data[..bytes_to_write])
                .context("Failed to write recovered file data")?;

            remaining -= bytes_to_write as u64;
        }

        if remaining != 0 {
            bail!("Cluster chain is too short for the original file size");
        }

        output.flush().context("Failed to flush recovered file")?;

        Ok(())
    })();

    if let Err(error) = result {
        drop(output);
        let _ = fs::remove_file(&output_path);
        return Err(error);
    }

    Ok(output_path)
}

/// Recover one file and return its recovery metadata.
pub fn recover_file_with_metadata(
    reader: &mut Fat32ClusterReader<'_>,
    entry: &DirectoryEntry,
    output_dir: impl AsRef<Path>,
    source_image: impl AsRef<Path>,
) -> Result<RecoveryRecord> {
    let output_path = recover_file(reader, entry, output_dir)?;

    let format = Path::new(&entry.name)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_uppercase())
        .filter(|extension| !extension.is_empty())
        .unwrap_or_else(|| "UNKNOWN".to_string());

    Ok(RecoveryRecord::new(
        output_path,
        source_image,
        format,
        u64::from(entry.size),
        None,
        if entry.size > 0 {
            Some(entry.first_cluster)
        } else {
            None
        },
        RecoveryMethod::QuickRecovery,
    ))
}

/// Recover a directory and all its nested files and directories.
pub fn recover_directory(
    reader: &mut Fat32ClusterReader<'_>,
    start_cluster: u32,
    output_dir: impl AsRef<Path>,
) -> Result<Vec<PathBuf>> {
    let records = recover_directory_with_metadata(reader, start_cluster, output_dir, "")?;

    Ok(records
        .into_iter()
        .map(|record| PathBuf::from(record.output_path))
        .collect())
}

/// Recover a directory and return metadata for every recovered file.
pub fn recover_directory_with_metadata(
    reader: &mut Fat32ClusterReader<'_>,
    start_cluster: u32,
    output_dir: impl AsRef<Path>,
    source_image: impl AsRef<Path>,
) -> Result<Vec<RecoveryRecord>> {
    recover_directory_with_method(
        reader,
        start_cluster,
        output_dir,
        source_image,
        RecoveryMethod::QuickRecovery,
    )
}

/// Recover a directory using the specified recovery method.
pub fn recover_directory_with_method(
    reader: &mut Fat32ClusterReader<'_>,
    start_cluster: u32,
    output_dir: impl AsRef<Path>,
    source_image: impl AsRef<Path>,
    method: RecoveryMethod,
) -> Result<Vec<RecoveryRecord>> {
    let output_dir = output_dir.as_ref();

    fs::create_dir_all(output_dir).context("Failed to create recovery directory")?;

    let mut visited = HashSet::new();
    let mut recovered_files = Vec::new();

    recover_directory_recursive(
        reader,
        start_cluster,
        output_dir,
        &mut visited,
        &mut recovered_files,
        source_image.as_ref(),
        method,
    )?;

    Ok(recovered_files)
}

fn create_recovery_subdirectory(parent: &Path, name: &str) -> Result<PathBuf> {
    let output_path = parent.join(name);

    fs::create_dir(&output_path).with_context(|| {
        format!(
            "Cannot create recovery directory {}; it may already exist",
            output_path.display()
        )
    })?;

    Ok(output_path)
}

fn recover_directory_recursive(
    reader: &mut Fat32ClusterReader<'_>,
    start_cluster: u32,
    output_dir: &Path,
    visited: &mut HashSet<u32>,
    recovered_files: &mut Vec<RecoveryRecord>,
    source_image: &Path,
    method: RecoveryMethod,
) -> Result<()> {
    if !visited.insert(start_cluster) {
        bail!("Circular directory reference detected at cluster {start_cluster}");
    }

    let entries = reader
        .read_directory(start_cluster)
        .context("Failed to read directory")?;

    for entry in entries {
        let name = entry.name.as_str();

        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
            || name.chars().any(char::is_control)
        {
            bail!("Invalid directory entry name");
        }

        if entry.is_directory() {
            if entry.first_cluster < 2 {
                bail!("Invalid directory cluster for {name}");
            }

            let output_path = create_recovery_subdirectory(output_dir, name)?;

            recover_directory_recursive(
                reader,
                entry.first_cluster,
                &output_path,
                visited,
                recovered_files,
                source_image,
                method,
            )?;
        } else {
            let recovered = recover_file(reader, &entry, output_dir)?;

            let format = Path::new(&entry.name)
                .extension()
                .and_then(|extension| extension.to_str())
                .map(|extension| extension.to_ascii_uppercase())
                .filter(|extension| !extension.is_empty())
                .unwrap_or_else(|| "UNKNOWN".to_string());

            recovered_files.push(RecoveryRecord::new(
                recovered,
                source_image,
                format,
                u64::from(entry.size),
                None,
                if entry.size > 0 {
                    Some(entry.first_cluster)
                } else {
                    None
                },
                method,
            ));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::reader::DiskImageReader;
    use crate::filesystem::directory::fat32::Fat32ClusterReader;

    #[test]
    #[ignore = "Requires local FAT32 test image"]
    fn recovers_real_fat32_files() {
        let image_path = "test-images/test-fat32-directory.img";
        let output_dir = std::env::temp_dir().join("recuvax-recovery-test");

        let _ = fs::remove_dir_all(&output_dir);

        let mut disk = DiskImageReader::open(image_path).unwrap();

        let mut fat = Fat32ClusterReader::new(&mut disk, 2048, 102_400_000).unwrap();

        let entries = fat.read_directory(2).unwrap();

        for name in ["hello.txt", "notes with spaces.txt"] {
            let entry = entries.iter().find(|entry| entry.name == name).unwrap();

            let recovered = recover_file(&mut fat, entry, &output_dir).unwrap();

            println!("Recovered: {}", recovered.display());
        }

        let documents = entries
            .iter()
            .find(|entry| entry.name == "Documents")
            .unwrap();

        let document_entries = fat.read_directory(documents.first_cluster).unwrap();

        let report = document_entries
            .iter()
            .find(|entry| entry.name == "report.txt")
            .unwrap();

        let recovered = recover_file(&mut fat, report, &output_dir).unwrap();

        println!("Recovered: {}", recovered.display());

        assert_eq!(
            fs::read(output_dir.join("hello.txt")).unwrap(),
            b"Hello from RecuvaX\n"
        );

        assert_eq!(
            fs::read(output_dir.join("notes with spaces.txt")).unwrap(),
            b"Testing FAT32 directory parser\n"
        );

        assert_eq!(fs::read(recovered).unwrap(), b"This is a test document\n");

        let _ = fs::remove_dir_all(&output_dir);
    }

    #[test]
    #[ignore = "Requires local FAT32 test image"]
    fn recovers_nested_fat32_directory() {
        let image_path = "test-images/test-fat32-directory.img";

        let output = std::env::temp_dir().join("recuvax-recursive-test");

        let _ = fs::remove_dir_all(&output);

        let mut disk = DiskImageReader::open(image_path).unwrap();

        let mut fat = Fat32ClusterReader::new(&mut disk, 2048, 102_400_000).unwrap();

        let recovered = recover_directory(&mut fat, 2, &output).unwrap();

        assert_eq!(recovered.len(), 3);

        assert_eq!(
            fs::read(output.join("hello.txt")).unwrap(),
            b"Hello from RecuvaX\n"
        );

        assert_eq!(
            fs::read(output.join("notes with spaces.txt")).unwrap(),
            b"Testing FAT32 directory parser\n"
        );

        assert_eq!(
            fs::read(output.join("Documents/report.txt")).unwrap(),
            b"This is a test document\n"
        );

        println!("Recovered {} files", recovered.len());

        let _ = fs::remove_dir_all(&output);
    }

    #[test]
    fn creates_new_recovery_subdirectory() {
        let root = std::env::temp_dir().join(format!(
            "recuvax-create-directory-test-{}",
            std::process::id()
        ));

        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let result = create_recovery_subdirectory(&root, "Documents");

        assert!(result.is_ok());
        assert!(root.join("Documents").is_dir());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rejects_existing_recovery_subdirectory_without_modifying_contents() {
        let root = std::env::temp_dir().join(format!(
            "recuvax-existing-directory-test-{}",
            std::process::id()
        ));

        let _ = fs::remove_dir_all(&root);

        let existing_dir = root.join("Documents");
        fs::create_dir_all(&existing_dir).unwrap();

        let existing_file = existing_dir.join("important.txt");
        fs::write(&existing_file, b"Do not overwrite this file").unwrap();

        let result = create_recovery_subdirectory(&root, "Documents");

        assert!(result.is_err());
        assert_eq!(
            fs::read(&existing_file).unwrap(),
            b"Do not overwrite this file"
        );

        fs::remove_dir_all(&root).unwrap();
    }
}
