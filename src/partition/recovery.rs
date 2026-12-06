use anyhow::{Context, Result};

use crate::disk::reader::{DiskImageReader, SECTOR_SIZE};
use crate::filesystem::{detector::FileSystem, metadata};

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

pub fn run(path: &str) -> Result<()> {
    println!("\n=== PARTITION RECOVERY ===");
    println!("Source image: {path}");
    println!("Mode: Read-only filesystem signature scanning");

    let candidates = scan_image(path)?;

    println!("\nCandidates found: {}", candidates.len());

    if candidates.is_empty() {
        println!("No supported filesystem candidates found.");
        return Ok(());
    }

    for (index, candidate) in candidates.iter().enumerate() {
        println!("\n#{}", index + 1);
        println!("Start LBA : {}", candidate.start_lba);
        println!("Filesystem: {:?}", candidate.filesystem);
        println!("Size      : {}", format_size(candidate.size_bytes));
        println!("Validation: {}", candidate.validation);

        if let Some(backup_lba) = candidate.backup_lba {
            println!("Backup LBA: {backup_lba}");
        }

        if let Some(uuid) = candidate.apfs_uuid {
            println!("APFS UUID : {}", format_uuid(&uuid));
        }

        if let Some(xid) = candidate.apfs_xid {
            println!("APFS XID  : {xid}");
        }
    }

    println!("\nNote:");
    println!("- VALIDATED means implemented structural checks passed.");
    println!("- It does not guarantee complete filesystem integrity.");
    println!("- APFS candidates with the same UUID are grouped together.");
    println!("- APFS NXSB metadata and checksum checks passed on the tested real image.");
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
}
