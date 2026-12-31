use file_type::FileType;
use polars::frame::DataFrame;
use polars::io::SerReader;
use polars::prelude::{CsvParseOptions, CsvReadOptions, IntoLazy};
use polars_sql::SQLContext;
use rsql_driver::{
    Error, Result, TypedDriver, UrlExtension, open_regular_file, parse_bounded_byte_limit,
};
use rsql_driver_polars::Connection;
use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::path::Path;
use url::Url;

const DEFAULT_MAX_DELIMITED_BYTES: u64 = 256 * 1024 * 1024;
const MAX_DELIMITED_ROWS: usize = 5_000_000;
const MAX_DELIMITED_COLUMNS: usize = 4_096;
const MAX_DELIMITED_CELLS: usize = 5_000_000;
const UTF8_BOM: &[u8; 3] = b"\xef\xbb\xbf";

#[derive(Debug)]
pub struct Driver;

struct DelimitedOptions {
    has_header: bool,
    ignore_errors: bool,
    infer_schema_length: Option<usize>,
    skip_rows: usize,
    skip_rows_after_header: usize,
    truncate_ragged_lines: bool,
    eol: u8,
    quote: Option<u8>,
    separator: u8,
    max_bytes: u64,
}

fn detect_polars_compression_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 4 {
        return None;
    }
    match bytes.get(..4)? {
        [0x1f, 0x8b, _, _] => Some("gzip"),
        [0x28, 0xb5, 0x2f, 0xfd] => Some("zstd"),
        [0x78, 0x01 | 0x5e | 0x9c | 0xda, _, _] => Some("zlib"),
        _ => None,
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum LineContent {
    Empty,
    SingleCr,
    NonEmpty,
}

impl LineContent {
    const fn push(self, byte: u8) -> Self {
        match self {
            Self::Empty if byte == b'\r' => Self::SingleCr,
            Self::Empty | Self::SingleCr | Self::NonEmpty => Self::NonEmpty,
        }
    }

    const fn is_empty_or_cr(self) -> bool {
        matches!(self, Self::Empty | Self::SingleCr)
    }
}

#[derive(Clone, Copy)]
enum ScanPhase {
    SkipEmpty,
    SkipRowsBeforeHeader(usize),
    Header,
    SkipRowsAfterHeader(usize),
    Data,
}

struct DelimitedScanState {
    phase: ScanPhase,
    has_header: bool,
    skip_rows: usize,
    skip_rows_after_header: usize,
    max_columns: usize,
    data_rows: usize,
}

impl DelimitedScanState {
    const fn new(opts: &DelimitedOptions) -> Self {
        let phase = if opts.has_header {
            ScanPhase::SkipEmpty
        } else {
            ScanPhase::SkipRowsBeforeHeader(opts.skip_rows)
        };
        Self {
            phase,
            has_header: opts.has_header,
            skip_rows: opts.skip_rows,
            skip_rows_after_header: opts.skip_rows_after_header,
            max_columns: 0,
            data_rows: 0,
        }
    }

    const fn is_active_record(&self) -> bool {
        match self.phase {
            ScanPhase::SkipEmpty => self.skip_rows == 0,
            ScanPhase::SkipRowsBeforeHeader(0) => {
                self.has_header || self.skip_rows_after_header == 0
            }
            ScanPhase::Header | ScanPhase::SkipRowsAfterHeader(0) | ScanPhase::Data => true,
            ScanPhase::SkipRowsBeforeHeader(_) | ScanPhase::SkipRowsAfterHeader(_) => false,
        }
    }

    fn finish_record(&mut self, row_cols: usize, is_empty_or_cr: bool) -> Result<()> {
        loop {
            match self.phase {
                ScanPhase::SkipEmpty => {
                    if is_empty_or_cr {
                        return Ok(());
                    }
                    self.phase = ScanPhase::SkipRowsBeforeHeader(self.skip_rows);
                }
                ScanPhase::SkipRowsBeforeHeader(0) => {
                    self.phase = if self.has_header {
                        ScanPhase::Header
                    } else {
                        ScanPhase::SkipRowsAfterHeader(self.skip_rows_after_header)
                    };
                }
                ScanPhase::SkipRowsBeforeHeader(remaining) => {
                    self.phase = ScanPhase::SkipRowsBeforeHeader(remaining - 1);
                    return Ok(());
                }
                ScanPhase::Header => {
                    if row_cols > MAX_DELIMITED_COLUMNS {
                        return Err(Error::io(format!(
                            "Delimited column count ({row_cols}) exceeds maximum allowed limit of {MAX_DELIMITED_COLUMNS}"
                        )));
                    }
                    self.max_columns = self.max_columns.max(row_cols);
                    self.phase = ScanPhase::SkipRowsAfterHeader(self.skip_rows_after_header);
                    return Ok(());
                }
                ScanPhase::SkipRowsAfterHeader(0) => {
                    self.phase = ScanPhase::Data;
                }
                ScanPhase::SkipRowsAfterHeader(remaining) => {
                    self.phase = ScanPhase::SkipRowsAfterHeader(remaining - 1);
                    return Ok(());
                }
                ScanPhase::Data => {
                    if row_cols > MAX_DELIMITED_COLUMNS {
                        return Err(Error::io(format!(
                            "Delimited column count ({row_cols}) exceeds maximum allowed limit of {MAX_DELIMITED_COLUMNS}"
                        )));
                    }
                    self.data_rows = self.data_rows.saturating_add(1);
                    if self.data_rows > MAX_DELIMITED_ROWS {
                        return Err(Error::io(format!(
                            "Delimited file exceeds maximum allowed row count of {MAX_DELIMITED_ROWS}"
                        )));
                    }
                    self.max_columns = self.max_columns.max(row_cols);
                    let expanded_cells = self.data_rows.saturating_mul(self.max_columns);
                    if expanded_cells > MAX_DELIMITED_CELLS {
                        return Err(Error::io(format!(
                            "Delimited columnar cell expansion ({} rows x {} columns = {expanded_cells} cells) exceeds maximum allowed limit of {MAX_DELIMITED_CELLS} cells",
                            self.data_rows, self.max_columns
                        )));
                    }
                    return Ok(());
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum RfcQuoteState {
    FieldStart,
    UnquotedField,
    InQuotes,
    SkipEscapedQuote,
}

struct RfcScanTracker {
    state: DelimitedScanState,
    quote_state: RfcQuoteState,
    line_content: LineContent,
    record_started: bool,
    row_cols: usize,
    quote: Option<u8>,
    separator: u8,
    eol: u8,
}

impl RfcScanTracker {
    const fn new(opts: &DelimitedOptions, quote: Option<u8>) -> Self {
        Self {
            state: DelimitedScanState::new(opts),
            quote_state: RfcQuoteState::FieldStart,
            line_content: LineContent::Empty,
            record_started: false,
            row_cols: 1,
            quote,
            separator: opts.separator,
            eol: opts.eol,
        }
    }

    const fn in_quotes(&self) -> bool {
        matches!(
            self.quote_state,
            RfcQuoteState::InQuotes | RfcQuoteState::SkipEscapedQuote
        )
    }

    fn feed(&mut self, byte: u8, next_byte: Option<u8>) -> Result<()> {
        match self.quote_state {
            RfcQuoteState::SkipEscapedQuote => {
                self.quote_state = RfcQuoteState::InQuotes;
                return Ok(());
            }
            RfcQuoteState::InQuotes => {
                if Some(byte) == self.quote {
                    if next_byte == self.quote {
                        self.quote_state = RfcQuoteState::SkipEscapedQuote;
                    } else {
                        self.quote_state = RfcQuoteState::UnquotedField;
                    }
                }
                return Ok(());
            }
            RfcQuoteState::FieldStart | RfcQuoteState::UnquotedField => {}
        }

        if byte == self.eol {
            self.state
                .finish_record(self.row_cols, self.line_content.is_empty_or_cr())?;
            self.quote_state = RfcQuoteState::FieldStart;
            self.line_content = LineContent::Empty;
            self.record_started = false;
            self.row_cols = 1;
            return Ok(());
        }

        self.record_started = true;
        self.line_content = self.line_content.push(byte);

        if matches!(self.quote_state, RfcQuoteState::FieldStart) && Some(byte) == self.quote {
            self.quote_state = RfcQuoteState::InQuotes;
            return Ok(());
        }

        if byte == self.separator {
            self.row_cols = self.row_cols.saturating_add(1);
            if self.state.is_active_record() && self.row_cols > MAX_DELIMITED_COLUMNS {
                return Err(Error::io(format!(
                    "Delimited column count exceeds maximum allowed limit of {MAX_DELIMITED_COLUMNS}"
                )));
            }
            self.quote_state = RfcQuoteState::FieldStart;
            return Ok(());
        }

        self.quote_state = RfcQuoteState::UnquotedField;
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        if self.record_started {
            self.state
                .finish_record(self.row_cols, self.line_content.is_empty_or_cr())?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum PolarsFieldState {
    Start,
    Unquoted,
    QuotedInQuotes,
    QuotedOutOfQuotes,
}

struct PolarsScanTracker {
    state: DelimitedScanState,
    in_quotes: bool,
    field_state: PolarsFieldState,
    line_content: LineContent,
    record_started: bool,
    row_cols: usize,
    quote: Option<u8>,
    separator: u8,
    eol: u8,
}

impl PolarsScanTracker {
    const fn new(opts: &DelimitedOptions) -> Self {
        Self {
            state: DelimitedScanState::new(opts),
            in_quotes: false,
            field_state: PolarsFieldState::Start,
            line_content: LineContent::Empty,
            record_started: false,
            row_cols: 1,
            quote: opts.quote,
            separator: opts.separator,
            eol: opts.eol,
        }
    }

    fn advance_column(&mut self) -> Result<()> {
        self.row_cols = self.row_cols.saturating_add(1);
        if self.state.is_active_record() && self.row_cols > MAX_DELIMITED_COLUMNS {
            return Err(Error::io(format!(
                "Delimited column count exceeds maximum allowed limit of {MAX_DELIMITED_COLUMNS}"
            )));
        }
        self.field_state = PolarsFieldState::Start;
        Ok(())
    }

    fn feed(&mut self, byte: u8) -> Result<()> {
        let is_quote = Some(byte) == self.quote;
        if is_quote {
            self.in_quotes = !self.in_quotes;
        } else if byte == self.eol && !self.in_quotes {
            self.state
                .finish_record(self.row_cols, self.line_content.is_empty_or_cr())?;
            self.field_state = PolarsFieldState::Start;
            self.line_content = LineContent::Empty;
            self.record_started = false;
            self.row_cols = 1;
            return Ok(());
        }

        self.record_started = true;
        self.line_content = self.line_content.push(byte);

        match self.field_state {
            PolarsFieldState::Start => {
                if is_quote {
                    self.field_state = PolarsFieldState::QuotedInQuotes;
                } else if byte == self.separator {
                    self.advance_column()?;
                } else {
                    self.field_state = PolarsFieldState::Unquoted;
                }
            }
            PolarsFieldState::Unquoted => {
                if byte == self.separator {
                    self.advance_column()?;
                }
            }
            PolarsFieldState::QuotedInQuotes => {
                if is_quote {
                    self.field_state = PolarsFieldState::QuotedOutOfQuotes;
                    if byte == self.separator {
                        self.advance_column()?;
                    }
                }
            }
            PolarsFieldState::QuotedOutOfQuotes => {
                if is_quote {
                    self.field_state = PolarsFieldState::QuotedInQuotes;
                } else if byte == self.separator {
                    self.advance_column()?;
                }
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        if self.record_started {
            self.state
                .finish_record(self.row_cols, self.line_content.is_empty_or_cr())?;
        }
        Ok(())
    }
}

fn prevalidate_delimited_bytes(bytes: &[u8], opts: &DelimitedOptions) -> Result<()> {
    let body = bytes.strip_prefix(UTF8_BOM).unwrap_or(bytes);
    if body.is_empty() {
        return Ok(());
    }

    let rfc_quote = opts.quote.filter(|&q| q != opts.separator && q != opts.eol);
    let mut rfc = RfcScanTracker::new(opts, rfc_quote);
    let mut polars = PolarsScanTracker::new(opts);
    let mut total_eols: usize = 0;
    let mut raw_row_cols: usize = 1;
    let mut raw_max_cols: usize = 1;

    for (i, &b) in body.iter().enumerate() {
        if b == opts.eol {
            total_eols = total_eols.saturating_add(1);
            raw_max_cols = raw_max_cols.max(raw_row_cols);
            raw_row_cols = 1;
        } else if b == opts.separator {
            raw_row_cols = raw_row_cols.saturating_add(1);
        }

        rfc.feed(b, body.get(i + 1).copied())?;
        polars.feed(b)?;
    }

    rfc.finish()?;
    polars.finish()?;

    if rfc.in_quotes() || polars.in_quotes || opts.quote == Some(opts.eol) {
        raw_max_cols = raw_max_cols.max(raw_row_cols);
        let conservative_rows = total_eols.saturating_add(1);
        let conservative_cols = rfc
            .state
            .max_columns
            .max(polars.state.max_columns)
            .max(rfc.row_cols)
            .max(polars.row_cols)
            .max(raw_max_cols);
        if conservative_cols > MAX_DELIMITED_COLUMNS
            || conservative_rows > MAX_DELIMITED_ROWS
            || conservative_rows.saturating_mul(conservative_cols) > MAX_DELIMITED_CELLS
        {
            return Err(Error::io(format!(
                "Delimited file with unterminated quote exceeds maximum allowed limits ({MAX_DELIMITED_COLUMNS} columns, {MAX_DELIMITED_CELLS} cells)"
            )));
        }
    }

    Ok(())
}

fn read_delimited_dataframe(file_name: &str, opts: &DelimitedOptions) -> Result<DataFrame> {
    let file = open_regular_file(Path::new(file_name))?;
    let file_len = file.metadata()?.len();
    if file_len > opts.max_bytes {
        return Err(Error::io(format!(
            "Delimited file size ({file_len} bytes) exceeds maximum allowed limit of {} bytes",
            opts.max_bytes
        )));
    }

    let capacity = usize::try_from(file_len).unwrap_or(0).min(16 * 1024 * 1024);
    let mut bytes = Vec::with_capacity(capacity);
    file.take(opts.max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > opts.max_bytes {
        return Err(Error::io(format!(
            "Delimited file exceeds maximum allowed limit of {} bytes",
            opts.max_bytes
        )));
    }

    if let Some(algo) = detect_polars_compression_magic(&bytes) {
        // `polars-io` (compiled without `decompress`) panics unconditionally when the first 4
        // bytes match GZIP, ZSTD, or ZLIB magic — including plain ASCII CSV starting with `x^`
        // (`0x78 0x5e`, e.g. `x^2,y`). For valid UTF-8 text starting with `x^`, prepending a
        // UTF-8 BOM bypasses `SupportedCompression::check` while Polars strips the BOM on read.
        if algo == "zlib"
            && bytes.starts_with(b"x^")
            && !bytes.contains(&0)
            && std::str::from_utf8(&bytes).is_ok()
        {
            let mut prefixed = Vec::with_capacity(bytes.len().saturating_add(UTF8_BOM.len()));
            prefixed.extend_from_slice(UTF8_BOM);
            prefixed.extend_from_slice(&bytes);
            bytes = prefixed;
        } else {
            return Err(Error::io(format!(
                "Compressed {algo} file detected; open it using the corresponding compression driver (e.g. gzip:// or zstd://) instead"
            )));
        }
    }

    prevalidate_delimited_bytes(&bytes, opts)?;

    let parse_options = CsvParseOptions::default()
        .with_eol_char(opts.eol)
        .with_quote_char(opts.quote)
        .with_separator(opts.separator)
        .with_truncate_ragged_lines(opts.truncate_ragged_lines);
    let df = CsvReadOptions::default()
        .with_has_header(opts.has_header)
        .with_ignore_errors(opts.ignore_errors)
        .with_infer_schema_length(opts.infer_schema_length)
        .with_skip_rows(opts.skip_rows)
        .with_skip_rows_after_header(opts.skip_rows_after_header)
        .with_low_memory(true)
        .with_parse_options(parse_options)
        .into_reader_with_file_handle(Cursor::new(bytes))
        .finish()
        .map_err(|error| Error::io(error.to_string()))?;

    if df.height() > MAX_DELIMITED_ROWS {
        return Err(Error::io(format!(
            "Delimited file exceeds maximum allowed row count of {MAX_DELIMITED_ROWS}"
        )));
    }
    let max_bytes_usize = usize::try_from(opts.max_bytes).unwrap_or(usize::MAX);
    if df.estimated_size() > max_bytes_usize {
        return Err(Error::io(format!(
            "Delimited in-memory size exceeds maximum allowed limit of {} bytes",
            opts.max_bytes
        )));
    }
    Ok(df)
}

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "delimited"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url)?;
        let query_parameters: HashMap<String, String> =
            parsed_url.query_pairs().into_owned().collect();

        let file_name = parsed_url.to_file()?.to_string_lossy().to_string();
        let max_bytes = parse_bounded_byte_limit(
            &parsed_url,
            "max_decompressed_bytes",
            DEFAULT_MAX_DELIMITED_BYTES,
            DEFAULT_MAX_DELIMITED_BYTES,
        )?;

        let has_header = query_parameters
            .get("has_header")
            .is_none_or(|value| value == "true");
        let ignore_errors = query_parameters
            .get("ignore_errors")
            .is_some_and(|value| value == "true");
        let infer_schema_length = match query_parameters.get("infer_schema_length") {
            Some(infer_schema_length) => {
                let length = infer_schema_length
                    .parse::<usize>()
                    .map_err(|error| Error::conversion(error.to_string()))?;
                if length == 0 { None } else { Some(length) }
            }
            None => Some(100),
        };
        let skip_rows = query_parameters
            .get("skip_rows")
            .map_or("0", String::as_str)
            .parse::<usize>()
            .map_err(|error| Error::conversion(error.to_string()))?;
        let skip_rows_after_header = query_parameters
            .get("skip_rows_after_header")
            .map_or("0", String::as_str)
            .parse::<usize>()
            .map_err(|error| Error::conversion(error.to_string()))?;
        let truncate_ragged_lines = query_parameters
            .get("truncate_ragged_lines")
            .is_some_and(|value| value == "true");

        let eol = match query_parameters.get("eol") {
            Some(eol) => string_to_ascii_char(eol)?,
            None => b'\n',
        };
        let quote = match query_parameters.get("quote") {
            Some(quote) if quote.is_empty() => None,
            Some(quote) => Some(string_to_ascii_char(quote)?),
            None => Some(b'"'),
        };
        let separator = match query_parameters.get("separator") {
            Some(separator) => string_to_ascii_char(separator)?,
            None => b',',
        };

        let table_name = rsql_driver_polars::get_table_name(&file_name)?;
        let opts = DelimitedOptions {
            has_header,
            ignore_errors,
            infer_schema_length,
            skip_rows,
            skip_rows_after_header,
            truncate_ragged_lines,
            eol,
            quote,
            separator,
            max_bytes,
        };

        #[cfg(not(target_family = "wasm"))]
        let data_frame =
            tokio::task::spawn_blocking(move || read_delimited_dataframe(&file_name, &opts))
                .await
                .map_err(Error::io_from)??;
        #[cfg(target_family = "wasm")]
        let data_frame = read_delimited_dataframe(&file_name, &opts)?;

        let context = SQLContext::new();
        context.register(table_name.as_str(), data_frame.lazy());

        Connection::new(url, context).await
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

rsql_driver::impl_dyn_driver!(Driver);

fn string_to_ascii_char(value: &str) -> Result<u8> {
    let mut chars = value.chars();
    let Some(ch) = chars.next() else {
        return Err(Error::conversion(format!(
            "Invalid character length; expected 1 character: {value}"
        )));
    };
    if chars.next().is_some() {
        return Err(Error::conversion(format!(
            "Invalid character length; expected 1 character: {value}"
        )));
    }
    if !ch.is_ascii() {
        return Err(Error::conversion(format!("Invalid character: {ch}")));
    }
    u8::try_from(ch).map_err(|error| Error::conversion(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::Driver as DynDriver;
    use rsql_driver_test_utils::dataset_url;

    #[test]
    fn test_string_to_ascii_char() {
        assert_eq!(string_to_ascii_char(",").expect("comma"), b',');
        assert!(string_to_ascii_char("").is_err());
        assert!(string_to_ascii_char("ab").is_err());
        assert!(string_to_ascii_char("é").is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_delimited_connect_options() {
        let driver = Driver;
        assert_eq!(DynDriver::identifier(&driver), "delimited");
        assert!(!DynDriver::supports_file_type(
            &driver,
            FileType::from_bytes(b"")
        ));

        let base = dataset_url("delimited", "users.csv");
        let conn = DynDriver::connect(
            &driver,
            &format!(
                "{base}?has_header=true&ignore_errors=true&infer_schema_length=0&skip_rows=0&skip_rows_after_header=0&truncate_ragged_lines=true&eol=%0A&quote=%22&separator=%2C"
            ),
        )
        .await
        .expect("connect with all options");
        assert!(conn.url().contains("truncate_ragged_lines=true"));

        let conn2 = DynDriver::connect(&driver, &format!("{base}?infer_schema_length=50"))
            .await
            .expect("connect with infer_schema_length");
        assert!(conn2.url().contains("infer_schema_length=50"));

        assert!(
            DynDriver::connect(&driver, &format!("{base}?infer_schema_length=bad"))
                .await
                .is_err()
        );
        assert!(
            DynDriver::connect(&driver, &format!("{base}?skip_rows=bad"))
                .await
                .is_err()
        );
        assert!(
            DynDriver::connect(&driver, &format!("{base}?skip_rows_after_header=bad"))
                .await
                .is_err()
        );
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic on mismatch"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_rfc4180_quoted_fields_default_and_opt_out() -> Result<()> {
        use rsql_driver::{ConnectionExt, QueryResultExt, RowExt, file_path_to_url};

        let dir = tempfile::tempdir()?;
        let csv_path = dir.path().join("quoted.csv");
        std::fs::write(
            &csv_path,
            "id,name,note\n1,\"Doe, Jane\",\"She said \"\"hi\"\"\"\n2,Bob,plain\n",
        )?;

        let url = file_path_to_url("delimited", &csv_path, "");
        let mut conn = DynDriver::connect(&Driver, &url).await?;
        let mut qr = conn
            .query("SELECT id, name, note FROM quoted ORDER BY id", ())
            .await?;
        let row1 = qr.next().await?.expect("row 1");
        assert_eq!(row1.get::<i64>(0)?, 1);
        assert_eq!(row1.get::<&str>(1)?, "Doe, Jane");
        assert_eq!(row1.get::<&str>(2)?, "She said \"hi\"");
        let row2 = qr.next().await?.expect("row 2");
        assert_eq!(row2.get::<i64>(0)?, 2);
        assert_eq!(row2.get::<&str>(1)?, "Bob");
        assert!(qr.next().await?.is_none());
        drop(qr);
        conn.close().await?;

        // Explicit `?quote=` disables quote parsing
        let raw_path = dir.path().join("raw.csv");
        std::fs::write(&raw_path, "id,val\n1,\"unquoted\"\n")?;
        let no_quote_url = file_path_to_url("delimited", &raw_path, "quote=");
        let mut conn2 = DynDriver::connect(&Driver, &no_quote_url).await?;
        let mut qr2 = conn2.query("SELECT val FROM raw", ()).await?;
        let row = qr2.next().await?.expect("row");
        assert_eq!(row.get::<&str>(0)?, "\"unquoted\"");
        drop(qr2);
        conn2.close().await?;
        Ok(())
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic on mismatch"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_zlib_ascii_prefix_and_compressed_magic_bytes() -> Result<()> {
        use rsql_driver::{ConnectionExt, QueryResultExt, RowExt, file_path_to_url};

        let dir = tempfile::tempdir()?;

        // Plain ASCII CSV starting with `x^` (0x78 0x5E, ZLIB magic bytes) must NOT panic in
        // polars-io and must preserve the column name verbatim.
        let caret_path = dir.path().join("caret.csv");
        std::fs::write(&caret_path, "x^2,y\n1,2\n3,4\n")?;
        let caret_url = file_path_to_url("delimited", &caret_path, "");
        let mut conn = DynDriver::connect(&Driver, &caret_url).await?;
        let mut qr = conn
            .query("SELECT \"x^2\", y FROM caret ORDER BY y", ())
            .await?;
        let row1 = qr.next().await?.expect("row 1");
        assert_eq!(row1.get::<i64>(0)?, 1);
        assert_eq!(row1.get::<i64>(1)?, 2);
        let row2 = qr.next().await?.expect("row 2");
        assert_eq!(row2.get::<i64>(0)?, 3);
        assert_eq!(row2.get::<i64>(1)?, 4);
        drop(qr);
        conn.close().await?;

        // Genuine GZIP / ZSTD / binary ZLIB magic bytes must return Err instead of panicking.
        for (name, bytes) in [
            ("bad_gz.csv", b"\x1f\x8b\x08\x00\x00\x00".as_slice()),
            ("bad_zst.csv", b"\x28\xb5\x2f\xfd\x00\x00".as_slice()),
            ("bad_zlib.csv", b"\x78\x9c\xff\xff\x00\x00".as_slice()),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes)?;
            let url = file_path_to_url("delimited", &path, "");
            assert!(
                DynDriver::connect(&Driver, &url).await.is_err(),
                "{name} must return Err instead of panicking"
            );
        }
        Ok(())
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic on mismatch"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_delimited_column_limit_and_cell_expansion_bomb_rejected() -> Result<()> {
        use rsql_driver::{ConnectionExt, QueryResultExt, RowExt, file_path_to_url};
        use std::fmt::Write as _;

        let dir = tempfile::tempdir()?;

        // > MAX_DELIMITED_COLUMNS on row 1 must be rejected before Polars materializes columns.
        let wide_cols_path = dir.path().join("too_many_cols.csv");
        let mut wide_header = String::new();
        for i in 0..=MAX_DELIMITED_COLUMNS {
            if i > 0 {
                wide_header.push(',');
            }
            write!(wide_header, "c{i}").expect("write");
        }
        wide_header.push_str("\n1\n");
        std::fs::write(&wide_cols_path, &wide_header)?;
        let wide_url = file_path_to_url("delimited", &wide_cols_path, "");
        assert!(DynDriver::connect(&Driver, &wide_url).await.is_err());

        // Wide header (4,096 columns) + 2,000 short rows (`1\n`) = 8,192,000 > MAX_DELIMITED_CELLS.
        let cell_bomb_path = dir.path().join("cell_bomb.csv");
        let mut bomb = String::new();
        for i in 0..MAX_DELIMITED_COLUMNS {
            if i > 0 {
                bomb.push(',');
            }
            write!(bomb, "c{i}").expect("write");
        }
        bomb.push('\n');
        for _ in 0..2_000 {
            bomb.push_str("1\n");
        }
        std::fs::write(&cell_bomb_path, &bomb)?;
        for query in ["", "has_header=false", "truncate_ragged_lines=true"] {
            let url = file_path_to_url("delimited", &cell_bomb_path, query);
            assert!(
                DynDriver::connect(&Driver, &url).await.is_err(),
                "cell bomb must be rejected with query={query:?}"
            );
        }

        // Tab-separated cell bomb must also respect `separator`.
        let tsv_bomb_path = dir.path().join("cell_bomb.tsv");
        let tsv_bomb = bomb.replace(',', "\t");
        std::fs::write(&tsv_bomb_path, &tsv_bomb)?;
        let tsv_url = file_path_to_url("delimited", &tsv_bomb_path, "separator=%09");
        assert!(DynDriver::connect(&Driver, &tsv_url).await.is_err());

        // Unterminated quote after wide header must not hide thousands of subsequent lines.
        let unclosed_path = dir.path().join("unclosed_bomb.csv");
        let mut unclosed = String::new();
        for i in 0..MAX_DELIMITED_COLUMNS {
            if i > 0 {
                unclosed.push(',');
            }
            write!(unclosed, "c{i}").expect("write");
        }
        unclosed.push_str("\n\"unclosed\n");
        for _ in 0..2_000 {
            unclosed.push_str("1\n");
        }
        std::fs::write(&unclosed_path, &unclosed)?;
        let unclosed_url = file_path_to_url("delimited", &unclosed_path, "");
        assert!(DynDriver::connect(&Driver, &unclosed_url).await.is_err());

        // Valid CSV with quoted field containing >4,096 commas, embedded newlines, and escaped
        // quotes must STILL succeed (separators/newlines inside quotes are data, not columns/rows).
        let quoted_path = dir.path().join("quoted_large.csv");
        let mut quoted_field = String::new();
        for _ in 0..5_000 {
            quoted_field.push(',');
        }
        quoted_field.push_str("line1\nline2\"\"quoted\"\"");
        let quoted_csv = format!("id,payload\n1,\"{quoted_field}\"\n");
        std::fs::write(&quoted_path, &quoted_csv)?;
        let quoted_url = file_path_to_url("delimited", &quoted_path, "");
        let mut conn = DynDriver::connect(&Driver, &quoted_url).await?;
        let mut qr = conn
            .query("SELECT id, payload FROM quoted_large", ())
            .await?;
        let row = qr.next().await?.expect("row 1");
        assert_eq!(row.get::<i64>(0)?, 1);
        assert!(row.get::<&str>(1)?.contains("line1\nline2\"quoted\""));
        assert!(qr.next().await?.is_none());
        drop(qr);
        conn.close().await?;

        // `skip_rows` and `skip_rows_after_header` respected on valid files while still catching bombs.
        let skipped_path = dir.path().join("skipped_valid.csv");
        std::fs::write(
            &skipped_path,
            "preamble\nid,name\nunit_row\n1,Alice\n2,Bob\n",
        )?;
        let skipped_url = file_path_to_url(
            "delimited",
            &skipped_path,
            "skip_rows=1&skip_rows_after_header=1",
        );
        let mut conn2 = DynDriver::connect(&Driver, &skipped_url).await?;
        let mut qr2 = conn2
            .query("SELECT id, name FROM skipped_valid ORDER BY id", ())
            .await?;
        let r1 = qr2.next().await?.expect("r1");
        assert_eq!(r1.get::<i64>(0)?, 1);
        assert_eq!(r1.get::<&str>(1)?, "Alice");
        drop(qr2);
        conn2.close().await?;

        Ok(())
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic on mismatch"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_delimited_quote_parity_desync_rejected() -> Result<()> {
        use rsql_driver::file_path_to_url;
        use std::fmt::Write as _;

        let dir = tempfile::tempdir()?;

        // Mid-field quote parity desync (`a","\n` followed by 2,000 `1\n` rows and `"\n`):
        // RFC-4180 field-start quoting swallows all 2,000 rows into one quoted field, while
        // Polars SplitLines/CountLines toggles on every quote byte and sees all 2,000 rows.
        let desync_path = dir.path().join("quote_desync_bomb.csv");
        let mut payload = String::new();
        for i in 0..MAX_DELIMITED_COLUMNS {
            if i > 0 {
                payload.push(',');
            }
            write!(payload, "c{i}").expect("write");
        }
        payload.push_str("\na\",\"\n");
        for _ in 0..2_000 {
            payload.push_str("1\n");
        }
        payload.push_str("\"\n");
        std::fs::write(&desync_path, &payload)?;
        let desync_url = file_path_to_url("delimited", &desync_path, "");
        assert!(
            DynDriver::connect(&Driver, &desync_url).await.is_err(),
            "mid-field quote parity desync must be rejected"
        );

        // Mid-field quote desync combined with `skip_rows=1` hiding a wide header line.
        let wide_desync_path = dir.path().join("wide_quote_desync.csv");
        let mut wide_desync = String::from("a\",\"\nb\"");
        for i in 1..=MAX_DELIMITED_COLUMNS {
            write!(wide_desync, ",c{i}").expect("write");
        }
        wide_desync.push_str("\"\n1\n");
        std::fs::write(&wide_desync_path, &wide_desync)?;
        let wide_desync_url = file_path_to_url("delimited", &wide_desync_path, "skip_rows=1");
        assert!(
            DynDriver::connect(&Driver, &wide_desync_url).await.is_err(),
            "mid-field quote desync hiding wide header must be rejected"
        );

        Ok(())
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic on mismatch"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_delimited_leading_empty_lines_before_skip_rows() -> Result<()> {
        use rsql_driver::{ConnectionExt, QueryResultExt, RowExt, file_path_to_url};
        use std::fmt::Write as _;

        let dir = tempfile::tempdir()?;

        // Bypass payload: leading blank line + preamble + wide header + skipped unit row.
        // Polars discards leading empty lines (State::SkipEmpty) BEFORE `skip_rows`, so the
        // 5,000-column line becomes the header and must be rejected.
        let bypass_path = dir.path().join("leading_blank_bypass.csv");
        let mut bypass = String::from("\npreamble\n");
        for i in 0..=MAX_DELIMITED_COLUMNS {
            if i > 0 {
                bypass.push(',');
            }
            write!(bypass, "c{i}").expect("write");
        }
        bypass.push_str("\nunit\n1\n");
        std::fs::write(&bypass_path, &bypass)?;
        let bypass_url = file_path_to_url(
            "delimited",
            &bypass_path,
            "skip_rows=1&skip_rows_after_header=1",
        );
        assert!(
            DynDriver::connect(&Driver, &bypass_url).await.is_err(),
            "leading blank line + skip_rows must still reject wide header"
        );

        // Valid CSV: leading blank line + wide skipped preamble (> MAX_DELIMITED_COLUMNS) +
        // normal header + data rows with `skip_rows=1` must succeed (not falsely rejected).
        for (name, eol) in [
            ("leading_blank_valid_lf.csv", "\n"),
            ("leading_blank_valid_crlf.csv", "\r\n"),
        ] {
            let valid_path = dir.path().join(name);
            let mut valid = String::from(eol);
            for i in 0..=(MAX_DELIMITED_COLUMNS + 100) {
                if i > 0 {
                    valid.push(',');
                }
                write!(valid, "p{i}").expect("write");
            }
            valid.push_str(eol);
            valid.push_str("id,name");
            valid.push_str(eol);
            valid.push_str("1,Alice");
            valid.push_str(eol);
            valid.push_str("2,Bob");
            valid.push_str(eol);
            std::fs::write(&valid_path, &valid)?;

            let valid_url = file_path_to_url("delimited", &valid_path, "skip_rows=1");
            let mut conn = DynDriver::connect(&Driver, &valid_url).await?;
            let table = name.trim_end_matches(".csv");
            let mut qr = conn
                .query(&format!("SELECT id, name FROM {table} ORDER BY id"), ())
                .await?;
            let r1 = qr.next().await?.expect("row 1");
            assert_eq!(r1.get::<i64>(0)?, 1);
            assert_eq!(r1.get::<&str>(1)?, "Alice");
            let r2 = qr.next().await?.expect("row 2");
            assert_eq!(r2.get::<i64>(0)?, 2);
            assert_eq!(r2.get::<&str>(1)?, "Bob");
            assert!(qr.next().await?.is_none());
            drop(qr);
            conn.close().await?;
        }

        Ok(())
    }
}
