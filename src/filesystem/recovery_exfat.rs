use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::config::Settings;
use crate::filesystem::directory::exfat::{ExFatClusterReader, ExFatFileEntry};
use crate::recovery::{RecoveryMethod, RecoveryRecord};

const MAX_READER_FILE_SIZE: u64 = 64 * 1024 * 1024;

/// Validate an exFAT filename before using it as an output path.
pub fn validate_entry_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.chars().any(char::is_control)
    {
        bail!("Invalid filename in exFAT directory entry");
    }

    Ok(())
}

/// Return the effective maximum file size supported by both settings
/// and the current exFAT reader implementation.
fn effective_max_file_size(settings: &Settings) -> Result<u64> {
    let configured = u64::try_from(settings.max_file_size_bytes()?)
        .context("Configured maximum file size conversion failed")?;

    Ok(configured.min(MAX_READER_FILE_SIZE))
}

/// Recover one exFAT regular file without overwriting existing output.
pub fn recover_file(
    reader: &mut ExFatClusterReader<'_>,
    entry: &ExFatFileEntry,
    output_dir: impl AsRef<Path>,
    settings: &Settings,
) -> Result<PathBuf> {
    if entry.is_directory() {
        bail!("Cannot recover an exFAT directory as a regular file");
    }

    validate_entry_name(&entry.name)?;

    if entry.valid_data_length > entry.data_length {
        bail!("exFAT ValidDataLength exceeds DataLength");
    }

    let maximum_size = effective_max_file_size(settings)?;

    if entry.data_length > maximum_size {
        bail!(
            "File exceeds the supported recovery size limit: {} bytes (limit: {} bytes)",
            entry.data_length,
            maximum_size
        );
    }

    if entry.data_length > 0 && entry.first_cluster < 2 {
        bail!("Invalid first cluster for non-empty exFAT file");
    }

    let output_dir = output_dir.as_ref();

    fs::create_dir_all(output_dir).context("Failed to create exFAT recovery directory")?;

    let output_path = output_dir.join(&entry.name);

    // create_new ensures an existing file is never overwritten.
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&output_path)
        .context("Cannot create output file; it may already exist")?;

    let result = (|| -> Result<()> {
        if entry.data_length > 0 {
            let data = reader.read_file_data(
                entry.first_cluster,
                entry.valid_data_length,
                entry.data_length,
                entry.no_fat_chain,
            )?;

            if u64::try_from(data.len())? != entry.data_length {
                bail!("Recovered exFAT data length does not match DataLength");
            }

            output
                .write_all(&data)
                .context("Failed to write recovered exFAT file data")?;
        }

        output
            .flush()
            .context("Failed to flush recovered exFAT file")?;

        Ok(())
    })();

    if let Err(error) = result {
        drop(output);
        let _ = fs::remove_file(&output_path);
        return Err(error);
    }

    Ok(output_path)
}

/// Recover one exFAT file and return its metadata.
pub fn recover_file_with_metadata(
    reader: &mut ExFatClusterReader<'_>,
    entry: &ExFatFileEntry,
    output_dir: impl AsRef<Path>,
    source_image: impl AsRef<Path>,
    settings: &Settings,
) -> Result<RecoveryRecord> {
    let output_path = recover_file(reader, entry, output_dir, settings)?;

    let format = Path::new(&entry.name)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_uppercase)
        .filter(|extension| !extension.is_empty())
        .unwrap_or_else(|| "UNKNOWN".to_string());

    Ok(RecoveryRecord::new(
        output_path,
        source_image,
        format,
        entry.data_length,
        None,
        if entry.data_length > 0 {
            Some(entry.first_cluster)
        } else {
            None
        },
        RecoveryMethod::QuickRecovery,
    ))
}

/// Recover an exFAT directory and all nested files and directories.
pub fn recover_directory_with_metadata(
    reader: &mut ExFatClusterReader<'_>,
    start_cluster: u32,
    no_fat_chain: bool,
    output_dir: impl AsRef<Path>,
    source_image: impl AsRef<Path>,
    settings: &Settings,
) -> Result<Vec<RecoveryRecord>> {
    recover_directory_with_method(
        reader,
        start_cluster,
        no_fat_chain,
        output_dir,
        source_image,
        settings,
        RecoveryMethod::QuickRecovery,
    )
}

/// Recover an exFAT directory using the specified recovery method.
pub fn recover_directory_with_method(
    reader: &mut ExFatClusterReader<'_>,
    start_cluster: u32,
    no_fat_chain: bool,
    output_dir: impl AsRef<Path>,
    source_image: impl AsRef<Path>,
    settings: &Settings,
    method: RecoveryMethod,
) -> Result<Vec<RecoveryRecord>> {
    let output_dir = output_dir.as_ref();

    fs::create_dir_all(output_dir).context("Failed to create exFAT recovery directory")?;

    let mut visited = HashSet::new();
    let mut recovered_files = Vec::new();

    recover_directory_recursive(
        reader,
        start_cluster,
        no_fat_chain,
        output_dir,
        &mut visited,
        &mut recovered_files,
        source_image.as_ref(),
        settings,
        method,
    )?;

    Ok(recovered_files)
}

fn create_recovery_subdirectory(parent: &Path, name: &str) -> Result<PathBuf> {
    validate_entry_name(name)?;

    let output_path = parent.join(name);

    fs::create_dir(&output_path).with_context(|| {
        format!(
            "Cannot create recovery directory {}; it may already exist",
            output_path.display()
        )
    })?;

    Ok(output_path)
}

/// Create a dedicated recovery directory without overwriting existing data.
pub fn create_recovery_root(parent: &Path, name: &str) -> Result<PathBuf> {
    validate_entry_name(name)?;

    fs::create_dir_all(parent).context("Failed to create recovery output directory")?;

    create_recovery_subdirectory(parent, name)
}

fn recover_directory_recursive(
    reader: &mut ExFatClusterReader<'_>,
    start_cluster: u32,
    no_fat_chain: bool,
    output_dir: &Path,
    visited: &mut HashSet<u32>,
    recovered_files: &mut Vec<RecoveryRecord>,
    source_image: &Path,
    settings: &Settings,
    method: RecoveryMethod,
) -> Result<()> {
    if !visited.insert(start_cluster) {
        bail!("Circular exFAT directory reference detected at cluster {start_cluster}");
    }

    let directory_data = reader
        .read_directory(start_cluster, no_fat_chain)
        .context("Failed to read exFAT directory")?;

    let entries = ExFatClusterReader::parse_directory_entries(&directory_data)
        .context("Failed to parse exFAT directory entries")?;

    for entry in entries {
        validate_entry_name(&entry.name)?;

        if entry.is_directory() {
            if entry.first_cluster < 2 {
                bail!("Invalid directory cluster for {}", entry.name);
            }

            let child_output = create_recovery_subdirectory(output_dir, &entry.name)?;

            recover_directory_recursive(
                reader,
                entry.first_cluster,
                entry.no_fat_chain,
                &child_output,
                visited,
                recovered_files,
                source_image,
                settings,
                method,
            )?;
        } else {
            let output_path = recover_file(reader, &entry, output_dir, settings)?;

            let format = Path::new(&entry.name)
                .extension()
                .and_then(|extension| extension.to_str())
                .map(str::to_ascii_uppercase)
                .filter(|extension| !extension.is_empty())
                .unwrap_or_else(|| "UNKNOWN".to_string());

            recovered_files.push(RecoveryRecord::new(
                output_path,
                source_image,
                format,
                entry.data_length,
                None,
                if entry.data_length > 0 {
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

    use std::fs::OpenOptions;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    const SECTOR_SIZE: usize = 512;
    const PARTITION_LBA: usize = 2;
    const VOLUME_SECTORS: usize = 72;
    const FAT_SECTOR: usize = 24;
    const HEAP_SECTOR: usize = 25;
    const CLUSTER_COUNT: u32 = 8;

    const ENTRY_BITMAP: u8 = 0x81;
    const ENTRY_FILE: u8 = 0x85;
    const ENTRY_STREAM: u8 = 0xC0;
    const ENTRY_NAME: u8 = 0xC1;
    const ENTRY_SIZE: usize = 32;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestImage {
        path: PathBuf,
        bytes: Vec<u8>,
    }

    impl TestImage {
        fn create() -> Self {
            let mut bytes = vec![0u8; (PARTITION_LBA + VOLUME_SECTORS) * SECTOR_SIZE];

            let partition = PARTITION_LBA * SECTOR_SIZE;

            build_boot_region(&mut bytes, partition);
            build_boot_region(&mut bytes, partition + 12 * SECTOR_SIZE);

            for cluster in 2..=5 {
                set_fat(&mut bytes, cluster, 0xFFFF_FFFF);
            }

            // Root directory: active allocation bitmap entry.
            let root = cluster_offset(2);

            bytes[root] = ENTRY_BITMAP;
            bytes[root + 1] = 0;
            bytes[root + 20..root + 24].copy_from_slice(&3u32.to_le_bytes());
            bytes[root + 24..root + 32].copy_from_slice(&1u64.to_le_bytes());

            // Clusters 2, 3, 4, and 5 are allocated.
            bytes[cluster_offset(3)] = 0b0000_1111;

            // Default file contents.
            bytes[cluster_offset(4)..cluster_offset(4) + 5].copy_from_slice(b"HELLO");

            Self::write_image(bytes)
        }

        fn write_image(bytes: Vec<u8>) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);

            let path = std::env::temp_dir().join(format!(
                "recuvax-exfat-recovery-{}-{id}.img",
                std::process::id()
            ));

            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap();

            file.write_all(&bytes).unwrap();
            file.sync_all().unwrap();

            Self { path, bytes }
        }

        fn open_reader(&self) -> DiskImageReader {
            DiskImageReader::open(&self.path).unwrap()
        }
    }

    impl Drop for TestImage {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    fn cluster_offset(cluster: u32) -> usize {
        let index = (cluster - 2) as usize;

        PARTITION_LBA * SECTOR_SIZE + HEAP_SECTOR * SECTOR_SIZE + index * SECTOR_SIZE
    }

    fn set_fat(bytes: &mut [u8], cluster: u32, value: u32) {
        let offset = PARTITION_LBA * SECTOR_SIZE + FAT_SECTOR * SECTOR_SIZE + cluster as usize * 4;

        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn build_boot_region(bytes: &mut [u8], offset: usize) {
        let boot = &mut bytes[offset..offset + 12 * SECTOR_SIZE];

        boot[3..11].copy_from_slice(b"EXFAT   ");
        boot[510] = 0x55;
        boot[511] = 0xAA;

        boot[72..80].copy_from_slice(&(VOLUME_SECTORS as u64).to_le_bytes());
        boot[80..84].copy_from_slice(&(FAT_SECTOR as u32).to_le_bytes());
        boot[84..88].copy_from_slice(&1u32.to_le_bytes());
        boot[88..92].copy_from_slice(&(HEAP_SECTOR as u32).to_le_bytes());
        boot[92..96].copy_from_slice(&CLUSTER_COUNT.to_le_bytes());
        boot[96..100].copy_from_slice(&2u32.to_le_bytes());

        boot[106..108].copy_from_slice(&0u16.to_le_bytes());
        boot[108] = 9;
        boot[109] = 0;
        boot[110] = 1;

        let mut checksum = 0u32;

        for (index, byte) in boot[..11 * SECTOR_SIZE].iter().enumerate() {
            if matches!(index, 106 | 107 | 112) {
                continue;
            }

            checksum = checksum.rotate_right(1).wrapping_add(u32::from(*byte));
        }

        for chunk in boot[11 * SECTOR_SIZE..12 * SECTOR_SIZE].chunks_exact_mut(4) {
            chunk.copy_from_slice(&checksum.to_le_bytes());
        }
    }

    fn entry_set_checksum(set: &[u8]) -> u16 {
        let mut checksum = 0u16;

        for (index, byte) in set.iter().enumerate() {
            if index == 2 || index == 3 {
                continue;
            }

            checksum = checksum.rotate_right(1).wrapping_add(u16::from(*byte));
        }

        checksum
    }

    fn make_entry_set(
        name: &str,
        attributes: u16,
        first_cluster: u32,
        valid_data_length: u64,
        data_length: u64,
        no_fat_chain: bool,
    ) -> Vec<u8> {
        let encoded: Vec<u16> = name.encode_utf16().collect();

        assert!(!encoded.is_empty());
        assert!(encoded.len() <= 15);

        let mut set = vec![0u8; ENTRY_SIZE * 3];

        // File or directory entry.
        set[0] = ENTRY_FILE;
        set[1] = 2;
        set[4..6].copy_from_slice(&attributes.to_le_bytes());

        // Stream extension.
        let stream = ENTRY_SIZE;

        set[stream] = ENTRY_STREAM;
        set[stream + 1] = if no_fat_chain { 0x02 } else { 0x00 };
        set[stream + 3] = encoded.len() as u8;

        set[stream + 8..stream + 16].copy_from_slice(&valid_data_length.to_le_bytes());

        set[stream + 20..stream + 24].copy_from_slice(&first_cluster.to_le_bytes());

        set[stream + 24..stream + 32].copy_from_slice(&data_length.to_le_bytes());

        // File name entry.
        let name_entry = ENTRY_SIZE * 2;
        set[name_entry] = ENTRY_NAME;

        for (index, unit) in encoded.iter().enumerate() {
            let position = name_entry + 2 + index * 2;
            set[position..position + 2].copy_from_slice(&unit.to_le_bytes());
        }

        let checksum = entry_set_checksum(&set);
        set[2..4].copy_from_slice(&checksum.to_le_bytes());

        set
    }

    fn open_exfat<'a>(reader: &'a mut DiskImageReader) -> ExFatClusterReader<'a> {
        let mut exfat = ExFatClusterReader::new(
            reader,
            PARTITION_LBA as u64,
            (VOLUME_SECTORS * SECTOR_SIZE) as u64,
        )
        .unwrap();

        exfat.load_allocation_bitmap().unwrap();

        exfat
    }

    fn test_settings() -> Settings {
        Settings::default()
    }

    fn test_output_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "recuvax-{name}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn recovers_contiguous_file() {
        let image = TestImage::create();

        let mut bytes = image.bytes.clone();
        bytes[cluster_offset(4)..cluster_offset(4) + 5].copy_from_slice(b"HELLO");

        bytes[cluster_offset(5)] = b'B';

        fs::write(&image.path, &bytes).unwrap();

        let output = test_output_dir("exfat-contiguous");
        let mut disk = image.open_reader();
        let mut reader = open_exfat(&mut disk);

        let entry = ExFatFileEntry {
            name: "hello.txt".to_string(),
            attributes: 0x20,
            first_cluster: 4,
            valid_data_length: 513,
            data_length: 513,
            no_fat_chain: true,
        };

        let recovered = recover_file(&mut reader, &entry, &output, &test_settings()).unwrap();

        let data = fs::read(recovered).unwrap();

        assert_eq!(data.len(), 513);
        assert_eq!(&data[..5], b"HELLO");
        assert_eq!(data[512], b'B');

        fs::remove_dir_all(output).unwrap();
    }

    #[test]
    fn recovers_fat_linked_file() {
        let image = TestImage::create();

        let mut bytes = image.bytes.clone();

        set_fat(&mut bytes, 4, 5);

        bytes[cluster_offset(4)..cluster_offset(4) + 5].copy_from_slice(b"HELLO");

        bytes[cluster_offset(5)] = b'B';

        fs::write(&image.path, &bytes).unwrap();

        let output = test_output_dir("exfat-fat-linked");
        let mut disk = image.open_reader();
        let mut reader = open_exfat(&mut disk);

        let entry = ExFatFileEntry {
            name: "linked.txt".to_string(),
            attributes: 0x20,
            first_cluster: 4,
            valid_data_length: 513,
            data_length: 513,
            no_fat_chain: false,
        };

        let recovered = recover_file(&mut reader, &entry, &output, &test_settings()).unwrap();

        let data = fs::read(recovered).unwrap();

        assert_eq!(data.len(), 513);
        assert_eq!(&data[..5], b"HELLO");
        assert_eq!(data[512], b'B');

        fs::remove_dir_all(output).unwrap();
    }

    #[test]
    fn recovery_zero_fills_data_after_valid_data_length() {
        let image = TestImage::create();

        let output = test_output_dir("exfat-zero-fill");
        let mut disk = image.open_reader();
        let mut reader = open_exfat(&mut disk);

        let entry = ExFatFileEntry {
            name: "sparse.bin".to_string(),
            attributes: 0x20,
            first_cluster: 4,
            valid_data_length: 2,
            data_length: 5,
            no_fat_chain: false,
        };

        let recovered = recover_file(&mut reader, &entry, &output, &test_settings()).unwrap();

        assert_eq!(fs::read(recovered).unwrap(), b"HE\0\0\0");

        fs::remove_dir_all(output).unwrap();
    }

    #[test]
    fn refuses_to_overwrite_existing_file() {
        let image = TestImage::create();

        let output = test_output_dir("exfat-no-overwrite");
        fs::create_dir_all(&output).unwrap();

        let existing = output.join("hello.txt");
        fs::write(&existing, b"DO NOT OVERWRITE").unwrap();

        let mut disk = image.open_reader();
        let mut reader = open_exfat(&mut disk);

        let entry = ExFatFileEntry {
            name: "hello.txt".to_string(),
            attributes: 0x20,
            first_cluster: 4,
            valid_data_length: 5,
            data_length: 5,
            no_fat_chain: false,
        };

        assert!(recover_file(&mut reader, &entry, &output, &test_settings()).is_err());

        assert_eq!(fs::read(existing).unwrap(), b"DO NOT OVERWRITE");

        fs::remove_dir_all(output).unwrap();
    }

    #[test]
    fn rejects_file_exceeding_configured_size_limit() {
        let image = TestImage::create();

        let output = test_output_dir("exfat-size-limit");
        let mut disk = image.open_reader();
        let mut reader = open_exfat(&mut disk);

        let entry = ExFatFileEntry {
            name: "large.bin".to_string(),
            attributes: 0x20,
            first_cluster: 4,
            valid_data_length: 0,
            data_length: 2 * 1024 * 1024,
            no_fat_chain: false,
        };

        let settings = Settings {
            max_file_size_mb: 1,
            ..Settings::default()
        };

        let result = recover_file(&mut reader, &entry, &output, &settings);

        assert!(result.is_err());
        assert!(!output.join("large.bin").exists());

        let _ = fs::remove_dir_all(output);
    }

    #[test]
    fn recovers_nested_directory() {
        let image = TestImage::create();

        let mut bytes = image.bytes.clone();

        // Root directory contains Documents directory entry.
        let root = cluster_offset(2);

        let documents = make_entry_set(
            "Documents",
            0x10,
            4,
            SECTOR_SIZE as u64,
            SECTOR_SIZE as u64,
            false,
        );

        bytes[root + ENTRY_SIZE..root + ENTRY_SIZE + documents.len()].copy_from_slice(&documents);

        // Documents directory contains report.txt.
        let directory = cluster_offset(4);

        let report = make_entry_set("report.txt", 0x20, 5, 5, 5, false);

        bytes[directory..directory + report.len()].copy_from_slice(&report);

        // File contents.
        bytes[cluster_offset(5)..cluster_offset(5) + 5].copy_from_slice(b"HELLO");

        fs::write(&image.path, &bytes).unwrap();

        let output = test_output_dir("exfat-nested");
        let mut disk = image.open_reader();
        let mut reader = open_exfat(&mut disk);

        let records = recover_directory_with_metadata(
            &mut reader,
            2,
            false,
            &output,
            &image.path,
            &test_settings(),
        )
        .unwrap();

        assert_eq!(records.len(), 1);

        let recovered = output.join("Documents").join("report.txt");

        assert!(recovered.exists());
        assert_eq!(fs::read(recovered).unwrap(), b"HELLO");

        fs::remove_dir_all(output).unwrap();
    }

    #[test]
    fn recovery_does_not_modify_source_image() {
        let image = TestImage::create();
        let original = fs::read(&image.path).unwrap();

        let output = test_output_dir("exfat-source-unchanged");
        let mut disk = image.open_reader();
        let mut reader = open_exfat(&mut disk);

        let entry = ExFatFileEntry {
            name: "hello.txt".to_string(),
            attributes: 0x20,
            first_cluster: 4,
            valid_data_length: 5,
            data_length: 5,
            no_fat_chain: false,
        };

        recover_file(&mut reader, &entry, &output, &test_settings()).unwrap();

        drop(reader);
        drop(disk);

        let after = fs::read(&image.path).unwrap();

        assert_eq!(original, after);

        fs::remove_dir_all(output).unwrap();
    }

    #[test]
    fn recovery_metadata_contains_expected_values() {
        let image = TestImage::create();

        let output = test_output_dir("exfat-metadata");
        let mut disk = image.open_reader();
        let mut reader = open_exfat(&mut disk);

        let entry = ExFatFileEntry {
            name: "report.pdf".to_string(),
            attributes: 0x20,
            first_cluster: 4,
            valid_data_length: 5,
            data_length: 5,
            no_fat_chain: false,
        };

        let record =
            recover_file_with_metadata(&mut reader, &entry, &output, &image.path, &test_settings())
                .unwrap();

        assert_eq!(record.format, "PDF");
        assert_eq!(record.size_bytes, 5);
        assert_eq!(record.source_cluster, Some(4));
        assert_eq!(record.method, RecoveryMethod::QuickRecovery);

        fs::remove_dir_all(output).unwrap();
    }

    #[test]
    fn rejects_directory_as_regular_file() {
        let image = TestImage::create();

        let output = test_output_dir("exfat-reject-directory");
        let mut disk = image.open_reader();
        let mut reader = open_exfat(&mut disk);

        let entry = ExFatFileEntry {
            name: "Documents".to_string(),
            attributes: 0x10,
            first_cluster: 4,
            valid_data_length: 512,
            data_length: 512,
            no_fat_chain: false,
        };

        assert!(recover_file(&mut reader, &entry, &output, &test_settings()).is_err());

        assert!(!output.exists());
    }

    #[test]
    fn rejects_unsafe_entry_names() {
        let invalid_names = [
            "",
            ".",
            "..",
            "../outside.txt",
            "folder/file.txt",
            "folder\\file.txt",
            "invalid\nname.txt",
        ];

        for name in invalid_names {
            assert!(
                validate_entry_name(name).is_err(),
                "Expected filename to be rejected: {name:?}"
            );
        }
    }

    #[test]
    fn accepts_normal_entry_names() {
        let valid_names = [
            "report.txt",
            "Documents",
            "photo 2026.jpg",
            "laporan_final-v2.pdf",
        ];

        for name in valid_names {
            assert!(
                validate_entry_name(name).is_ok(),
                "Expected filename to be accepted: {name:?}"
            );
        }
    }

    #[test]
    fn creates_new_recovery_root_directory() {
        let parent = test_output_dir("exfat-recovery-root");
        let output = create_recovery_root(&parent, "Documents").unwrap();

        assert!(output.is_dir());

        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn refuses_existing_recovery_root_without_modifying_contents() {
        let parent = test_output_dir("exfat-existing-recovery-root");
        let existing = parent.join("Documents");

        fs::create_dir_all(&existing).unwrap();
        fs::write(existing.join("keep.txt"), b"KEEP THIS FILE").unwrap();

        assert!(create_recovery_root(&parent, "Documents").is_err());

        assert_eq!(
            fs::read(existing.join("keep.txt")).unwrap(),
            b"KEEP THIS FILE"
        );

        fs::remove_dir_all(parent).unwrap();
    }
}
