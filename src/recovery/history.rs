use anyhow::{Context, Result};
use dialoguer::{Select, theme::ColorfulTheme};
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::config::load_settings;

use super::report::RecoveryReport;

struct HistoryEntry {
    path: PathBuf,
    report: RecoveryReport,
}

fn is_report_filename(name: &str) -> bool {
    name == "recovery-report.json"
        || (name.starts_with("recovery-report-") && name.ends_with(".json"))
}

fn normalized_directory_path(path: &Path) -> Result<PathBuf> {
    if let Ok(canonical) = fs::canonicalize(path) {
        return Ok(canonical);
    }

    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };

    let mut normalized = PathBuf::new();

    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }

    Ok(normalized)
}

fn load_reports(directory: &Path) -> Result<(Vec<HistoryEntry>, Vec<String>)> {
    let mut entries = Vec::new();
    let mut warnings = Vec::new();

    if !directory.exists() {
        return Ok((entries, warnings));
    }

    if !directory.is_dir() {
        anyhow::bail!("History path is not a directory: {}", directory.display());
    }

    let directory_entries = fs::read_dir(directory).context("Failed to read history directory")?;

    for item in directory_entries {
        let item = match item {
            Ok(item) => item,
            Err(error) => {
                warnings.push(format!("Failed to read directory entry: {error}"));
                continue;
            }
        };

        let path = item.path();

        if !path.is_file() {
            continue;
        }

        let Some(filename) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };

        if !is_report_filename(filename) {
            continue;
        }

        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) => {
                warnings.push(format!(
                    "{}: failed to read report: {error}",
                    path.display()
                ));
                continue;
            }
        };

        match serde_json::from_str::<RecoveryReport>(&content) {
            Ok(report) => entries.push(HistoryEntry { path, report }),
            Err(error) => {
                warnings.push(format!("{}: invalid report JSON: {error}", path.display()));
            }
        }
    }

    Ok((entries, warnings))
}

fn load_reports_from_directories(directories: &[PathBuf]) -> (Vec<HistoryEntry>, Vec<String>) {
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    let mut visited = HashSet::new();

    for directory in directories {
        let normalized = match normalized_directory_path(directory) {
            Ok(path) => path,
            Err(error) => {
                warnings.push(format!(
                    "{}: failed to normalize directory: {error}",
                    directory.display()
                ));
                continue;
            }
        };

        if !visited.insert(normalized) {
            continue;
        }

        match load_reports(directory) {
            Ok((mut loaded, mut directory_warnings)) => {
                entries.append(&mut loaded);
                warnings.append(&mut directory_warnings);
            }
            Err(error) => {
                warnings.push(format!("{}: {error:#}", directory.display()));
            }
        }
    }

    entries.sort_by(|a, b| {
        b.report
            .generated_at
            .cmp(&a.report.generated_at)
            .then_with(|| a.path.cmp(&b.path))
    });

    (entries, warnings)
}

fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;

    let size = bytes as f64;

    if size >= GB {
        format!("{:.2} GB", size / GB)
    } else if size >= MB {
        format!("{:.2} MB", size / MB)
    } else if size >= KB {
        format!("{:.2} KB", size / KB)
    } else {
        format!("{bytes} bytes")
    }
}

fn format_timestamp(timestamp: u64) -> String {
    let Ok(timestamp) = i64::try_from(timestamp) else {
        return "Invalid timestamp".to_string();
    };

    let days = timestamp.div_euclid(86_400);
    let seconds = timestamp.rem_euclid(86_400);

    // Convert days since Unix epoch to a Gregorian calendar date.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;

    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;

    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);

    let month_part = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_part + 2) / 5 + 1;

    let month = if month_part < 10 {
        month_part + 3
    } else {
        month_part - 9
    };

    if month <= 2 {
        year += 1;
    }

    let hour = seconds / 3_600;
    let minute = (seconds % 3_600) / 60;
    let second = seconds % 60;

    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

fn method_name(method: super::metadata::RecoveryMethod) -> &'static str {
    match method {
        super::metadata::RecoveryMethod::QuickRecovery => "QUICK RECOVERY",
        super::metadata::RecoveryMethod::DeepRecovery => "DEEP RECOVERY",
        super::metadata::RecoveryMethod::PartitionRecovery => "PARTITION RECOVERY",
    }
}

fn display_report(entry: &HistoryEntry) {
    let report = &entry.report;

    println!("\n========== RECOVERY DETAILS ==========");
    println!("Report       : {}", entry.path.display());
    println!("Generated at : {}", format_timestamp(report.generated_at));
    println!("Schema       : {}", report.schema_version);
    println!("Files        : {}", report.total_files);
    println!("Total size   : {}", format_size(report.total_size_bytes));

    if report.records.is_empty() {
        println!("\nNo recovered files in this report.");
        return;
    }

    for (index, record) in report.records.iter().enumerate() {
        println!("\n--- File {} ---", index + 1);
        println!("Filename       : {}", record.filename);
        println!("Format         : {}", record.format);
        println!("Size           : {}", format_size(record.size_bytes));
        println!("Output         : {}", record.output_path);
        println!("Source image   : {}", record.source_image);
        println!("Method         : {}", method_name(record.method));
        println!("Verification   : {:?}", record.verification_status);
        println!("Recovered at   : {}", format_timestamp(record.recovered_at));

        match record.source_offset {
            Some(offset) => println!("Source offset  : {offset} bytes"),
            None => println!("Source offset  : N/A"),
        }

        match record.source_cluster {
            Some(cluster) => println!("Source cluster : {cluster}"),
            None => println!("Source cluster : N/A"),
        }
    }
}

pub fn run() -> Result<()> {
    println!("\n========== RECOVERY HISTORY ==========");
    println!("Searching Quick and Deep Recovery directories from Settings.");

    let settings = load_settings()?;

    let directories = vec![
        PathBuf::from(&settings.quick_recovery_directory),
        PathBuf::from(&settings.deep_recovery_directory),
    ];

    let (entries, warnings) = load_reports_from_directories(&directories);

    for warning in &warnings {
        eprintln!("\n[WARNING] {warning}");
    }

    if entries.is_empty() {
        println!("\nNo valid recovery reports found.");

        for directory in &directories {
            println!("Directory: {}", directory.display());
        }

        return Ok(());
    }

    println!("\nFound {} recovery report(s).", entries.len());

    loop {
        let options: Vec<String> = entries
            .iter()
            .map(|entry| {
                let report = &entry.report;

                let method = report
                    .records
                    .first()
                    .map(|record| method_name(record.method))
                    .unwrap_or("EMPTY REPORT");

                let source = report
                    .records
                    .first()
                    .map(|record| record.source_image.as_str())
                    .unwrap_or("Unknown source");

                format!(
                    "{} | {} files | {} | {} | {}",
                    method,
                    report.total_files,
                    format_size(report.total_size_bytes),
                    source,
                    format_timestamp(report.generated_at)
                )
            })
            .collect();

        let mut menu_options = options;
        menu_options.push("Back".to_string());

        println!("\n========== RECOVERY HISTORY ==========");

        let selection = Select::with_theme(&ColorfulTheme::default())
            .with_prompt("Select a report")
            .items(&menu_options)
            .default(0)
            .interact()?;

        if selection == entries.len() {
            break;
        }

        display_report(&entries[selection]);

        println!("\nPress Enter to return to history...");
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recovery::report::RecoveryReport;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temporary_directory(label: &str) -> PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);

        std::env::temp_dir().join(format!(
            "recuvax-history-{label}-{}-{id}",
            std::process::id()
        ))
    }

    fn write_test_report(directory: &Path, generated_at: u64) {
        fs::create_dir_all(directory).unwrap();

        let report = RecoveryReport {
            schema_version: 2,
            generated_at,
            total_files: 0,
            total_size_bytes: 0,
            records: Vec::new(),
        };

        let content = serde_json::to_string_pretty(&report).unwrap();

        fs::write(directory.join("recovery-report.json"), content).unwrap();
    }

    #[test]
    fn recognizes_report_filenames() {
        assert!(is_report_filename("recovery-report.json"));
        assert!(is_report_filename("recovery-report-000001.json"));
        assert!(!is_report_filename("other.json"));
        assert!(!is_report_filename("recovery-report.txt"));
        assert!(!is_report_filename("recovery-report-old.json.bak"));
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(format_size(500), "500 bytes");
        assert_eq!(format_size(1024), "1.00 KB");
        assert_eq!(format_size(1024 * 1024), "1.00 MB");
    }

    #[test]
    fn formats_unix_timestamps_as_utc() {
        assert_eq!(format_timestamp(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(format_timestamp(1_767_225_600), "2026-01-01 00:00:00 UTC");
    }

    #[test]
    fn rejects_timestamp_outside_supported_range() {
        assert_eq!(format_timestamp(u64::MAX), "Invalid timestamp");
    }

    #[test]
    fn handles_missing_directory() {
        let path = temporary_directory("missing");

        let (entries, warnings) = load_reports(&path).unwrap();

        assert!(entries.is_empty());
        assert!(warnings.is_empty());
    }

    #[test]
    fn loads_reports_from_multiple_directories() {
        let quick = temporary_directory("quick");
        let deep = temporary_directory("deep");

        write_test_report(&quick, 100);
        write_test_report(&deep, 200);

        let (entries, warnings) = load_reports_from_directories(&[quick.clone(), deep.clone()]);

        assert!(warnings.is_empty());
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].report.generated_at, 200);
        assert_eq!(entries[1].report.generated_at, 100);

        let _ = fs::remove_dir_all(quick);
        let _ = fs::remove_dir_all(deep);
    }

    #[test]
    fn deduplicates_identical_directories() {
        let directory = temporary_directory("duplicate");
        write_test_report(&directory, 100);

        let (entries, warnings) =
            load_reports_from_directories(&[directory.clone(), directory.clone()]);

        assert!(warnings.is_empty());
        assert_eq!(entries.len(), 1);

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn reports_invalid_directory_without_aborting_other_directories() {
        let invalid = temporary_directory("not-a-directory");
        let valid = temporary_directory("valid");

        fs::write(&invalid, b"not a directory").unwrap();
        write_test_report(&valid, 100);

        let (entries, warnings) = load_reports_from_directories(&[invalid.clone(), valid.clone()]);

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].report.generated_at, 100);
        assert_eq!(warnings.len(), 1);

        let _ = fs::remove_file(invalid);
        let _ = fs::remove_dir_all(valid);
    }
}
