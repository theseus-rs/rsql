use crate::writers::writer::Writer;
use std::fmt::Display;
use std::io::{Result, Write};
use std::string::FromUtf8Error;

/// An in-memory [`Writer`] that stores written bytes in a [`Vec<u8>`].
///
/// # Examples
///
/// ```
/// use rsql_formatters::writers::{MemoryWriter, Output};
///
/// let mut output = Output::new(Box::<MemoryWriter>::default());
/// writeln!(output, "hello")?;
///
/// assert_eq!(output.to_string(), "hello\n");
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Debug, Default)]
pub struct MemoryWriter {
    buffer: Vec<u8>,
}

impl MemoryWriter {
    /// Creates a new [`MemoryWriter`] initialized with `buffer`.
    #[must_use]
    pub const fn new(buffer: Vec<u8>) -> Self {
        Self { buffer }
    }

    /// Returns the buffered bytes as a slice.
    #[must_use]
    pub const fn as_slice(&self) -> &[u8] {
        self.buffer.as_slice()
    }

    /// Convert the buffer to a UTF-8 string.
    ///
    /// # Errors
    ///
    /// Returns an error if the buffer is not valid UTF-8.
    pub fn as_utf8(&self) -> std::result::Result<String, FromUtf8Error> {
        String::from_utf8(self.buffer.clone())
    }
}

impl Display for MemoryWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", String::from_utf8_lossy(&self.buffer))
    }
}

impl Write for MemoryWriter {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        self.buffer.write(buf)
    }

    fn flush(&mut self) -> Result<()> {
        self.buffer.flush()
    }
}

impl Writer for MemoryWriter {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_writer() -> anyhow::Result<()> {
        let data = "Hello, world!";
        let mut writer = MemoryWriter::default();
        writer.write_all(data.as_bytes())?;
        writer.flush()?;
        assert_eq!(writer.as_slice(), data.as_bytes());
        assert_eq!(writer.as_utf8()?, data);

        let writer = MemoryWriter::new(data.as_bytes().to_vec());
        assert_eq!(writer.to_string(), data);
        Ok(())
    }
}
