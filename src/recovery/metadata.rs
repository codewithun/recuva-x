use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryMethod {
    QuickRecovery,
    DeepRecovery,
    PartitionRecovery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    Valid,
    Invalid,
    Unverified,
}

impl Default for VerificationStatus {
    fn default() -> Self {
        Self::Unverified
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryRecord {
    pub filename: String,
    pub format: String,
    pub size_bytes: u64,
    pub output_path: String,
    pub source_image: String,
    pub source_offset: Option<u64>,
    pub source_cluster: Option<u32>,
    pub method: RecoveryMethod,
    #[serde(default)]
    pub verification_status: VerificationStatus,
    pub recovered_at: u64,
}

impl RecoveryRecord {
    pub fn new(
        output_path: impl AsRef<Path>,
        source_image: impl AsRef<Path>,
        format: impl Into<String>,
        size_bytes: u64,
        source_offset: Option<u64>,
        source_cluster: Option<u32>,
        method: RecoveryMethod,
    ) -> Self {
        let output_path = output_path.as_ref();

        Self {
            filename: output_path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            format: format.into(),
            size_bytes,
            output_path: output_path.to_string_lossy().into_owned(),
            source_image: source_image.as_ref().to_string_lossy().into_owned(),
            source_offset,
            source_cluster,
            method,
            verification_status: VerificationStatus::Unverified,
            recovered_at: current_timestamp(),
        }
    }

    pub fn with_verification_status(mut self, status: VerificationStatus) -> Self {
        self.verification_status = status;
        self
    }
}

pub fn current_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_recovery_record() {
        let record = RecoveryRecord::new(
            "/tmp/recovered/photo.jpg",
            "/tmp/disk.img",
            "JPEG",
            1024,
            Some(2048),
            Some(5),
            RecoveryMethod::QuickRecovery,
        );

        assert_eq!(record.filename, "photo.jpg");
        assert_eq!(record.format, "JPEG");
        assert_eq!(record.size_bytes, 1024);
        assert_eq!(record.source_offset, Some(2048));
        assert_eq!(record.source_cluster, Some(5));
        assert_eq!(record.method, RecoveryMethod::QuickRecovery);
        assert_eq!(record.verification_status, VerificationStatus::Unverified);
        assert!(record.recovered_at > 0);
    }

    #[test]
    fn serializes_recovery_method_as_snake_case() {
        let method = serde_json::to_string(&RecoveryMethod::DeepRecovery).unwrap();
        assert_eq!(method, "\"deep_recovery\"");
    }

    #[test]
    fn serializes_verification_status_as_snake_case() {
        let status = serde_json::to_string(&VerificationStatus::Valid).unwrap();
        assert_eq!(status, "\"valid\"");
    }

    #[test]
    fn supports_unknown_source_location() {
        let record = RecoveryRecord::new(
            "/tmp/recovered/file.bin",
            "/tmp/disk.img",
            "BIN",
            100,
            None,
            None,
            RecoveryMethod::DeepRecovery,
        );

        assert_eq!(record.source_offset, None);
        assert_eq!(record.source_cluster, None);
    }

    #[test]
    fn can_update_verification_status() {
        let record = RecoveryRecord::new(
            "/tmp/recovered/photo.jpg",
            "/tmp/disk.img",
            "JPEG",
            1024,
            Some(2048),
            None,
            RecoveryMethod::DeepRecovery,
        )
        .with_verification_status(VerificationStatus::Valid);

        assert_eq!(record.verification_status, VerificationStatus::Valid);
    }

    #[test]
    fn old_record_without_verification_status_remains_compatible() {
        let json = r#"{
            "filename": "photo.jpg",
            "format": "JPEG",
            "size_bytes": 1024,
            "output_path": "/tmp/photo.jpg",
            "source_image": "/tmp/disk.img",
            "source_offset": 100,
            "source_cluster": null,
            "method": "deep_recovery",
            "recovered_at": 123456
        }"#;

        let record: RecoveryRecord = serde_json::from_str(json).unwrap();

        assert_eq!(record.verification_status, VerificationStatus::Unverified);
    }
}
