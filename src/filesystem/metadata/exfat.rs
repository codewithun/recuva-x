use anyhow::{Context, Result, bail};

use crate::disk::reader::{DiskImageReader, SECTOR_SIZE};

const BOOT_REGION_SECTORS: u64 = 12;
const MAX_CLUSTER_SIZE: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExFatMetadata {
    pub bytes_per_sector: u32,
    pub volume_length: u64,
    pub fat_offset: u32,
    pub fat_length: u32,
    pub cluster_heap_offset: u32,
    pub cluster_count: u32,
    pub volume_size_bytes: u64,
    pub backup_boot_region_valid: bool,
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
        // exFAT excludes VolumeFlags and PercentInUse in sector zero.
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
    if region.len() < bytes_per_sector * BOOT_REGION_SECTORS as usize {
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
    let offset = start_lba
        .checked_mul(SECTOR_SIZE)
        .context("exFAT offset overflow")?;

    if offset.checked_add(512).context("exFAT boundary overflow")? > reader.size() {
        bail!("exFAT boot sector is outside image boundaries.");
    }

    let boot = reader.read_bytes(offset, 512)?;

    if &boot[3..11] != b"EXFAT   " || boot[510] != 0x55 || boot[511] != 0xAA {
        bail!("Invalid exFAT boot sector.");
    }

    let bytes_per_sector_shift = boot[108];

    if !(9..=12).contains(&bytes_per_sector_shift) {
        bail!("Unsupported exFAT bytes-per-sector shift.");
    }

    let bytes_per_sector = 1u32 << bytes_per_sector_shift;

    let volume_length = read_u64(&boot, 72)?;
    let fat_offset = read_u32(&boot, 80)?;
    let fat_length = read_u32(&boot, 84)?;
    let cluster_heap_offset = read_u32(&boot, 88)?;
    let cluster_count = read_u32(&boot, 92)?;
    let number_of_fats = boot[110];

    if volume_length == 0 || fat_length == 0 || cluster_count == 0 {
        bail!("Invalid exFAT volume geometry.");
    }

    if !matches!(number_of_fats, 1 | 2) {
        bail!("Invalid exFAT FAT count.");
    }

    let sectors_per_cluster_shift = boot[109];

    if sectors_per_cluster_shift > 25 {
        bail!("Invalid exFAT sectors-per-cluster shift.");
    }

    let cluster_size = u64::from(bytes_per_sector)
        .checked_mul(1u64 << sectors_per_cluster_shift)
        .context("exFAT cluster size overflow")?;

    if cluster_size > MAX_CLUSTER_SIZE {
        bail!("exFAT cluster size exceeds supported limit.");
    }

    let volume_size_bytes = volume_length
        .checked_mul(u64::from(bytes_per_sector))
        .context("exFAT volume size overflow")?;

    if volume_size_bytes > available_bytes {
        bail!("exFAT volume exceeds available image boundaries.");
    }

    let fat_end = u64::from(fat_offset)
        .checked_add(
            u64::from(fat_length)
                .checked_mul(u64::from(number_of_fats))
                .context("exFAT FAT size overflow")?,
        )
        .context("exFAT FAT boundary overflow")?;

    if fat_offset < 24 || fat_end > u64::from(cluster_heap_offset) {
        bail!("Invalid exFAT FAT or cluster heap boundaries.");
    }

    let heap_end = u64::from(cluster_heap_offset)
        .checked_add(
            u64::from(cluster_count)
                .checked_mul(1u64 << sectors_per_cluster_shift)
                .context("exFAT cluster heap overflow")?,
        )
        .context("exFAT cluster heap boundary overflow")?;

    if heap_end > volume_length {
        bail!("exFAT cluster heap exceeds volume boundaries.");
    }

    let bytes_per_sector_usize =
        usize::try_from(bytes_per_sector).context("exFAT sector size conversion failed")?;

    let region_size = bytes_per_sector_usize
        .checked_mul(BOOT_REGION_SECTORS as usize)
        .context("exFAT boot region allocation overflow")?;

    // Validate the main boot region.
    let main_region = read_boot_region(reader, offset, bytes_per_sector_usize)?;

    validate_boot_region(&main_region, bytes_per_sector_usize)?;

    // Validate the backup boot region independently.
    // Its failure does not invalidate a valid main boot region.
    let backup_offset = offset
        .checked_add(region_size as u64)
        .context("exFAT backup boot region offset overflow")?;

    let backup_end = backup_offset
        .checked_add(region_size as u64)
        .context("exFAT backup boot region boundary overflow")?;

    let volume_end = offset
        .checked_add(volume_size_bytes)
        .context("exFAT volume boundary overflow")?;

    let backup_boot_region_valid = backup_end <= reader.size()
        && backup_end <= volume_end
        && read_boot_region(reader, backup_offset, bytes_per_sector_usize)
            .and_then(|region| validate_boot_region(&region, bytes_per_sector_usize))
            .is_ok();

    Ok(ExFatMetadata {
        bytes_per_sector,
        volume_length,
        fat_offset,
        fat_length,
        cluster_heap_offset,
        cluster_count,
        volume_size_bytes,
        backup_boot_region_valid,
    })
}
