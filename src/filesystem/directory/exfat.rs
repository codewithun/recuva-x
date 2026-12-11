use std::collections::HashSet;

use anyhow::{Context, Result, bail};

use crate::{
    disk::reader::DiskImageReader,
    filesystem::metadata::exfat::{self, ExFatMetadata},
};

const ENTRY_SIZE: usize = 32;
const ENTRY_FILE: u8 = 0x85;
const ENTRY_STREAM: u8 = 0xC0;
const ENTRY_NAME: u8 = 0xC1;
const ENTRY_BITMAP: u8 = 0x81;

const MAX_BUFFERED_BYTES: u64 = 64 * 1024 * 1024;
const MAX_DIRECTORY_CLUSTERS: u64 = 131_072;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExFatFileEntry {
    pub name: String,
    pub attributes: u16,
    pub first_cluster: u32,
    pub valid_data_length: u64,
    pub data_length: u64,
    pub no_fat_chain: bool,
}

impl ExFatFileEntry {
    pub fn is_directory(&self) -> bool {
        self.attributes & 0x10 != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExFatFatEntry {
    Next(u32),
    EndOfChain,
    Free,
    Bad,
    Reserved,
}

pub struct ExFatClusterReader<'a> {
    reader: &'a mut DiskImageReader,
    metadata: ExFatMetadata,
    partition_end_bytes: u64,
    fat_offset_bytes: u64,
    heap_offset_bytes: u64,
    bitmap: Option<Vec<u8>>,
}

impl<'a> ExFatClusterReader<'a> {
    pub fn new(
        reader: &'a mut DiskImageReader,
        start_lba: u64,
        partition_size: u64,
    ) -> Result<Self> {
        let metadata = exfat::read(reader, start_lba, partition_size)?;

        let partition_end_bytes = metadata
            .partition_offset
            .checked_add(partition_size)
            .context("exFAT partition boundary overflow")?;

        let volume_end_bytes = metadata
            .partition_offset
            .checked_add(metadata.volume_size_bytes)
            .context("exFAT volume boundary overflow")?;

        if volume_end_bytes > partition_end_bytes || partition_end_bytes > reader.size() {
            bail!("exFAT volume exceeds partition or image boundaries");
        }

        let active_fat_offset = u64::from(metadata.fat_offset)
            .checked_add(
                u64::from(metadata.active_fat)
                    .checked_mul(u64::from(metadata.fat_length))
                    .context("exFAT active FAT offset overflow")?,
            )
            .context("exFAT active FAT offset overflow")?;

        let fat_offset_bytes = metadata
            .partition_offset
            .checked_add(
                active_fat_offset
                    .checked_mul(u64::from(metadata.bytes_per_sector))
                    .context("exFAT FAT byte offset overflow")?,
            )
            .context("exFAT FAT image offset overflow")?;

        let heap_offset_bytes = metadata
            .partition_offset
            .checked_add(
                u64::from(metadata.cluster_heap_offset)
                    .checked_mul(u64::from(metadata.bytes_per_sector))
                    .context("exFAT heap byte offset overflow")?,
            )
            .context("exFAT heap image offset overflow")?;

        Ok(Self {
            reader,
            metadata,
            partition_end_bytes,
            fat_offset_bytes,
            heap_offset_bytes,
            bitmap: None,
        })
    }

    pub fn metadata(&self) -> &ExFatMetadata {
        &self.metadata
    }

    fn validate_cluster(&self, cluster: u32) -> Result<()> {
        let maximum_cluster = u64::from(self.metadata.cluster_count)
            .checked_add(1)
            .context("exFAT maximum cluster number overflow")?;

        if cluster < 2 || u64::from(cluster) > maximum_cluster {
            bail!("Invalid exFAT cluster number: {cluster}");
        }

        Ok(())
    }

    fn validate_cluster_allocation(&self, cluster: u32) -> Result<()> {
        if self.bitmap.is_some() && !self.is_cluster_allocated(cluster)? {
            bail!("exFAT cluster {cluster} is not allocated.");
        }

        Ok(())
    }

    fn cluster_offset(&self, cluster: u32) -> Result<u64> {
        self.validate_cluster(cluster)?;

        let cluster_index = u64::from(cluster - 2);

        let relative = cluster_index
            .checked_mul(self.metadata.cluster_size_bytes)
            .context("exFAT cluster offset overflow")?;

        let offset = self
            .heap_offset_bytes
            .checked_add(relative)
            .context("exFAT cluster image offset overflow")?;

        let end = offset
            .checked_add(self.metadata.cluster_size_bytes)
            .context("exFAT cluster boundary overflow")?;

        let volume_end = self
            .metadata
            .partition_offset
            .checked_add(self.metadata.volume_size_bytes)
            .context("exFAT volume boundary overflow")?;

        if end > self.partition_end_bytes || end > volume_end || end > self.reader.size() {
            bail!("exFAT cluster exceeds partition, volume, or image boundaries");
        }

        Ok(offset)
    }

    pub fn read_cluster(&mut self, cluster: u32) -> Result<Vec<u8>> {
        let offset = self.cluster_offset(cluster)?;

        let size = usize::try_from(self.metadata.cluster_size_bytes)
            .context("exFAT cluster size conversion failed")?;

        self.reader
            .read_bytes(offset, size)
            .context("Failed to read exFAT cluster")
    }

    pub fn read_fat_entry(&mut self, cluster: u32) -> Result<ExFatFatEntry> {
        self.validate_cluster(cluster)?;

        let entry_offset = self
            .fat_offset_bytes
            .checked_add(
                u64::from(cluster)
                    .checked_mul(4)
                    .context("exFAT FAT entry offset overflow")?,
            )
            .context("exFAT FAT entry offset overflow")?;

        let entry_end = entry_offset
            .checked_add(4)
            .context("exFAT FAT entry boundary overflow")?;

        let fat_size = u64::from(self.metadata.fat_length)
            .checked_mul(u64::from(self.metadata.bytes_per_sector))
            .context("exFAT FAT size overflow")?;

        let fat_end = self
            .fat_offset_bytes
            .checked_add(fat_size)
            .context("exFAT FAT boundary overflow")?;

        if entry_end > fat_end
            || entry_end > self.partition_end_bytes
            || entry_end > self.reader.size()
        {
            bail!("exFAT FAT entry exceeds partition or image boundaries");
        }

        let bytes = self.reader.read_bytes(entry_offset, 4)?;

        let value = u32::from_le_bytes(
            bytes
                .as_slice()
                .try_into()
                .context("Invalid exFAT FAT entry size")?,
        );

        let maximum_cluster = u64::from(self.metadata.cluster_count)
            .checked_add(1)
            .context("exFAT maximum cluster number overflow")?;

        Ok(match value {
            0 => ExFatFatEntry::Free,
            0xFFFF_FFF7 => ExFatFatEntry::Bad,
            0xFFFF_FFF8..=0xFFFF_FFFF => ExFatFatEntry::EndOfChain,
            0x0000_0001 | 0xFFFF_FFF0..=0xFFFF_FFF6 => ExFatFatEntry::Reserved,
            next if next >= 2 && u64::from(next) <= maximum_cluster => ExFatFatEntry::Next(next),
            _ => ExFatFatEntry::Reserved,
        })
    }

    pub fn read_cluster_chain(&mut self, first_cluster: u32) -> Result<Vec<u8>> {
        self.validate_cluster(first_cluster)?;

        let cluster_size = self.metadata.cluster_size_bytes;

        if cluster_size == 0 || cluster_size > MAX_BUFFERED_BYTES {
            bail!("Unsupported exFAT cluster size.");
        }

        let max_clusters =
            (MAX_BUFFERED_BYTES / cluster_size).min(u64::from(self.metadata.cluster_count));

        let mut output = Vec::new();
        let mut visited = HashSet::new();
        let mut current = first_cluster;

        loop {
            if !visited.insert(current) {
                bail!("Circular exFAT cluster chain detected.");
            }

            let visited_count = u64::try_from(visited.len())
                .context("exFAT visited cluster count conversion failed")?;

            if visited_count > max_clusters {
                bail!("exFAT cluster chain exceeds the read buffer limit.");
            }

            self.validate_cluster_allocation(current)?;

            let output_length =
                u64::try_from(output.len()).context("exFAT output length conversion failed")?;

            let next_length = output_length
                .checked_add(cluster_size)
                .context("exFAT chain buffer size overflow")?;

            if next_length > MAX_BUFFERED_BYTES {
                bail!("exFAT chain exceeds the maximum buffered data limit.");
            }

            let cluster_data = self.read_cluster(current)?;

            output
                .try_reserve(cluster_data.len())
                .context("Unable to reserve exFAT chain buffer")?;

            output.extend_from_slice(&cluster_data);

            match self.read_fat_entry(current)? {
                ExFatFatEntry::Next(next) => current = next,
                ExFatFatEntry::EndOfChain => break,
                ExFatFatEntry::Free => {
                    bail!("Unexpected free cluster in exFAT chain.");
                }
                ExFatFatEntry::Bad => {
                    bail!("Bad cluster encountered in exFAT chain.");
                }
                ExFatFatEntry::Reserved => {
                    bail!("Reserved FAT entry in exFAT chain.");
                }
            }
        }

        Ok(output)
    }

    pub fn read_file_data(
        &mut self,
        first_cluster: u32,
        valid_data_length: u64,
        data_length: u64,
        no_fat_chain: bool,
    ) -> Result<Vec<u8>> {
        if valid_data_length > data_length {
            bail!("exFAT ValidDataLength exceeds DataLength.");
        }

        if data_length == 0 {
            return Ok(Vec::new());
        }

        if data_length > MAX_BUFFERED_BYTES {
            bail!("exFAT file exceeds the maximum buffered data limit.");
        }

        self.validate_cluster(first_cluster)?;

        let cluster_size = self.metadata.cluster_size_bytes;

        if cluster_size == 0 || cluster_size > MAX_BUFFERED_BYTES {
            bail!("Invalid or unsupported exFAT cluster size.");
        }

        let required_clusters = data_length
            .checked_add(cluster_size - 1)
            .context("exFAT file cluster count overflow")?
            / cluster_size;

        if required_clusters > u64::from(self.metadata.cluster_count) {
            bail!("exFAT file length exceeds volume capacity.");
        }

        let output_capacity =
            usize::try_from(data_length).context("exFAT file length conversion failed")?;

        let mut output = Vec::new();

        output
            .try_reserve_exact(output_capacity)
            .context("Unable to reserve exFAT file buffer")?;

        // Unwritten bytes remain zero, as required by exFAT ValidDataLength.
        output.resize(output_capacity, 0);

        let mut current = first_cluster;
        let mut visited = HashSet::new();

        for index in 0..required_clusters {
            self.validate_cluster(current)?;

            if !visited.insert(current) {
                bail!("Circular exFAT file cluster chain detected.");
            }

            self.validate_cluster_allocation(current)?;

            let cluster_start = index
                .checked_mul(cluster_size)
                .context("exFAT cluster data offset overflow")?;

            let valid_bytes = valid_data_length
                .saturating_sub(cluster_start)
                .min(cluster_size);

            // Read only the portion that is known to contain valid file data.
            // The remaining output bytes were initialized to zero above.
            if valid_bytes > 0 {
                let cluster_data = self.read_cluster(current)?;

                let bytes_to_copy = usize::try_from(valid_bytes)
                    .context("exFAT valid data length conversion failed")?;

                let output_start = usize::try_from(cluster_start)
                    .context("exFAT output offset conversion failed")?;

                let output_end = output_start
                    .checked_add(bytes_to_copy)
                    .context("exFAT output boundary overflow")?;

                let source = cluster_data
                    .get(..bytes_to_copy)
                    .context("exFAT cluster data is incomplete")?;

                output
                    .get_mut(output_start..output_end)
                    .context("exFAT output range is out of bounds")?
                    .copy_from_slice(source);
            }

            // Continue validating the allocation chain even when the remaining
            // file data is zero-filled rather than read from disk.
            if index + 1 < required_clusters {
                if no_fat_chain {
                    current = current
                        .checked_add(1)
                        .context("exFAT contiguous cluster number overflow")?;

                    self.validate_cluster(current)?;
                } else {
                    match self.read_fat_entry(current)? {
                        ExFatFatEntry::Next(next) => current = next,
                        ExFatFatEntry::EndOfChain => {
                            bail!("exFAT chain ended before the declared file length.");
                        }
                        ExFatFatEntry::Free => {
                            bail!("Free cluster in exFAT file chain.");
                        }
                        ExFatFatEntry::Bad => {
                            bail!("Bad cluster in exFAT file chain.");
                        }
                        ExFatFatEntry::Reserved => {
                            bail!("Reserved entry in exFAT file chain.");
                        }
                    }
                }
            }
        }

        Ok(output)
    }

    fn directory_bitmap_entry(&self, directory_data: &[u8]) -> Result<Option<(u8, u32, u64)>> {
        let mut active_bitmap = None;

        for entry in directory_data.chunks_exact(ENTRY_SIZE) {
            if entry[0] == 0 {
                break;
            }

            if entry[0] != ENTRY_BITMAP {
                continue;
            }

            let identifier = entry[1];

            if identifier >= self.metadata.number_of_fats {
                bail!("Invalid exFAT Allocation Bitmap identifier.");
            }

            if identifier != self.metadata.active_fat {
                continue;
            }

            if active_bitmap.is_some() {
                bail!("Duplicate Allocation Bitmap for the active exFAT FAT.");
            }

            let first_cluster = u32::from_le_bytes(entry[20..24].try_into()?);
            let data_length = u64::from_le_bytes(entry[24..32].try_into()?);

            if data_length == 0 {
                bail!("Active exFAT Allocation Bitmap has zero length.");
            }

            self.validate_cluster(first_cluster)?;

            active_bitmap = Some((identifier, first_cluster, data_length));
        }

        Ok(active_bitmap)
    }

    pub fn load_allocation_bitmap(&mut self) -> Result<()> {
        // The root directory must be read before the bitmap is available.
        let root = self.read_cluster_chain(self.metadata.root_cluster)?;

        let (_, first_cluster, data_length) = self
            .directory_bitmap_entry(&root)?
            .context("Allocation Bitmap for the active exFAT FAT was not found.")?;

        let required_bytes = u64::from(self.metadata.cluster_count)
            .checked_add(7)
            .context("exFAT allocation bitmap size overflow")?
            / 8;

        if data_length < required_bytes {
            bail!("exFAT Allocation Bitmap is too small for the cluster count.");
        }

        if required_bytes > MAX_BUFFERED_BYTES {
            bail!("exFAT Allocation Bitmap exceeds the supported memory limit.");
        }

        let required_length = usize::try_from(required_bytes)
            .context("exFAT Allocation Bitmap size conversion failed")?;

        let bitmap = self.read_file_data(first_cluster, required_bytes, required_bytes, false)?;

        if bitmap.len() != required_length {
            bail!("Incomplete exFAT Allocation Bitmap.");
        }

        self.bitmap = Some(bitmap);

        Ok(())
    }

    pub fn is_cluster_allocated(&self, cluster: u32) -> Result<bool> {
        self.validate_cluster(cluster)?;

        let bitmap = self
            .bitmap
            .as_ref()
            .context("Allocation Bitmap has not been loaded.")?;

        let bit_index =
            usize::try_from(cluster - 2).context("exFAT bitmap index conversion failed")?;

        let byte_index = bit_index / 8;
        let bit_offset = bit_index % 8;

        let byte = *bitmap
            .get(byte_index)
            .context("exFAT Allocation Bitmap index is out of range")?;

        Ok(byte & (1 << bit_offset) != 0)
    }

    pub fn read_directory(&mut self, first_cluster: u32, no_fat_chain: bool) -> Result<Vec<u8>> {
        self.validate_cluster(first_cluster)?;

        if !no_fat_chain {
            // read_cluster_chain validates allocation when the bitmap exists.
            return self.read_cluster_chain(first_cluster);
        }

        let cluster_size = self.metadata.cluster_size_bytes;

        if cluster_size == 0 || cluster_size > MAX_BUFFERED_BYTES {
            bail!("Unsupported exFAT directory cluster size.");
        }

        let max_clusters = (MAX_BUFFERED_BYTES / cluster_size)
            .min(MAX_DIRECTORY_CLUSTERS)
            .min(u64::from(self.metadata.cluster_count));

        let mut output = Vec::new();
        let mut current = first_cluster;

        for _ in 0..max_clusters {
            self.validate_cluster(current)?;
            self.validate_cluster_allocation(current)?;

            let cluster_data = self.read_cluster(current)?;

            output
                .try_reserve(cluster_data.len())
                .context("Unable to reserve exFAT directory buffer")?;

            output.extend_from_slice(&cluster_data);

            let has_end_marker = cluster_data
                .chunks_exact(ENTRY_SIZE)
                .any(|entry| entry[0] == 0);

            if has_end_marker {
                return Ok(output);
            }

            current = current
                .checked_add(1)
                .context("exFAT contiguous directory cluster overflow")?;
        }

        bail!("exFAT contiguous directory exceeds the supported cluster limit.");
    }

    pub fn parse_directory_entries(data: &[u8]) -> Result<Vec<ExFatFileEntry>> {
        let mut files = Vec::new();
        let mut offset = 0usize;

        while offset
            .checked_add(ENTRY_SIZE)
            .context("exFAT directory offset overflow")?
            <= data.len()
        {
            let primary = &data[offset..offset + ENTRY_SIZE];

            if primary[0] == 0 {
                break;
            }

            if primary[0] != ENTRY_FILE {
                offset += ENTRY_SIZE;
                continue;
            }

            let secondary_count = usize::from(primary[1]);

            if !(2..=18).contains(&secondary_count) {
                bail!("Invalid exFAT secondary entry count.");
            }

            let set_length = secondary_count
                .checked_add(1)
                .and_then(|count| count.checked_mul(ENTRY_SIZE))
                .context("exFAT directory entry set size overflow")?;

            let set_end = offset
                .checked_add(set_length)
                .context("exFAT directory entry set boundary overflow")?;

            let set = data
                .get(offset..set_end)
                .context("Incomplete exFAT directory entry set")?;

            Self::validate_entry_set_checksum(set)?;

            let mut stream: Option<&[u8]> = None;
            let mut name_units = Vec::new();
            let mut name_entry_count = 0usize;

            for secondary in set[ENTRY_SIZE..].chunks_exact(ENTRY_SIZE) {
                match secondary[0] {
                    ENTRY_STREAM => {
                        if stream.replace(secondary).is_some() {
                            bail!("Duplicate exFAT Stream Extension entry.");
                        }
                    }

                    ENTRY_NAME => {
                        name_entry_count = name_entry_count
                            .checked_add(1)
                            .context("exFAT filename entry count overflow")?;

                        for unit in secondary[2..32].chunks_exact(2) {
                            name_units.push(u16::from_le_bytes([unit[0], unit[1]]));
                        }
                    }

                    entry_type => {
                        if entry_type & 0xC0 != 0xC0 {
                            bail!("Invalid secondary entry type in exFAT file entry set.");
                        }

                        if entry_type & 0x20 == 0 {
                            bail!("Unsupported critical exFAT secondary entry.");
                        }
                    }
                }
            }

            let stream = stream.context("Missing exFAT Stream Extension entry")?;

            let name_length = usize::from(stream[3]);

            if name_length == 0 || name_length > 255 {
                bail!("Invalid exFAT file name length.");
            }

            let required_name_entries = name_length
                .checked_add(14)
                .context("exFAT filename entry count overflow")?
                / 15;

            if name_entry_count != required_name_entries {
                bail!("Invalid number of exFAT File Name entries.");
            }

            if name_length > name_units.len() {
                bail!("Incomplete exFAT filename.");
            }

            let name = String::from_utf16(&name_units[..name_length])
                .context("Invalid UTF-16 filename in exFAT directory")?;

            let valid_data_length = u64::from_le_bytes(stream[8..16].try_into()?);

            let first_cluster = u32::from_le_bytes(stream[20..24].try_into()?);

            let data_length = u64::from_le_bytes(stream[24..32].try_into()?);

            if valid_data_length > data_length {
                bail!("exFAT ValidDataLength exceeds DataLength.");
            }

            let flags = stream[1];

            if flags & !0x03 != 0 {
                bail!("Invalid exFAT Stream Extension flags.");
            }

            let no_fat_chain = flags & 0x02 != 0;

            if data_length > 0 && first_cluster < 2 {
                bail!("Invalid first cluster in exFAT file entry.");
            }

            if data_length == 0 && first_cluster != 0 {
                bail!("Empty exFAT file has an unexpected first cluster.");
            }

            files.push(ExFatFileEntry {
                name,
                attributes: u16::from_le_bytes(primary[4..6].try_into()?),
                first_cluster,
                valid_data_length,
                data_length,
                no_fat_chain,
            });

            offset = set_end;
        }

        Ok(files)
    }

    fn validate_entry_set_checksum(set: &[u8]) -> Result<()> {
        if set.len() < ENTRY_SIZE || set.len() % ENTRY_SIZE != 0 {
            bail!("Invalid exFAT directory entry set length.");
        }

        let expected = u16::from_le_bytes(set[2..4].try_into()?);
        let mut checksum = 0u16;

        for (index, byte) in set.iter().enumerate() {
            if index == 2 || index == 3 {
                continue;
            }

            checksum = checksum.rotate_right(1).wrapping_add(u16::from(*byte));
        }

        if checksum != expected {
            bail!("Invalid exFAT directory entry set checksum.");
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{self, OpenOptions},
        io::Write,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    const SECTOR: usize = 512;
    const PARTITION_LBA: usize = 2;
    const VOLUME_SECTORS: usize = 72;
    const CLUSTER_COUNT: u32 = 8;
    const FAT_SECTOR: usize = 24;
    const HEAP_SECTOR: usize = 25;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestImage {
        path: PathBuf,
        bytes: Vec<u8>,
    }

    impl TestImage {
        fn create() -> Self {
            let mut bytes = vec![0u8; (PARTITION_LBA + VOLUME_SECTORS) * SECTOR];

            let partition = PARTITION_LBA * SECTOR;

            // Main and backup boot regions.
            build_boot_region(&mut bytes, partition);
            build_boot_region(&mut bytes, partition + 12 * SECTOR);

            // FAT entries.
            set_fat(&mut bytes, 2, 0xFFFF_FFFF);
            set_fat(&mut bytes, 3, 0xFFFF_FFFF);
            set_fat(&mut bytes, 4, 0xFFFF_FFFF);
            set_fat(&mut bytes, 5, 0xFFFF_FFFF);

            // Root directory contains the active allocation bitmap entry.
            let root = cluster_offset(2);

            bytes[root] = ENTRY_BITMAP;
            bytes[root + 1] = 0;
            bytes[root + 20..root + 24].copy_from_slice(&3u32.to_le_bytes());
            bytes[root + 24..root + 32].copy_from_slice(&1u64.to_le_bytes());

            // Bitmap: clusters 2, 3, 4 and 5 are allocated.
            let bitmap = cluster_offset(3);
            bytes[bitmap] = 0b0000_1111;

            // File data.
            let file = cluster_offset(4);
            bytes[file..file + 5].copy_from_slice(b"HELLO");

            let id = COUNTER.fetch_add(1, Ordering::Relaxed);

            let path = std::env::temp_dir().join(format!(
                "recuvax-exfat-test-{}-{id}.img",
                std::process::id()
            ));

            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap();

            output.write_all(&bytes).unwrap();
            output.sync_all().unwrap();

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
        let cluster_index = (cluster - 2) as usize;

        PARTITION_LBA * SECTOR + HEAP_SECTOR * SECTOR + cluster_index * SECTOR
    }

    fn set_fat(bytes: &mut [u8], cluster: u32, value: u32) {
        let offset = PARTITION_LBA * SECTOR + FAT_SECTOR * SECTOR + cluster as usize * 4;

        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn build_boot_region(bytes: &mut [u8], offset: usize) {
        let boot = &mut bytes[offset..offset + 12 * SECTOR];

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

        let checksum = {
            let mut value = 0u32;

            for (index, byte) in boot[..11 * SECTOR].iter().enumerate() {
                if matches!(index, 106 | 107 | 112) {
                    continue;
                }

                value = value.rotate_right(1).wrapping_add(u32::from(*byte));
            }

            value
        };

        for chunk in boot[11 * SECTOR..12 * SECTOR].chunks_exact_mut(4) {
            chunk.copy_from_slice(&checksum.to_le_bytes());
        }
    }

    fn open_exfat_with_reader<'a>(reader: &'a mut DiskImageReader) -> ExFatClusterReader<'a> {
        ExFatClusterReader::new(
            reader,
            PARTITION_LBA as u64,
            (VOLUME_SECTORS * SECTOR) as u64,
        )
        .unwrap()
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

    fn refresh_entry_set_checksum(set: &mut [u8]) {
        let checksum = entry_set_checksum(set);
        set[2..4].copy_from_slice(&checksum.to_le_bytes());
    }

    fn make_file_entry(name: &str, data: &[u8]) -> Vec<u8> {
        let encoded: Vec<u16> = name.encode_utf16().collect();

        assert!(!encoded.is_empty());
        assert!(encoded.len() <= 255);

        let name_entries = encoded.len().div_ceil(15);
        let secondary_count = 1 + name_entries;

        let mut set = vec![0u8; (secondary_count + 1) * ENTRY_SIZE];

        // File Directory Entry.
        set[0] = ENTRY_FILE;
        set[1] = secondary_count as u8;
        set[4..6].copy_from_slice(&0x20u16.to_le_bytes());

        // Stream Extension.
        let stream = ENTRY_SIZE;
        set[stream] = ENTRY_STREAM;
        set[stream + 1] = 0x02;
        set[stream + 3] = encoded.len() as u8;
        set[stream + 8..stream + 16].copy_from_slice(&(data.len() as u64).to_le_bytes());
        set[stream + 20..stream + 24].copy_from_slice(&4u32.to_le_bytes());
        set[stream + 24..stream + 32].copy_from_slice(&(data.len() as u64).to_le_bytes());

        // File Name entries.
        for (index, chunk) in encoded.chunks(15).enumerate() {
            let start = ENTRY_SIZE * (2 + index);

            set[start] = ENTRY_NAME;

            for (unit_index, unit) in chunk.iter().enumerate() {
                let position = start + 2 + unit_index * 2;
                set[position..position + 2].copy_from_slice(&unit.to_le_bytes());
            }
        }

        let checksum = entry_set_checksum(&set);
        set[2..4].copy_from_slice(&checksum.to_le_bytes());

        set
    }

    #[test]
    fn reads_valid_exfat_metadata() {
        let image = TestImage::create();
        let mut reader = image.open_reader();

        let cluster_reader = open_exfat_with_reader(&mut reader);
        let metadata = cluster_reader.metadata();

        assert_eq!(metadata.bytes_per_sector, 512);
        assert_eq!(metadata.volume_length, 72);
        assert_eq!(metadata.fat_offset, 24);
        assert_eq!(metadata.cluster_heap_offset, 25);
        assert_eq!(metadata.cluster_count, 8);
        assert_eq!(metadata.root_cluster, 2);
        assert!(metadata.backup_boot_region_valid);
    }

    #[test]
    fn reads_fat_end_of_chain() {
        let image = TestImage::create();
        let mut reader = image.open_reader();

        let mut cluster_reader = open_exfat_with_reader(&mut reader);

        assert_eq!(
            cluster_reader.read_fat_entry(2).unwrap(),
            ExFatFatEntry::EndOfChain
        );
    }

    #[test]
    fn reads_fat_next_cluster() {
        let image = TestImage::create();

        let mut bytes = image.bytes.clone();
        set_fat(&mut bytes, 2, 3);
        fs::write(&image.path, &bytes).unwrap();

        let mut reader = image.open_reader();
        let mut cluster_reader = open_exfat_with_reader(&mut reader);

        assert_eq!(
            cluster_reader.read_fat_entry(2).unwrap(),
            ExFatFatEntry::Next(3)
        );
    }

    #[test]
    fn reads_fat_free_cluster() {
        let image = TestImage::create();

        let mut bytes = image.bytes.clone();
        set_fat(&mut bytes, 5, 0);

        fs::write(&image.path, &bytes).unwrap();

        let mut reader = image.open_reader();
        let mut cluster_reader = open_exfat_with_reader(&mut reader);

        assert_eq!(
            cluster_reader.read_fat_entry(5).unwrap(),
            ExFatFatEntry::Free
        );
    }

    #[test]
    fn reads_fat_bad_cluster() {
        let image = TestImage::create();

        let mut bytes = image.bytes.clone();
        set_fat(&mut bytes, 5, 0xFFFF_FFF7);

        fs::write(&image.path, &bytes).unwrap();

        let mut reader = image.open_reader();
        let mut cluster_reader = open_exfat_with_reader(&mut reader);

        assert_eq!(
            cluster_reader.read_fat_entry(5).unwrap(),
            ExFatFatEntry::Bad
        );
    }

    #[test]
    fn reads_fat_reserved_entry() {
        let image = TestImage::create();

        let mut bytes = image.bytes.clone();
        set_fat(&mut bytes, 5, 1);

        fs::write(&image.path, &bytes).unwrap();

        let mut reader = image.open_reader();
        let mut cluster_reader = open_exfat_with_reader(&mut reader);

        assert_eq!(
            cluster_reader.read_fat_entry(5).unwrap(),
            ExFatFatEntry::Reserved
        );
    }

    #[test]
    fn reads_file_data() {
        let image = TestImage::create();
        let mut reader = image.open_reader();

        let mut cluster_reader = open_exfat_with_reader(&mut reader);

        let data = cluster_reader.read_file_data(4, 5, 5, false).unwrap();

        assert_eq!(data, b"HELLO");
    }

    #[test]
    fn loads_allocation_bitmap() {
        let image = TestImage::create();
        let mut reader = image.open_reader();

        let mut cluster_reader = open_exfat_with_reader(&mut reader);

        cluster_reader.load_allocation_bitmap().unwrap();

        assert!(cluster_reader.is_cluster_allocated(2).unwrap());
        assert!(cluster_reader.is_cluster_allocated(3).unwrap());
        assert!(cluster_reader.is_cluster_allocated(4).unwrap());
        assert!(cluster_reader.is_cluster_allocated(5).unwrap());
        assert!(!cluster_reader.is_cluster_allocated(6).unwrap());
    }

    #[test]
    fn reads_allocated_cluster_chain() {
        let image = TestImage::create();
        let mut reader = image.open_reader();

        let mut cluster_reader = open_exfat_with_reader(&mut reader);
        cluster_reader.load_allocation_bitmap().unwrap();

        let data = cluster_reader.read_cluster_chain(4).unwrap();

        assert_eq!(data.len(), SECTOR);
        assert_eq!(&data[..5], b"HELLO");
    }

    #[test]
    fn rejects_unallocated_cluster_chain() {
        let image = TestImage::create();
        let mut reader = image.open_reader();

        let mut cluster_reader = open_exfat_with_reader(&mut reader);
        cluster_reader.load_allocation_bitmap().unwrap();

        assert!(cluster_reader.read_cluster_chain(6).is_err());
    }

    #[test]
    fn reads_directory_entries_with_unicode_filename() {
        let set = make_file_entry("résumé.txt", b"HELLO");

        let entries = ExFatClusterReader::parse_directory_entries(&set).unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "résumé.txt");
        assert_eq!(entries[0].first_cluster, 4);
        assert_eq!(entries[0].data_length, 5);
        assert_eq!(entries[0].valid_data_length, 5);
        assert!(!entries[0].is_directory());
    }

    #[test]
    fn rejects_directory_entry_with_invalid_checksum() {
        let mut set = make_file_entry("hello.txt", b"HELLO");

        set[40] ^= 0x01;

        assert!(ExFatClusterReader::parse_directory_entries(&set).is_err());
    }

    #[test]
    fn rejects_circular_cluster_chain() {
        let image = TestImage::create();

        let mut bytes = image.bytes.clone();
        set_fat(&mut bytes, 4, 5);
        set_fat(&mut bytes, 5, 4);

        fs::write(&image.path, &bytes).unwrap();

        let mut reader = image.open_reader();
        let mut cluster_reader = open_exfat_with_reader(&mut reader);

        assert!(cluster_reader.read_cluster_chain(4).is_err());
    }

    #[test]
    fn source_image_is_unchanged_after_exfat_reads() {
        let image = TestImage::create();
        let original = fs::read(&image.path).unwrap();

        {
            let mut reader = image.open_reader();
            let mut cluster_reader = open_exfat_with_reader(&mut reader);

            cluster_reader.load_allocation_bitmap().unwrap();
            let _ = cluster_reader.read_file_data(4, 5, 5, false).unwrap();
            let _ = cluster_reader.read_directory(2, false).unwrap();
        }

        let after = fs::read(&image.path).unwrap();

        assert_eq!(original, after);
    }

    #[test]
    fn reads_contiguous_file_data_across_clusters() {
        let image = TestImage::create();

        let mut bytes = image.bytes.clone();
        let second_cluster = cluster_offset(5);
        bytes[second_cluster] = b'B';
        fs::write(&image.path, &bytes).unwrap();

        let mut reader = image.open_reader();
        let mut cluster_reader = open_exfat_with_reader(&mut reader);
        cluster_reader.load_allocation_bitmap().unwrap();

        let data = cluster_reader.read_file_data(4, 513, 513, true).unwrap();

        assert_eq!(data.len(), 513);
        assert_eq!(data[512], b'B');
    }

    #[test]
    fn reads_fat_linked_file_data_across_clusters() {
        let image = TestImage::create();

        let mut bytes = image.bytes.clone();
        set_fat(&mut bytes, 4, 5);
        bytes[cluster_offset(5)] = b'B';
        fs::write(&image.path, &bytes).unwrap();

        let mut reader = image.open_reader();
        let mut cluster_reader = open_exfat_with_reader(&mut reader);
        cluster_reader.load_allocation_bitmap().unwrap();

        let data = cluster_reader.read_file_data(4, 513, 513, false).unwrap();

        assert_eq!(data.len(), 513);
        assert_eq!(data[512], b'B');
    }

    #[test]
    fn rejects_file_data_when_fat_chain_ends_too_early() {
        let image = TestImage::create();
        let mut reader = image.open_reader();

        let mut cluster_reader = open_exfat_with_reader(&mut reader);
        cluster_reader.load_allocation_bitmap().unwrap();

        assert!(cluster_reader.read_file_data(4, 513, 513, false).is_err());
    }

    #[test]
    fn rejects_unallocated_file_data() {
        let image = TestImage::create();
        let mut reader = image.open_reader();

        let mut cluster_reader = open_exfat_with_reader(&mut reader);
        cluster_reader.load_allocation_bitmap().unwrap();

        assert!(cluster_reader.read_file_data(6, 1, 1, false).is_err());
    }

    #[test]
    fn rejects_allocation_bitmap_with_zero_length() {
        let image = TestImage::create();

        let mut bytes = image.bytes.clone();
        let root = cluster_offset(2);

        bytes[root + 24..root + 32].copy_from_slice(&0u64.to_le_bytes());
        fs::write(&image.path, &bytes).unwrap();

        let mut reader = image.open_reader();
        let mut cluster_reader = open_exfat_with_reader(&mut reader);

        assert!(cluster_reader.load_allocation_bitmap().is_err());
    }

    #[test]
    fn rejects_duplicate_active_allocation_bitmap() {
        let image = TestImage::create();

        let mut bytes = image.bytes.clone();
        let root = cluster_offset(2);
        let duplicate = root + ENTRY_SIZE;

        bytes[duplicate] = ENTRY_BITMAP;
        bytes[duplicate + 1] = 0;
        bytes[duplicate + 20..duplicate + 24].copy_from_slice(&3u32.to_le_bytes());
        bytes[duplicate + 24..duplicate + 32].copy_from_slice(&1u64.to_le_bytes());

        fs::write(&image.path, &bytes).unwrap();

        let mut reader = image.open_reader();
        let mut cluster_reader = open_exfat_with_reader(&mut reader);

        assert!(cluster_reader.load_allocation_bitmap().is_err());
    }

    #[test]
    fn reads_contiguous_directory_across_clusters() {
        let image = TestImage::create();

        let mut bytes = image.bytes.clone();

        let first = cluster_offset(4);
        let second = cluster_offset(5);

        for entry in bytes[first..first + SECTOR].chunks_exact_mut(ENTRY_SIZE) {
            entry[0] = ENTRY_BITMAP;
        }

        bytes[second..second + SECTOR].fill(0);

        fs::write(&image.path, &bytes).unwrap();

        let mut reader = image.open_reader();
        let mut cluster_reader = open_exfat_with_reader(&mut reader);
        cluster_reader.load_allocation_bitmap().unwrap();

        let directory = cluster_reader.read_directory(4, true).unwrap();

        assert_eq!(directory.len(), SECTOR * 2);
    }

    #[test]
    fn reads_fat_linked_directory_across_clusters() {
        let image = TestImage::create();

        let mut bytes = image.bytes.clone();

        set_fat(&mut bytes, 4, 5);

        let first = cluster_offset(4);
        let second = cluster_offset(5);

        for entry in bytes[first..first + SECTOR].chunks_exact_mut(ENTRY_SIZE) {
            entry[0] = ENTRY_BITMAP;
        }

        bytes[second..second + SECTOR].fill(0);

        fs::write(&image.path, &bytes).unwrap();

        let mut reader = image.open_reader();
        let mut cluster_reader = open_exfat_with_reader(&mut reader);
        cluster_reader.load_allocation_bitmap().unwrap();

        let directory = cluster_reader.read_directory(4, false).unwrap();

        assert_eq!(directory.len(), SECTOR * 2);
    }

    #[test]
    fn rejects_invalid_stream_extension_flags() {
        let mut set = make_file_entry("hello.txt", b"HELLO");

        set[ENTRY_SIZE + 1] = 0x80;
        refresh_entry_set_checksum(&mut set);

        assert!(ExFatClusterReader::parse_directory_entries(&set).is_err());
    }

    #[test]
    fn rejects_duplicate_stream_extension() {
        let mut set = make_file_entry("hello.txt", b"HELLO");

        set[ENTRY_SIZE * 2] = ENTRY_STREAM;
        refresh_entry_set_checksum(&mut set);

        assert!(ExFatClusterReader::parse_directory_entries(&set).is_err());
    }

    #[test]
    fn rejects_unknown_critical_secondary_entry() {
        let mut set = make_file_entry("hello.txt", b"HELLO");

        // 0xC2: in-use, secondary, critical, but unsupported.
        set[ENTRY_SIZE * 2] = 0xC2;
        refresh_entry_set_checksum(&mut set);

        assert!(ExFatClusterReader::parse_directory_entries(&set).is_err());
    }

    #[test]
    fn rejects_invalid_secondary_entry_type() {
        let mut set = make_file_entry("hello.txt", b"HELLO");

        set[ENTRY_SIZE * 2] = 0x01;
        refresh_entry_set_checksum(&mut set);

        assert!(ExFatClusterReader::parse_directory_entries(&set).is_err());
    }

    #[test]
    fn zero_fills_file_data_after_valid_data_length() {
        let image = TestImage::create();

        let mut reader = image.open_reader();
        let mut cluster_reader = open_exfat_with_reader(&mut reader);
        cluster_reader.load_allocation_bitmap().unwrap();

        let data = cluster_reader.read_file_data(4, 2, 5, false).unwrap();

        assert_eq!(data, b"HE\0\0\0");
    }

    #[test]
    fn zero_fills_entire_file_when_valid_data_length_is_zero() {
        let image = TestImage::create();

        let mut reader = image.open_reader();
        let mut cluster_reader = open_exfat_with_reader(&mut reader);
        cluster_reader.load_allocation_bitmap().unwrap();

        let data = cluster_reader.read_file_data(4, 0, 5, false).unwrap();

        assert_eq!(data, vec![0; 5]);
    }

    #[test]
    fn rejects_valid_data_length_greater_than_data_length() {
        let image = TestImage::create();

        let mut reader = image.open_reader();
        let mut cluster_reader = open_exfat_with_reader(&mut reader);

        assert!(cluster_reader.read_file_data(4, 6, 5, false).is_err());
    }
}
