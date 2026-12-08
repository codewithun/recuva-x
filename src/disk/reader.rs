use anyhow::{Context, Result, bail};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const SECTOR_SIZE: u64 = 512;

pub struct DiskImageReader {
    file: File,
    path: PathBuf,
    size: u64,
}

impl DiskImageReader {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();

        let metadata = std::fs::metadata(path)
            .with_context(|| format!("Cannot access image: {}", path.display()))?;

        if !metadata.is_file() {
            bail!("The selected path is not a regular file.");
        }

        let file = OpenOptions::new()
            .read(true)
            .open(path)
            .with_context(|| "Failed to open disk image in read-only mode")?;

        Ok(Self {
            file,
            path: path.to_path_buf(),
            size: metadata.len(),
        })
    }

    fn validate_read_range(&self, offset: u64, length: usize) -> Result<()> {
        let length = u64::try_from(length).context("Requested read length is too large")?;

        let end = offset.checked_add(length).context("Read offset overflow")?;

        if end > self.size {
            bail!("Read operation exceeds image boundaries.");
        }

        Ok(())
    }

    pub fn read_into(&mut self, offset: u64, buffer: &mut [u8]) -> Result<()> {
        self.validate_read_range(offset, buffer.len())?;

        self.file
            .seek(SeekFrom::Start(offset))
            .context("Failed to seek to requested offset")?;

        self.file
            .read_exact(buffer)
            .context("Failed to read requested bytes")?;

        Ok(())
    }

    pub fn read_bytes(&mut self, offset: u64, length: usize) -> Result<Vec<u8>> {
        // Validate before allocating memory.
        self.validate_read_range(offset, length)?;

        let mut buffer = Vec::new();

        buffer
            .try_reserve_exact(length)
            .context("Unable to allocate requested read buffer")?;

        buffer.resize(length, 0);

        self.read_into(offset, &mut buffer)?;

        Ok(buffer)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn sector_count(&self) -> u64 {
        self.size / SECTOR_SIZE
    }

    pub fn read_sector(&mut self, sector_number: u64) -> Result<[u8; 512]> {
        if sector_number >= self.sector_count() {
            bail!("Sector number is outside the image boundaries.");
        }

        let offset = sector_number
            .checked_mul(SECTOR_SIZE)
            .context("Sector offset overflow")?;

        let mut buffer = [0u8; 512];

        self.read_into(offset, &mut buffer)?;

        Ok(buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn create_test_image() -> (PathBuf, File) {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);

        let path =
            std::env::temp_dir().join(format!("recuvax-reader-test-{}-{id}", std::process::id()));

        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();

        file.write_all(b"0123456789ABCDEF").unwrap();
        file.sync_all().unwrap();

        (path, file)
    }

    #[test]
    fn reads_into_reusable_buffer() {
        let (path, file) = create_test_image();

        let mut reader = DiskImageReader::open(&path).unwrap();
        let mut buffer = [0u8; 4];

        reader.read_into(4, &mut buffer).unwrap();
        assert_eq!(&buffer, b"4567");

        reader.read_into(8, &mut buffer).unwrap();
        assert_eq!(&buffer, b"89AB");

        drop(reader);
        drop(file);

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn reads_bytes_within_image_boundaries() {
        let (path, file) = create_test_image();

        let mut reader = DiskImageReader::open(&path).unwrap();

        let result = reader.read_bytes(4, 4).unwrap();

        assert_eq!(result, b"4567");

        drop(reader);
        drop(file);

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_read_into_outside_image() {
        let (path, file) = create_test_image();

        let mut reader = DiskImageReader::open(&path).unwrap();
        let mut buffer = [0u8; 8];

        assert!(reader.read_into(12, &mut buffer).is_err());

        drop(reader);
        drop(file);

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_read_bytes_outside_image_before_allocation() {
        let (path, file) = create_test_image();

        let mut reader = DiskImageReader::open(&path).unwrap();

        assert!(reader.read_bytes(0, usize::MAX).is_err());

        drop(reader);
        drop(file);

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_offset_overflow() {
        let (path, file) = create_test_image();

        let mut reader = DiskImageReader::open(&path).unwrap();

        assert!(reader.read_bytes(u64::MAX, 1).is_err());

        drop(reader);
        drop(file);

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn reading_does_not_modify_source_image() {
        let (path, file) = create_test_image();

        let original = std::fs::read(&path).unwrap();

        {
            let mut reader = DiskImageReader::open(&path).unwrap();

            let _ = reader.read_bytes(0, 8).unwrap();
            let _ = reader.read_bytes(8, 8).unwrap();
        }

        let after_read = std::fs::read(&path).unwrap();

        assert_eq!(original, after_read);

        drop(file);

        std::fs::remove_file(path).unwrap();
    }
}
