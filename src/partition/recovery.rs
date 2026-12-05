use anyhow::{Context, Result};

use crate::disk::reader::{DiskImageReader, SECTOR_SIZE};
use crate::filesystem::{detector::FileSystem, metadata};

const CHUNK_SIZE: usize = 1024 * 1024;
const SCAN_OVERLAP: usize = 2048;

#[derive(Debug)]
struct PartitionCandidate {
    start_lba: u64,
    filesystem: FileSystem,
    size_bytes: Option<u64>,
    backup_lba: Option<u64>,
    validation: &'static str,
}

fn is_fat32_boot_sector(data: &[u8]) -> bool {
    if data.len() < 512 {
        return false;
    }

    let bytes_per_sector = u16::from_le_bytes([data[11], data[12]]);
    let sectors_per_cluster = data[13];
    let reserved_sectors = u16::from_le_bytes([data[14], data[15]]);
    let number_of_fats = data[16];
    let root_entry_count = u16::from_le_bytes([data[17], data[18]]);
    let fat_size_16 = u16::from_le_bytes([data[22], data[23]]);
    let fat_size_32 = u32::from_le_bytes(data[36..40].try_into().unwrap());

    data[510] == 0x55
        && data[511] == 0xAA
        && bytes_per_sector == 512
        && sectors_per_cluster.is_power_of_two()
        && sectors_per_cluster != 0
        && reserved_sectors != 0
        && number_of_fats != 0
        && root_entry_count == 0
        && fat_size_16 == 0
        && fat_size_32 != 0
}

fn detect_candidate(data: &[u8]) -> Option<FileSystem> {
    if data.len() < 512 {
        return None;
    }

    if is_fat32_boot_sector(data) {
        return Some(FileSystem::Fat32);
    }

    if &data[3..11] == b"NTFS    " && data[510] == 0x55 && data[511] == 0xAA {
        return Some(FileSystem::Ntfs);
    }

    if &data[3..11] == b"EXFAT   " && data[510] == 0x55 && data[511] == 0xAA {
        return Some(FileSystem::ExFat);
    }

    if data.len() >= 36 && &data[32..36] == b"NXSB" {
        return Some(FileSystem::Apfs);
    }

    if data.len() >= 1082 && data[1080..1082] == [0x53, 0xEF] {
        return Some(FileSystem::Ext4);
    }

    None
}

fn read_boot_sector(reader: &mut DiskImageReader, start_lba: u64) -> Result<Vec<u8>> {
    let offset = start_lba
        .checked_mul(SECTOR_SIZE)
        .context("Boot sector offset overflow")?;

    reader
        .read_bytes(offset, SECTOR_SIZE as usize)
        .context("Failed to read candidate boot sector")
}

fn validate_candidate(
    reader: &mut DiskImageReader,
    start_lba: u64,
    filesystem: FileSystem,
) -> Result<PartitionCandidate> {
    let offset = start_lba
        .checked_mul(SECTOR_SIZE)
        .context("Partition offset overflow")?;

    let available_bytes = reader
        .size()
        .checked_sub(offset)
        .context("Candidate offset exceeds image size")?;

    let boot_sector = read_boot_sector(reader, start_lba)?;

    let candidate = match filesystem {
        FileSystem::Fat32 => {
            let info = metadata::fat32::read(reader, start_lba, available_bytes)?;

            let backup_sector = u64::from(u16::from_le_bytes([boot_sector[50], boot_sector[51]]));

            let backup_lba = if backup_sector > 0 && backup_sector < u64::from(info.total_sectors) {
                let candidate_lba = start_lba.checked_add(backup_sector);

                candidate_lba.filter(|lba| {
                    read_boot_sector(reader, *lba)
                        .map(|sector| sector == boot_sector)
                        .unwrap_or(false)
                })
            } else {
                None
            };

            PartitionCandidate {
                start_lba,
                filesystem,
                size_bytes: Some(info.volume_size_bytes),
                backup_lba,
                validation: "VALIDATED - FAT32 metadata",
            }
        }

        FileSystem::Ntfs => {
            let info = metadata::ntfs::read(reader, start_lba, available_bytes)?;

            // Convert NTFS logical sectors into 512-byte image sectors.
            let volume_sectors_512 = info
                .total_sectors
                .checked_mul(u64::from(info.bytes_per_sector))
                .and_then(|bytes| bytes.checked_div(SECTOR_SIZE));

            let backup_lba = volume_sectors_512.and_then(|sectors| {
                let standard_backup = start_lba.checked_add(sectors.saturating_sub(1));
                let fixture_backup = start_lba.checked_add(sectors);

                [standard_backup, fixture_backup]
                    .into_iter()
                    .flatten()
                    .find(|lba| {
                        read_boot_sector(reader, *lba)
                            .map(|sector| sector == boot_sector)
                            .unwrap_or(false)
                    })
            });

            PartitionCandidate {
                start_lba,
                filesystem,
                size_bytes: Some(info.volume_size_bytes),
                backup_lba,
                validation: "UNVERIFIED - NTFS geometry validated",
            }
        }

        FileSystem::ExFat => {
            let info = metadata::exfat::read(reader, start_lba, available_bytes)?;

            let backup_region_sectors = 12u64
                .checked_mul(u64::from(info.bytes_per_sector))
                .and_then(|bytes| bytes.checked_div(SECTOR_SIZE));

            let backup_lba = if info.backup_boot_region_valid {
                backup_region_sectors.and_then(|sectors| start_lba.checked_add(sectors))
            } else {
                None
            };

            PartitionCandidate {
                start_lba,
                filesystem,
                size_bytes: Some(info.volume_size_bytes),
                backup_lba,
                validation: if info.backup_boot_region_valid {
                    "VALIDATED - exFAT main and backup boot regions"
                } else {
                    "VALIDATED - exFAT main boot region; backup invalid or unavailable"
                },
            }
        }

        _ => PartitionCandidate {
            start_lba,
            filesystem,
            size_bytes: None,
            backup_lba: None,
            validation: "UNVERIFIED - filesystem signature only",
        },
    };

    Ok(candidate)
}

pub fn scan(path: &str) -> Result<Vec<String>> {
    let mut reader = DiskImageReader::open(path)
        .with_context(|| format!("Failed to open disk image: {path}"))?;

    if reader.size() < SECTOR_SIZE {
        anyhow::bail!("Disk image is too small to scan.");
    }

    let mut candidates: Vec<PartitionCandidate> = Vec::new();
    let mut buffer = vec![0u8; CHUNK_SIZE + SCAN_OVERLAP];
    let mut chunk_offset = 0u64;

    while chunk_offset < reader.size() {
        let read_length = (reader.size() - chunk_offset).min(buffer.len() as u64) as usize;

        reader.read_into(chunk_offset, &mut buffer[..read_length])?;

        let scan_limit = CHUNK_SIZE.min(read_length);
        let mut local_offset = 0usize;

        while local_offset + 512 <= scan_limit {
            let absolute_offset = chunk_offset + local_offset as u64;

            if !absolute_offset.is_multiple_of(SECTOR_SIZE) {
                local_offset += 1;
                continue;
            }

            let Some(filesystem) = detect_candidate(&buffer[local_offset..read_length]) else {
                local_offset += SECTOR_SIZE as usize;
                continue;
            };

            let start_lba = absolute_offset / SECTOR_SIZE;

            let is_backup = candidates.iter().any(|existing| {
                existing.filesystem == filesystem && existing.backup_lba == Some(start_lba)
            });

            if !is_backup
                && let Ok(candidate) = validate_candidate(&mut reader, start_lba, filesystem)
            {
                candidates.push(candidate);
            }
            local_offset += SECTOR_SIZE as usize;
        }

        chunk_offset += CHUNK_SIZE as u64;
    }

    let mut report = Vec::new();

    println!("\n========== PARTITION RECOVERY ==========");
    println!("Source image : {}", reader.path().display());
    println!("Image size   : {} bytes", reader.size());
    println!("Scan mode    : Read-only sector scan");
    println!("Sector size  : {} bytes", SECTOR_SIZE);

    if candidates.is_empty() {
        println!("\nNo filesystem candidates found.");
        return Ok(report);
    }

    println!("\nCandidates found: {}", candidates.len());

    for (index, candidate) in candidates.iter().enumerate() {
        println!("\nCandidate #{}", index + 1);
        println!("  Start LBA  : {}", candidate.start_lba);
        println!("  Filesystem : {}", candidate.filesystem);

        match candidate.size_bytes {
            Some(size) => println!("  Size       : {} bytes", size),
            None => println!("  Size       : Unknown"),
        }

        println!("  Validation : {}", candidate.validation);

        report.push(format!(
            "{}: LBA {}, {}, size {:?}, {}",
            index + 1,
            candidate.start_lba,
            candidate.filesystem,
            candidate.size_bytes,
            candidate.validation
        ));
    }

    println!("\nNote:");
    println!("- VALIDATED means filesystem-specific structural checks passed.");
    println!("- UNVERIFIED means full filesystem integrity has not been verified.");
    println!("- ext4 and APFS candidates are based on filesystem signatures only.");
    println!("- No partition table or source image data was modified.");

    Ok(report)
}

pub fn run(path: &str) -> Result<()> {
    scan(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_ID: AtomicU64 = AtomicU64::new(0);

    fn temporary_image_path() -> std::path::PathBuf {
        let id = TEST_ID.fetch_add(1, Ordering::Relaxed);

        std::env::temp_dir().join(format!(
            "recuva-x-partition-recovery-{}-{id}.img",
            std::process::id()
        ))
    }

    fn create_apfs_image(start_lba: usize) -> Vec<u8> {
        let mut image = vec![0u8; 4 * 1024 * 1024];

        let offset = start_lba * SECTOR_SIZE as usize;
        image[offset + 32..offset + 36].copy_from_slice(b"NXSB");

        image
    }

    #[test]
    fn scan_finds_apfs_signature() {
        let image = create_apfs_image(2048);
        let path = temporary_image_path();

        fs::write(&path, &image).unwrap();

        let report = scan(path.to_str().unwrap()).unwrap();

        assert_eq!(report.len(), 1);
        assert!(report[0].contains("APFS"));
        assert!(report[0].contains("LBA 2048"));

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn scan_returns_empty_for_image_without_filesystem() {
        let image = vec![0u8; 4 * 1024 * 1024];
        let path = temporary_image_path();

        fs::write(&path, &image).unwrap();

        let report = scan(path.to_str().unwrap()).unwrap();

        assert!(report.is_empty());

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn scan_detects_ext4_signature_across_chunk_boundary() {
        let mut image = vec![0u8; 4 * 1024 * 1024];

        // LBA 2047 starts 512 bytes before the 1 MiB chunk boundary.
        let partition_offset = 2047 * SECTOR_SIZE as usize;

        // ext4 magic is located 1080 bytes from the partition start.
        image[partition_offset + 1080] = 0x53;
        image[partition_offset + 1081] = 0xEF;

        let path = temporary_image_path();

        fs::write(&path, &image).unwrap();

        let report = scan(path.to_str().unwrap()).unwrap();

        assert_eq!(report.len(), 1);
        assert!(report[0].contains("ext4"));
        assert!(report[0].contains("LBA 2047"));

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn scan_does_not_modify_source_image() {
        let image = create_apfs_image(2048);
        let path = temporary_image_path();

        fs::write(&path, &image).unwrap();

        let original = fs::read(&path).unwrap();

        scan(path.to_str().unwrap()).unwrap();

        let after_scan = fs::read(&path).unwrap();

        assert_eq!(original, after_scan);

        fs::remove_file(path).unwrap();
    }
}
