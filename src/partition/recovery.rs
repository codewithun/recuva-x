use anyhow::{Context, Result};

use crate::disk::reader::{DiskImageReader, SECTOR_SIZE};
use crate::filesystem::{detector::FileSystem, metadata};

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

pub fn run(path: &str) -> Result<()> {
    println!("\n=== PARTITION RECOVERY ===");
    println!("Source image: {path}");
    println!("Mode: Read-only filesystem signature scanning");

    let reader = DiskImageReader::open(path)?;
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

    println!("\nJSON report: {}", report_path.display());

    println!("\nNote:");
    println!("- Validation does not guarantee complete filesystem integrity.");
    println!("- Overlapping candidates are flagged, not automatically discarded.");
    println!("- APFS candidates with the same UUID are grouped together.");
    println!("- No partition table or source image data was modified.");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs::{self, OpenOptions};
    use std::io::{Seek, SeekFrom, Write};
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
}
