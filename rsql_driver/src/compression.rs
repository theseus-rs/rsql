use crate::{Error, Result};
#[cfg(feature = "file-type")]
use file_type::FileType;
use std::future::Future;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use url::Url;

/// Maximum number of prefix bytes read when sniffing a file's type.
#[cfg(feature = "file-type")]
pub const MAX_FILE_TYPE_SNIFF_BYTES: u64 = 64 * 1024;

/// Default maximum number of bytes a compression driver will decompress (1 GiB).
pub const DEFAULT_MAX_DECOMPRESSED_BYTES: u64 = 1024 * 1024 * 1024;

/// Maximum number of nested compression driver delegations allowed in a single connection chain.
pub const MAX_DECOMPRESSION_DEPTH: usize = 4;

#[cfg(not(target_family = "wasm"))]
tokio::task_local! {
    static DECOMPRESSION_DEPTH: usize;
}

#[cfg(any(target_family = "wasm", test))]
std::thread_local! {
    static WASM_DECOMPRESSION_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(target_family = "wasm", test))]
struct DepthResetGuard {
    previous: usize,
}

#[cfg(any(target_family = "wasm", test))]
impl Drop for DepthResetGuard {
    fn drop(&mut self) {
        WASM_DECOMPRESSION_DEPTH.with(|cell| cell.set(self.previous));
    }
}

#[cfg(any(target_family = "wasm", test))]
pin_project_lite::pin_project! {
    struct DecompressionDepthFuture<F> {
        depth: usize,
        #[pin]
        inner: F,
    }
}

#[cfg(any(target_family = "wasm", test))]
impl<F, T> Future for DecompressionDepthFuture<F>
where
    F: Future<Output = Result<T>>,
{
    type Output = Result<T>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.project();
        let previous = WASM_DECOMPRESSION_DEPTH.with(|cell| cell.replace(*this.depth));
        let _guard = DepthResetGuard { previous };
        this.inner.poll(cx)
    }
}

#[cfg(any(target_family = "wasm", test))]
async fn with_thread_local_decompression_depth<F, T>(fut: F) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    let current_depth = WASM_DECOMPRESSION_DEPTH.with(std::cell::Cell::get);
    if current_depth >= MAX_DECOMPRESSION_DEPTH {
        return Err(Error::io(format!(
            "Maximum decompression nesting depth ({MAX_DECOMPRESSION_DEPTH}) exceeded"
        )));
    }
    DecompressionDepthFuture {
        depth: current_depth + 1,
        inner: fut,
    }
    .await
}

/// Parses an optional byte-size query parameter from `url`, enforcing `1..=max_bytes` and
/// returning the strictest (minimum) value when the parameter appears multiple times.
///
/// # Errors
/// Returns an error if any occurrence of `param_name` is zero, exceeds `max_bytes`, or is not a
/// valid `u64`.
pub fn parse_bounded_byte_limit(
    url: &Url,
    param_name: &str,
    default_bytes: u64,
    max_bytes: u64,
) -> Result<u64> {
    let cap = max_bytes.min(u64::MAX - 1);
    let mut strictest: Option<u64> = None;
    for (key, value) in url.query_pairs() {
        if key == param_name {
            let limit = value.parse::<u64>().map_err(|error| {
                Error::invalid_url(format!("Invalid {param_name} value '{value}': {error}"))
            })?;
            if limit == 0 {
                return Err(Error::invalid_url(format!(
                    "{param_name} must be greater than 0"
                )));
            }
            if limit > cap {
                return Err(Error::invalid_url(format!(
                    "{param_name} value {limit} exceeds maximum allowed limit of {cap} bytes"
                )));
            }
            strictest = Some(strictest.map_or(limit, |prev| prev.min(limit)));
        }
    }
    Ok(strictest.unwrap_or_else(|| default_bytes.min(cap)))
}

/// Parses an optional `max_decompressed_bytes` query parameter from `url`, defaulting to
/// [`DEFAULT_MAX_DECOMPRESSED_BYTES`] and rejecting values above it.
///
/// When `max_decompressed_bytes` is specified multiple times, the strictest (minimum) value wins.
///
/// # Errors
/// Returns an error if `max_decompressed_bytes` is zero, exceeds
/// [`DEFAULT_MAX_DECOMPRESSED_BYTES`], or is not a valid `u64`.
pub fn parse_max_decompressed_bytes(url: &Url) -> Result<u64> {
    parse_bounded_byte_limit(
        url,
        "max_decompressed_bytes",
        DEFAULT_MAX_DECOMPRESSED_BYTES,
        DEFAULT_MAX_DECOMPRESSED_BYTES,
    )
}

/// Copies bytes from `reader` into `writer`, failing with an I/O error if more than `max_bytes`
/// would be written.
///
/// # Errors
/// Returns an error on underlying read/write failures or if the decompressed output exceeds
/// `max_bytes`.
pub fn copy_bounded<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    max_bytes: u64,
) -> Result<u64> {
    let limit = max_bytes.saturating_add(1);
    let mut limited = reader.take(limit);
    let copied = io::copy(&mut limited, writer)
        .map_err(|error| Error::io(format!("Failed to decompress data: {error}")))?;
    if copied > max_bytes {
        return Err(Error::io(format!(
            "Decompressed data exceeds maximum allowed size of {max_bytes} bytes"
        )));
    }
    Ok(copied)
}

/// Maximum byte length allowed for a sanitized temporary basename (below the 255-byte filesystem
/// limit with room for reserved-name prefixes).
const MAX_TEMP_FILE_NAME_BYTES: usize = 200;

/// Returns `true` if `name` is a Windows reserved DOS device name.
///
/// Matches `CON`, `NUL`, `AUX`, `PRN`, `COM0`..`COM9`, `COM¹`..`COM³`, `LPT0`..`LPT9`, and
/// `LPT¹`..`LPT³`, ignoring case, extensions, alternate data stream suffixes, and trailing
/// dots/spaces.
#[must_use]
pub fn is_windows_reserved_device_name(name: &str) -> bool {
    let trimmed = name.trim_end_matches(['.', ' ']);
    let bytes = trimmed.as_bytes();
    let without_drive = if bytes.len() >= 2
        && bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(1) == Some(&b':')
    {
        trimmed.get(2..).unwrap_or_default()
    } else {
        trimmed
    };
    let base = without_drive
        .split(['.', ':'])
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let normalized: String = base
        .chars()
        .map(|c| match c {
            '\u{00B9}' => '1',
            '\u{00B2}' => '2',
            '\u{00B3}' => '3',
            other => other.to_ascii_uppercase(),
        })
        .collect();
    matches!(
        normalized.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CONIN$"
            | "CONOUT$"
            | "COM0"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT0"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.get(..end).unwrap_or_default()
}

fn cap_temp_file_name_length(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_string();
    }
    if let Some((stem, ext)) = name.rsplit_once('.')
        && !stem.is_empty()
        && !ext.is_empty()
        && ext.len() <= 32
        && ext.len() + 1 < max_bytes
    {
        let stem_budget = max_bytes - ext.len() - 1;
        let truncated_stem = truncate_utf8_prefix(stem, stem_budget).trim_end_matches(['.', ' ']);
        if !truncated_stem.is_empty() {
            return format!("{truncated_stem}.{ext}");
        }
    }
    truncate_utf8_prefix(name, max_bytes)
        .trim_end_matches(['.', ' '])
        .to_string()
}

/// Sanitizes an untrusted filename into a safe temporary basename.
///
/// Rejects path traversal, empty names, `.`/`..`, NUL/colon characters, strips Windows-illegal and
/// control characters, trims trailing dots/spaces, caps filename byte length while preserving file
/// extensions, and prefixes Windows reserved DOS device names.
#[must_use]
pub fn sanitize_temp_file_name(raw_name: &str, fallback: &str) -> String {
    let candidate = raw_name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .trim();
    if candidate.is_empty() || candidate.contains('\0') || candidate.contains(':') {
        return fallback.to_string();
    }
    let cleaned: String = candidate
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return fallback.to_string();
    }
    let capped = cap_temp_file_name_length(trimmed, MAX_TEMP_FILE_NAME_BYTES);
    let final_name = capped.trim_end_matches(['.', ' ']);
    if final_name.is_empty() || final_name == "." || final_name == ".." {
        return fallback.to_string();
    }
    if is_windows_reserved_device_name(final_name) {
        return format!("_{final_name}");
    }
    final_name.to_string()
}

/// Computes a safe decompressed output filename by removing the outer compression extension from
/// `source` and validating the resulting basename against path traversal and Windows reserved
/// device names.
#[must_use]
pub fn decompressed_file_name(source: &Path, fallback: &str) -> String {
    let mut stripped = source
        .file_name()
        .map_or_else(|| PathBuf::from(fallback), PathBuf::from);
    stripped.set_extension("");
    let raw = stripped.to_string_lossy();
    sanitize_temp_file_name(raw.as_ref(), fallback)
}

/// Opens `path` for reading only if it refers to a regular file, refusing FIFOs, sockets,
/// directories, and character/block devices.
///
/// Checks metadata before opening (and uses `O_NONBLOCK` on Unix) so pointing a driver at a FIFO
/// or named pipe never hangs a worker thread.
///
/// # Errors
///
/// Returns an I/O error if `path` cannot be inspected, is not a regular file, or cannot be opened.
pub fn open_regular_file(path: &Path) -> Result<std::fs::File> {
    let pre_meta = std::fs::symlink_metadata(path)?;
    if pre_meta.file_type().is_symlink() {
        let target_meta = std::fs::metadata(path)?;
        if !target_meta.is_file() {
            return Err(Error::io(format!(
                "Refusing to read non-regular file '{}'",
                path.display()
            )));
        }
    } else if !pre_meta.is_file() {
        return Err(Error::io(format!(
            "Refusing to read non-regular file '{}'",
            path.display()
        )));
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Error::io(format!(
            "Refusing to read non-regular file '{}'",
            path.display()
        )));
    }
    Ok(file)
}

/// Sniffs the [`FileType`] of a local file by reading at most [`MAX_FILE_TYPE_SNIFF_BYTES`] bytes,
/// avoiding loading entire large files into RAM.
///
/// # Errors
///
/// Returns an error if the file cannot be opened or read, or is not a regular file.
#[cfg(feature = "file-type")]
pub fn sniff_file_type(path: &Path) -> Result<&'static FileType> {
    let file = open_regular_file(path)?;
    let mut buffer = Vec::new();
    file.take(MAX_FILE_TYPE_SNIFF_BYTES)
        .read_to_end(&mut buffer)?;
    let detected = FileType::from_bytes(&buffer);
    if let Some(ext) = path.extension().and_then(|ext| ext.to_str()) {
        let ext_lower = ext.to_ascii_lowercase();
        if !detected.extensions().contains(&ext_lower.as_str()) {
            let ext_types = FileType::from_extension(&ext_lower);
            if let Some(matched) = ext_types
                .iter()
                .copied()
                .find(|ft| ft.file_format().is_match(&buffer))
            {
                return Ok(matched);
            }
            if (detected.extensions().is_empty() || detected.extensions().contains(&"zip"))
                && let Some(first) = ext_types.first().copied()
            {
                return Ok(first);
            }
        }
    }
    Ok(detected)
}

/// Asynchronous version of [`sniff_file_type`] that runs bounded prefix sniffing on Tokio's
/// blocking thread pool so async worker threads are never blocked.
///
/// # Errors
///
/// Returns an error if the file cannot be opened or read, or if the blocking task fails.
#[cfg(all(feature = "file-type", not(target_family = "wasm")))]
pub async fn sniff_file_type_async(path: PathBuf) -> Result<&'static FileType> {
    tokio::task::spawn_blocking(move || sniff_file_type(&path))
        .await
        .map_err(|error| Error::io(format!("File type detection task failed: {error}")))?
}

/// Runs `fut` while tracking recursive decompression depth across compression drivers.
///
/// # Errors
/// Returns an error if nested decompression exceeds [`MAX_DECOMPRESSION_DEPTH`], or propagates any
/// error returned by `fut`.
#[cfg(not(target_family = "wasm"))]
pub async fn with_decompression_depth<F, T>(fut: F) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    let current_depth = DECOMPRESSION_DEPTH.try_with(|&depth| depth).unwrap_or(0);
    if current_depth >= MAX_DECOMPRESSION_DEPTH {
        return Err(Error::io(format!(
            "Maximum decompression nesting depth ({MAX_DECOMPRESSION_DEPTH}) exceeded"
        )));
    }
    DECOMPRESSION_DEPTH.scope(current_depth + 1, fut).await
}

/// Runs `fut` while tracking recursive decompression depth across compression drivers.
///
/// # Errors
/// Returns an error if nested decompression exceeds [`MAX_DECOMPRESSION_DEPTH`], or propagates any
/// error returned by `fut`.
#[cfg(target_family = "wasm")]
pub async fn with_decompression_depth<F, T>(fut: F) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    with_thread_local_decompression_depth(fut).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_parse_max_decompressed_bytes() -> Result<()> {
        let default_url = Url::parse("gzip:///tmp/data.csv.gz")?;
        assert_eq!(
            parse_max_decompressed_bytes(&default_url)?,
            DEFAULT_MAX_DECOMPRESSED_BYTES
        );

        let custom_url = Url::parse("gzip:///tmp/data.csv.gz?max_decompressed_bytes=4096")?;
        assert_eq!(parse_max_decompressed_bytes(&custom_url)?, 4096);

        let zero_url = Url::parse("gzip:///tmp/data.csv.gz?max_decompressed_bytes=0")?;
        assert!(parse_max_decompressed_bytes(&zero_url).is_err());

        let bad_url = Url::parse("gzip:///tmp/data.csv.gz?max_decompressed_bytes=abc")?;
        assert!(parse_max_decompressed_bytes(&bad_url).is_err());

        // Reject values exceeding the hard cap (including u64::MAX)
        let huge_url = Url::parse(&format!(
            "gzip:///tmp/data.csv.gz?max_decompressed_bytes={}",
            u64::MAX
        ))?;
        assert!(parse_max_decompressed_bytes(&huge_url).is_err());

        let over_cap_url = Url::parse(&format!(
            "gzip:///tmp/data.csv.gz?max_decompressed_bytes={}",
            DEFAULT_MAX_DECOMPRESSED_BYTES + 1
        ))?;
        assert!(parse_max_decompressed_bytes(&over_cap_url).is_err());

        // Duplicate parameters must choose the strictest (minimum) value
        let dup_url = Url::parse(
            "gzip:///tmp/data.csv.gz?max_decompressed_bytes=8192&max_decompressed_bytes=1024",
        )?;
        assert_eq!(parse_max_decompressed_bytes(&dup_url)?, 1024);
        Ok(())
    }

    #[test]
    fn test_copy_bounded_allows_exact_and_rejects_overflow() -> Result<()> {
        let input = vec![b'a'; 10];
        let mut out = Vec::new();
        assert_eq!(copy_bounded(&mut Cursor::new(&input), &mut out, 10)?, 10);
        assert_eq!(out, input);

        let mut out2 = Vec::new();
        let err = copy_bounded(&mut Cursor::new(&input), &mut out2, 9)
            .expect_err("expected size limit error");
        assert!(err.to_string().contains("exceeds maximum allowed size"));
        Ok(())
    }

    #[tokio::test]
    async fn test_with_decompression_depth_limit() -> Result<()> {
        fn recurse(remaining: usize) -> crate::BoxFuture<'static, Result<usize>> {
            Box::pin(async move {
                with_decompression_depth(async move {
                    if remaining == 1 {
                        Ok(1)
                    } else {
                        recurse(remaining - 1).await
                    }
                })
                .await
            })
        }

        assert_eq!(recurse(MAX_DECOMPRESSION_DEPTH).await?, 1);
        let err = recurse(MAX_DECOMPRESSION_DEPTH + 1)
            .await
            .expect_err("expected depth limit error");
        assert!(
            err.to_string()
                .contains("Maximum decompression nesting depth")
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_wasm_thread_local_decompression_depth_limit() -> Result<()> {
        fn recurse(remaining: usize) -> crate::BoxFuture<'static, Result<usize>> {
            Box::pin(async move {
                with_thread_local_decompression_depth(async move {
                    tokio::task::yield_now().await;
                    if remaining == 1 {
                        Ok(1)
                    } else {
                        recurse(remaining - 1).await
                    }
                })
                .await
            })
        }

        // Concurrent futures at max depth must not interfere across yield points.
        let (a, b) = tokio::join!(
            recurse(MAX_DECOMPRESSION_DEPTH),
            recurse(MAX_DECOMPRESSION_DEPTH)
        );
        assert_eq!(a?, 1);
        assert_eq!(b?, 1);

        let err = recurse(MAX_DECOMPRESSION_DEPTH + 1)
            .await
            .expect_err("expected depth limit error");
        assert!(
            err.to_string()
                .contains("Maximum decompression nesting depth")
        );
        Ok(())
    }

    #[test]
    fn test_sanitize_temp_file_name_and_decompressed_name() {
        assert!(is_windows_reserved_device_name("CON"));
        assert!(is_windows_reserved_device_name("con.csv"));
        assert!(is_windows_reserved_device_name("NUL.txt"));
        assert!(is_windows_reserved_device_name("com1.json"));
        assert!(is_windows_reserved_device_name("LPT9."));
        assert!(!is_windows_reserved_device_name("config.csv"));
        assert!(!is_windows_reserved_device_name("console.csv"));

        assert_eq!(sanitize_temp_file_name("CON.csv", "data"), "_CON.csv");
        assert_eq!(sanitize_temp_file_name("..", "data"), "data");
        assert_eq!(sanitize_temp_file_name(".", "data"), "data");
        assert_eq!(sanitize_temp_file_name("../a/b.csv", "data"), "b.csv");

        assert_eq!(decompressed_file_name(Path::new("..gz"), "data"), "data");
        assert_eq!(decompressed_file_name(Path::new("...gz"), "data"), "data");
        assert_eq!(decompressed_file_name(Path::new("CON.gz"), "data"), "_CON");
        assert_eq!(
            decompressed_file_name(Path::new("users.csv.gz"), "data"),
            "users.csv"
        );
        // Trailing dots, illegal Windows chars, superscript DOS devices, and long basenames
        assert_eq!(decompressed_file_name(Path::new("foo..gz"), "data"), "foo");
        assert!(is_windows_reserved_device_name("COM\u{00B9}.csv"));
        assert!(is_windows_reserved_device_name("lpt\u{00B3}.txt"));
        assert_eq!(
            sanitize_temp_file_name("COM\u{00B9}.csv", "data"),
            "_COM\u{00B9}.csv"
        );
        assert_eq!(
            sanitize_temp_file_name("a<b>c\"d|e?f*g\x01h.csv", "data"),
            "a_b_c_d_e_f_g_h.csv"
        );
        let long_name = format!("{}.csv", "a".repeat(300));
        let sanitized_long = sanitize_temp_file_name(&long_name, "data");
        assert!(sanitized_long.len() <= MAX_TEMP_FILE_NAME_BYTES);
        assert!(
            Path::new(&sanitized_long)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("csv"))
        );
    }
}
