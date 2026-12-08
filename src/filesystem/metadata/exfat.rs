use anyhow::{Context, Result, bail};

use crate::disk::reader::{DiskImageReader, SECTOR_SIZE};

const BOOT_REGION_SECTORS: u64 = 12;
const MAX_CLUSTER_SIZE: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExFatMetadata {
    // Existing public fields — keep these for Partition Recovery.
    pub bytes_per_sector: u32,
    pub volume_length: u64,
    pub fat_offset: u32,
    pub fat_length: u32,
    pub cluster_heap_offset: u32,
    pub cluster_count: u32,
    pub volume_size_bytes: u64,
    pub backup_boot_region_valid: bool,

    // Additional fields for filesystem reading and recovery.
    pub partition_offset: u64,
    pub root_cluster: u32,
    pub volume_flags: u16,
    pub bytes_per_sector_shift: u8,
    pub sectors_per_cluster_shift: u8,
    pub sectors_per_cluster: u32,
    pub cluster_size_bytes: u64,
    pub number_of_fats: u8,
    pub active_fat: u8,
}

fn read_u16(data: &[u8], offset: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(
        data.get(offset..offset + 2)
            .context("Invalid exFAT 16-bit field")?
            .try_into()?,
    ))
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        data.get(offset..offset + 4)
            .context("Invalid exFAT 32-bit field")?
            .try_into()?,
    ))
}

fn read_u64(data: &[u8], offset: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(
        data.get(offset..offset + 8)
            .context("Invalid exFAT 64-bit field")?
            .try_into()?,
    ))
}

fn boot_checksum(region: &[u8], bytes_per_sector: usize) -> Result<u32> {
    let required = bytes_per_sector
        .checked_mul(BOOT_REGION_SECTORS as usize)
        .context("exFAT boot region size overflow")?;

    if region.len() < required {
        bail!("Incomplete exFAT boot region.");
    }

    let mut checksum = 0u32;

    for (index, byte) in region[..required - bytes_per_sector].iter().enumerate() {
        if matches!(index, 106 | 107 | 112) {
            continue;
        }

        checksum = checksum.rotate_right(1).wrapping_add(u32::from(*byte));
    }

    Ok(checksum)
}

fn validate_checksum_sector(region: &[u8], bytes_per_sector: usize) -> Result<()> {
    let checksum = boot_checksum(region, bytes_per_sector)?;

    let checksum_start = 11usize
        .checked_mul(bytes_per_sector)
        .context("exFAT checksum sector offset overflow")?;

    let checksum_end = checksum_start
        .checked_add(bytes_per_sector)
        .context("exFAT checksum sector boundary overflow")?;

    let checksum_sector = region
        .get(checksum_start..checksum_end)
        .context("Missing exFAT checksum sector")?;

    for chunk in checksum_sector.chunks_exact(4) {
        let stored = u32::from_le_bytes(chunk.try_into()?);

        if stored != checksum {
            bail!("Invalid exFAT boot region checksum.");
        }
    }

    Ok(())
}

fn validate_boot_region(region: &[u8], bytes_per_sector: usize) -> Result<()> {
    let required = bytes_per_sector
        .checked_mul(BOOT_REGION_SECTORS as usize)
        .context("exFAT boot region size overflow")?;

    if region.len() < required {
        bail!("Incomplete exFAT boot region.");
    }

    let boot_sector = &region[..bytes_per_sector];

    if boot_sector.len() < 512
        || &boot_sector[3..11] != b"EXFAT   "
        || boot_sector[510] != 0x55
        || boot_sector[511] != 0xAA
    {
        bail!("Invalid exFAT boot sector in boot region.");
    }

    validate_checksum_sector(region, bytes_per_sector)
}

fn boot_regions_have_matching_geometry(main_region: &[u8], backup_region: &[u8]) -> Result<bool> {
    if main_region.len() < 512 || backup_region.len() < 512 {
        bail!("Incomplete exFAT boot sector for geometry comparison.");
    }

    let main = &main_region[..512];
    let backup = &backup_region[..512];

    // These fields define the volume layout and must agree.
    // VolumeFlags and PercentInUse are intentionally excluded.
    let matching = read_u64(main, 72)? == read_u64(backup, 72)?
        && read_u32(main, 80)? == read_u32(backup, 80)?
        && read_u32(main, 84)? == read_u32(backup, 84)?
        && read_u32(main, 88)? == read_u32(backup, 88)?
        && read_u32(main, 92)? == read_u32(backup, 92)?
        && read_u32(main, 96)? == read_u32(backup, 96)?
        && main[108] == backup[108]
        && main[109] == backup[109]
        && main[110] == backup[110];

    Ok(matching)
}

fn read_boot_region(
    reader: &mut DiskImageReader,
    offset: u64,
    bytes_per_sector: usize,
) -> Result<Vec<u8>> {
    let region_size = bytes_per_sector
        .checked_mul(BOOT_REGION_SECTORS as usize)
        .context("exFAT boot region size overflow")?;

    reader
        .read_bytes(offset, region_size)
        .context("Failed to read exFAT boot region")
}

pub fn read(
    reader: &mut DiskImageReader,
    start_lba: u64,
    available_bytes: u64,
) -> Result<ExFatMetadata> {
    let partition_offset = start_lba
        .checked_mul(SECTOR_SIZE)
        .context("exFAT partition offset overflow")?;

    let boot_end = partition_offset
        .checked_add(512)
        .context("exFAT boot sector boundary overflow")?;

    if boot_end > reader.size() {
        bail!("exFAT boot sector is outside image boundaries.");
    }

    let boot = reader.read_bytes(partition_offset, 512)?;

    if &boot[3..11] != b"EXFAT   " || boot[510] != 0x55 || boot[511] != 0xAA {
        bail!("Invalid exFAT boot sector.");
    }

    let bytes_per_sector_shift = boot[108];

    if !(9..=12).contains(&bytes_per_sector_shift) {
        bail!("Unsupported exFAT bytes-per-sector shift.");
    }

    let bytes_per_sector = 1u32 << bytes_per_sector_shift;
    let sectors_per_cluster_shift = boot[109];

    if sectors_per_cluster_shift > 25 {
        bail!("Invalid exFAT sectors-per-cluster shift.");
    }

    let sectors_per_cluster = 1u32
        .checked_shl(u32::from(sectors_per_cluster_shift))
        .context("Invalid exFAT sectors-per-cluster value")?;

    let cluster_size_bytes = u64::from(bytes_per_sector)
        .checked_mul(u64::from(sectors_per_cluster))
        .context("exFAT cluster size overflow")?;

    if cluster_size_bytes > MAX_CLUSTER_SIZE {
        bail!("exFAT cluster size exceeds supported limit.");
    }

    let volume_length = read_u64(&boot, 72)?;
    let fat_offset = read_u32(&boot, 80)?;
    let fat_length = read_u32(&boot, 84)?;
    let cluster_heap_offset = read_u32(&boot, 88)?;
    let cluster_count = read_u32(&boot, 92)?;
    let root_cluster = read_u32(&boot, 96)?;
    let volume_flags = read_u16(&boot, 106)?;
    let number_of_fats = boot[110];

    // Main and backup boot regions each occupy 12 sectors.
    if volume_length < BOOT_REGION_SECTORS * 2 || fat_length == 0 || cluster_count == 0 {
        bail!("Invalid exFAT volume geometry.");
    }

    if !matches!(number_of_fats, 1 | 2) {
        bail!("Invalid exFAT FAT count.");
    }

    let active_fat = (volume_flags & 1) as u8;

    if number_of_fats == 1 && active_fat != 0 {
        bail!("Invalid active FAT selection for a single-FAT exFAT volume.");
    }

    if active_fat >= number_of_fats {
        bail!("Selected exFAT FAT does not exist.");
    }

    let maximum_cluster = u64::from(cluster_count)
        .checked_add(1)
        .context("exFAT maximum cluster number overflow")?;

    if root_cluster < 2 || u64::from(root_cluster) > maximum_cluster {
        bail!("Invalid exFAT root directory cluster.");
    }

    let volume_size_bytes = volume_length
        .checked_mul(u64::from(bytes_per_sector))
        .context("exFAT volume size overflow")?;

    if volume_size_bytes > available_bytes {
        bail!("exFAT volume exceeds available image boundaries.");
    }

    let partition_end = partition_offset
        .checked_add(volume_size_bytes)
        .context("exFAT partition boundary overflow")?;

    if partition_end > reader.size() {
        bail!("exFAT volume exceeds disk image boundaries.");
    }

    let all_fats_size = u64::from(fat_length)
        .checked_mul(u64::from(number_of_fats))
        .context("exFAT FAT size overflow")?;

    let fat_end = u64::from(fat_offset)
        .checked_add(all_fats_size)
        .context("exFAT FAT boundary overflow")?;

    if fat_offset < 24 || fat_end > u64::from(cluster_heap_offset) {
        bail!("Invalid exFAT FAT or cluster heap boundaries.");
    }

    // Each FAT must contain entries for all data clusters plus reserved entries.
    let required_fat_entries = u64::from(cluster_count)
        .checked_add(2)
        .context("exFAT FAT entry count overflow")?;

    let required_fat_bytes = required_fat_entries
        .checked_mul(4)
        .context("exFAT FAT byte size overflow")?;

    let actual_fat_bytes = u64::from(fat_length)
        .checked_mul(u64::from(bytes_per_sector))
        .context("exFAT FAT byte size overflow")?;

    if actual_fat_bytes < required_fat_bytes {
        bail!("exFAT FAT is too small for the declared cluster count.");
    }

    let heap_sectors = u64::from(cluster_count)
        .checked_mul(u64::from(sectors_per_cluster))
        .context("exFAT cluster heap size overflow")?;

    let heap_end = u64::from(cluster_heap_offset)
        .checked_add(heap_sectors)
        .context("exFAT cluster heap boundary overflow")?;

    if heap_end > volume_length {
        bail!("exFAT cluster heap exceeds volume boundaries.");
    }

    let bytes_per_sector_usize =
        usize::try_from(bytes_per_sector).context("exFAT sector size conversion failed")?;

    let region_size = bytes_per_sector_usize
        .checked_mul(BOOT_REGION_SECTORS as usize)
        .context("exFAT boot region allocation overflow")?;

    let main_region = read_boot_region(reader, partition_offset, bytes_per_sector_usize)?;
    validate_boot_region(&main_region, bytes_per_sector_usize)?;

    let region_size_u64 =
        u64::try_from(region_size).context("exFAT boot region size conversion failed")?;

    let backup_offset = partition_offset
        .checked_add(region_size_u64)
        .context("exFAT backup boot region offset overflow")?;

    let backup_end = backup_offset
        .checked_add(region_size_u64)
        .context("exFAT backup boot region boundary overflow")?;

    let backup_boot_region_valid = if backup_end <= reader.size() && backup_end <= partition_end {
        match read_boot_region(reader, backup_offset, bytes_per_sector_usize) {
            Ok(backup_region) => {
                match validate_boot_region(&backup_region, bytes_per_sector_usize) {
                    Ok(()) => boot_regions_have_matching_geometry(&main_region, &backup_region)
                        .unwrap_or(false),
                    Err(_) => false,
                }
            }
            Err(_) => false,
        }
    } else {
        false
    };

    Ok(ExFatMetadata {
        bytes_per_sector,
        volume_length,
        fat_offset,
        fat_length,
        cluster_heap_offset,
        cluster_count,
        volume_size_bytes,
        backup_boot_region_valid,
        partition_offset,
        root_cluster,
        volume_flags,
        bytes_per_sector_shift,
        sectors_per_cluster_shift,
        sectors_per_cluster,
        cluster_size_bytes,
        number_of_fats,
        active_fat,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_SECTOR_SIZE: usize = 512;
    const TEST_BOOT_REGION_SIZE: usize = TEST_SECTOR_SIZE * 12;

    fn make_valid_boot_region() -> Vec<u8> {
        let mut region = vec![0u8; TEST_BOOT_REGION_SIZE];

        let boot = &mut region[..TEST_SECTOR_SIZE];

        boot[3..11].copy_from_slice(b"EXFAT   ");
        boot[510] = 0x55;
        boot[511] = 0xAA;

        boot[72..80].copy_from_slice(&72u64.to_le_bytes());
        boot[80..84].copy_from_slice(&24u32.to_le_bytes());
        boot[84..88].copy_from_slice(&1u32.to_le_bytes());
        boot[88..92].copy_from_slice(&25u32.to_le_bytes());
        boot[92..96].copy_from_slice(&8u32.to_le_bytes());
        boot[96..100].copy_from_slice(&2u32.to_le_bytes());

        boot[106..108].copy_from_slice(&0u16.to_le_bytes());
        boot[108] = 9;
        boot[109] = 0;
        boot[110] = 1;

        let checksum = boot_checksum(&region, TEST_SECTOR_SIZE).unwrap();

        for chunk in region[11 * TEST_SECTOR_SIZE..].chunks_exact_mut(4) {
            chunk.copy_from_slice(&checksum.to_le_bytes());
        }

        region
    }

    #[test]
    fn accepts_valid_boot_region() {
        let region = make_valid_boot_region();

        assert!(validate_boot_region(&region, TEST_SECTOR_SIZE).is_ok());
    }

    #[test]
    fn rejects_incomplete_boot_region() {
        let region = vec![0u8; TEST_BOOT_REGION_SIZE - 1];

        assert!(validate_boot_region(&region, TEST_SECTOR_SIZE).is_err());
    }

    #[test]
    fn rejects_invalid_oem_identifier() {
        let mut region = make_valid_boot_region();

        region[3..11].copy_from_slice(b"INVALID!");

        assert!(validate_boot_region(&region, TEST_SECTOR_SIZE).is_err());
    }

    #[test]
    fn rejects_invalid_boot_signature() {
        let mut region = make_valid_boot_region();

        region[510] = 0;
        region[511] = 0;

        assert!(validate_boot_region(&region, TEST_SECTOR_SIZE).is_err());
    }

    #[test]
    fn rejects_invalid_boot_checksum() {
        let mut region = make_valid_boot_region();

        region[11 * TEST_SECTOR_SIZE] ^= 0x01;

        assert!(validate_boot_region(&region, TEST_SECTOR_SIZE).is_err());
    }

    #[test]
    fn accepts_matching_boot_region_geometry() {
        let main = make_valid_boot_region();
        let mut backup = make_valid_boot_region();

        // VolumeFlags and PercentInUse are not part of geometry comparison.
        backup[106..108].copy_from_slice(&1u16.to_le_bytes());
        backup[112] = 50;

        assert!(boot_regions_have_matching_geometry(&main, &backup).unwrap());
    }

    #[test]
    fn rejects_mismatched_boot_region_geometry() {
        let main = make_valid_boot_region();
        let mut backup = make_valid_boot_region();

        backup[92..96].copy_from_slice(&9u32.to_le_bytes());

        assert!(!boot_regions_have_matching_geometry(&main, &backup).unwrap());
    }
}
