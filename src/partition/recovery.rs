use anyhow::{Context, Result, bail};
use dialoguer::{Confirm, Select};
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::{Settings, load_settings};
use crate::disk::reader::{DiskImageReader, SECTOR_SIZE};
use crate::filesystem::{
    detector::FileSystem, directory::exfat::ExFatClusterReader,
    directory::fat32::Fat32ClusterReader, metadata,
    recovery::recover_directory_with_method as recover_fat32_directory,
    recovery_exfat::recover_directory_with_method as recover_exfat_directory,
};
use crate::recovery::{RecoveryMethod, write_report as write_recovery_report};

use super::report::{
    CandidateConfidence, PartitionCandidateReport, PartitionOverlap, PartitionRecoveryReport,
};

const CHUNK_SIZE: usize = 1024 * 1024;
const SCAN_OVERLAP: usize = 2048;

#[derive(Debug, Clone)]
struct PartitionCandidate {
    start_lba: u64,
    filesystem: FileSystem,
    size_bytes: Option<u64>,
    backup_lba: Option<u64>,
    validation: &'static str,
    apfs_uuid: Option<[u8; 16]>,
    apfs_xid: Option<u64>,
}

fn detect_candidate(data: &[u8]) -> Option<FileSystem> {
    if data.len() < 2048 {
        return None;
    }

    if data.get(32..36) == Some(b"NXSB") {
        return Some(FileSystem::Apfs);
    }

    if data.get(3..11) == Some(b"NTFS    ") {
        return Some(FileSystem::Ntfs);
    }

    if data.get(3..11) == Some(b"EXFAT   ") {
        return Some(FileSystem::ExFat);
    }

    if data.get(1080..1082) == Some(&[0x53, 0xEF]) {
        return Some(FileSystem::Ext4);
    }

    if data.get(510..512) == Some(&[0x55, 0xAA]) && data.get(82..90) == Some(b"FAT32   ") {
        return Some(FileSystem::Fat32);
    }

    None
}

fn validate_candidate(
    reader: &mut DiskImageReader,
    start_lba: u64,
    filesystem: FileSystem,
) -> Result<PartitionCandidate> {
    let start_offset = start_lba
        .checked_mul(SECTOR_SIZE)
        .context("Partition offset overflow")?;

    let available_bytes = reader
        .size()
        .checked_sub(start_offset)
        .context("Partition starts outside image boundaries")?;

    match filesystem {
        FileSystem::Fat32 => {
            let info = metadata::fat32::read(reader, start_lba, available_bytes)?;

            Ok(PartitionCandidate {
                start_lba,
                filesystem,
                size_bytes: Some(info.volume_size_bytes),
                backup_lba: None,
                validation: "VALIDATED - FAT32 metadata",
                apfs_uuid: None,
                apfs_xid: None,
            })
        }

        FileSystem::Ntfs => {
            let info = metadata::ntfs::read(reader, start_lba, available_bytes)?;

            let volume_sectors_512 = info
                .volume_size_bytes
                .checked_div(SECTOR_SIZE)
                .context("NTFS volume sector calculation failed")?;

            let backup_lba = start_lba
                .checked_add(volume_sectors_512)
                .and_then(|value| value.checked_sub(1))
                .filter(|lba| {
                    lba.checked_mul(SECTOR_SIZE)
                        .is_some_and(|offset| offset < reader.size())
                });

            Ok(PartitionCandidate {
                start_lba,
                filesystem,
                size_bytes: Some(info.volume_size_bytes),
                backup_lba,
                validation: "UNVERIFIED - NTFS geometry validated",
                apfs_uuid: None,
                apfs_xid: None,
            })
        }

        FileSystem::ExFat => {
            let info = metadata::exfat::read(reader, start_lba, available_bytes)?;

            let backup_offset_sectors = (12u64)
                .checked_mul(u64::from(info.bytes_per_sector))
                .and_then(|bytes| bytes.checked_div(SECTOR_SIZE));

            let backup_lba =
                backup_offset_sectors.and_then(|sectors| start_lba.checked_add(sectors));

            Ok(PartitionCandidate {
                start_lba,
                filesystem,
                size_bytes: Some(info.volume_size_bytes),
                backup_lba,
                validation: if info.backup_boot_region_valid {
                    "VALIDATED - exFAT main and backup boot regions"
                } else {
                    "UNVERIFIED - exFAT main boot region only"
                },
                apfs_uuid: None,
                apfs_xid: None,
            })
        }

        FileSystem::Apfs => {
            let info = metadata::apfs::ApfsMetadata::read(reader, start_lba)?;

            Ok(PartitionCandidate {
                start_lba,
                filesystem,
                size_bytes: Some(info.volume_size_bytes),
                backup_lba: None,
                validation: "VALIDATED - APFS NXSB metadata and checksum",
                apfs_uuid: Some(info.uuid),
                apfs_xid: Some(info.xid),
            })
        }

        _ => Ok(PartitionCandidate {
            start_lba,
            filesystem,
            size_bytes: None,
            backup_lba: None,
            validation: "UNVERIFIED - filesystem signature only",
            apfs_uuid: None,
            apfs_xid: None,
        }),
    }
}

fn insert_candidate(candidates: &mut Vec<PartitionCandidate>, candidate: PartitionCandidate) {
    if let Some(uuid) = candidate.apfs_uuid {
        if let Some(existing) = candidates
            .iter_mut()
            .find(|item| item.filesystem == FileSystem::Apfs && item.apfs_uuid == Some(uuid))
        {
            if let Some(xid) = candidate.apfs_xid {
                existing.apfs_xid = Some(existing.apfs_xid.unwrap_or(0).max(xid));
            }

            return;
        }
    }

    candidates.push(candidate);
}

fn is_inside_existing_volume(candidates: &[PartitionCandidate], absolute_offset: u64) -> bool {
    candidates.iter().any(|candidate| {
        let Some(size_bytes) = candidate.size_bytes else {
            return false;
        };

        let Some(start_offset) = candidate.start_lba.checked_mul(SECTOR_SIZE) else {
            return false;
        };

        let Some(end_offset) = start_offset.checked_add(size_bytes) else {
            return false;
        };

        absolute_offset >= start_offset && absolute_offset < end_offset
    })
}

fn scan_image(path: &str) -> Result<Vec<PartitionCandidate>> {
    let mut reader = DiskImageReader::open(path)?;

    let image_size = reader.size();

    let mut candidates: Vec<PartitionCandidate> = Vec::new();

    let mut buffer = vec![0u8; CHUNK_SIZE + SCAN_OVERLAP];

    let mut offset = 0u64;

    while offset < image_size {
        let remaining = image_size - offset;

        let read_length = remaining.min(CHUNK_SIZE as u64) as usize;

        let mut read_size = read_length;

        if remaining > read_length as u64 {
            read_size += SCAN_OVERLAP.min(buffer.len() - read_size);
        }

        reader.read_into(offset, &mut buffer[..read_size])?;

        let scan_limit = read_length.saturating_sub(2048);

        for local_offset in (0..scan_limit).step_by(SECTOR_SIZE as usize) {
            let absolute_offset = offset + local_offset as u64;

            if absolute_offset % SECTOR_SIZE != 0 {
                continue;
            }

            let start_lba = absolute_offset / SECTOR_SIZE;

            let data = &buffer[local_offset..read_size];

            let inside_existing_volume = is_inside_existing_volume(&candidates, absolute_offset);

            let Some(filesystem) = detect_candidate(data) else {
                continue;
            };

            if inside_existing_volume && filesystem != FileSystem::Apfs {
                continue;
            }

            let is_backup = candidates
                .iter()
                .any(|candidate| candidate.backup_lba == Some(start_lba));

            if is_backup {
                continue;
            }

            if let Ok(candidate) = validate_candidate(&mut reader, start_lba, filesystem) {
                insert_candidate(&mut candidates, candidate);
            }
        }

        if remaining <= CHUNK_SIZE as u64 {
            break;
        }

        offset += read_length as u64;
    }

    Ok(candidates)
}

fn format_size(size: Option<u64>) -> String {
    match size {
        Some(bytes) => {
            let mib = bytes as f64 / (1024.0 * 1024.0);
            format!("{mib:.2} MiB")
        }
        None => "Unknown".to_string(),
    }
}

fn format_uuid(uuid: &[u8; 16]) -> String {
    let hex = uuid
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();

    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn classify_candidate(candidate: &PartitionCandidate) -> CandidateConfidence {
    match candidate.filesystem {
        FileSystem::Fat32 | FileSystem::Apfs => {
            if candidate.validation.starts_with("VALIDATED") {
                CandidateConfidence::Validated
            } else {
                CandidateConfidence::SignatureOnly
            }
        }
        FileSystem::ExFat => {
            if candidate.validation.starts_with("VALIDATED") {
                CandidateConfidence::Validated
            } else if candidate.validation == "UNVERIFIED - exFAT main boot region only" {
                CandidateConfidence::PartiallyValidated
            } else {
                CandidateConfidence::SignatureOnly
            }
        }
        FileSystem::Ntfs => {
            if candidate.validation == "UNVERIFIED - NTFS geometry validated" {
                CandidateConfidence::PartiallyValidated
            } else {
                CandidateConfidence::SignatureOnly
            }
        }
        _ => CandidateConfidence::SignatureOnly,
    }
}

fn candidate_end_lba(candidate: &PartitionCandidate) -> Option<u64> {
    let size = candidate.size_bytes?;

    if size == 0 {
        return None;
    }

    let sectors = size
        .checked_add(SECTOR_SIZE - 1)?
        .checked_div(SECTOR_SIZE)?;

    candidate.start_lba.checked_add(sectors.checked_sub(1)?)
}

fn detect_overlaps(candidates: &[PartitionCandidate]) -> (Vec<PartitionOverlap>, Vec<Vec<u64>>) {
    let mut overlaps = Vec::new();
    let mut candidate_overlaps = vec![Vec::new(); candidates.len()];

    for first in 0..candidates.len() {
        let Some(first_end) = candidate_end_lba(&candidates[first]) else {
            continue;
        };

        for second in (first + 1)..candidates.len() {
            let Some(second_end) = candidate_end_lba(&candidates[second]) else {
                continue;
            };

            let first_start = candidates[first].start_lba;
            let second_start = candidates[second].start_lba;

            let intersects = first_start <= second_end && second_start <= first_end;

            if intersects {
                overlaps.push(PartitionOverlap {
                    first_start_lba: first_start,
                    second_start_lba: second_start,
                });

                candidate_overlaps[first].push(second_start);
                candidate_overlaps[second].push(first_start);
            }
        }
    }

    (overlaps, candidate_overlaps)
}

fn build_candidate_reports(
    candidates: &[PartitionCandidate],
    candidate_overlaps: &[Vec<u64>],
) -> Vec<PartitionCandidateReport> {
    candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| PartitionCandidateReport {
            start_lba: candidate.start_lba,
            end_lba: candidate_end_lba(candidate),
            filesystem: candidate.filesystem.to_string(),
            size_bytes: candidate.size_bytes,
            confidence: classify_candidate(candidate),
            validation: candidate.validation.to_string(),
            overlaps: candidate_overlaps[index].clone(),
            apfs_uuid: candidate.apfs_uuid.as_ref().map(format_uuid),
            apfs_xid: candidate.apfs_xid,
        })
        .collect()
}

fn filesystem_recovery_name(filesystem: FileSystem) -> Option<&'static str> {
    match filesystem {
        FileSystem::Fat32 => Some("fat32"),
        FileSystem::ExFat => Some("exfat"),
        _ => None,
    }
}

fn is_execution_candidate(
    candidate: &PartitionCandidate,
    overlaps: &[u64],
    image_size: u64,
) -> bool {
    if !matches!(candidate.filesystem, FileSystem::Fat32 | FileSystem::ExFat) {
        return false;
    }

    if classify_candidate(candidate) != CandidateConfidence::Validated {
        return false;
    }

    if !overlaps.is_empty() {
        return false;
    }

    let Some(size) = candidate.size_bytes.filter(|size| *size > 0) else {
        return false;
    };

    let Some(start) = candidate.start_lba.checked_mul(SECTOR_SIZE) else {
        return false;
    };

    start.checked_add(size).is_some_and(|end| end <= image_size)
}

fn create_partition_output_dir(
    output_root: &Path,
    start_lba: u64,
    filesystem: FileSystem,
) -> Result<PathBuf> {
    let filesystem_name = filesystem_recovery_name(filesystem)
        .context("Unsupported filesystem for partition recovery")?;

    fs::create_dir_all(output_root).context("Failed to create partition recovery directory")?;

    let base_name = format!("partition-{filesystem_name}-{start_lba}");
    let mut sequence = 0u64;

    loop {
        let name = if sequence == 0 {
            base_name.clone()
        } else {
            format!("{base_name}-{sequence:03}")
        };

        let output = output_root.join(name);

        match fs::create_dir(&output) {
            Ok(()) => return Ok(output),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                sequence = sequence
                    .checked_add(1)
                    .context("Partition output directory sequence overflow")?;
            }
            Err(error) => {
                return Err(error).context("Failed to create partition output directory");
            }
        }
    }
}

fn revalidate_for_execution(
    reader: &mut DiskImageReader,
    candidate: &PartitionCandidate,
    image_size: u64,
) -> Result<PartitionCandidate> {
    if !matches!(candidate.filesystem, FileSystem::Fat32 | FileSystem::ExFat) {
        bail!("This filesystem does not have a recovery engine");
    }

    if classify_candidate(candidate) != CandidateConfidence::Validated {
        bail!("Only fully validated candidates can be executed");
    }

    let original_size = candidate
        .size_bytes
        .filter(|size| *size > 0)
        .context("Candidate has an unknown or zero partition size")?;

    let start_offset = candidate
        .start_lba
        .checked_mul(SECTOR_SIZE)
        .context("Partition start offset overflow")?;

    let end_offset = start_offset
        .checked_add(original_size)
        .context("Partition end offset overflow")?;

    if end_offset > image_size {
        bail!("Partition exceeds the source image boundary");
    }

    let current = validate_candidate(reader, candidate.start_lba, candidate.filesystem)
        .context("Partition metadata revalidation failed")?;

    if current.filesystem != candidate.filesystem {
        bail!("Filesystem changed since the initial scan");
    }

    if current.size_bytes != Some(original_size) {
        bail!("Partition size changed since the initial scan");
    }

    if classify_candidate(&current) != CandidateConfidence::Validated {
        bail!("Partition is no longer fully validated");
    }

    if candidate.filesystem == FileSystem::ExFat
        && current.validation != "VALIDATED - exFAT main and backup boot regions"
    {
        bail!("exFAT backup boot region is not valid");
    }

    Ok(current)
}

fn execute_partition_recovery(
    reader: &mut DiskImageReader,
    source_image: &str,
    candidate: &PartitionCandidate,
    image_size: u64,
    overlapping_start_lbas: &[u64],
) -> Result<()> {
    let settings = if candidate.filesystem == FileSystem::ExFat {
        Some(load_settings().context("Failed to load recovery settings")?)
    } else {
        None
    };

    execute_partition_recovery_with_options(
        reader,
        source_image,
        candidate,
        image_size,
        overlapping_start_lbas,
        Path::new("partition-recovered"),
        settings.as_ref(),
    )?;

    Ok(())
}

fn execute_partition_recovery_with_options(
    reader: &mut DiskImageReader,
    source_image: &str,
    candidate: &PartitionCandidate,
    image_size: u64,
    overlapping_start_lbas: &[u64],
    output_root: &Path,
    settings: Option<&Settings>,
) -> Result<PathBuf> {
    if !overlapping_start_lbas.is_empty() {
        bail!("Overlapping partition candidates cannot be recovered");
    }
    let validated = revalidate_for_execution(reader, candidate, image_size)?;

    let partition_size = validated
        .size_bytes
        .context("Validated partition size is missing")?;

    println!("\nStarting partition recovery...");

    let (output_dir, records) = match validated.filesystem {
        FileSystem::Fat32 => {
            let info = metadata::fat32::read(reader, validated.start_lba, partition_size)
                .context("Failed to read FAT32 metadata before recovery")?;

            let mut filesystem_reader =
                Fat32ClusterReader::new(reader, validated.start_lba, partition_size)
                    .context("Failed to initialize FAT32 reader")?;

            let output_dir = create_partition_output_dir(
                output_root,
                validated.start_lba,
                validated.filesystem,
            )?;

            println!("Output directory: {}", output_dir.display());

            let records = recover_fat32_directory(
                &mut filesystem_reader,
                info.root_cluster,
                &output_dir,
                source_image,
                RecoveryMethod::PartitionRecovery,
            )
            .context("FAT32 partition recovery failed")?;

            (output_dir, records)
        }

        FileSystem::ExFat => {
            let info = metadata::exfat::read(reader, validated.start_lba, partition_size)
                .context("Failed to read exFAT metadata before recovery")?;

            if !info.backup_boot_region_valid {
                bail!("exFAT backup boot region failed validation");
            }

            let settings = settings.context("Recovery settings are required for exFAT recovery")?;

            let mut filesystem_reader =
                ExFatClusterReader::new(reader, validated.start_lba, partition_size)
                    .context("Failed to initialize exFAT reader")?;

            filesystem_reader
                .load_allocation_bitmap()
                .context("Failed to load exFAT allocation bitmap")?;

            let output_dir = create_partition_output_dir(
                output_root,
                validated.start_lba,
                validated.filesystem,
            )?;

            println!("Output directory: {}", output_dir.display());

            let records = recover_exfat_directory(
                &mut filesystem_reader,
                info.root_cluster,
                false,
                &output_dir,
                source_image,
                settings,
                RecoveryMethod::PartitionRecovery,
            )
            .context("exFAT partition recovery failed")?;

            (output_dir, records)
        }

        _ => bail!("Unsupported filesystem for partition recovery"),
    };

    println!("\n=== PARTITION RECOVERY RESULT ===");
    println!("Recovered files: {}", records.len());

    let total_size = records
        .iter()
        .map(|record| record.size_bytes)
        .fold(0u64, u64::saturating_add);

    println!("Recovered size : {}", format_size(Some(total_size)));

    match write_recovery_report(&output_dir, &records) {
        Ok(report_path) => {
            println!("Recovery report: {}", report_path.display());
        }
        Err(error) => {
            eprintln!("WARNING: Failed to write recovery report: {error:#}");
            eprintln!("Recovered files remain in the output directory.");
        }
    }

    println!("Output directory: {}", output_dir.display());

    Ok(output_dir)
}

pub fn run(path: &str) -> Result<()> {
    println!("\n=== PARTITION RECOVERY ===");
    println!("Source image: {path}");
    println!("Mode: Read-only filesystem signature scanning");

    let mut reader = DiskImageReader::open(path)?;
    let image_size = reader.size();

    let candidates = scan_image(path)?;

    let (overlaps, candidate_overlaps) = detect_overlaps(&candidates);

    let candidate_reports = build_candidate_reports(&candidates, &candidate_overlaps);

    println!("\nCandidates found: {}", candidates.len());

    if candidates.is_empty() {
        println!("No supported filesystem candidates found.");
    }

    for (index, candidate) in candidates.iter().enumerate() {
        println!("\n#{}", index + 1);
        println!("Start LBA : {}", candidate.start_lba);
        println!("Filesystem: {}", candidate.filesystem);
        println!("Size      : {}", format_size(candidate.size_bytes));
        println!("Confidence: {:?}", classify_candidate(candidate));
        println!("Validation: {}", candidate.validation);

        if let Some(end_lba) = candidate_end_lba(candidate) {
            println!("End LBA   : {end_lba}");
        }

        if let Some(backup_lba) = candidate.backup_lba {
            println!("Backup LBA: {backup_lba}");
        }

        if let Some(uuid) = candidate.apfs_uuid {
            println!("APFS UUID : {}", format_uuid(&uuid));
        }

        if let Some(xid) = candidate.apfs_xid {
            println!("APFS XID  : {xid}");
        }

        if !candidate_overlaps[index].is_empty() {
            println!(
                "WARNING   : Overlaps with candidate(s) at LBA {:?}",
                candidate_overlaps[index]
            );
        }
    }

    let validated = candidate_reports
        .iter()
        .filter(|item| item.confidence == CandidateConfidence::Validated)
        .count();

    let partially_validated = candidate_reports
        .iter()
        .filter(|item| item.confidence == CandidateConfidence::PartiallyValidated)
        .count();

    let signature_only = candidate_reports
        .iter()
        .filter(|item| item.confidence == CandidateConfidence::SignatureOnly)
        .count();

    println!("\n=== SCAN SUMMARY ===");
    println!("Validated           : {validated}");
    println!("Partially validated : {partially_validated}");
    println!("Signature only      : {signature_only}");
    println!("Overlapping pairs   : {}", overlaps.len());

    let report = PartitionRecoveryReport::new(path, image_size, candidate_reports, overlaps);

    let report_path = super::report::write_report("partition-recovery-reports", &report)?;

    println!("\nJSON scan report: {}", report_path.display());

    let eligible: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter_map(|(index, candidate)| {
            is_execution_candidate(candidate, &candidate_overlaps[index], image_size)
                .then_some(index)
        })
        .collect();

    if eligible.is_empty() {
        println!("\nNo fully validated, non-overlapping FAT32/exFAT candidate is eligible.");
        println!("No partition recovery was executed.");
        println!("\nNote:");
        println!("- APFS, NTFS, and Ext4 remain scan-only.");
        println!("- Partially validated and overlapping candidates cannot be recovered.");
        println!("- The source image was opened read-only.");
        return Ok(());
    }

    println!("\n=== RECOVERABLE PARTITIONS ===");

    let labels: Vec<String> = eligible
        .iter()
        .map(|index| {
            let candidate = &candidates[*index];
            format!(
                "{} | Start LBA {} | {}",
                candidate.filesystem,
                candidate.start_lba,
                format_size(candidate.size_bytes),
            )
        })
        .collect();

    let selected = Select::new()
        .with_prompt("Select a partition to recover")
        .items(&labels)
        .default(0)
        .interact()?;

    let candidate = &candidates[eligible[selected]];

    println!("\n=== RECOVERY CONFIRMATION ===");
    println!("Source image : {path}");
    println!("Filesystem   : {}", candidate.filesystem);
    println!("Start LBA    : {}", candidate.start_lba);
    println!("Partition size: {}", format_size(candidate.size_bytes));
    println!("Method       : PartitionRecovery");

    let confirmed = Confirm::new()
        .with_prompt("Execute recovery into a new, non-overwriting output directory?")
        .default(false)
        .interact()?;

    if !confirmed {
        println!("Recovery cancelled. No partition files were recovered.");
        return Ok(());
    }

    execute_partition_recovery(
        &mut reader,
        path,
        candidate,
        image_size,
        &candidate_overlaps[eligible[selected]],
    )?;

    println!("\nPartition recovery completed.");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs::{self, OpenOptions};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temporary_image_path() -> String {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);

        std::env::temp_dir()
            .join(format!("recuva-x-partition-{id}.img"))
            .to_string_lossy()
            .to_string()
    }

    fn create_apfs_superblock(xid: u64, uuid: [u8; 16]) -> Vec<u8> {
        let mut block = vec![0u8; 4096];

        block[8..16].copy_from_slice(&1u64.to_le_bytes());
        block[16..24].copy_from_slice(&xid.to_le_bytes());
        block[24..28].copy_from_slice(&0x8000_0001u32.to_le_bytes());
        block[32..36].copy_from_slice(b"NXSB");
        block[36..40].copy_from_slice(&4096u32.to_le_bytes());
        block[40..48].copy_from_slice(&512u64.to_le_bytes());
        block[72..88].copy_from_slice(&uuid);

        let checksum = metadata::apfs::fletcher64(&block).unwrap();

        block[0..8].copy_from_slice(&checksum.to_le_bytes());

        block
    }

    fn create_apfs_image(start_lba: u64, xid: u64) -> String {
        let path = temporary_image_path();

        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .read(true)
            .open(&path)
            .unwrap();

        file.set_len(4 * 1024 * 1024).unwrap();

        let uuid = [
            0x29, 0xae, 0x82, 0xbe, 0x2f, 0x8e, 0x49, 0x84, 0xb9, 0x1f, 0x18, 0x69, 0x0e, 0xe5,
            0x18, 0xc3,
        ];

        let block = create_apfs_superblock(xid, uuid);

        file.seek(SeekFrom::Start(start_lba * SECTOR_SIZE)).unwrap();

        file.write_all(&block).unwrap();
        file.flush().unwrap();

        path
    }

    #[test]
    fn scan_finds_valid_apfs_superblock() {
        let path = create_apfs_image(2048, 5);

        let candidates = scan_image(&path).unwrap();

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].filesystem, FileSystem::Apfs);
        assert_eq!(candidates[0].start_lba, 2048);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn scan_rejects_invalid_apfs_checksum() {
        let path = create_apfs_image(2048, 5);

        let mut file = OpenOptions::new().write(true).open(&path).unwrap();

        file.seek(SeekFrom::Start(2048 * SECTOR_SIZE + 100))
            .unwrap();

        file.write_all(&[0xFF]).unwrap();
        file.flush().unwrap();

        let candidates = scan_image(&path).unwrap();

        assert!(candidates.is_empty());

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn scan_deduplicates_apfs_superblocks_by_uuid() {
        let path = create_apfs_image(2048, 5);

        let uuid = [
            0x29, 0xae, 0x82, 0xbe, 0x2f, 0x8e, 0x49, 0x84, 0xb9, 0x1f, 0x18, 0x69, 0x0e, 0xe5,
            0x18, 0xc3,
        ];

        let second_block = create_apfs_superblock(7, uuid);

        let mut file = OpenOptions::new().write(true).open(&path).unwrap();

        file.seek(SeekFrom::Start(2064 * SECTOR_SIZE)).unwrap();

        file.write_all(&second_block).unwrap();
        file.flush().unwrap();

        let candidates = scan_image(&path).unwrap();

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].start_lba, 2048);
        assert_eq!(candidates[0].apfs_xid, Some(7));

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn scan_returns_empty_for_image_without_filesystem() {
        let path = temporary_image_path();

        fs::write(&path, vec![0u8; 1024 * 1024]).unwrap();

        let candidates = scan_image(&path).unwrap();

        assert!(candidates.is_empty());

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn scan_does_not_modify_source_image() {
        let path = create_apfs_image(2048, 5);

        let before = fs::read(&path).unwrap();

        let _ = scan_image(&path).unwrap();

        let after = fs::read(&path).unwrap();

        assert_eq!(before, after);

        fs::remove_file(path).unwrap();
    }

    fn test_candidate(
        start_lba: u64,
        size_bytes: Option<u64>,
        filesystem: FileSystem,
        validation: &'static str,
    ) -> PartitionCandidate {
        PartitionCandidate {
            start_lba,
            filesystem,
            size_bytes,
            backup_lba: None,
            validation,
            apfs_uuid: None,
            apfs_xid: None,
        }
    }

    #[test]
    fn classifies_candidates_by_validation_level() {
        let fat32 = test_candidate(
            2048,
            Some(1024 * 1024),
            FileSystem::Fat32,
            "VALIDATED - FAT32 metadata",
        );

        let exfat_valid = test_candidate(
            4096,
            Some(1024 * 1024),
            FileSystem::ExFat,
            "VALIDATED - exFAT main and backup boot regions",
        );

        let exfat_partial = test_candidate(
            6144,
            Some(1024 * 1024),
            FileSystem::ExFat,
            "UNVERIFIED - exFAT main boot region only",
        );

        let ntfs = test_candidate(
            8192,
            Some(1024 * 1024),
            FileSystem::Ntfs,
            "UNVERIFIED - NTFS geometry validated",
        );

        let ext4 = test_candidate(
            10240,
            None,
            FileSystem::Ext4,
            "UNVERIFIED - filesystem signature only",
        );

        let apfs = test_candidate(
            12288,
            Some(1024 * 1024),
            FileSystem::Apfs,
            "VALIDATED - APFS NXSB metadata and checksum",
        );

        let fat32_unverified = test_candidate(
            14336,
            Some(1024 * 1024),
            FileSystem::Fat32,
            "UNVERIFIED - filesystem signature only",
        );

        let apfs_unverified = test_candidate(
            16384,
            Some(1024 * 1024),
            FileSystem::Apfs,
            "UNVERIFIED - filesystem signature only",
        );

        assert_eq!(classify_candidate(&apfs), CandidateConfidence::Validated);

        assert_eq!(
            classify_candidate(&fat32_unverified),
            CandidateConfidence::SignatureOnly
        );

        assert_eq!(
            classify_candidate(&apfs_unverified),
            CandidateConfidence::SignatureOnly
        );

        assert_eq!(classify_candidate(&fat32), CandidateConfidence::Validated);
        assert_eq!(
            classify_candidate(&exfat_valid),
            CandidateConfidence::Validated
        );
        assert_eq!(
            classify_candidate(&exfat_partial),
            CandidateConfidence::PartiallyValidated
        );
        assert_eq!(
            classify_candidate(&ntfs),
            CandidateConfidence::PartiallyValidated
        );
        assert_eq!(
            classify_candidate(&ext4),
            CandidateConfidence::SignatureOnly
        );
    }

    #[test]
    fn rejects_partially_validated_candidate_for_execution() {
        let path = temporary_image_path();
        fs::write(&path, vec![0u8; 4 * 1024 * 1024]).unwrap();

        let mut reader = DiskImageReader::open(&path).unwrap();
        let image_size = reader.size();

        let candidates = [
            test_candidate(
                2048,
                Some(1024 * 1024),
                FileSystem::ExFat,
                "UNVERIFIED - exFAT main boot region only",
            ),
            test_candidate(
                2048,
                Some(1024 * 1024),
                FileSystem::Fat32,
                "UNVERIFIED - filesystem signature only",
            ),
        ];

        for candidate in &candidates {
            assert!(revalidate_for_execution(&mut reader, candidate, image_size).is_err());
        }

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn calculates_candidate_end_lba() {
        let candidate = test_candidate(2048, Some(1024), FileSystem::Fat32, "Test");

        assert_eq!(candidate_end_lba(&candidate), Some(2049));
    }

    #[test]
    fn calculates_end_lba_for_partial_sector() {
        let candidate = test_candidate(2048, Some(513), FileSystem::Fat32, "Test");

        assert_eq!(candidate_end_lba(&candidate), Some(2049));
    }

    #[test]
    fn rejects_end_lba_for_zero_or_unknown_size() {
        let zero = test_candidate(2048, Some(0), FileSystem::Ext4, "Test");

        let unknown = test_candidate(2048, None, FileSystem::Ext4, "Test");

        assert_eq!(candidate_end_lba(&zero), None);
        assert_eq!(candidate_end_lba(&unknown), None);
    }

    #[test]
    fn detects_overlapping_candidates() {
        let candidates = vec![
            test_candidate(100, Some(1024), FileSystem::Fat32, "Test"),
            test_candidate(101, Some(1024), FileSystem::Ntfs, "Test"),
        ];

        let (overlaps, candidate_overlaps) = detect_overlaps(&candidates);

        assert_eq!(overlaps.len(), 1);
        assert_eq!(overlaps[0].first_start_lba, 100);
        assert_eq!(overlaps[0].second_start_lba, 101);

        assert_eq!(candidate_overlaps[0], vec![101]);
        assert_eq!(candidate_overlaps[1], vec![100]);
    }

    #[test]
    fn does_not_detect_overlap_for_adjacent_candidates() {
        let candidates = vec![
            test_candidate(100, Some(512), FileSystem::Fat32, "Test"),
            test_candidate(101, Some(512), FileSystem::Ntfs, "Test"),
        ];

        let (overlaps, _) = detect_overlaps(&candidates);

        assert!(overlaps.is_empty());
    }

    #[test]
    fn ignores_candidates_with_unknown_size_during_overlap_detection() {
        let candidates = vec![
            test_candidate(100, None, FileSystem::Ext4, "Test"),
            test_candidate(100, Some(4096), FileSystem::Fat32, "Test"),
        ];

        let (overlaps, candidate_overlaps) = detect_overlaps(&candidates);

        assert!(overlaps.is_empty());
        assert!(candidate_overlaps.iter().all(Vec::is_empty));
    }

    #[test]
    fn execution_candidate_requires_validated_supported_partition() {
        let image_size = 4 * 1024 * 1024;

        let valid_fat32 = test_candidate(
            2048,
            Some(1024 * 1024),
            FileSystem::Fat32,
            "VALIDATED - FAT32 metadata",
        );

        let valid_exfat = test_candidate(
            4096,
            Some(1024 * 1024),
            FileSystem::ExFat,
            "VALIDATED - exFAT main and backup boot regions",
        );

        let partial_exfat = test_candidate(
            2048,
            Some(1024 * 1024),
            FileSystem::ExFat,
            "UNVERIFIED - exFAT main boot region only",
        );

        let signature_only = test_candidate(
            2048,
            Some(1024 * 1024),
            FileSystem::Fat32,
            "UNVERIFIED - filesystem signature only",
        );

        let unknown_size =
            test_candidate(2048, None, FileSystem::Fat32, "VALIDATED - FAT32 metadata");

        let zero_size = test_candidate(
            2048,
            Some(0),
            FileSystem::Fat32,
            "VALIDATED - FAT32 metadata",
        );

        let unsupported = test_candidate(
            2048,
            Some(1024 * 1024),
            FileSystem::Ntfs,
            "VALIDATED - NTFS metadata",
        );

        let outside_image = test_candidate(
            8192,
            Some(1024 * 1024),
            FileSystem::Fat32,
            "VALIDATED - FAT32 metadata",
        );

        assert!(is_execution_candidate(&valid_fat32, &[], image_size));
        assert!(is_execution_candidate(&valid_exfat, &[], image_size));

        for candidate in [
            &partial_exfat,
            &signature_only,
            &unknown_size,
            &zero_size,
            &unsupported,
            &outside_image,
        ] {
            assert!(!is_execution_candidate(candidate, &[], image_size));
        }

        assert!(!is_execution_candidate(
            &valid_fat32,
            &[valid_fat32.start_lba],
            image_size
        ));
    }

    const E2E_PARTITION_LBA: u64 = 2;
    const E2E_SECTOR_SIZE: usize = 512;
    const E2E_FAT32_PARTITION_SIZE: usize = 1024 * 1024;

    fn e2e_output_root(image_path: &str) -> PathBuf {
        PathBuf::from(format!("{image_path}.output"))
    }

    fn write_fat32_entry(image: &mut [u8], cluster: u32, value: u32) {
        let partition_offset = (E2E_PARTITION_LBA as usize) * E2E_SECTOR_SIZE;
        let entry_offset = (cluster * 4) as usize;

        // First FAT copy.
        let first_fat = partition_offset + 32 * E2E_SECTOR_SIZE;
        image[first_fat + entry_offset..first_fat + entry_offset + 4]
            .copy_from_slice(&value.to_le_bytes());

        // Second FAT copy.
        let second_fat = partition_offset + 36 * E2E_SECTOR_SIZE;
        image[second_fat + entry_offset..second_fat + entry_offset + 4]
            .copy_from_slice(&value.to_le_bytes());
    }

    fn e2e_fat32_cluster_offset(cluster: u32) -> usize {
        let partition_offset = (E2E_PARTITION_LBA as usize) * E2E_SECTOR_SIZE;
        let data_sector = 40 + (cluster - 2) as usize * 8;

        partition_offset + data_sector * E2E_SECTOR_SIZE
    }

    fn write_fat32_directory_entry(
        directory: &mut [u8],
        index: usize,
        name: &[u8; 11],
        attributes: u8,
        first_cluster: u32,
        size: u32,
    ) {
        let offset = index * 32;
        let entry = &mut directory[offset..offset + 32];

        entry.fill(0);
        entry[0..11].copy_from_slice(name);
        entry[11] = attributes;
        entry[20..22].copy_from_slice(&((first_cluster >> 16) as u16).to_le_bytes());
        entry[26..28].copy_from_slice(&(first_cluster as u16).to_le_bytes());
        entry[28..32].copy_from_slice(&size.to_le_bytes());
    }

    fn create_e2e_fat32_image() -> (String, Vec<u8>, Vec<u8>) {
        let path = temporary_image_path();

        let partition_offset = (E2E_PARTITION_LBA as usize) * E2E_SECTOR_SIZE;
        let mut image = vec![0u8; partition_offset + E2E_FAT32_PARTITION_SIZE + 4096];

        let boot = &mut image[partition_offset..partition_offset + 512];

        boot[11..13].copy_from_slice(&512u16.to_le_bytes());
        boot[13] = 8;
        boot[14..16].copy_from_slice(&32u16.to_le_bytes());
        boot[16] = 2;
        boot[17..19].copy_from_slice(&0u16.to_le_bytes());
        boot[19..21].copy_from_slice(&0u16.to_le_bytes());
        boot[22..24].copy_from_slice(&0u16.to_le_bytes());
        boot[32..36].copy_from_slice(&2048u32.to_le_bytes());
        boot[36..40].copy_from_slice(&4u32.to_le_bytes());
        boot[44..48].copy_from_slice(&2u32.to_le_bytes());
        boot[82..90].copy_from_slice(b"FAT32   ");
        boot[510..512].copy_from_slice(&[0x55, 0xAA]);

        const EOC: u32 = 0x0FFF_FFFF;

        for cluster in [2, 4, 5] {
            write_fat32_entry(&mut image, cluster, EOC);
        }

        // Root directory: DOCS/
        let root_offset = e2e_fat32_cluster_offset(2);

        write_fat32_directory_entry(
            &mut image[root_offset..root_offset + 4096],
            0,
            b"DOCS       ",
            0x10,
            4,
            0,
        );

        // DOCS directory: HELLO.TXT
        let docs_offset = e2e_fat32_cluster_offset(4);
        let expected = b"partition recovery e2e\n";

        write_fat32_directory_entry(
            &mut image[docs_offset..docs_offset + 4096],
            0,
            b"HELLO   TXT",
            0x20,
            5,
            expected.len() as u32,
        );

        // File data.
        let file_offset = e2e_fat32_cluster_offset(5);
        image[file_offset..file_offset + expected.len()].copy_from_slice(expected);

        (path, image, expected.to_vec())
    }

    fn write_exfat_entry_set(
        directory: &mut [u8],
        offset: usize,
        name: &str,
        attributes: u16,
        first_cluster: u32,
        data_length: u64,
    ) -> usize {
        let name_units: Vec<u16> = name.encode_utf16().collect();
        let filename_entries = name_units.len().div_ceil(15);
        let secondary_count = 1 + filename_entries;
        let total_length = (1 + secondary_count) * 32;

        let set = &mut directory[offset..offset + total_length];
        set.fill(0);

        // File directory entry.
        set[0] = 0x85;
        set[1] = secondary_count as u8;
        set[4..6].copy_from_slice(&attributes.to_le_bytes());

        // Stream extension.
        let stream = &mut set[32..64];
        stream[0] = 0xC0;
        stream[1] = 0x02; // NoFatChain = false.
        stream[3] = name_units.len() as u8;
        stream[8..16].copy_from_slice(&data_length.to_le_bytes());
        stream[20..24].copy_from_slice(&first_cluster.to_le_bytes());
        stream[24..32].copy_from_slice(&data_length.to_le_bytes());

        // Filename entries.
        for entry_index in 0..filename_entries {
            let entry_offset = 64 + entry_index * 32;
            let entry = &mut set[entry_offset..entry_offset + 32];

            entry[0] = 0xC1;

            for character_index in 0..15 {
                let name_index = entry_index * 15 + character_index;

                if let Some(unit) = name_units.get(name_index) {
                    let position = 2 + character_index * 2;
                    entry[position..position + 2].copy_from_slice(&unit.to_le_bytes());
                }
            }
        }

        // Entry-set checksum excludes checksum bytes 2 and 3.
        let mut checksum = 0u16;

        for (index, byte) in set.iter().enumerate() {
            if index == 2 || index == 3 {
                continue;
            }

            checksum = checksum.rotate_right(1).wrapping_add(u16::from(*byte));
        }

        set[2..4].copy_from_slice(&checksum.to_le_bytes());

        total_length
    }

    fn create_e2e_exfat_boot_region() -> Vec<u8> {
        let mut region = vec![0u8; 12 * E2E_SECTOR_SIZE];

        region[3..11].copy_from_slice(b"EXFAT   ");
        region[510..512].copy_from_slice(&[0x55, 0xAA]);

        region[72..80].copy_from_slice(&72u64.to_le_bytes());
        region[80..84].copy_from_slice(&24u32.to_le_bytes());
        region[84..88].copy_from_slice(&1u32.to_le_bytes());
        region[88..92].copy_from_slice(&25u32.to_le_bytes());
        region[92..96].copy_from_slice(&8u32.to_le_bytes());
        region[96..100].copy_from_slice(&2u32.to_le_bytes());

        region[108] = 9; // BytesPerSectorShift = 512.
        region[109] = 0; // SectorsPerClusterShift = 0.
        region[110] = 1; // NumberOfFats.

        let mut checksum = 0u32;

        for (index, byte) in region[..11 * E2E_SECTOR_SIZE].iter().enumerate() {
            if index == 106 || index == 107 || index == 112 {
                continue;
            }

            checksum = checksum.rotate_right(1).wrapping_add(u32::from(*byte));
        }

        let checksum_sector = 11 * E2E_SECTOR_SIZE;

        for chunk in region[checksum_sector..].chunks_exact_mut(4) {
            chunk.copy_from_slice(&checksum.to_le_bytes());
        }

        region
    }

    fn create_e2e_exfat_image() -> (String, Vec<u8>, Vec<u8>) {
        let path = temporary_image_path();

        // Keep the raw image larger than the scanner's minimum scan window.
        let mut image = vec![0u8; 1024 * 1024 + 4096];

        let partition_offset = (E2E_PARTITION_LBA as usize) * E2E_SECTOR_SIZE;
        let boot_region = create_e2e_exfat_boot_region();

        // Main and backup boot regions.
        image[partition_offset..partition_offset + boot_region.len()].copy_from_slice(&boot_region);

        let backup_offset = partition_offset + 12 * E2E_SECTOR_SIZE;
        image[backup_offset..backup_offset + boot_region.len()].copy_from_slice(&boot_region);

        // FAT: clusters 2, 3 and 4 are allocated and terminated.
        let fat_offset = partition_offset + 24 * E2E_SECTOR_SIZE;

        for cluster in [2u32, 3, 4] {
            let offset = fat_offset + cluster as usize * 4;

            image[offset..offset + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        }

        let cluster_offset =
            |cluster: u32| partition_offset + (25 + (cluster - 2) as usize) * E2E_SECTOR_SIZE;

        // Root directory cluster 2.
        let root_offset = cluster_offset(2);

        // Allocation bitmap entry.
        let bitmap_entry = &mut image[root_offset..root_offset + 32];
        bitmap_entry[0] = 0x81;
        bitmap_entry[1] = 0;
        bitmap_entry[20..24].copy_from_slice(&3u32.to_le_bytes());
        bitmap_entry[24..32].copy_from_slice(&1u64.to_le_bytes());

        // hello.txt in the root directory.
        let expected = b"HELLO";
        let entry_length = write_exfat_entry_set(
            &mut image[root_offset..root_offset + 512],
            32,
            "hello.txt",
            0x20,
            4,
            expected.len() as u64,
        );

        assert!(entry_length > 0);

        // Allocation bitmap: clusters 2, 3 and 4 are allocated.
        let bitmap_offset = cluster_offset(3);
        image[bitmap_offset] = 0b0000_0111;

        // File content in cluster 4.
        let file_offset = cluster_offset(4);
        image[file_offset..file_offset + expected.len()].copy_from_slice(expected);

        (path, image, expected.to_vec())
    }

    fn assert_partition_recovery_method(output_dir: &Path) {
        let report = fs::read_dir(output_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .expect("Recovery report JSON should exist");

        let contents = fs::read_to_string(report).unwrap();

        assert!(
            contents.contains("partition_recovery"),
            "Recovery report should identify PartitionRecovery"
        );
    }

    #[test]
    fn e2e_fat32_partition_recovery_recovers_nested_file_without_modifying_source() {
        let (path, image, expected) = create_e2e_fat32_image();

        fs::write(&path, &image).unwrap();

        let original = fs::read(&path).unwrap();
        let output_root = e2e_output_root(&path);

        fs::create_dir_all(&output_root).unwrap();

        let mut reader = DiskImageReader::open(&path).unwrap();
        let image_size = reader.size();

        let candidates = scan_image(&path).unwrap();

        let candidate = candidates
            .iter()
            .find(|candidate| candidate.filesystem == FileSystem::Fat32)
            .expect("Scanner should discover the FAT32 partition");

        assert_eq!(candidate.start_lba, E2E_PARTITION_LBA);
        assert_eq!(
            classify_candidate(candidate),
            CandidateConfidence::Validated
        );

        assert!(is_execution_candidate(candidate, &[], image_size));

        let first_output = execute_partition_recovery_with_options(
            &mut reader,
            &path,
            candidate,
            image_size,
            &[],
            &output_root,
            None,
        )
        .unwrap();

        let recovered_file = first_output.join("DOCS").join("HELLO.TXT");

        assert_eq!(fs::read(&recovered_file).unwrap(), expected);

        assert_partition_recovery_method(&first_output);

        // A second execution must use a different output directory.
        let second_output = execute_partition_recovery_with_options(
            &mut reader,
            &path,
            candidate,
            image_size,
            &[],
            &output_root,
            None,
        )
        .unwrap();

        assert_ne!(first_output, second_output);

        // The first recovery must remain unchanged.
        assert_eq!(fs::read(&recovered_file).unwrap(), expected);

        drop(reader);

        assert_eq!(fs::read(&path).unwrap(), original);

        fs::remove_dir_all(output_root).unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn e2e_exfat_partition_recovery_recovers_file_without_modifying_source() {
        let (path, image, expected) = create_e2e_exfat_image();

        fs::write(&path, &image).unwrap();

        let original = fs::read(&path).unwrap();
        let output_root = e2e_output_root(&path);

        fs::create_dir_all(&output_root).unwrap();

        let mut reader = DiskImageReader::open(&path).unwrap();
        let image_size = reader.size();

        let candidates = scan_image(&path).unwrap();

        let candidate = candidates
            .iter()
            .find(|candidate| candidate.filesystem == FileSystem::ExFat)
            .expect("Scanner should discover the exFAT partition");

        assert_eq!(candidate.start_lba, E2E_PARTITION_LBA);
        assert_eq!(
            classify_candidate(candidate),
            CandidateConfidence::Validated
        );

        assert_eq!(
            candidate.validation,
            "VALIDATED - exFAT main and backup boot regions"
        );

        assert!(is_execution_candidate(candidate, &[], image_size));

        let settings = Settings::default();

        let first_output = execute_partition_recovery_with_options(
            &mut reader,
            &path,
            candidate,
            image_size,
            &[],
            &output_root,
            Some(&settings),
        )
        .unwrap();

        let recovered_file = first_output.join("hello.txt");

        assert_eq!(fs::read(&recovered_file).unwrap(), expected);

        assert_partition_recovery_method(&first_output);

        // Re-running must not overwrite the first recovery.
        let second_output = execute_partition_recovery_with_options(
            &mut reader,
            &path,
            candidate,
            image_size,
            &[],
            &output_root,
            Some(&settings),
        )
        .unwrap();

        assert_ne!(first_output, second_output);
        assert_eq!(fs::read(&recovered_file).unwrap(), expected);

        drop(reader);

        assert_eq!(fs::read(&path).unwrap(), original);

        fs::remove_dir_all(output_root).unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn e2e_rejects_overlapping_partition_without_creating_output() {
        let (path, image, _) = create_e2e_fat32_image();
        fs::write(&path, &image).unwrap();

        let output_root = e2e_output_root(&path);

        let mut reader = DiskImageReader::open(&path).unwrap();
        let image_size = reader.size();

        let candidates = scan_image(&path).unwrap();

        let candidate = candidates
            .iter()
            .find(|candidate| candidate.filesystem == FileSystem::Fat32)
            .expect("FAT32 candidate should exist")
            .clone();

        let mut overlapping = candidate.clone();
        overlapping.start_lba += 1;

        let (_, candidate_overlaps) = detect_overlaps(&[candidate.clone(), overlapping]);

        assert!(!candidate_overlaps[0].is_empty());

        let original = fs::read(&path).unwrap();

        let result = execute_partition_recovery_with_options(
            &mut reader,
            &path,
            &candidate,
            image_size,
            &candidate_overlaps[0],
            &output_root,
            None,
        );

        assert!(result.is_err());
        assert!(
            !output_root.exists(),
            "Rejected recovery must not create output directory"
        );
        assert_eq!(fs::read(&path).unwrap(), original);

        drop(reader);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn e2e_rejects_fat32_metadata_mutation_after_scan() {
        let (path, image, _) = create_e2e_fat32_image();
        fs::write(&path, &image).unwrap();

        let output_root = e2e_output_root(&path);

        let mut reader = DiskImageReader::open(&path).unwrap();
        let image_size = reader.size();

        let candidates = scan_image(&path).unwrap();

        let candidate = candidates
            .iter()
            .find(|candidate| candidate.filesystem == FileSystem::Fat32)
            .expect("FAT32 candidate should exist")
            .clone();

        let partition_offset = (E2E_PARTITION_LBA as usize) * E2E_SECTOR_SIZE;

        // Corrupt sectors-per-cluster after scanning.
        let mut file = OpenOptions::new().write(true).open(&path).unwrap();

        file.seek(SeekFrom::Start((partition_offset + 13) as u64))
            .unwrap();
        file.write_all(&[0]).unwrap();
        file.flush().unwrap();
        drop(file);

        let mutated_source = fs::read(&path).unwrap();

        let result = execute_partition_recovery_with_options(
            &mut reader,
            &path,
            &candidate,
            image_size,
            &[],
            &output_root,
            None,
        );

        assert!(result.is_err());
        assert!(
            !output_root.exists(),
            "Failed revalidation must not create output directory"
        );
        assert_eq!(fs::read(&path).unwrap(), mutated_source);

        drop(reader);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn e2e_rejects_exfat_backup_mutation_after_scan() {
        let (path, image, _) = create_e2e_exfat_image();
        fs::write(&path, &image).unwrap();

        let output_root = e2e_output_root(&path);

        let mut reader = DiskImageReader::open(&path).unwrap();
        let image_size = reader.size();

        let candidates = scan_image(&path).unwrap();

        let candidate = candidates
            .iter()
            .find(|candidate| candidate.filesystem == FileSystem::ExFat)
            .expect("exFAT candidate should exist")
            .clone();

        let partition_offset = (E2E_PARTITION_LBA as usize) * E2E_SECTOR_SIZE;

        // Corrupt the checksum sector in the backup boot region.
        let backup_checksum_offset = partition_offset + 23 * E2E_SECTOR_SIZE;

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();

        file.seek(SeekFrom::Start(backup_checksum_offset as u64))
            .unwrap();

        let mut checksum_byte = [0u8; 1];
        file.read_exact(&mut checksum_byte).unwrap();

        checksum_byte[0] ^= 0x01;

        file.seek(SeekFrom::Start(backup_checksum_offset as u64))
            .unwrap();
        file.write_all(&checksum_byte).unwrap();
        file.flush().unwrap();
        drop(file);

        let mutated_source = fs::read(&path).unwrap();

        let result = execute_partition_recovery_with_options(
            &mut reader,
            &path,
            &candidate,
            image_size,
            &[],
            &output_root,
            Some(&Settings::default()),
        );

        assert!(result.is_err());
        assert!(
            !output_root.exists(),
            "Failed revalidation must not create output directory"
        );
        assert_eq!(fs::read(&path).unwrap(), mutated_source);

        drop(reader);
        fs::remove_file(path).unwrap();
    }
}
