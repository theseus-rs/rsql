use crate::writers::writer::Writer;
use arboard::Clipboard;
use std::fmt::{Debug, Display};
use std::io;
use std::io::{Result, Write};
use std::string::FromUtf8Error;

/// A [`Writer`] that buffers UTF-8 output and copies it to the system clipboard on flush.
pub struct ClipboardWriter {
    clipboard: Option<Clipboard>,
    buffer: Vec<u8>,
    dirty: bool,
}

impl ClipboardWriter {
    /// Creates a new [`ClipboardWriter`] using the given `clipboard` handle and initial `buffer`.
    #[must_use]
    pub const fn new(clipboard: Clipboard, buffer: Vec<u8>) -> Self {
        let dirty = !buffer.is_empty();
        Self {
            clipboard: Some(clipboard),
            buffer,
            dirty,
        }
    }

    /// Creates a new [`ClipboardWriter`] by initializing the system clipboard, returning an error
    /// if the clipboard is unavailable.
    ///
    /// # Errors
    ///
    /// Returns an error if the system clipboard cannot be initialized.
    pub fn try_new() -> Result<Self> {
        let clipboard = Clipboard::new().map_err(io::Error::other)?;
        Ok(Self::new(clipboard, Vec::new()))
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

impl Default for ClipboardWriter {
    fn default() -> Self {
        Self {
            clipboard: Clipboard::new().ok(),
            buffer: Vec::new(),
            dirty: false,
        }
    }
}

impl Debug for ClipboardWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ClipboardWriter: {}",
            String::from_utf8_lossy(&self.buffer)
        )
    }
}

impl Display for ClipboardWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", String::from_utf8_lossy(&self.buffer))
    }
}

impl Write for ClipboardWriter {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        let written = self.buffer.write(buf)?;
        if written > 0 {
            self.dirty = true;
        }
        Ok(written)
    }

    fn flush(&mut self) -> Result<()> {
        self.buffer.flush()?;
        if !self.dirty {
            return Ok(());
        }
        let data = std::str::from_utf8(&self.buffer)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        self.clipboard
            .as_mut()
            .ok_or_else(|| io::Error::other("Clipboard is unavailable"))?
            .set_text(data)
            .map_err(io::Error::other)?;
        self.dirty = false;
        Ok(())
    }
}

impl Drop for ClipboardWriter {
    fn drop(&mut self) {
        if self.dirty {
            drop(self.flush());
        }
    }
}

impl Writer for ClipboardWriter {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unavailable_clipboard() {
        let mut writer = ClipboardWriter {
            clipboard: None,
            buffer: vec![0xff],
            dirty: true,
        };
        assert!(writer.as_utf8().is_err());
        assert_eq!(format!("{writer:?}"), "ClipboardWriter: �");
        assert_eq!(writer.to_string(), "�");
        assert_eq!(
            writer.flush().map_err(|error| error.kind()),
            Err(io::ErrorKind::InvalidData)
        );

        let mut writer = ClipboardWriter {
            clipboard: None,
            buffer: Vec::new(),
            dirty: false,
        };
        writer.write_all(b"text").expect("write to buffer");
        assert_eq!(writer.as_utf8().as_deref().ok(), Some("text"));
        assert_eq!(
            writer.flush().map_err(|error| error.kind()),
            Err(io::ErrorKind::Other)
        );

        let mut clean_writer = ClipboardWriter {
            clipboard: None,
            buffer: b"stale".to_vec(),
            dirty: false,
        };
        assert!(clean_writer.flush().is_ok());

        let default_writer = ClipboardWriter::default();
        assert_eq!(default_writer.as_slice(), b"");
    }

    // Run the real X11 integration in its own display, without changing the
    // user's clipboard. Headless development hosts may lack xvfb-run.
    #[cfg(target_os = "linux")]
    fn run_clipboard_test(xvfb: &std::path::Path) -> Result<()> {
        let status = std::process::Command::new(xvfb)
            .arg("-a")
            .arg(std::env::current_exe()?)
            .args(["--exact", "writers::clipboard::tests::isolated_clipboard"])
            .env_remove("WAYLAND_DISPLAY")
            .env("RSQL_TEST_VIRTUAL_DISPLAY", "1")
            .status();
        match status {
            Ok(exit) => assert!(exit.success(), "clipboard test failed: {exit}"),
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::NotFound),
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn isolated_clipboard() -> std::result::Result<(), Box<dyn std::error::Error>> {
        if std::env::var_os("RSQL_TEST_VIRTUAL_DISPLAY").is_some() {
            return test_writer();
        }
        run_clipboard_test(std::path::Path::new("xvfb-run"))?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unavailable_virtual_display_is_optional() -> Result<()> {
        let dir = tempfile::tempdir()?;
        run_clipboard_test(&dir.path().join("missing-xvfb-run"))
    }

    #[cfg_attr(not(target_os = "linux"), test)]
    fn test_writer() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let data = "Hello, world!";
        let mut writer = ClipboardWriter::new(Clipboard::new()?, Vec::new());
        writer.write_all(data.as_bytes())?;
        writer.flush()?;

        let mut clipboard = Clipboard::new()?;
        let clipboard_data = clipboard.get_text()?;
        assert_eq!(data, clipboard_data);
        assert_eq!(writer.as_slice(), data.as_bytes());
        assert_eq!(writer.as_utf8()?, data);
        Ok(())
    }
}
