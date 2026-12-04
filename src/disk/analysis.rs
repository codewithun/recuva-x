use anyhow::Result;

use super::reader::{DiskImageReader, SECTOR_SIZE};
use crate::filesystem::{detector, metadata};
use crate::partition::{gpt, mbr};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartitionScheme {
    Gpt,
    Mbr,
    Unknown,
}

impl std::fmt::Display for PartitionScheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Gpt => "GPT",
            Self::Mbr => "MBR",
            Self::Unknown => "UNKNOWN",
        };

        write!(f, "{name}")
    }
}

#[derive(Debug, Clone)]
pub struct PartitionInfo {
    pub index: usize,
    pub name: Option<String>,
    pub type_description: String,
    pub start_lba: u64,
    pub sectors: u64,
    pub size_bytes: u64,
    pub filesystem: String,
    pub metadata: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DiskAnalysis {
    pub path: String,
    pub size_bytes: u64,
    pub sector_count: u64,
    pub partition_scheme: PartitionScheme,
    pub first_sector_preview: String,
    pub partitions: Vec<PartitionInfo>,
    pub warnings: Vec<String>,
}

impl DiskAnalysis {
    pub fn print_report(&self, heading: &str) {
        println!("\n========== {heading} ==========");

        println!("Source       : {}", self.path);
        println!("Size         : {} bytes", self.size_bytes);
        println!("Sectors      : {}", self.sector_count);
        println!("Sector Size  : {} bytes", SECTOR_SIZE);
        println!("Partition    : {}", self.partition_scheme);

        if !self.first_sector_preview.is_empty() {
            println!("\nFirst 16 bytes:");
            println!("  {}", self.first_sector_preview);
        }

        println!("\n========== PARTITIONS ==========");

        if self.partitions.is_empty() {
            println!("No allocated partitions found.");
        }

        for partition in &self.partitions {
            println!("\nPartition #{}", partition.index);

            if let Some(name) = &partition.name {
                println!("  Name          : {name}");
            }

            println!("  Type          : {}", partition.type_description);
            println!("  Start LBA     : {}", partition.start_lba);
            println!("  Sectors       : {}", partition.sectors);
            println!("  Size          : {} bytes", partition.size_bytes);
            println!("  Filesystem    : {}", partition.filesystem);

            for line in &partition.metadata {
                println!("  {line}");
            }
        }

        if !self.warnings.is_empty() {
            println!("\n========== WARNINGS ==========");

            for warning in &self.warnings {
                println!("  [!] {warning}");
            }
        }

        println!("\n================================");
    }
}

pub fn analyze(path: &str) -> Result<DiskAnalysis> {
    let mut reader = DiskImageReader::open(path)?;
    analyze_reader(&mut reader)
}

pub fn analyze_reader(reader: &mut DiskImageReader) -> Result<DiskAnalysis> {
    let mut result = DiskAnalysis {
        path: reader.path().display().to_string(),
        size_bytes: reader.size(),
        sector_count: reader.sector_count(),
        partition_scheme: PartitionScheme::Unknown,
        first_sector_preview: String::new(),
        partitions: Vec::new(),
        warnings: Vec::new(),
    };

    if reader.size() < SECTOR_SIZE {
        result.warnings.push(
            "Image is smaller than one standard sector; partition analysis was skipped."
                .to_string(),
        );

        return Ok(result);
    }

    let first_sector = reader.read_sector(0)?;

    result.first_sector_preview = first_sector[..16]
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(" ");

    let has_mbr_signature = first_sector[510] == 0x55 && first_sector[511] == 0xAA;

    let has_gpt_signature = if reader.size() >= SECTOR_SIZE * 2 {
        let second_sector = reader.read_sector(1)?;
        &second_sector[..8] == b"EFI PART"
    } else {
        false
    };

    // GPT ANALYSIS
    if has_gpt_signature {
        result.partition_scheme = PartitionScheme::Gpt;

        let partitions = gpt::parse(reader)?;

        for partition in partitions {
            let start_lba = partition.first_lba;
            let sectors = partition.last_lba - partition.first_lba + 1;
            let size_bytes = partition.size_bytes();

            let filesystem = detector::detect(reader, start_lba, size_bytes)?;

            let metadata = collect_filesystem_metadata(
                reader,
                &filesystem,
                start_lba,
                size_bytes,
                &mut result.warnings,
            );

            result.partitions.push(PartitionInfo {
                index: partition.index,
                name: Some(partition.name),
                type_description: format!("GUID {}", partition.type_guid),
                start_lba,
                sectors,
                size_bytes,
                filesystem: filesystem.to_string(),
                metadata,
            });
        }
    }
    // MBR ANALYSIS
    else if has_mbr_signature {
        result.partition_scheme = PartitionScheme::Mbr;

        let partitions = mbr::parse(reader)?;

        for partition in partitions {
            let start_lba = u64::from(partition.start_lba);
            let sectors = u64::from(partition.sectors);
            let size_bytes = partition.size_bytes();

            let filesystem = detector::detect(reader, start_lba, size_bytes)?;

            let metadata = collect_filesystem_metadata(
                reader,
                &filesystem,
                start_lba,
                size_bytes,
                &mut result.warnings,
            );

            result.partitions.push(PartitionInfo {
                index: partition.index,
                name: None,
                type_description: format!(
                    "0x{:02X} ({}){}",
                    partition.partition_type,
                    mbr::partition_type_name(partition.partition_type),
                    if partition.bootable { ", bootable" } else { "" }
                ),
                start_lba,
                sectors,
                size_bytes,
                filesystem: filesystem.to_string(),
                metadata,
            });
        }
    } else {
        result
            .warnings
            .push("No recognized MBR or GPT partition signature was found.".to_string());
    }

    if result.partitions.is_empty() && result.partition_scheme != PartitionScheme::Unknown {
        result
            .warnings
            .push("The partition table contains no allocated partitions.".to_string());
    }

    Ok(result)
}

fn collect_filesystem_metadata(
    reader: &mut DiskImageReader,
    filesystem: &detector::FileSystem,
    start_lba: u64,
    partition_size: u64,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    if *filesystem != detector::FileSystem::Fat32 {
        return Vec::new();
    }

    match metadata::fat32::read(reader, start_lba, partition_size) {
        Ok(info) => vec![
            "FAT32 Metadata:".to_string(),
            format!("    Bytes per Sector    : {}", info.bytes_per_sector),
            format!("    Sectors per Cluster : {}", info.sectors_per_cluster),
            format!(
                "    Cluster Size        : {} bytes",
                info.cluster_size_bytes
            ),
            format!("    Reserved Sectors    : {}", info.reserved_sectors),
            format!("    Number of FATs      : {}", info.number_of_fats),
            format!("    Total Sectors       : {}", info.total_sectors),
            format!(
                "    FAT Size            : {} sectors",
                info.fat_size_sectors
            ),
            format!("    Root Cluster        : {}", info.root_cluster),
            format!("    Data Clusters       : {}", info.data_cluster_count),
            format!(
                "    FAT Capacity        : {} entries",
                info.fat_capacity_entries
            ),
            format!("    Volume Size         : {} bytes", info.volume_size_bytes),
        ],
        Err(error) => {
            warnings.push(format!(
                "FAT32 metadata could not be read at LBA {start_lba}: {error:#}"
            ));

            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_ID: AtomicU64 = AtomicU64::new(0);

    fn with_image<T>(image: &[u8], test: impl FnOnce(&mut DiskImageReader) -> T) -> T {
        let id = TEST_ID.fetch_add(1, Ordering::Relaxed);

        let path =
            std::env::temp_dir().join(format!("recuva-x-analysis-{}-{id}.img", std::process::id()));

        fs::write(&path, image).expect("Failed to create test image");

        let mut reader = DiskImageReader::open(&path).expect("Failed to open test image");

        let result = test(&mut reader);

        drop(reader);

        fs::remove_file(path).expect("Failed to remove test image");

        result
    }

    #[test]
    fn reports_image_smaller_than_one_sector() {
        with_image(&[0u8; 128], |reader| {
            let result = analyze_reader(reader).unwrap();

            assert_eq!(result.partition_scheme, PartitionScheme::Unknown);
            assert!(result.partitions.is_empty());
            assert_eq!(result.warnings.len(), 1);
        });
    }

    #[test]
    fn detects_unknown_partition_scheme() {
        with_image(&vec![0u8; 4096], |reader| {
            let result = analyze_reader(reader).unwrap();

            assert_eq!(result.partition_scheme, PartitionScheme::Unknown);
            assert!(result.partitions.is_empty());

            assert!(
                result
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("No recognized MBR or GPT"))
            );
        });
    }

    #[test]
    fn detects_empty_mbr_partition_table() {
        let mut image = vec![0u8; 4096];

        image[510] = 0x55;
        image[511] = 0xAA;

        with_image(&image, |reader| {
            let result = analyze_reader(reader).unwrap();

            assert_eq!(result.partition_scheme, PartitionScheme::Mbr);
            assert!(result.partitions.is_empty());
            assert!(!result.warnings.is_empty());
        });
    }
}
