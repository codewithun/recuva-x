use anyhow::{Context, Result};
use serde::Serialize;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateConfidence {
    Validated,
    PartiallyValidated,
    SignatureOnly,
}

#[derive(Debug, Clone, Serialize)]
pub struct PartitionCandidateReport {
    pub start_lba: u64,
    pub end_lba: Option<u64>,
    pub filesystem: String,
    pub size_bytes: Option<u64>,
    pub confidence: CandidateConfidence,
    pub validation: String,
    pub overlaps: Vec<u64>,
    pub apfs_uuid: Option<String>,
    pub apfs_xid: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PartitionOverlap {
    pub first_start_lba: u64,
    pub second_start_lba: u64,
}

#[derive(Debug, Serialize)]
pub struct PartitionRecoveryReport {
    pub schema_version: u32,
    pub generated_at: u64,
    pub source_image: String,
    pub image_size_bytes: u64,
    pub total_candidates: usize,
    pub validated_candidates: usize,
    pub partially_validated_candidates: usize,
    pub signature_only_candidates: usize,
    pub overlaps: Vec<PartitionOverlap>,
    pub candidates: Vec<PartitionCandidateReport>,
}

impl PartitionRecoveryReport {
    pub fn new(
        source_image: impl AsRef<Path>,
        image_size_bytes: u64,
        candidates: Vec<PartitionCandidateReport>,
        overlaps: Vec<PartitionOverlap>,
    ) -> Self {
        let validated_candidates = candidates
            .iter()
            .filter(|item| item.confidence == CandidateConfidence::Validated)
            .count();

        let partially_validated_candidates = candidates
            .iter()
            .filter(|item| item.confidence == CandidateConfidence::PartiallyValidated)
            .count();

        let signature_only_candidates = candidates
            .iter()
            .filter(|item| item.confidence == CandidateConfidence::SignatureOnly)
            .count();

        Self {
            schema_version: 1,
            generated_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            source_image: source_image.as_ref().to_string_lossy().into_owned(),
            image_size_bytes,
            total_candidates: candidates.len(),
            validated_candidates,
            partially_validated_candidates,
            signature_only_candidates,
            overlaps,
            candidates,
        }
    }
}

/// Writes a JSON report without overwriting an existing report.
pub fn write_report(
    output_dir: impl AsRef<Path>,
    report: &PartitionRecoveryReport,
) -> Result<PathBuf> {
    let output_dir = output_dir.as_ref();

    fs::create_dir_all(output_dir)
        .context("Failed to create partition recovery report directory")?;

    let mut sequence = 0u64;

    loop {
        let filename = if sequence == 0 {
            "partition-recovery-report.json".to_string()
        } else {
            format!("partition-recovery-report-{sequence:06}.json")
        };

        let path = output_dir.join(filename);

        let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                sequence = sequence.saturating_add(1);

                if sequence == u64::MAX {
                    anyhow::bail!("Unable to allocate a unique partition report filename");
                }

                continue;
            }
            Err(error) => return Err(error).context("Failed to create partition report"),
        };

        let result = (|| -> Result<()> {
            serde_json::to_writer_pretty(&mut file, report)
                .context("Failed to serialize partition recovery report")?;

            file.write_all(b"\n")
                .context("Failed to finish partition recovery report")?;

            file.flush()
                .context("Failed to flush partition recovery report")?;

            Ok(())
        })();

        if let Err(error) = result {
            drop(file);
            let _ = fs::remove_file(&path);
            return Err(error);
        }

        return Ok(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temporary_directory() -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("recuva-x-partition-report-{id}"))
    }

    fn candidate(confidence: CandidateConfidence) -> PartitionCandidateReport {
        PartitionCandidateReport {
            start_lba: 2048,
            end_lba: Some(4095),
            filesystem: "APFS".to_string(),
            size_bytes: Some(1024 * 1024),
            confidence,
            validation: "Test validation".to_string(),
            overlaps: Vec::new(),
            apfs_uuid: None,
            apfs_xid: None,
        }
    }

    #[test]
    fn aggregates_candidate_confidence_counts() {
        let report = PartitionRecoveryReport::new(
            "test.img",
            10 * 1024 * 1024,
            vec![
                candidate(CandidateConfidence::Validated),
                candidate(CandidateConfidence::PartiallyValidated),
                candidate(CandidateConfidence::SignatureOnly),
                candidate(CandidateConfidence::Validated),
            ],
            Vec::new(),
        );

        assert_eq!(report.total_candidates, 4);
        assert_eq!(report.validated_candidates, 2);
        assert_eq!(report.partially_validated_candidates, 1);
        assert_eq!(report.signature_only_candidates, 1);
    }

    #[test]
    fn writes_valid_json_report() {
        let directory = temporary_directory();

        let report = PartitionRecoveryReport::new(
            "test.img",
            10 * 1024 * 1024,
            vec![candidate(CandidateConfidence::Validated)],
            Vec::new(),
        );

        let path = write_report(&directory, &report).unwrap();

        let content = fs::read_to_string(&path).unwrap();
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();

        assert_eq!(json["schema_version"], 1);
        assert_eq!(json["source_image"], "test.img");
        assert_eq!(json["total_candidates"], 1);
        assert_eq!(json["validated_candidates"], 1);

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn does_not_overwrite_existing_report() {
        let directory = temporary_directory();
        fs::create_dir_all(&directory).unwrap();

        let original_path = directory.join("partition-recovery-report.json");
        fs::write(&original_path, "original-content").unwrap();

        let report = PartitionRecoveryReport::new("test.img", 1024, Vec::new(), Vec::new());

        let new_path = write_report(&directory, &report).unwrap();

        assert_ne!(original_path, new_path);
        assert_eq!(
            fs::read_to_string(&original_path).unwrap(),
            "original-content"
        );

        assert!(new_path.exists());

        fs::remove_dir_all(directory).unwrap();
    }
}
