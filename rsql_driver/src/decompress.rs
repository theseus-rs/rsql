use crate::{Error, Result};
use std::fs::{File, create_dir_all};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

const IO_BUFFER_BYTES: usize = 128 * 1024;

/// Decode a compressed file into a separate temporary directory, stripping the
/// compression suffix when present. The caller owns the temporary directory.
///
/// # Errors
///
/// Returns an error if the destination exists or opening, decoding, writing or flushing fails.
pub fn decompress_file<R: Read>(
    file: &Path,
    temp_dir: &Path,
    suffix: &str,
    decode: impl FnOnce(BufReader<File>) -> Result<R>,
) -> Result<PathBuf> {
    let Some(file_name) = file.file_name() else {
        return Err(Error::conversion(format!(
            "File name is not a valid path: {}",
            file.display()
        )));
    };

    let mut file_name = PathBuf::from(file_name);
    if let Some(extension) = file_name.extension()
        && extension.to_string_lossy().eq_ignore_ascii_case(suffix)
    {
        file_name.set_extension("");
    }
    create_dir_all(temp_dir)?;
    file_name = temp_dir.join(file_name);

    let file =
        File::open(file).map_err(|error| Error::io(format!("Failed to open file: {error}")))?;
    let reader = BufReader::with_capacity(IO_BUFFER_BYTES, file);
    let mut decoder = decode(reader)?;
    let output_file = File::create_new(&file_name)
        .map_err(|error| Error::io(format!("Failed to create output file: {error}")))?;
    let mut writer = BufWriter::with_capacity(IO_BUFFER_BYTES, output_file);

    copy_decoded(&mut decoder, &mut writer)?;
    Ok(file_name)
}

fn copy_decoded(reader: &mut impl Read, writer: &mut impl Write) -> Result<()> {
    io::copy(reader, writer)
        .map_err(|error| Error::io(format!("Failed to decompress data: {error}")))?;
    writer
        .flush()
        .map_err(|error| Error::io(format!("Failed to flush output file: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_failure_after_writing_decoded_data() {
        struct FailOnFlush(Vec<u8>);
        impl Write for FailOnFlush {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.write(buf)
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("disk full"))
            }
        }
        let mut output = FailOnFlush(Vec::new());
        let error = copy_decoded(&mut &b"abc"[..], &mut output).unwrap_err();
        assert_eq!(output.0, b"abc");
        assert!(
            error
                .to_string()
                .contains("Failed to flush output file: disk full")
        );
    }
}
