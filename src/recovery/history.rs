use anyhow::{Context, Result};
use dialoguer::{Input, Select, theme::ColorfulTheme};
use std::fs;
use std::path::{Path, PathBuf};

use super::report::RecoveryReport;

struct HistoryEntry {
    path: PathBuf,
    report: RecoveryReport,
}

fn is_report_filename(name: &str) -> bool {
    name == "recovery-report.json"
        || (name.starts_with("recovery-report-") && name.ends_with(".json"))
}

fn load_reports(directory: &Path) -> Result<(Vec<HistoryEntry>, Vec<String>)> {
    let mut entries = Vec::new();
    let mut warnings = Vec::new();

    if !directory.exists() {
        return Ok((entries, warnings));
    }

    if !directory.is_dir() {
        anyhow::bail!("History path is not a directory.");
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
                warnings.push(format!("{}: invalid report JSON: {error}", path.display()))
            }
        }
    }

    entries.sort_by(|a, b| {
        b.report
            .generated_at
            .cmp(&a.report.generated_at)
            .then_with(|| a.path.cmp(&b.path))
    });

    Ok((entries, warnings))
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

fn method_name(method: super::metadata::RecoveryMethod) -> &'static str {
    match method {
        super::metadata::RecoveryMethod::QuickRecovery => "QUICK RECOVERY",
        super::metadata::RecoveryMethod::DeepRecovery => "DEEP RECOVERY",
    }
}

fn display_report(entry: &HistoryEntry) {
    let report = &entry.report;

    println!("\n========== RECOVERY DETAILS ==========");
    println!("Report       : {}", entry.path.display());
    println!("Generated at : Unix timestamp {}", report.generated_at);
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
        println!("Recovered at   : Unix timestamp {}", record.recovered_at);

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
    println!("Searches for recovery-report*.json files.");

    let directory: String = Input::with_theme(&ColorfulTheme::default())
        .with_prompt("Recovery reports directory")
        .default("recovered".to_string())
        .interact_text()?;

    let directory = PathBuf::from(directory.trim());

    if directory.as_os_str().is_empty() {
        anyhow::bail!("History directory cannot be empty.");
    }

    let (entries, warnings) = load_reports(&directory)?;

    for warning in &warnings {
        eprintln!("\n[WARNING] {warning}");
    }

    if entries.is_empty() {
        println!("\nNo valid recovery reports found.");
        println!("Directory: {}", directory.display());
        return Ok(());
    }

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
                    report.generated_at
                )
            })
            .collect();

        let mut menu_options = options.clone();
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
    fn handles_missing_directory() {
        let path =
            std::env::temp_dir().join(format!("recuva-history-missing-{}", std::process::id()));

        let (entries, warnings) = load_reports(&path).unwrap();

        assert!(entries.is_empty());
        assert!(warnings.is_empty());
    }
}
