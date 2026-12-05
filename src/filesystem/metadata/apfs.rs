use anyhow::{Context, Result, bail, ensure};

use crate::disk::reader::{DiskImageReader, SECTOR_SIZE};

const NXSB_MAGIC: &[u8; 4] = b"NXSB";
const NX_SUPERBLOCK_TYPE: u16 = 0x0001;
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

/// Calculate the APFS Fletcher-64 checksum.
///
/// APFS stores the checksum in the first 8 bytes.
/// The calculation therefore starts at byte 8.
pub fn fletcher64(data: &[u8]) -> Result<u64> {
    ensure!(
        data.len() >= 8,
        "APFS checksum input is shorter than the object header"
    );

    let checksum_data = &data[8..];

    ensure!(
        checksum_data.len() % 4 == 0,
        "APFS checksum input is not aligned to 32-bit words"
    );

    let mut sum1 = 0u64;
    let mut sum2 = 0u64;

    for chunk in checksum_data.chunks_exact(4) {
        let word =
            u32::from_le_bytes(chunk.try_into().expect("chunk has exactly four bytes")) as u64;

        sum1 = (sum1 + word) % FLETCHER_MODULUS;
        sum2 = (sum2 + sum1) % FLETCHER_MODULUS;
    }

    let check1 = FLETCHER_MODULUS - ((sum1 + sum2) % FLETCHER_MODULUS);

    let check2 = FLETCHER_MODULUS - ((sum1 + check1) % FLETCHER_MODULUS);

    Ok((check2 << 32) | check1)
}

fn read_u16(data: &[u8], offset: usize) -> Result<u16> {
    let bytes = data
        .get(offset..offset + 2)
        .context("APFS metadata field is out of bounds")?;

    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32> {
    let bytes = data
        .get(offset..offset + 4)
        .context("APFS metadata field is out of bounds")?;

    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_u64(data: &[u8], offset: usize) -> Result<u64> {
    let bytes = data
        .get(offset..offset + 8)
        .context("APFS metadata field is out of bounds")?;

    Ok(u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

impl ApfsMetadata {
    pub fn read(reader: &mut DiskImageReader, start_lba: u64) -> Result<Self> {
        let start_offset = start_lba
            .checked_mul(SECTOR_SIZE)
            .context("APFS start offset overflow")?;

        ensure!(
            start_offset < reader.size(),
            "APFS start offset is outside the image"
        );

        // Read the first 4 KiB to inspect the block size.
        let header = reader
            .read_bytes(start_offset, MIN_BLOCK_SIZE as usize)
            .context("Unable to read APFS superblock header")?;

        ensure!(
            header.get(32..36) == Some(NXSB_MAGIC.as_slice()),
            "Invalid APFS NXSB magic"
        );

        let block_size = read_u32(&header, 36)?;

        ensure!(
            (MIN_BLOCK_SIZE..=MAX_BLOCK_SIZE).contains(&block_size) && block_size.is_power_of_two(),
            "Invalid APFS block size: {block_size}"
        );

        let block = reader
            .read_bytes(start_offset, block_size as usize)
            .context("Unable to read complete APFS superblock")?;

        // APFS object header:
        // 0..8   checksum
        // 8..16  object identifier
        // 16..24 transaction identifier (XID)
        // 24..26 object type
        // 28..32 subtype / reserved fields
        let stored_checksum = read_u64(&block, 0)?;
        let calculated_checksum = fletcher64(&block)?;

        ensure!(
            stored_checksum == calculated_checksum,
            "APFS Fletcher-64 checksum mismatch"
        );

        let object_type = read_u16(&block, 24)?;

        ensure!(
            object_type == NX_SUPERBLOCK_TYPE,
            "APFS object is not an NX superblock"
        );

        let block_count = read_u64(&block, 40)?;
        let xid = read_u64(&block, 16)?;

        ensure!(block_count > 0, "APFS container has an invalid block count");

        let volume_size_bytes = block_count
            .checked_mul(u64::from(block_size))
            .context("APFS container size overflow")?;

        let end_offset = start_offset
            .checked_add(volume_size_bytes)
            .context("APFS container end offset overflow")?;

        ensure!(
            end_offset <= reader.size(),
            "APFS container extends beyond the image boundary"
        );

        let uuid_slice = block
            .get(72..88)
            .context("APFS UUID field is out of bounds")?;

        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(uuid_slice);

        ensure!(
            uuid.iter().any(|byte| *byte != 0),
            "APFS container UUID is empty"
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
    fn fletcher64_accepts_aligned_data() {
        let mut block = vec![0u8; 4096];

        block[8..12].copy_from_slice(&1u32.to_le_bytes());

        let checksum = fletcher64(&block).unwrap();

        assert_ne!(checksum, 0);
    }

    #[test]
    fn fletcher64_rejects_short_input() {
        assert!(fletcher64(&[0u8; 4]).is_err());
    }

    #[test]
    fn fletcher64_rejects_unaligned_input() {
        assert!(fletcher64(&[0u8; 10]).is_err());
    }

    #[test]
    fn checksum_changes_when_object_data_changes() {
        let mut block = vec![0u8; 4096];

        let original = fletcher64(&block).unwrap();

        block[128] = 0xAA;

        let modified = fletcher64(&block).unwrap();

        assert_ne!(original, modified);
    }
}
