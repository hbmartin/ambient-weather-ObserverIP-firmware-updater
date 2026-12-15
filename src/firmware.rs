use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

use crate::{asix, tftp};

#[derive(Debug)]
pub(crate) struct FirmwareImage {
    filename: String,
    bytes: Vec<u8>,
}

impl FirmwareImage {
    pub(crate) fn load(path: &Path) -> io::Result<Self> {
        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if !fs::metadata(path)?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the firmware path must point to a regular file",
            ));
        }
        let mut bytes = Vec::new();
        File::open(path)?
            .take(tftp::MAX_IMAGE_LEN as u64 + 1)
            .read_to_end(&mut bytes)?;
        Self::new(filename.to_owned(), bytes)
    }

    pub(crate) fn new(filename: String, bytes: Vec<u8>) -> io::Result<Self> {
        if filename.is_empty()
            || filename.len() > asix::MAX_FILENAME_LEN
            || !filename
                .bytes()
                .all(|byte| (b' '..=b'~').contains(&byte) && byte != b'/' && byte != b'\\')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "use a printable ASCII firmware basename of at most {} bytes without path separators",
                    asix::MAX_FILENAME_LEN
                ),
            ));
        }
        if bytes.is_empty() || bytes.len() > tftp::MAX_IMAGE_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "the firmware file must contain between 1 and {} bytes for one TFTP transfer",
                    tftp::MAX_IMAGE_LEN
                ),
            ));
        }
        Ok(Self { filename, bytes })
    }

    pub(crate) fn filename(&self) -> &str {
        &self.filename
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_a_local_image_without_a_versioned_filename() {
        let image = FirmwareImage::new("candidate.bin".into(), vec![0, 1, 255]).unwrap();
        assert_eq!(image.filename(), "candidate.bin");
        assert_eq!(image.bytes(), [0, 1, 255]);
    }

    #[test]
    fn rejects_an_empty_image_and_a_filename_that_wont_fit() {
        assert!(FirmwareImage::new("candidate.bin".into(), Vec::new()).is_err());
        assert!(FirmwareImage::new("a".repeat(128), vec![1]).is_err());
        assert!(FirmwareImage::new("a".repeat(127), vec![1]).is_ok());
    }
}
