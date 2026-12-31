use crate::writers::writer::Writer;
use std::fmt::{Debug, Display};
use std::io::{Result, Write};

/// A [`Writer`] that duplicates written output to multiple underlying writers.
#[derive(Default)]
pub struct FanoutWriter {
    writers: Vec<Box<dyn Writer + Send + Sync>>,
}

impl FanoutWriter {
    /// Creates a new [`FanoutWriter`] that forwards writes to each writer in `writers`.
    #[must_use]
    pub fn new(writers: Vec<Box<dyn Writer + Send + Sync>>) -> Self {
        Self { writers }
    }
}

impl Write for FanoutWriter {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        let mut first_error = None;
        for writer in &mut self.writers {
            if let Err(error) = writer.write_all(buf)
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        first_error.map_or(Ok(buf.len()), Err)
    }

    fn flush(&mut self) -> Result<()> {
        let mut first_error = None;
        for writer in &mut self.writers {
            if let Err(error) = writer.flush()
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

impl Display for FanoutWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let writers = self
            .writers
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        write!(f, "{writers}")
    }
}

impl Debug for FanoutWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("fanout")
            .field("writers", &self.writers)
            .finish()
    }
}

impl Writer for FanoutWriter {
    fn is_terminal(&self) -> bool {
        !self.writers.is_empty() && self.writers.iter().all(|writer| writer.is_terminal())
    }

    fn supports_color(&self) -> bool {
        !self.writers.is_empty() && self.writers.iter().all(|writer| writer.supports_color())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::writers::MemoryWriter;

    #[test]
    fn test_writer() -> Result<()> {
        let data = "foo";
        let memory_writer1 = MemoryWriter::default();
        let memory_writer2 = MemoryWriter::default();
        let mut writer =
            FanoutWriter::new(vec![Box::new(memory_writer1), Box::new(memory_writer2)]);
        assert!(format!("{writer:?}").contains("writers"));
        writer.write_all(data.as_bytes())?;
        writer.flush()?;
        let output = writer.to_string();
        assert_eq!(output, "foo,foo");
        Ok(())
    }

    #[test]
    fn test_fanout_writer_handles_short_writes() -> Result<()> {
        #[derive(Debug, Default)]
        struct ShortWriter {
            buf: Vec<u8>,
        }

        impl Write for ShortWriter {
            fn write(&mut self, buf: &[u8]) -> Result<usize> {
                let n = buf.len().min(2);
                self.buf.extend_from_slice(buf.get(..n).unwrap_or_default());
                Ok(n)
            }

            fn flush(&mut self) -> Result<()> {
                Ok(())
            }
        }

        impl Display for ShortWriter {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}", String::from_utf8_lossy(&self.buf))
            }
        }

        impl Writer for ShortWriter {}

        let mut fanout = FanoutWriter::new(vec![
            Box::new(ShortWriter::default()),
            Box::new(MemoryWriter::default()),
        ]);
        let written = fanout.write(b"hello world")?;
        assert_eq!(written, 11);
        fanout.flush()?;
        assert_eq!(fanout.to_string(), "hello world,hello world");
        Ok(())
    }

    #[test]
    fn test_fanout_write_writes_all_on_error() {
        #[derive(Debug)]
        struct FailingWriteAndFlushWriter;
        impl Write for FailingWriteAndFlushWriter {
            fn write(&mut self, _buf: &[u8]) -> Result<usize> {
                Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "epipe"))
            }
            fn flush(&mut self) -> Result<()> {
                Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "epipe"))
            }
        }
        impl Display for FailingWriteAndFlushWriter {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("failing-wf")
            }
        }
        impl Writer for FailingWriteAndFlushWriter {}

        let secondary = MemoryWriter::default();
        let mut fanout_w = FanoutWriter::new(vec![
            Box::new(FailingWriteAndFlushWriter),
            Box::new(secondary),
        ]);
        assert!(fanout_w.write_all(b"preserved").is_err());
        assert!(fanout_w.to_string().ends_with(",preserved"));
    }

    #[test]
    fn test_fanout_flush_flushes_all_writers_on_error() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        #[derive(Debug)]
        struct FailingFlushWriter;
        impl Write for FailingFlushWriter {
            fn write(&mut self, buf: &[u8]) -> Result<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> Result<()> {
                Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "epipe"))
            }
        }
        impl Display for FailingFlushWriter {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("failing")
            }
        }
        impl Writer for FailingFlushWriter {}

        #[derive(Debug)]
        struct TrackingWriter(Arc<AtomicBool>);
        impl Write for TrackingWriter {
            fn write(&mut self, buf: &[u8]) -> Result<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> Result<()> {
                self.0.store(true, Ordering::SeqCst);
                Ok(())
            }
        }
        impl Display for TrackingWriter {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("tracking")
            }
        }
        impl Writer for TrackingWriter {}

        let flushed = Arc::new(AtomicBool::new(false));
        let mut fanout = FanoutWriter::new(vec![
            Box::new(FailingFlushWriter),
            Box::new(TrackingWriter(Arc::clone(&flushed))),
        ]);
        let err = fanout.flush().expect_err("expected first flush error");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        assert!(
            flushed.load(Ordering::SeqCst),
            "second writer must still be flushed after first writer fails"
        );
    }
}
