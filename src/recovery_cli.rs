use anyhow::{Context, Result};
use dialoguer::{Input, Select, theme::ColorfulTheme};
use std::path::{Path, PathBuf};

use crate::config::{Settings, load_settings};
use crate::disk::reader::DiskImageReader;
use crate::filesystem::{
    detector::{self, FileSystem},
    directory::{
        entries::DirectoryEntry,
        exfat::{ExFatClusterReader, ExFatFileEntry},
        fat32::Fat32ClusterReader,
    },
    recovery, recovery_exfat,
};
use crate::partition::{gpt, mbr};
use crate::recovery::{RecoveryRecord, write_report};

struct PartitionCandidate {
    index: usize,
    start_lba: u64,
    size_bytes: u64,
    filesystem: FileSystem,
}

fn discover_supported_partitions(reader: &mut DiskImageReader) -> Result<Vec<PartitionCandidate>> {
    let mut candidates = Vec::new();

    if reader.sector_count() < 2 {
        anyhow::bail!("Disk image is too small.");
    }

    let sector = reader.read_sector(1)?;

    if &sector[0..8] == b"EFI PART" {
        let partitions = gpt::parse(reader)?;

        for partition in partitions {
            let size = partition.size_bytes();
            let filesystem = detector::detect(reader, partition.first_lba, size)?;

            if matches!(filesystem, FileSystem::Fat32 | FileSystem::ExFat) {
                candidates.push(PartitionCandidate {
                    index: partition.index,
                    start_lba: partition.first_lba,
                    size_bytes: size,
                    filesystem,
                });
            }
        }
    } else {
        let partitions = mbr::parse(reader)?;

        for partition in partitions {
            let start_lba = u64::from(partition.start_lba);
            let size = partition.size_bytes();
            let filesystem = detector::detect(reader, start_lba, size)?;

            if matches!(filesystem, FileSystem::Fat32 | FileSystem::ExFat) {
                candidates.push(PartitionCandidate {
                    index: partition.index,
                    start_lba,
                    size_bytes: size,
                    filesystem,
                });
            }
        }
    }

    Ok(candidates)
}

/// Ask for the output directory using the configured default.
fn output_directory(settings: &Settings) -> Result<PathBuf> {
    let path: String = Input::with_theme(&ColorfulTheme::default())
        .with_prompt("Recovery output directory")
        .default(settings.quick_recovery_directory.clone())
        .interact_text()?;

    let path = PathBuf::from(path.trim());

    if path.as_os_str().is_empty() {
        anyhow::bail!("Output directory cannot be empty.");
    }

    Ok(path)
}

/// Write a report without treating report failure as recovery failure.
fn export_recovery_report(output_dir: &Path, records: &[RecoveryRecord]) {
    match write_report(output_dir, records) {
        Ok(path) => {
            println!("Recovery report: {}", path.display());
        }
        Err(error) => {
            eprintln!(
                "Warning: Files were recovered, but the JSON report could not be saved: {error:#}"
            );
        }
    }
}

// -----------------------------------------------------------------------------
// FAT32 recovery
// -----------------------------------------------------------------------------

fn recover_single_file(
    reader: &mut Fat32ClusterReader<'_>,
    entry: &DirectoryEntry,
    source_image: &Path,
    settings: &Settings,
) -> Result<()> {
    let output = output_directory(settings)?;

    let record = recovery::recover_file_with_metadata(reader, entry, &output, source_image)?;

    println!("\nRecovered successfully!");
    println!("Output: {}", record.output_path);
    println!("Source cluster: {:?}", record.source_cluster);

    export_recovery_report(&output, &[record]);

    Ok(())
}

fn recover_selected_directory(
    reader: &mut Fat32ClusterReader<'_>,
    entry: &DirectoryEntry,
    source_image: &Path,
    settings: &Settings,
) -> Result<()> {
    let output = output_directory(settings)?.join(&entry.name);

    let records = recovery::recover_directory_with_metadata(
        reader,
        entry.first_cluster,
        &output,
        source_image,
    )?;

    println!("\nRecovered {} files.", records.len());
    println!("Output: {}", output.display());

    export_recovery_report(&output, &records);

    Ok(())
}

fn recover_current_directory(
    reader: &mut Fat32ClusterReader<'_>,
    cluster: u32,
    source_image: &Path,
    settings: &Settings,
) -> Result<()> {
    let output = output_directory(settings)?;

    let records =
        recovery::recover_directory_with_metadata(reader, cluster, &output, source_image)?;

    println!("\nRecovered {} files.", records.len());
    println!("Output: {}", output.display());

    export_recovery_report(&output, &records);

    Ok(())
}

fn browse_fat32_directory(
    reader: &mut Fat32ClusterReader<'_>,
    root_cluster: u32,
    source_image: &Path,
    settings: &Settings,
) -> Result<()> {
    let mut stack = vec![(root_cluster, String::from("/"))];

    loop {
        let (current_cluster, current_name) = stack
            .last()
            .context("Directory navigation stack is empty")?;

        println!("\n========== QUICK RECOVERY: FAT32 ==========");
        println!("Current directory: {current_name}");
        println!("Cluster: {current_cluster}");

        let entries = reader.read_directory(*current_cluster)?;

        let mut options = vec!["Recover current directory".to_string()];

        for entry in &entries {
            let label = if entry.is_directory() {
                format!("[DIR]  {}", entry.name)
            } else {
                format!("[FILE] {} ({} bytes)", entry.name, entry.size)
            };

            options.push(label);
        }

        if stack.len() > 1 {
            options.push("Go to parent directory".to_string());
        }

        options.push("Cancel".to_string());

        let selection = Select::with_theme(&ColorfulTheme::default())
            .with_prompt("Select an item")
            .items(&options)
            .default(0)
            .interact()?;

        if selection == 0 {
            match recover_current_directory(reader, *current_cluster, source_image, settings) {
                Ok(()) => {}
                Err(error) => eprintln!("\nRecovery failed: {error:#}"),
            }

            continue;
        }

        if selection <= entries.len() {
            let entry = entries[selection - 1].clone();

            if entry.is_directory() {
                let actions = ["Open directory", "Recover directory", "Back"];

                let action = Select::with_theme(&ColorfulTheme::default())
                    .with_prompt(&entry.name)
                    .items(actions)
                    .default(0)
                    .interact()?;

                match action {
                    0 => {
                        stack.push((entry.first_cluster, entry.name.clone()));
                    }
                    1 => match recover_selected_directory(reader, &entry, source_image, settings) {
                        Ok(()) => {}
                        Err(error) => {
                            eprintln!("\nRecovery failed: {error:#}");
                        }
                    },
                    _ => {}
                }
            } else {
                match recover_single_file(reader, &entry, source_image, settings) {
                    Ok(()) => {}
                    Err(error) => {
                        eprintln!("\nRecovery failed: {error:#}");
                    }
                }
            }

            continue;
        }

        let parent_index = entries.len() + 1;

        if stack.len() > 1 && selection == parent_index {
            stack.pop();
            continue;
        }

        break;
    }

    Ok(())
}

// -----------------------------------------------------------------------------
// exFAT recovery
// -----------------------------------------------------------------------------

fn recover_exfat_single_file(
    reader: &mut ExFatClusterReader<'_>,
    entry: &ExFatFileEntry,
    source_image: &Path,
    settings: &Settings,
) -> Result<()> {
    let output = output_directory(settings)?;

    let record =
        recovery_exfat::recover_file_with_metadata(reader, entry, &output, source_image, settings)?;

    println!("\nRecovered successfully!");
    println!("Output: {}", record.output_path);
    println!("Source cluster: {:?}", record.source_cluster);

    export_recovery_report(&output, &[record]);

    Ok(())
}

fn recover_exfat_selected_directory(
    reader: &mut ExFatClusterReader<'_>,
    entry: &ExFatFileEntry,
    source_image: &Path,
    settings: &Settings,
) -> Result<()> {
    recovery_exfat::validate_entry_name(&entry.name)?;

    if entry.first_cluster < 2 {
        anyhow::bail!("Invalid directory cluster for {}", entry.name);
    }

    let base_output = output_directory(settings)?;

    let output = recovery_exfat::create_recovery_root(&base_output, &entry.name)?;

    let records = recovery_exfat::recover_directory_with_metadata(
        reader,
        entry.first_cluster,
        entry.no_fat_chain,
        &output,
        source_image,
        settings,
    )?;

    println!("\nRecovered {} files.", records.len());
    println!("Output: {}", output.display());

    export_recovery_report(&output, &records);

    Ok(())
}

fn recover_exfat_current_directory(
    reader: &mut ExFatClusterReader<'_>,
    cluster: u32,
    no_fat_chain: bool,
    source_image: &Path,
    settings: &Settings,
) -> Result<()> {
    let output = output_directory(settings)?;

    let records = recovery_exfat::recover_directory_with_metadata(
        reader,
        cluster,
        no_fat_chain,
        &output,
        source_image,
        settings,
    )?;

    println!("\nRecovered {} files.", records.len());
    println!("Output: {}", output.display());

    export_recovery_report(&output, &records);

    Ok(())
}

fn browse_exfat_directory(
    reader: &mut ExFatClusterReader<'_>,
    root_cluster: u32,
    source_image: &Path,
    settings: &Settings,
) -> Result<()> {
    // The root directory is FAT-chained. Child directories carry their own
    // no_fat_chain flag from the exFAT Stream Extension entry.
    let mut stack = vec![(root_cluster, String::from("/"), false)];

    loop {
        let (current_cluster, current_name, current_no_fat_chain) = stack
            .last()
            .context("Directory navigation stack is empty")?;

        println!("\n========== QUICK RECOVERY: exFAT ==========");
        println!("Current directory: {current_name}");
        println!("Cluster: {current_cluster}");
        println!("No FAT chain: {current_no_fat_chain}");

        let directory_data = reader.read_directory(*current_cluster, *current_no_fat_chain)?;

        let entries = ExFatClusterReader::parse_directory_entries(&directory_data)?;

        let mut options = vec!["Recover current directory".to_string()];

        for entry in &entries {
            let label = if entry.is_directory() {
                format!("[DIR]  {}", entry.name)
            } else {
                format!("[FILE] {} ({} bytes)", entry.name, entry.data_length)
            };

            options.push(label);
        }

        if stack.len() > 1 {
            options.push("Go to parent directory".to_string());
        }

        options.push("Cancel".to_string());

        let selection = Select::with_theme(&ColorfulTheme::default())
            .with_prompt("Select an item")
            .items(&options)
            .default(0)
            .interact()?;

        if selection == 0 {
            match recover_exfat_current_directory(
                reader,
                *current_cluster,
                *current_no_fat_chain,
                source_image,
                settings,
            ) {
                Ok(()) => {}
                Err(error) => eprintln!("\nRecovery failed: {error:#}"),
            }

            continue;
        }

        if selection <= entries.len() {
            let entry = entries[selection - 1].clone();

            if entry.is_directory() {
                let actions = ["Open directory", "Recover directory", "Back"];

                let action = Select::with_theme(&ColorfulTheme::default())
                    .with_prompt(&entry.name)
                    .items(actions)
                    .default(0)
                    .interact()?;

                match action {
                    0 => {
                        if let Err(error) = recovery_exfat::validate_entry_name(&entry.name) {
                            eprintln!("\nInvalid directory name: {error:#}");
                            continue;
                        }

                        if entry.first_cluster < 2 {
                            eprintln!("\nInvalid directory cluster: {}", entry.first_cluster);
                            continue;
                        }

                        stack.push((entry.first_cluster, entry.name.clone(), entry.no_fat_chain));
                    }
                    1 => match recover_exfat_selected_directory(
                        reader,
                        &entry,
                        source_image,
                        settings,
                    ) {
                        Ok(()) => {}
                        Err(error) => {
                            eprintln!("\nRecovery failed: {error:#}");
                        }
                    },
                    _ => {}
                }
            } else {
                match recover_exfat_single_file(reader, &entry, source_image, settings) {
                    Ok(()) => {}
                    Err(error) => {
                        eprintln!("\nRecovery failed: {error:#}");
                    }
                }
            }

            continue;
        }

        let parent_index = entries.len() + 1;

        if stack.len() > 1 && selection == parent_index {
            stack.pop();
            continue;
        }

        break;
    }

    Ok(())
}

// -----------------------------------------------------------------------------
// Quick Recovery entry point
// -----------------------------------------------------------------------------

pub fn run() -> Result<()> {
    println!("\n========== QUICK RECOVERY ==========");

    let settings = load_settings()?;

    println!(
        "Default output directory: {}",
        settings.quick_recovery_directory
    );

    let image_path: String = Input::with_theme(&ColorfulTheme::default())
        .with_prompt("Enter disk image path")
        .interact_text()?;

    let source_image = PathBuf::from(image_path.trim());

    let mut reader = DiskImageReader::open(&source_image)?;

    println!("\nScanning partitions...");

    let partitions = discover_supported_partitions(&mut reader)?;

    if partitions.is_empty() {
        println!("No supported FAT32 or exFAT partitions found.");
        return Ok(());
    }

    let options: Vec<String> = partitions
        .iter()
        .map(|partition| {
            format!(
                "Partition #{} | {} | Start LBA: {} | Size: {} MB",
                partition.index,
                partition.filesystem,
                partition.start_lba,
                partition.size_bytes / (1024 * 1024)
            )
        })
        .collect();

    let selection = Select::with_theme(&ColorfulTheme::default())
        .with_prompt("Select supported partition")
        .items(&options)
        .default(0)
        .interact()?;

    let partition = &partitions[selection];

    match partition.filesystem {
        FileSystem::Fat32 => {
            let mut fat_reader =
                Fat32ClusterReader::new(&mut reader, partition.start_lba, partition.size_bytes)?;

            let root_cluster = fat_reader.metadata().root_cluster;

            println!("\nFAT32 partition selected.");
            println!("Root cluster: {root_cluster}");

            browse_fat32_directory(&mut fat_reader, root_cluster, &source_image, &settings)?;
        }

        FileSystem::ExFat => {
            let mut exfat_reader =
                ExFatClusterReader::new(&mut reader, partition.start_lba, partition.size_bytes)?;

            // Load the allocation bitmap before browsing. Subsequent cluster
            // reads can then reject clusters marked as unallocated.
            exfat_reader.load_allocation_bitmap()?;

            let root_cluster = exfat_reader.metadata().root_cluster;

            println!("\nexFAT partition selected.");
            println!("Root cluster: {root_cluster}");
            println!("Allocation Bitmap: loaded");

            browse_exfat_directory(&mut exfat_reader, root_cluster, &source_image, &settings)?;
        }

        _ => {
            anyhow::bail!("Selected partition has an unsupported filesystem.");
        }
    }

    Ok(())
}
