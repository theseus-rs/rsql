use crate::writers::writer::Writer;
use std::fmt::Display;
use std::fs::File;
use std::io::{BufWriter, Result, Write};
use std::path::Path;
use std::str::FromStr;

const FILE_BUFFER_BYTES: usize = 64 * 1024;

/// A buffered [`Writer`] that writes formatted output to a [`File`].
#[derive(Debug)]
pub struct FileWriter {
    writer: BufWriter<File>,
}

impl FileWriter {
    /// Creates a new [`FileWriter`] wrapping an open [`File`] with a 64 KiB write buffer.
    #[must_use]
    pub fn new(file: File) -> Self {
        Self {
            writer: BufWriter::with_capacity(FILE_BUFFER_BYTES, file),
        }
    }

    /// Returns a reference to the underlying [`File`].
    #[must_use]
    pub fn file(&self) -> &File {
        self.writer.get_ref()
    }

    /// Create a new `FileWriter` from a path.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be created.
    pub fn from_path<P: AsRef<Path>>(path: P) -> Result<Self> {
        Ok(Self::new(File::create(path)?))
    }
}

impl Display for FileWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.writer.get_ref(), f)
    }
}

impl FromStr for FileWriter {
    type Err = std::io::Error;

    fn from_str(s: &str) -> Result<Self> {
        Ok(Self::new(File::create(s)?))
    }
}

impl Write for FileWriter {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        self.writer.write(buf)
    }

    fn flush(&mut self) -> Result<()> {
        self.writer.flush()
    }
}

impl Writer for FileWriter {}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    #[test]
    fn test_writer() -> anyhow::Result<()> {
        let mut writer = FileWriter::new(NamedTempFile::new()?.into_file());
        writer.write_all(b"Hello, world!")?;
        writer.flush()?;

        let file = NamedTempFile::new()?;
        let path = file.as_ref().to_string_lossy().to_string();
        let writer = FileWriter::from_str(path.as_str())?;
        assert!(writer.to_string().contains("File"));

        let writer = FileWriter::from_path(path)?;
        assert!(writer.file().metadata().is_ok());

        Ok(())
    }
}
