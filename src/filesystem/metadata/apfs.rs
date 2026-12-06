use anyhow::{Context, Result, ensure};

use crate::disk::reader::DiskImageReader;

const NXSB_MAGIC: &[u8; 4] = b"NXSB";
const NX_SUPERBLOCK_TYPE: u32 = 0x0001;
const OBJECT_TYPE_MASK: u32 = 0x0000_FFFF;

const MIN_BLOCK_SIZE: u32 = 4096;
const MAX_BLOCK_SIZE: u32 = 65536;
const FLETCHER_MODULUS: u64 = 0xFFFF_FFFF;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApfsMetadata {
    pub block_size: u32,
    pub block_count: u64,
    pub xid: u64,
    pub uuid: [u8; 16],
    pub volume_size_bytes: u64,
}

pub fn fletcher64(data: &[u8]) -> Result<u64> {
    ensure!(data.len() >= 8, "APFS checksum input is too short");
    ensure!(
        (data.len() - 8) % 4 == 0,
        "APFS checksum input must be 32-bit aligned"
    );

    let mut sum1 = 0u64;
    let mut sum2 = 0u64;

    for chunk in data[8..].chunks_exact(4) {
        let word =
            u32::from_le_bytes(chunk.try_into().context("Invalid APFS checksum word")?) as u64;

        sum1 = (sum1 + word) % FLETCHER_MODULUS;
        sum2 = (sum2 + sum1) % FLETCHER_MODULUS;
    }

    let check1 = FLETCHER_MODULUS - ((sum1 + sum2) % FLETCHER_MODULUS);
    let check2 = FLETCHER_MODULUS - ((sum1 + check1) % FLETCHER_MODULUS);

    Ok((check2 << 32) | check1)
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32> {
    let bytes = data
        .get(offset..offset + 4)
        .context("APFS field exceeds buffer")?;

    Ok(u32::from_le_bytes(bytes.try_into()?))
}

fn read_u64(data: &[u8], offset: usize) -> Result<u64> {
    let bytes = data
        .get(offset..offset + 8)
        .context("APFS field exceeds buffer")?;

    Ok(u64::from_le_bytes(bytes.try_into()?))
}

fn is_nx_superblock_object_type(object_type: u32) -> bool {
    object_type & OBJECT_TYPE_MASK == NX_SUPERBLOCK_TYPE
}

impl ApfsMetadata {
    pub fn read(reader: &mut DiskImageReader, start_lba: u64) -> Result<Self> {
        let start_offset = start_lba
            .checked_mul(512)
            .context("APFS start offset overflow")?;

        let header = reader
            .read_bytes(start_offset, 4096)
            .context("Failed to read APFS superblock header")?;

        ensure!(
            header.get(32..36) == Some(NXSB_MAGIC.as_slice()),
            "Invalid APFS NXSB signature"
        );

        let block_size = read_u32(&header, 36)?;

        ensure!(
            (MIN_BLOCK_SIZE..=MAX_BLOCK_SIZE).contains(&block_size),
            "Unsupported APFS block size: {block_size}"
        );

        ensure!(
            block_size.is_power_of_two(),
            "APFS block size must be a power of two"
        );

        let block = reader
            .read_bytes(start_offset, block_size as usize)
            .context("Failed to read complete APFS superblock")?;

        let stored_checksum = read_u64(&block, 0)?;
        let calculated_checksum = fletcher64(&block)?;

        ensure!(
            stored_checksum == calculated_checksum,
            "APFS superblock checksum mismatch"
        );

        // APFS object type is a 32-bit field.
        // The lower 16 bits identify the object type;
        // upper bits contain object flags.
        let object_type = read_u32(&block, 24)?;

        ensure!(
            is_nx_superblock_object_type(object_type),
            "Invalid APFS superblock object type: {object_type:#010x}"
        );

        let xid = read_u64(&block, 16)?;
        let block_count = read_u64(&block, 40)?;

        ensure!(block_count > 0, "Invalid APFS block count");

        let volume_size_bytes = block_count
            .checked_mul(u64::from(block_size))
            .context("APFS volume size overflow")?;

        let volume_end = start_offset
            .checked_add(volume_size_bytes)
            .context("APFS volume boundary overflow")?;

        ensure!(
            volume_end <= reader.size(),
            "APFS volume exceeds image boundaries"
        );

        let uuid_slice = block.get(72..88).context("APFS UUID field is missing")?;
        let uuid: [u8; 16] = uuid_slice.try_into()?;

        ensure!(
            uuid.iter().any(|byte| *byte != 0),
            "APFS UUID cannot be zero"
        );

        Ok(Self {
            block_size,
            block_count,
            xid,
            uuid,
            volume_size_bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fletcher64_rejects_short_input() {
        assert!(fletcher64(&[0; 4]).is_err());
    }

    #[test]
    fn fletcher64_rejects_unaligned_input() {
        assert!(fletcher64(&[0; 10]).is_err());
    }

    #[test]
    fn fletcher64_accepts_aligned_data() {
        assert!(fletcher64(&[0; 4096]).is_ok());
    }

    #[test]
    fn checksum_changes_when_object_data_changes() {
        let mut block = vec![0u8; 4096];

        let original = fletcher64(&block).unwrap();

        block[100] = 1;

        let modified = fletcher64(&block).unwrap();

        assert_ne!(original, modified);
    }

    #[test]
    fn accepts_nx_superblock_with_object_flags() {
        assert!(is_nx_superblock_object_type(0x8000_0001));
    }

    #[test]
    fn accepts_nx_superblock_without_object_flags() {
        assert!(is_nx_superblock_object_type(0x0000_0001));
    }

    #[test]
    fn rejects_invalid_object_type() {
        assert!(!is_nx_superblock_object_type(0x8000_0002));
        assert!(!is_nx_superblock_object_type(0x0000_0000));
    }
}
