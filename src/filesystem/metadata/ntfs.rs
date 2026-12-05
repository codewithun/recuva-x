use anyhow::{Context, Result, bail};

use crate::disk::reader::{DiskImageReader, SECTOR_SIZE};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NtfsMetadata {
    pub bytes_per_sector: u16,
    pub sectors_per_cluster: u8,
    pub total_sectors: u64,
    pub volume_size_bytes: u64,
}

pub fn read(
    reader: &mut DiskImageReader,
    start_lba: u64,
    available_bytes: u64,
) -> Result<NtfsMetadata> {
    let offset = start_lba
        .checked_mul(SECTOR_SIZE)
        .context("NTFS offset overflow")?;

    if offset.checked_add(512).context("NTFS boundary overflow")? > reader.size() {
        bail!("NTFS boot sector is outside image boundaries.");
    }

    let boot = reader.read_bytes(offset, 512)?;

    if &boot[3..11] != b"NTFS    " || boot[510] != 0x55 || boot[511] != 0xAA {
        bail!("Invalid NTFS boot sector.");
    }

    let bytes_per_sector = u16::from_le_bytes([boot[11], boot[12]]);
    let sectors_per_cluster = boot[13];
    let total_sectors = u64::from_le_bytes(
        boot[40..48]
            .try_into()
            .context("Invalid NTFS total sectors field")?,
    );

    if !matches!(bytes_per_sector, 512 | 1024 | 2048 | 4096) {
        bail!("Unsupported NTFS bytes-per-sector value.");
    }

    if sectors_per_cluster == 0 || !sectors_per_cluster.is_power_of_two() {
        bail!("Invalid NTFS sectors-per-cluster value.");
    }

    let cluster_size = u64::from(bytes_per_sector)
        .checked_mul(u64::from(sectors_per_cluster))
        .context("NTFS cluster size overflow")?;

    if cluster_size > 2 * 1024 * 1024 {
        bail!("NTFS cluster size exceeds supported limit.");
    }

    if total_sectors == 0 {
        bail!("NTFS total sectors cannot be zero.");
    }

    let volume_size_bytes = total_sectors
        .checked_mul(u64::from(bytes_per_sector))
        .context("NTFS volume size overflow")?;

    if volume_size_bytes > available_bytes {
        bail!("NTFS volume exceeds available image boundaries.");
    }

    Ok(NtfsMetadata {
        bytes_per_sector,
        sectors_per_cluster,
        total_sectors,
        volume_size_bytes,
    })
}
