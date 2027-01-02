use crate::writers::MemoryWriter;
use std::fmt::{Debug, Display};
use std::io;
use std::io::Write;

/// A configurable output sink wrapping a boxed [`Writer`].
#[derive(Debug)]
pub struct Output {
    writer: Box<dyn Writer + Send + Sync>,
}

impl Output {
    /// Creates a new [`Output`] backed by the given `writer`.
    #[must_use]
    pub fn new(writer: Box<dyn Writer + Send + Sync>) -> Self {
        Self { writer }
    }

    /// Replaces the underlying [`Writer`], flushing the previous writer first.
    pub fn set(&mut self, writer: Box<dyn Writer + Send + Sync>) {
        drop(self.try_set(writer));
    }

    /// Replaces the underlying [`Writer`], flushing the previous writer first and returning any
    /// flush error.
    ///
    /// # Errors
    ///
    /// Returns an error if flushing the previous writer fails. The new writer is still installed
    /// so subsequent writes do not target a broken sink.
    pub fn try_set(&mut self, writer: Box<dyn Writer + Send + Sync>) -> io::Result<()> {
        let flush_result = self.writer.flush();
        self.writer = writer;
        flush_result
    }

    /// Returns `true` if the active output writer is attached to an interactive terminal.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        self.writer.is_terminal()
    }

    /// Returns `true` if the active output writer supports ANSI color escape sequences.
    #[must_use]
    pub fn supports_color(&self) -> bool {
        self.writer.supports_color()
    }

    /// Write a formatted string to the output.
    ///
    /// # Errors
    ///
    /// Returns an error if the write operation fails.
    #[expect(
        clippy::same_name_method,
        reason = "inherent convenience method delegating to Write::write_fmt"
    )]
    pub fn write_fmt(&mut self, fmt: std::fmt::Arguments) -> io::Result<()> {
        self.writer.write_fmt(fmt)
    }
}

impl Default for Output {
    fn default() -> Self {
        Self::new(Box::<MemoryWriter>::default())
    }
}

impl Display for Output {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.writer)
    }
}

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writer.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

/// A writable output destination that supports [`Debug`], [`Display`], and [`Write`].
pub trait Writer: Debug + Display + Write {
    /// Returns `true` if this writer is connected to an interactive terminal.
    fn is_terminal(&self) -> bool {
        false
    }

    /// Returns `true` if this writer accepts ANSI color escape sequences when color is enabled.
    fn supports_color(&self) -> bool {
        self.is_terminal()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_output() -> io::Result<()> {
        let mut output = Output::default();
        let writer = MemoryWriter::default();
        output.set(Box::new(writer));
        output.write_all(b"Hello, world!")?;
        output.flush()?;
        assert_eq!(output.to_string(), "Hello, world!");
        Ok(())
    }
}
