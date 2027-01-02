use calamine::{
    CellErrorType, Data, Ods, Range, Reader, SheetType, Sheets, Xls, XlsOptions, Xlsb, Xlsx,
    XlsxError,
};
use file_type::FileType;
use polars::datatypes::{Float64Type, Int64Type, PlSmallStr};
use polars::frame::DataFrame;
use polars::prelude::{
    BooleanChunkedBuilder, ChunkedBuilder, Column, IntoLazy, IntoSeries, PrimitiveChunkedBuilder,
    StringChunkedBuilder,
};
use polars::series::Series;
use polars_sql::SQLContext;
use quick_xml::Reader as XmlReader;
use quick_xml::events::{BytesStart, Event};
use rsql_driver::{
    Error, Result, TypedDriver, UrlExtension, open_regular_file, parse_bounded_byte_limit,
};
use rsql_driver_polars::Connection;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use url::Url;
use zip::ZipArchive;

const DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 10_000;
const MAX_ZIP_OVERHEAD_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ZIP_CENTRAL_DIR_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ZIP_COMPRESSION_RATIO: u64 = 200;
const MIN_RATIO_CHECK_BYTES: u64 = 1024 * 1024;
const MAX_WORKBOOK_CELLS: usize = 5_000_000;
const MAX_WORKBOOK_STRING_BYTES: usize = 64 * 1024 * 1024;
const MAX_ODS_CONTENT_XML_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ODS_XML_ELEMENTS: usize = 2_000_000;
const MAX_ODS_STYLE_NAME_BYTES: usize = 16 * 1024;
const ODS_MAX_COLUMNS: usize = 16_384;
const MAX_XLS_SHEETS: usize = 10_000;
const MAX_XLS_RECORDS_SCANNED: usize = MAX_WORKBOOK_CELLS * 2;
const MAX_XLS_SHARED_FORMULAS: usize = 200_000;
const MAX_XLS_SHARED_FORMULA_SCAN_WORK: usize = 4_000_000;
const XLS_SHARED_FORMULA_INDEXED_MAX_SPAN: u8 = 64;
const MAX_BIFF_FORMULA_RGCE_BYTES: usize = 8_192;
const MAX_SINGLE_FORMULA_EXPANDED_BYTES: usize = 32_768;
const MAX_BIFF_FORMULA_SPACE_INSERTS: usize = 2_048;
const MAX_SINGLE_FORMULA_SHIFT_BYTES: usize = 4 * 1024 * 1024;
const MAX_WORKBOOK_FORMULA_SHIFT_BYTES: usize = 64 * 1024 * 1024;
const OLE2_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "excel"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url)?;
        let query_parameters: HashMap<String, String> =
            parsed_url.query_pairs().into_owned().collect();

        let file_name = parsed_url.to_file()?.to_string_lossy().to_string();
        let has_header = query_parameters
            .get("has_header")
            .is_none_or(|value| value == "true");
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

        // Validate optional legacy query parameters for compatibility.
        if let Some(infer_schema_length) = query_parameters.get("infer_schema_length") {
            let _length = infer_schema_length
                .parse::<usize>()
                .map_err(|error| Error::conversion(error.to_string()))?;
        }
        let max_uncompressed_bytes = parse_bounded_byte_limit(
            &parsed_url,
            "max_decompressed_bytes",
            DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES,
            DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES,
        )?;

        let base_table_name = rsql_driver_polars::get_table_name(&file_name)?;

        #[cfg(not(target_family = "wasm"))]
        let tables = tokio::task::spawn_blocking(move || {
            load_workbook_tables(
                &file_name,
                &base_table_name,
                has_header,
                skip_rows,
                skip_rows_after_header,
                max_uncompressed_bytes,
            )
        })
        .await
        .map_err(Error::io_from)??;

        #[cfg(target_family = "wasm")]
        let tables = load_workbook_tables(
            &file_name,
            &base_table_name,
            has_header,
            skip_rows,
            skip_rows_after_header,
            max_uncompressed_bytes,
        )?;

        let context = SQLContext::new();
        for (table_name, data_frame) in tables {
            context.register(table_name.as_str(), data_frame.lazy());
        }

        Connection::new(url, context).await
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type
            .media_types()
            .contains(&"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")
    }
}

rsql_driver::impl_dyn_driver!(Driver);

fn parse_ods_repeat_attr(event: &BytesStart<'_>, attr_name: &str) -> Result<usize> {
    for attr in event.attributes() {
        let attr = attr.map_err(|error| Error::io(error.to_string()))?;
        if attr.key.as_ref() == attr_name {
            let val = attr
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map_err(|error| Error::io(error.to_string()))?;
            let parsed = val.trim().parse::<usize>().map_err(|error| {
                Error::io(format!("Invalid ODS {attr_name} value '{val}': {error}"))
            })?;
            return Ok(parsed.max(1));
        }
    }
    Ok(1)
}

#[derive(Clone, Copy, Debug)]
struct OdsCellAttrs {
    repeats: usize,
    has_value: bool,
    attr_string_bytes: usize,
    reads_text: bool,
}

fn inspect_ods_cell_attrs(event: &BytesStart<'_>) -> Result<OdsCellAttrs> {
    let mut repeats = 1usize;
    let mut has_value = false;
    let mut attr_string_bytes = 0usize;
    let mut reads_text = false;
    for attr in event.attributes() {
        let attr = attr.map_err(|error| Error::io(error.to_string()))?;
        match attr.key.as_ref() {
            "table:number-columns-repeated" => {
                let val = attr
                    .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                    .map_err(|error| Error::io(error.to_string()))?;
                let parsed = val.trim().parse::<usize>().map_err(|error| {
                    Error::io(format!(
                        "Invalid ODS table:number-columns-repeated value '{val}': {error}"
                    ))
                })?;
                repeats = parsed.max(1);
            }
            "office:value-type" => {
                has_value = true;
                let val = attr
                    .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                    .map_err(|error| Error::io(error.to_string()))?;
                if matches!(val.as_ref(), "string" | "error") {
                    reads_text = true;
                }
            }
            "calcext:value-type" => {
                let val = attr
                    .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                    .map_err(|error| Error::io(error.to_string()))?;
                if val.as_ref() == "error" {
                    has_value = true;
                    reads_text = true;
                }
            }
            "office:value" | "office:boolean-value" => {
                has_value = true;
            }
            "office:string-value" | "office:date-value" | "office:time-value" | "table:formula" => {
                has_value = true;
                let val = attr
                    .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                    .map_err(|error| Error::io(error.to_string()))?;
                attr_string_bytes = attr_string_bytes.saturating_add(val.len());
            }
            _ => {}
        }
    }
    Ok(OdsCellAttrs {
        repeats,
        has_value,
        attr_string_bytes,
        reads_text,
    })
}

fn extract_ods_attr_decoded(
    event: &BytesStart<'_>,
    attr_name: &str,
    max_decoded_bytes: Option<usize>,
) -> Result<Option<String>> {
    for attr in event.attributes() {
        let attr = attr.map_err(|error| Error::io(error.to_string()))?;
        if attr.key.as_ref() == attr_name {
            if let Some(limit) = max_decoded_bytes
                && attr.value.len() > limit.saturating_mul(6)
            {
                return Err(Error::io(format!(
                    "ODS {attr_name} attribute length exceeds maximum allowed limit of {limit} bytes"
                )));
            }
            let decoded = quick_xml::escape::unescape(attr.value.as_ref())
                .map_err(|error| Error::io(error.to_string()))?;
            if let Some(limit) = max_decoded_bytes
                && decoded.len() > limit
            {
                return Err(Error::io(format!(
                    "ODS {attr_name} attribute length ({} bytes) exceeds maximum allowed limit of {limit} bytes",
                    decoded.len()
                )));
            }
            return Ok(Some(decoded.into_owned()));
        }
    }
    Ok(None)
}

fn parse_ods_space_count(event: &BytesStart<'_>) -> Result<usize> {
    for attr in event.attributes() {
        let attr = attr.map_err(|error| Error::io(error.to_string()))?;
        if attr.key.as_ref() == "text:c" {
            let val = attr
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map_err(|error| Error::io(error.to_string()))?;
            let parsed = val
                .trim()
                .parse::<usize>()
                .map_err(|error| Error::io(format!("Invalid ODS text:c value '{val}': {error}")))?;
            return Ok(parsed.max(1));
        }
    }
    Ok(1)
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum OdsDepth {
    #[default]
    Outside,
    Table,
    Row,
    Cell,
}

struct OdsPrevalidateBudget {
    cells: usize,
    raw_cells: usize,
    string_bytes: usize,
    active_style_name_bytes: Option<usize>,
    in_named_expressions: bool,
    seen_table_names: HashSet<String>,
}

#[derive(Default)]
struct OdsTableBounds {
    depth: OdsDepth,
    nested_table_depth: usize,
    current_row_index: usize,
    current_row_repeats: usize,
    current_col_index: usize,
    current_cell_repeats: usize,
    current_cell_non_empty: bool,
    current_cell_reads_text: bool,
    current_cell_paragraphs: usize,
    current_cell_string_bytes: usize,
    pending_empty_col_repeats: usize,
    row_pushed_cells: usize,
    row_has_data: bool,
    row_min_col: usize,
    row_max_col: usize,
    row_non_empty_cells: usize,
    row_string_bytes: usize,
    table_first_row: Option<usize>,
    table_last_row: usize,
    table_min_col: usize,
    table_max_col: usize,
}

impl OdsTableBounds {
    fn start_table(&mut self) {
        *self = Self {
            depth: OdsDepth::Table,
            row_min_col: usize::MAX,
            table_min_col: usize::MAX,
            ..Self::default()
        };
    }

    const fn start_row(&mut self, repeats: usize) {
        self.depth = OdsDepth::Row;
        self.current_row_repeats = repeats;
        self.current_col_index = 0;
        self.current_cell_paragraphs = 0;
        self.pending_empty_col_repeats = 0;
        self.row_pushed_cells = 0;
        self.row_has_data = false;
        self.row_min_col = usize::MAX;
        self.row_max_col = 0;
        self.row_non_empty_cells = 0;
        self.row_string_bytes = 0;
    }

    fn finish_cell(&mut self, budget: &OdsPrevalidateBudget) -> Result<()> {
        // Mirror `calamine::ods::read_row`, which eagerly flushes any preceding
        // `empty_col_repeats` into `cells` and `formulas` (capped at `ODS_MAX_COLUMNS`) whenever
        // a subsequent cell element appears in the same row, even if that cell is also empty.
        let remaining_cols = ODS_MAX_COLUMNS.saturating_sub(self.row_pushed_cells);
        let capped_empty = self.pending_empty_col_repeats.min(remaining_cols);
        self.row_pushed_cells = self.row_pushed_cells.saturating_add(capped_empty);
        self.pending_empty_col_repeats = 0;

        let remaining_cols = ODS_MAX_COLUMNS.saturating_sub(self.row_pushed_cells);
        let capped_repeats = self.current_cell_repeats.min(remaining_cols);
        if self.current_cell_non_empty {
            self.row_pushed_cells = self.row_pushed_cells.saturating_add(capped_repeats);
        } else {
            self.pending_empty_col_repeats = capped_repeats;
        }
        if self.row_pushed_cells > budget.raw_cells {
            return Err(Error::io(format!(
                "ODS spreadsheet materialized cells exceed maximum allowed limit of {MAX_WORKBOOK_CELLS} cells"
            )));
        }

        if self.current_cell_non_empty {
            let col_start = self.current_col_index;
            let col_end = col_start
                .saturating_add(self.current_cell_repeats)
                .saturating_sub(1);
            self.row_has_data = true;
            self.row_min_col = self.row_min_col.min(col_start);
            self.row_max_col = self.row_max_col.max(col_end);
            self.row_non_empty_cells = self
                .row_non_empty_cells
                .saturating_add(self.current_cell_repeats);
            if self
                .row_non_empty_cells
                .saturating_mul(self.current_row_repeats)
                > budget.cells
            {
                return Err(Error::io(format!(
                    "ODS spreadsheet repeated cells exceed maximum allowed limit of {MAX_WORKBOOK_CELLS} cells"
                )));
            }
            let cell_total_str = self
                .current_cell_string_bytes
                .saturating_mul(self.current_cell_repeats);
            self.row_string_bytes = self.row_string_bytes.saturating_add(cell_total_str);
            if self
                .row_string_bytes
                .saturating_mul(self.current_row_repeats)
                > budget.string_bytes
            {
                return Err(Error::io(format!(
                    "ODS spreadsheet repeated string/formula data exceeds maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
                )));
            }
        }
        self.current_col_index = self
            .current_col_index
            .saturating_add(self.current_cell_repeats);
        if self.row_has_data && self.current_col_index > MAX_WORKBOOK_CELLS {
            return Err(Error::io(format!(
                "ODS spreadsheet row width exceeds maximum allowed limit of {MAX_WORKBOOK_CELLS} cells"
            )));
        }
        self.depth = OdsDepth::Row;
        self.current_cell_non_empty = false;
        self.current_cell_reads_text = false;
        self.current_cell_paragraphs = 0;
        self.current_cell_repeats = 1;
        self.current_cell_string_bytes = 0;
        Ok(())
    }

    fn finish_row(&mut self, budget: &mut OdsPrevalidateBudget) -> Result<()> {
        if self.row_pushed_cells > budget.raw_cells {
            return Err(Error::io(format!(
                "ODS spreadsheet materialized cells exceed maximum allowed limit of {MAX_WORKBOOK_CELLS} cells"
            )));
        }
        budget.raw_cells = budget.raw_cells.saturating_sub(self.row_pushed_cells);

        if self.row_has_data {
            let row_start = self.current_row_index;
            let row_end = row_start
                .saturating_add(self.current_row_repeats)
                .saturating_sub(1);
            if self.table_first_row.is_none() {
                self.table_first_row = Some(row_start);
            }
            self.table_last_row = row_end;
            self.table_min_col = self.table_min_col.min(self.row_min_col);
            self.table_max_col = self.table_max_col.max(self.row_max_col);
            let span = self.dense_cell_span();
            if span > budget.cells {
                return Err(Error::io(format!(
                    "ODS spreadsheet cell span ({span} cells) exceeds maximum allowed limit of {MAX_WORKBOOK_CELLS} cells"
                )));
            }
            let row_total_str = self
                .row_string_bytes
                .saturating_mul(self.current_row_repeats);
            if row_total_str > budget.string_bytes {
                return Err(Error::io(format!(
                    "ODS spreadsheet cumulative string/formula data exceeds maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
                )));
            }
            budget.string_bytes = budget.string_bytes.saturating_sub(row_total_str);
        }
        self.current_row_index = self
            .current_row_index
            .saturating_add(self.current_row_repeats);
        self.depth = OdsDepth::Table;
        self.current_cell_paragraphs = 0;
        self.pending_empty_col_repeats = 0;
        self.row_pushed_cells = 0;
        self.row_has_data = false;
        self.row_min_col = usize::MAX;
        self.row_max_col = 0;
        self.row_non_empty_cells = 0;
        self.row_string_bytes = 0;
        self.current_col_index = 0;
        self.current_row_repeats = 1;
        Ok(())
    }

    const fn dense_cell_span(&self) -> usize {
        let Some(first_row) = self.table_first_row else {
            return 0;
        };
        if self.table_min_col > self.table_max_col {
            return 0;
        }
        let height = self
            .table_last_row
            .saturating_sub(first_row)
            .saturating_add(1);
        let width = self
            .table_max_col
            .saturating_sub(self.table_min_col)
            .saturating_add(1);
        height.saturating_mul(width)
    }
}

fn handle_ods_outside_start(
    tag: &str,
    e: &BytesStart<'_>,
    state: &mut OdsTableBounds,
    budget: &mut OdsPrevalidateBudget,
) -> Result<()> {
    match tag {
        "table:named-expressions" => {
            budget.in_named_expressions = true;
        }
        "style:style" => {
            // Mirror `calamine::ods::parse_content`: `style_name` is updated on `<style:style>`
            // (and cleared to `None` when `style:name` is absent), and intentionally persists
            // across `</style:style>` and `<table:table>` boundaries.
            let style_name =
                extract_ods_attr_decoded(e, "style:name", Some(MAX_ODS_STYLE_NAME_BYTES))?;
            budget.active_style_name_bytes = style_name.map(|s| s.len());
        }
        "style:table-properties" => {
            // Mirror `calamine::ods::parse_content`: every `<style:table-properties>` while
            // `style_name.is_some()` clones `style_name` and inserts it into `styles`.
            if let Some(name_bytes) = budget.active_style_name_bytes {
                let cost = name_bytes.max(16);
                if cost > budget.string_bytes {
                    return Err(Error::io(format!(
                        "ODS style table-properties allocation exceeds maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
                    )));
                }
                budget.string_bytes = budget.string_bytes.saturating_sub(cost);
            }
        }
        "table:table" => {
            // Mirror `calamine::ods::parse_content`: ONLY enter `read_table` when
            // `<table:table>` carries a `table:name` attribute. Nameless outer wrappers stay
            // in `OdsDepth::Outside` so inner named `<table:table table:name="...">` elements
            // are still validated.
            if let Some(table_name) = extract_ods_attr_decoded(e, "table:name", None)? {
                if !budget.seen_table_names.insert(table_name) {
                    return Err(Error::io(
                        "Invalid ODS content.xml: duplicate table name is not permitted",
                    ));
                }
                state.start_table();
            }
        }
        _ => {}
    }
    Ok(())
}

fn handle_ods_start(
    e: &BytesStart<'_>,
    state: &mut OdsTableBounds,
    budget: &mut OdsPrevalidateBudget,
) -> Result<()> {
    if budget.in_named_expressions {
        return Ok(());
    }
    let name = e.name();
    let tag = name.as_ref();
    // Reject nested `<table:table-cell>` / `<table:covered-table-cell>` while already inside a
    // cell (even inside a nested `<table:table>`): `calamine::ods::get_datatype` enables
    // `expand_empty_elements` and exits on the first `Event::End("table:table-cell")`, which
    // would otherwise let subsequent sibling cells bypass prevalidation.
    if state.depth == OdsDepth::Cell
        && matches!(tag, "table:table-cell" | "table:covered-table-cell")
    {
        return Err(Error::io(
            "Invalid ODS content.xml: nested table-cell element is not supported",
        ));
    }
    if state.nested_table_depth > 0 {
        if tag == "table:table" {
            state.nested_table_depth = state.nested_table_depth.saturating_add(1);
            return Ok(());
        }
        // Inside a string/error cell (`calamine::ods::get_datatype`), text/paragraph/space
        // elements inside nested markup are still concatenated into the cell string.
        if !(state.depth == OdsDepth::Cell && state.current_cell_reads_text) {
            return Ok(());
        }
    }
    if state.depth == OdsDepth::Outside && state.nested_table_depth == 0 {
        return handle_ods_outside_start(tag, e, state, budget);
    }
    match tag {
        "table:table" if state.nested_table_depth == 0 => {
            // Mirror `calamine::ods::read_table`: inner `<table:table>` directly inside a
            // table is ignored while its `<table:table-row>` children are still parsed.
            if matches!(state.depth, OdsDepth::Row | OdsDepth::Cell) {
                state.nested_table_depth = 1;
            }
        }
        "table:table-row" if state.depth == OdsDepth::Table && state.nested_table_depth == 0 => {
            let repeats = parse_ods_repeat_attr(e, "table:number-rows-repeated")?;
            state.start_row(repeats);
        }
        "table:table-cell" | "table:covered-table-cell"
            if state.depth == OdsDepth::Row && state.nested_table_depth == 0 =>
        {
            let attrs = inspect_ods_cell_attrs(e)?;
            state.depth = OdsDepth::Cell;
            state.current_cell_repeats = attrs.repeats;
            state.current_cell_non_empty = attrs.has_value;
            state.current_cell_reads_text = attrs.reads_text;
            state.current_cell_paragraphs = 0;
            state.current_cell_string_bytes = attrs.attr_string_bytes;
        }
        "text:p" if state.depth == OdsDepth::Cell => {
            // `calamine::ods::get_datatype` enables `expand_empty_elements(true)` and pushes '\n'
            // for every `<text:p>` or `<text:p/>` after the first paragraph in a cell.
            if state.current_cell_paragraphs > 0 {
                state.current_cell_non_empty = true;
                state.current_cell_string_bytes = state.current_cell_string_bytes.saturating_add(1);
                if state.current_cell_string_bytes > budget.string_bytes {
                    return Err(Error::io(format!(
                        "ODS spreadsheet string data exceeds maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
                    )));
                }
            }
            state.current_cell_paragraphs = state.current_cell_paragraphs.saturating_add(1);
        }
        "text:s" if state.depth == OdsDepth::Cell => {
            let count = parse_ods_space_count(e)?;
            state.current_cell_non_empty = true;
            state.current_cell_string_bytes = state.current_cell_string_bytes.saturating_add(count);
            if state.current_cell_string_bytes > budget.string_bytes {
                return Err(Error::io(format!(
                    "ODS spreadsheet string data exceeds maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
                )));
            }
        }
        "text:tab" | "text:line-break" if state.depth == OdsDepth::Cell => {
            state.current_cell_non_empty = true;
            state.current_cell_string_bytes = state.current_cell_string_bytes.saturating_add(1);
            if state.current_cell_string_bytes > budget.string_bytes {
                return Err(Error::io(format!(
                    "ODS spreadsheet string data exceeds maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
                )));
            }
        }
        _ => {}
    }
    Ok(())
}

/// Streams ODS `content.xml` before `calamine::Ods::new` opens it, rejecting repeat-count cell,
/// leading empty column materialization, `<text:p>` newline, `<text:s text:c="..."/>`, string,
/// and formula amplification bombs (and matching `calamine`'s handling of nameless/nested
/// `<table:table>` elements and `expand_empty_elements = true`) before `calamine` expands them.
#[expect(
    clippy::too_many_lines,
    reason = "streams ODS content.xml checking cell/row/column repeats, text, CDATA, and entity references together"
)]
fn prevalidate_ods_content_xml_entry<RS: Read + Seek>(
    archive: &mut ZipArchive<RS>,
    entry_index: usize,
    max_uncompressed_bytes: u64,
) -> Result<()> {
    let entry = archive
        .by_index(entry_index)
        .map_err(|error| Error::io(error.to_string()))?;
    let xml_limit = max_uncompressed_bytes.min(MAX_ODS_CONTENT_XML_BYTES);
    let limited = entry.take(xml_limit.saturating_add(1));
    let mut reader = XmlReader::from_reader(BufReader::new(limited));
    // Match `calamine::ods::parse_content`: `trim_text(false)` and `expand_empty_elements = true`.
    let xml_cfg = reader.config_mut();
    xml_cfg.trim_text(false);
    xml_cfg.expand_empty_elements = true;

    let mut buf = Vec::with_capacity(1024);
    let mut elements = 0usize;
    let mut budget = OdsPrevalidateBudget {
        cells: MAX_WORKBOOK_CELLS,
        raw_cells: MAX_WORKBOOK_CELLS,
        string_bytes: MAX_WORKBOOK_STRING_BYTES,
        active_style_name_bytes: None,
        in_named_expressions: false,
        seen_table_names: HashSet::new(),
    };
    let mut state = OdsTableBounds::default();

    loop {
        if reader.buffer_position() > xml_limit {
            return Err(Error::io(format!(
                "ODS content.xml exceeds maximum allowed size of {xml_limit} bytes"
            )));
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                elements = elements.saturating_add(1);
                if elements > MAX_ODS_XML_ELEMENTS {
                    return Err(Error::io(format!(
                        "ODS content.xml exceeds maximum element count of {MAX_ODS_XML_ELEMENTS}"
                    )));
                }
                handle_ods_start(&e, &mut state, &mut budget)?;
            }
            Ok(Event::Text(e))
                if state.depth == OdsDepth::Cell
                    && (state.nested_table_depth == 0 || state.current_cell_reads_text) =>
            {
                let has_meaningful_text = state.current_cell_reads_text
                    || !e.bytes().all(|byte| byte.is_ascii_whitespace());
                if !e.is_empty() && has_meaningful_text {
                    state.current_cell_non_empty = true;
                    state.current_cell_string_bytes =
                        state.current_cell_string_bytes.saturating_add(e.len());
                    if state.current_cell_string_bytes > budget.string_bytes {
                        return Err(Error::io(format!(
                            "ODS spreadsheet string data exceeds maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
                        )));
                    }
                }
            }
            Ok(Event::CData(e))
                if state.depth == OdsDepth::Cell
                    && (state.nested_table_depth == 0 || state.current_cell_reads_text) =>
            {
                if !e.is_empty() {
                    state.current_cell_non_empty = true;
                    state.current_cell_string_bytes =
                        state.current_cell_string_bytes.saturating_add(e.len());
                    if state.current_cell_string_bytes > budget.string_bytes {
                        return Err(Error::io(format!(
                            "ODS spreadsheet string data exceeds maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
                        )));
                    }
                }
            }
            Ok(Event::GeneralRef(e))
                if state.depth == OdsDepth::Cell
                    && (state.nested_table_depth == 0 || state.current_cell_reads_text) =>
            {
                let expanded_bytes = if let Some(ch) = e
                    .resolve_char_ref()
                    .map_err(|error| Error::io(error.to_string()))?
                {
                    ch.len_utf8()
                } else {
                    match e.as_ref() {
                        "amp" | "lt" | "gt" | "quot" | "apos" => 1,
                        other => other.len().max(1),
                    }
                };
                state.current_cell_non_empty = true;
                state.current_cell_string_bytes = state
                    .current_cell_string_bytes
                    .saturating_add(expanded_bytes);
                if state.current_cell_string_bytes > budget.string_bytes {
                    return Err(Error::io(format!(
                        "ODS spreadsheet string data exceeds maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
                    )));
                }
            }
            Ok(Event::End(e)) => {
                if budget.in_named_expressions {
                    if e.name().as_ref() == "table:named-expressions" {
                        budget.in_named_expressions = false;
                    }
                    buf.clear();
                    continue;
                }
                if state.nested_table_depth > 0 {
                    if e.name().as_ref() == "table:table" {
                        state.nested_table_depth = state.nested_table_depth.saturating_sub(1);
                    }
                    buf.clear();
                    continue;
                }
                match e.name().as_ref() {
                    "table:table-cell" | "table:covered-table-cell"
                        if state.depth == OdsDepth::Cell =>
                    {
                        state.finish_cell(&budget)?;
                    }
                    "table:table-row" if state.depth == OdsDepth::Row => {
                        state.finish_row(&mut budget)?;
                    }
                    "table:table" if state.depth == OdsDepth::Table => {
                        budget.cells = budget.cells.saturating_sub(state.dense_cell_span());
                        state.depth = OdsDepth::Outside;
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(error) => return Err(Error::io(error.to_string())),
            _ => {}
        }
        buf.clear();
    }
    Ok(())
}

fn read_u16_le_at(slice: &[u8], offset: usize) -> Option<u16> {
    let b0 = *slice.get(offset)?;
    let b1 = *slice.get(offset.checked_add(1)?)?;
    Some(u16::from(b0) | (u16::from(b1) << 8))
}

fn read_u32_le_at(slice: &[u8], offset: usize) -> Option<u32> {
    let b0 = *slice.get(offset)?;
    let b1 = *slice.get(offset.checked_add(1)?)?;
    let b2 = *slice.get(offset.checked_add(2)?)?;
    let b3 = *slice.get(offset.checked_add(3)?)?;
    Some(u32::from(b0) | (u32::from(b1) << 8) | (u32::from(b2) << 16) | (u32::from(b3) << 24))
}

fn read_u64_le_at(slice: &[u8], offset: usize) -> Option<u64> {
    let lo = u64::from(read_u32_le_at(slice, offset)?);
    let hi = u64::from(read_u32_le_at(slice, offset.checked_add(4)?)?);
    Some(lo | (hi << 32))
}

const CFB_ENDOFCHAIN: u32 = 0xFFFF_FFFE;
const CFB_FREESECT: u32 = 0xFFFF_FFFF;
const CFB_MAXREGSECT: u32 = 0xFFFF_FFFA;

struct CfbLayout {
    sector_size: usize,
    max_sectors: usize,
    file_len: u64,
    fat: Vec<u32>,
}

impl CfbLayout {
    fn walk_chain_sectors(&self, start_sector: u32, max_len: usize) -> Result<Vec<u32>> {
        if start_sector == CFB_ENDOFCHAIN || start_sector == CFB_FREESECT {
            return Ok(Vec::new());
        }
        let mut sectors = Vec::new();
        let mut visited: HashSet<u32> = HashSet::new();
        let mut cur = start_sector;
        let limit = max_len.min(self.max_sectors);
        while cur != CFB_ENDOFCHAIN {
            if cur > CFB_MAXREGSECT {
                return Err(Error::io(format!(
                    "Invalid XLS CFB sector chain: unexpected special sector 0x{cur:08X}"
                )));
            }
            if !visited.insert(cur) {
                return Err(Error::io(
                    "Invalid XLS CFB file: cycle detected in sector chain",
                ));
            }
            if sectors.len() >= limit {
                return Err(Error::io(
                    "Invalid XLS CFB file: sector chain exceeds allowed sector budget",
                ));
            }
            let cur_idx = usize::try_from(cur).unwrap_or(usize::MAX);
            let next = self.fat.get(cur_idx).copied().ok_or_else(|| {
                Error::io(format!(
                    "Invalid XLS CFB file: sector {cur} is unmapped in FAT"
                ))
            })?;
            sectors.push(cur);
            cur = next;
        }
        Ok(sectors)
    }

    fn read_chain(
        &self,
        file: &mut File,
        start_sector: u32,
        limit_bytes: usize,
        fail_if_exceeds_limit: bool,
    ) -> Result<Vec<u8>> {
        if limit_bytes == 0 || start_sector == CFB_ENDOFCHAIN || start_sector == CFB_FREESECT {
            return Ok(Vec::new());
        }
        let sector_size_u64 = u64::try_from(self.sector_size).unwrap_or(512);
        let mut out = Vec::new();
        let mut visited: HashSet<u32> = HashSet::new();
        let mut cur = start_sector;
        let mut buf = vec![0u8; self.sector_size];
        while cur != CFB_ENDOFCHAIN {
            if out.len() >= limit_bytes {
                if fail_if_exceeds_limit {
                    return Err(Error::io(format!(
                        "Invalid XLS CFB file: sector chain exceeds {limit_bytes}-byte limit"
                    )));
                }
                break;
            }
            if cur > CFB_MAXREGSECT {
                return Err(Error::io(format!(
                    "Invalid XLS CFB sector chain: unexpected special sector 0x{cur:08X}"
                )));
            }
            if !visited.insert(cur) {
                return Err(Error::io(
                    "Invalid XLS CFB file: cycle detected in sector chain",
                ));
            }
            if visited.len() > self.max_sectors {
                return Err(Error::io(
                    "Invalid XLS CFB file: sector chain exceeds file sector count",
                ));
            }
            let cur_idx = usize::try_from(cur).unwrap_or(usize::MAX);
            let next = self.fat.get(cur_idx).copied().ok_or_else(|| {
                Error::io(format!(
                    "Invalid XLS CFB file: sector {cur} is unmapped in FAT"
                ))
            })?;
            let take = limit_bytes.saturating_sub(out.len()).min(self.sector_size);
            let take_u64 = u64::try_from(take).unwrap_or(u64::MAX);
            let offset = u64::from(cur)
                .saturating_add(1)
                .saturating_mul(sector_size_u64);
            if offset.saturating_add(take_u64) > self.file_len {
                return Err(Error::io(format!(
                    "Invalid XLS CFB file: sector {cur} extends past end of file"
                )));
            }
            file.seek(SeekFrom::Start(offset))?;
            if let Some(chunk) = buf.get_mut(..take) {
                file.read_exact(chunk)?;
                out.extend_from_slice(chunk);
            }
            cur = next;
        }
        Ok(out)
    }

    fn read_mini_stream(
        &self,
        file: &mut File,
        first_minifat_sector: u32,
        root_start_sector: u32,
        root_stream_len: u64,
        start_mini_sector: u32,
        stream_len: usize,
    ) -> Result<Vec<u8>> {
        const MINI_SECTOR_SIZE: usize = 64;
        const MINI_SECTOR_SIZE_U64: u64 = 64;

        if stream_len == 0 {
            return Ok(Vec::new());
        }
        let max_minifat_bytes = usize::try_from(self.file_len)
            .unwrap_or(usize::MAX)
            .min(MAX_CFB_FAT_ENTRIES.saturating_mul(4));
        let minifat_bytes = self.read_chain(file, first_minifat_sector, max_minifat_bytes, true)?;
        let mut minifat: Vec<u32> = minifat_bytes
            .as_chunks::<4>()
            .0
            .iter()
            .filter_map(|chunk| read_u32_le_at(chunk, 0))
            .collect();
        while minifat.last() == Some(&CFB_FREESECT) {
            minifat.pop();
        }
        let root_mini_sectors =
            usize::try_from(root_stream_len / MINI_SECTOR_SIZE_U64).unwrap_or(usize::MAX);
        if minifat.len() > root_mini_sectors {
            minifat.truncate(root_mini_sectors);
        }

        let sector_size_u64 = u64::try_from(self.sector_size).unwrap_or(512);
        let root_sectors = self.walk_chain_sectors(root_start_sector, self.max_sectors)?;
        let mut out = Vec::with_capacity(stream_len);
        let mut visited: HashSet<u32> = HashSet::new();
        let mut cur = start_mini_sector;
        let mut mini_buf = [0u8; MINI_SECTOR_SIZE];

        while cur != CFB_ENDOFCHAIN && out.len() < stream_len {
            if cur > CFB_MAXREGSECT {
                return Err(Error::io(format!(
                    "Invalid XLS CFB mini-stream chain: unexpected special sector 0x{cur:08X}"
                )));
            }
            if !visited.insert(cur) {
                return Err(Error::io(
                    "Invalid XLS CFB file: cycle detected in mini-stream sector chain",
                ));
            }
            let cur_idx = usize::try_from(cur).unwrap_or(usize::MAX);
            let next = minifat.get(cur_idx).copied().ok_or_else(|| {
                Error::io(format!(
                    "Invalid XLS CFB file: mini sector {cur} is unmapped in MiniFAT"
                ))
            })?;
            let take = stream_len.saturating_sub(out.len()).min(MINI_SECTOR_SIZE);
            let take_u64 = u64::try_from(take).unwrap_or(u64::MAX);
            let mini_offset = u64::from(cur).saturating_mul(MINI_SECTOR_SIZE_U64);
            if mini_offset.saturating_add(take_u64) > root_stream_len {
                return Err(Error::io(format!(
                    "Invalid XLS CFB file: mini sector {cur} extends past root mini-stream"
                )));
            }
            let reg_idx = usize::try_from(mini_offset / sector_size_u64).unwrap_or(usize::MAX);
            let in_sector_offset = mini_offset % sector_size_u64;
            let &reg_sector = root_sectors.get(reg_idx).ok_or_else(|| {
                Error::io(format!(
                    "Invalid XLS CFB file: mini sector {cur} has no backing root stream sector"
                ))
            })?;
            let file_offset = u64::from(reg_sector)
                .saturating_add(1)
                .saturating_mul(sector_size_u64)
                .saturating_add(in_sector_offset);
            if file_offset.saturating_add(take_u64) > self.file_len {
                return Err(Error::io(format!(
                    "Invalid XLS CFB file: mini sector {cur} extends past end of file"
                )));
            }
            file.seek(SeekFrom::Start(file_offset))?;
            if let Some(chunk) = mini_buf.get_mut(..take) {
                file.read_exact(chunk)?;
                out.extend_from_slice(chunk);
            }
            cur = next;
        }
        Ok(out)
    }
}

const MAX_CFB_FAT_ENTRIES: usize = 4_194_304;

#[expect(
    clippy::too_many_lines,
    reason = "mirrors permissive cfb::CompoundFile::open DIFAT and FAT loading with full bounds and cycle validation"
)]
fn load_cfb_fat(
    file: &mut File,
    header: &[u8; 512],
    sector_size: usize,
    max_sectors: usize,
    file_len: u64,
) -> Result<Vec<u32>> {
    const NUM_HEADER_DIFAT_ENTRIES: usize = 109;

    let sector_size_u64 = u64::try_from(sector_size).unwrap_or(512);
    let entries_per_sector = (sector_size / 4).max(1);
    let max_fat_sectors = max_sectors.min(MAX_CFB_FAT_ENTRIES / entries_per_sector);
    let num_fat_sectors = usize::try_from(read_u32_le_at(header, 44).unwrap_or(0)).unwrap_or(0);
    let mut difat_sector = read_u32_le_at(header, 68).unwrap_or(CFB_ENDOFCHAIN);

    // Mirror `cfb-0.17.0` header DIFAT loading: stop at the first `CFB_FREESECT` sentinel while
    // keeping the 109-entry header width so legacy files with zero-padded trailing header DIFAT
    // slots after `CFB_FREESECT` are accepted cleanly.
    let mut difat_entries = vec![CFB_FREESECT; NUM_HEADER_DIFAT_ENTRIES];
    for (slot_idx, slot) in difat_entries.iter_mut().enumerate() {
        if let Some(sec) = read_u32_le_at(header, 76 + slot_idx * 4) {
            if sec == CFB_FREESECT {
                break;
            }
            if sec > CFB_MAXREGSECT {
                return Err(Error::io(format!(
                    "Invalid XLS CFB header: DIFAT refers to invalid sector index 0x{sec:08X}"
                )));
            }
            *slot = sec;
        }
    }

    // Mirror permissive `cfb::CompoundFile::open`: walk `first_difat_sector` until
    // `CFB_ENDOFCHAIN` or `CFB_FREESECT` regardless of `num_difat_sectors`.
    let mut visited_difat: HashSet<u32> = HashSet::new();
    let mut sector_buf = vec![0u8; sector_size];
    while difat_sector != CFB_ENDOFCHAIN && difat_sector != CFB_FREESECT {
        if difat_sector > CFB_MAXREGSECT {
            return Err(Error::io(format!(
                "Invalid XLS CFB file: DIFAT chain includes invalid sector index 0x{difat_sector:08X}"
            )));
        }
        if visited_difat.len() >= max_sectors {
            return Err(Error::io(
                "Invalid XLS CFB file: DIFAT chain exceeds file sector budget",
            ));
        }
        if !visited_difat.insert(difat_sector) {
            return Err(Error::io(
                "Invalid XLS CFB file: cycle detected in DIFAT sector chain",
            ));
        }
        let offset = u64::from(difat_sector)
            .saturating_add(1)
            .saturating_mul(sector_size_u64);
        if offset.saturating_add(sector_size_u64) > file_len {
            return Err(Error::io(format!(
                "Invalid XLS CFB file: DIFAT sector {difat_sector} extends past end of file"
            )));
        }
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut sector_buf)?;
        let entries_len = sector_size.saturating_sub(4);
        let mut idx = 0usize;
        while idx + 4 <= entries_len {
            if let Some(sec) = read_u32_le_at(&sector_buf, idx) {
                if sec != CFB_FREESECT && sec > CFB_MAXREGSECT {
                    return Err(Error::io(format!(
                        "Invalid XLS CFB file: DIFAT refers to invalid sector index 0x{sec:08X}"
                    )));
                }
                if difat_entries.len() >= MAX_CFB_FAT_ENTRIES {
                    return Err(Error::io(
                        "Invalid XLS CFB file: DIFAT entry count exceeds maximum allowed limit",
                    ));
                }
                difat_entries.push(sec);
            }
            idx += 4;
        }
        difat_sector = read_u32_le_at(&sector_buf, entries_len).unwrap_or(CFB_ENDOFCHAIN);
    }

    // Mirror permissive `cfb` DIFAT trimming for zero-padded or FREE_SECTOR-padded DIFAT sectors.
    while difat_entries.len() > NUM_HEADER_DIFAT_ENTRIES
        && difat_entries.len() > num_fat_sectors
        && difat_entries.last() == Some(&0)
    {
        difat_entries.pop();
    }
    while difat_entries.last() == Some(&CFB_FREESECT) {
        difat_entries.pop();
    }

    let mut fat_sectors: Vec<u32> = Vec::new();
    let mut seen_fat_sectors: HashSet<u32> = HashSet::new();
    for sec in difat_entries {
        if sec > CFB_MAXREGSECT {
            return Err(Error::io(format!(
                "Invalid XLS CFB file: DIFAT contains invalid FAT sector index 0x{sec:08X}"
            )));
        }
        if !seen_fat_sectors.insert(sec) {
            // Permissive `cfb` skips duplicate sector 0 entries produced by zero-padded DIFATs.
            if sec == 0 {
                continue;
            }
            return Err(Error::io(format!(
                "Invalid XLS CFB file: DIFAT lists FAT sector {sec} more than once"
            )));
        }
        if fat_sectors.len() >= max_fat_sectors {
            return Err(Error::io(
                "Invalid XLS CFB file: FAT sector count exceeds file sector budget",
            ));
        }
        fat_sectors.push(sec);
    }

    let fat_capacity = fat_sectors
        .len()
        .saturating_mul(entries_per_sector)
        .min(MAX_CFB_FAT_ENTRIES);
    let mut fat = Vec::with_capacity(fat_capacity);
    for sec in fat_sectors {
        let offset = u64::from(sec)
            .saturating_add(1)
            .saturating_mul(sector_size_u64);
        if offset.saturating_add(sector_size_u64) > file_len {
            return Err(Error::io(format!(
                "Invalid XLS CFB file: FAT sector {sec} extends past end of file"
            )));
        }
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut sector_buf)?;
        let mut idx = 0usize;
        while idx + 4 <= sector_size {
            if fat.len() >= MAX_CFB_FAT_ENTRIES {
                return Err(Error::io(
                    "Invalid XLS CFB file: FAT exceeds maximum allowed entries",
                ));
            }
            if let Some(entry) = read_u32_le_at(&sector_buf, idx) {
                fat.push(entry);
            }
            idx += 4;
        }
    }
    Ok(fat)
}

const CFB_NO_STREAM: u32 = 0xFFFF_FFFF;
const CFB_MAX_REG_SID: u32 = 0xFFFF_FFFA;
const CFB_MINI_STREAM_CUTOFF: u32 = 4096;

fn decode_cfb_entry_name(entry: &[u8; 128]) -> Option<String> {
    let name_len = usize::from(read_u16_le_at(entry, 64)?).min(64);
    if name_len < 2 || !name_len.is_multiple_of(2) {
        return None;
    }
    let name_slice = entry.get(..name_len - 2)?;
    let mut utf16 = Vec::with_capacity(name_slice.len() / 2);
    let mut idx = 0usize;
    while idx + 2 <= name_slice.len() {
        if let Some(unit) = read_u16_le_at(name_slice, idx) {
            utf16.push(unit);
        }
        idx += 2;
    }
    Some(String::from_utf16_lossy(&utf16))
}

#[derive(Clone, Copy, Debug)]
struct CfbWorkbookEntry {
    root_start_sector: u32,
    root_stream_len: u64,
    start_sector: u32,
    stream_len: u64,
}

fn read_cfb_entry_stream_len(entry: &[u8; 128], sector_shift: u16) -> u64 {
    let low_len = u64::from(read_u32_le_at(entry, 120).unwrap_or(0));
    let high_len = if sector_shift == 12 {
        u64::from(read_u32_le_at(entry, 124).unwrap_or(0))
    } else {
        0
    };
    low_len | (high_len << 32)
}

fn find_cfb_workbook_entry(
    dir_bytes: &[u8],
    sector_shift: u16,
) -> Result<Option<CfbWorkbookEntry>> {
    let entries = dir_bytes.as_chunks::<128>().0;
    let Some(root) = entries.first() else {
        return Ok(None);
    };
    // MS-CFB directory entry 0 must be the Root Storage Object (Object Type 5).
    if root.get(66) != Some(&5) {
        return Err(Error::io(
            "Invalid XLS CFB directory: root entry is missing or invalid",
        ));
    }
    // Per MS-CFB §2.6.2, the Root Storage Object must not have left or right siblings; reject
    // non-NO_STREAM root siblings because `cfb` indexes them as root-level entries.
    let root_left_sibling = read_u32_le_at(root, 68).unwrap_or(CFB_NO_STREAM);
    let root_right_sibling = read_u32_le_at(root, 72).unwrap_or(CFB_NO_STREAM);
    if root_left_sibling != CFB_NO_STREAM || root_right_sibling != CFB_NO_STREAM {
        return Err(Error::io(
            "Invalid XLS CFB directory: root entry must not have sibling entries",
        ));
    }
    let root_start_sector = read_u32_le_at(root, 116).unwrap_or(CFB_ENDOFCHAIN);
    let root_stream_len = read_cfb_entry_stream_len(root, sector_shift);
    let root_child = read_u32_le_at(root, 76).unwrap_or(CFB_NO_STREAM);
    if root_child == CFB_NO_STREAM || root_child > CFB_MAX_REG_SID {
        return Ok(None);
    }

    // Traverse ONLY the root storage's direct child red-black sibling tree (left/right links,
    // never descending into sub-storage children), preferring root "Workbook" over root "Book"
    // to match `calamine::Xls::new_with_options`.
    let mut visited = vec![false; entries.len()];
    if let Some(root_slot) = visited.first_mut() {
        *root_slot = true;
    }
    let mut stack = vec![root_child];
    let mut workbook_entry: Option<(u32, u64)> = None;
    let mut book_entry: Option<(u32, u64)> = None;

    while let Some(did) = stack.pop() {
        if did == CFB_NO_STREAM || did > CFB_MAX_REG_SID {
            continue;
        }
        let idx = usize::try_from(did).unwrap_or(usize::MAX);
        let Some(entry) = entries.get(idx) else {
            return Err(Error::io(
                "Invalid XLS CFB directory: root sibling index out of bounds",
            ));
        };
        if visited.get(idx).copied().unwrap_or(true) {
            return Err(Error::io(
                "Invalid XLS CFB directory: cycle detected in root sibling tree",
            ));
        }
        if let Some(slot) = visited.get_mut(idx) {
            *slot = true;
        }
        for sib_offset in [68usize, 72usize] {
            if let Some(sib) = read_u32_le_at(entry, sib_offset)
                && sib != CFB_NO_STREAM
                && sib <= CFB_MAX_REG_SID
            {
                stack.push(sib);
            }
        }
        // MS-CFB directory entry offset 66 is Object Type: 2 = Stream Object.
        if entry.get(66) != Some(&2) {
            continue;
        }
        let Some(name) = decode_cfb_entry_name(entry) else {
            continue;
        };
        let Some(start_sec) = read_u32_le_at(entry, 116) else {
            continue;
        };
        let stream_len = read_cfb_entry_stream_len(entry, sector_shift);

        if name.eq_ignore_ascii_case("Workbook") {
            if workbook_entry.is_some() {
                return Err(Error::io(
                    "Invalid XLS CFB directory: duplicate root Workbook stream",
                ));
            }
            workbook_entry = Some((start_sec, stream_len));
        } else if name.eq_ignore_ascii_case("Book") {
            if book_entry.is_some() {
                return Err(Error::io(
                    "Invalid XLS CFB directory: duplicate root Book stream",
                ));
            }
            book_entry = Some((start_sec, stream_len));
        }
    }

    Ok(workbook_entry
        .or(book_entry)
        .map(|(start_sector, stream_len)| CfbWorkbookEntry {
            root_start_sector,
            root_stream_len,
            start_sector,
            stream_len,
        }))
}

/// Extracts the OLE2/CFB `Workbook` (or `Book`) stream (including `< 4096`-byte mini-streams)
/// from a legacy `.xls` file and pre-scans BIFF8 `SST`, `LABELSST`/`LABEL`/`RSTRING`, `Lbl`,
/// `ShrFmla`/`Array`, and `FORMULA` records so string and shared-formula amplification bombs are
/// rejected before `calamine::Xls::new_with_options` materializes them.
fn prevalidate_xls_sst_strings(
    file: &mut File,
    file_len: u64,
    max_uncompressed_bytes: u64,
) -> Result<()> {
    if file_len < 512 {
        return Ok(());
    }
    file.seek(SeekFrom::Start(0))?;
    let mut header = [0u8; 512];
    file.read_exact(&mut header)?;

    let sector_shift = read_u16_le_at(&header, 30).unwrap_or(0);
    if !matches!(sector_shift, 9 | 12) {
        return Ok(());
    }
    let sector_size = 1usize << sector_shift;
    let sector_size_u64 = u64::try_from(sector_size).unwrap_or(512);
    let max_sectors =
        usize::try_from(file_len.div_ceil(sector_size_u64).saturating_sub(1)).unwrap_or(0);
    if max_sectors == 0 {
        return Ok(());
    }

    let first_dir_sector = read_u32_le_at(&header, 48).unwrap_or(CFB_ENDOFCHAIN);
    let mini_cutoff = read_u32_le_at(&header, 56).unwrap_or(0);
    if mini_cutoff != CFB_MINI_STREAM_CUTOFF {
        return Err(Error::io(format!(
            "Invalid XLS CFB header: mini stream cutoff ({mini_cutoff}) must be {CFB_MINI_STREAM_CUTOFF}"
        )));
    }
    let first_minifat_sector = read_u32_le_at(&header, 60).unwrap_or(CFB_ENDOFCHAIN);
    let fat = load_cfb_fat(file, &header, sector_size, max_sectors, file_len)?;
    let layout = CfbLayout {
        sector_size,
        max_sectors,
        file_len,
        fat,
    };

    let dir_bytes = layout.read_chain(file, first_dir_sector, 4 * 1024 * 1024, true)?;
    let Some(wb) = find_cfb_workbook_entry(&dir_bytes, sector_shift)? else {
        return Ok(());
    };
    let workbook_bytes = if wb.stream_len < u64::from(CFB_MINI_STREAM_CUTOFF) {
        let mini_sector_shift = read_u16_le_at(&header, 32).unwrap_or(0);
        if wb.stream_len > 0 && mini_sector_shift != 6 {
            return Err(Error::io(format!(
                "Invalid XLS CFB header: mini sector shift ({mini_sector_shift}) must be 6"
            )));
        }
        let read_len = usize::try_from(wb.stream_len).unwrap_or(0);
        layout.read_mini_stream(
            file,
            first_minifat_sector,
            wb.root_start_sector,
            wb.root_stream_len,
            wb.start_sector,
            read_len,
        )?
    } else {
        let read_len = usize::try_from(wb.stream_len.min(file_len)).unwrap_or(usize::MAX);
        layout.read_chain(file, wb.start_sector, read_len, false)?
    };
    scan_biff8_sst_and_labels_with_limit(&workbook_bytes, max_uncompressed_bytes)
}

struct BiffRecord<'a> {
    rec_id: u16,
    payload: &'a [u8],
    cont: Vec<&'a [u8]>,
}

fn next_biff_record<'a>(stream: &'a [u8], pos: &mut usize) -> Option<BiffRecord<'a>> {
    let rec_id = read_u16_le_at(stream, *pos)?;
    let rec_len = usize::from(read_u16_le_at(stream, pos.checked_add(2)?)?);
    let data_start = pos.checked_add(4)?;
    let data_end = data_start.checked_add(rec_len)?;
    let payload = stream.get(data_start..data_end)?;
    *pos = data_end;

    // Mirror `calamine::xls::RecordIter::next`: eagerly attach immediately following
    // CONTINUE (0x003C) records whenever more than 4 bytes remain.
    let mut cont = Vec::new();
    while stream.len().saturating_sub(*pos) > 4 && read_u16_le_at(stream, *pos) == Some(0x003C) {
        let Some(cont_len) = read_u16_le_at(stream, *pos + 2).map(usize::from) else {
            break;
        };
        let Some(cont_start) = pos.checked_add(4) else {
            break;
        };
        let Some(cont_end) = cont_start.checked_add(cont_len) else {
            break;
        };
        let Some(cont_payload) = stream.get(cont_start..cont_end) else {
            break;
        };
        cont.push(cont_payload);
        *pos = cont_end;
    }

    Some(BiffRecord {
        rec_id,
        payload,
        cont,
    })
}

struct Biff8ScanTotals {
    records_scanned: usize,
    cells: usize,
    string_bytes: usize,
    formula_shift_bytes: usize,
    shared_formula_count: usize,
    shared_formula_index_bytes: usize,
    shared_formula_budget: usize,
    shared_formula_scan_work: usize,
}

impl Biff8ScanTotals {
    fn new(max_uncompressed_bytes: u64) -> Self {
        Self {
            records_scanned: 0,
            cells: 0,
            string_bytes: 0,
            formula_shift_bytes: 0,
            shared_formula_count: 0,
            shared_formula_index_bytes: 0,
            shared_formula_budget: usize::try_from(max_uncompressed_bytes)
                .unwrap_or(usize::MAX)
                .min(MAX_WORKBOOK_STRING_BYTES),
            shared_formula_scan_work: 0,
        }
    }

    fn charge_records(&mut self, count: usize) -> Result<()> {
        self.records_scanned = self.records_scanned.saturating_add(count);
        if self.records_scanned > MAX_XLS_RECORDS_SCANNED {
            return Err(Error::io(format!(
                "XLS workbook record count exceeds maximum allowed limit of {MAX_XLS_RECORDS_SCANNED}"
            )));
        }
        Ok(())
    }

    fn charge_cells(&mut self, count: usize) -> Result<()> {
        self.cells = self.cells.saturating_add(count);
        if self.cells > MAX_WORKBOOK_CELLS {
            return Err(Error::io(format!(
                "XLS spreadsheet cell count exceeds maximum allowed limit of {MAX_WORKBOOK_CELLS} cells"
            )));
        }
        Ok(())
    }

    fn charge_strings(&mut self, bytes: usize, label: &str) -> Result<()> {
        self.string_bytes = self.string_bytes.saturating_add(bytes);
        if self.string_bytes > MAX_WORKBOOK_STRING_BYTES {
            return Err(Error::io(format!(
                "XLS spreadsheet cumulative {label} exceeds maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
            )));
        }
        Ok(())
    }

    fn charge_formula_shift_work(&mut self, bytes: usize) -> Result<()> {
        self.formula_shift_bytes = self.formula_shift_bytes.saturating_add(bytes);
        if self.formula_shift_bytes > MAX_WORKBOOK_FORMULA_SHIFT_BYTES {
            return Err(Error::io(format!(
                "XLS spreadsheet cumulative formula shift work exceeds maximum allowed limit of {MAX_WORKBOOK_FORMULA_SHIFT_BYTES} bytes"
            )));
        }
        Ok(())
    }

    fn charge_shared_formula(&mut self, indexed_span_entries: usize) -> Result<()> {
        self.shared_formula_count = self.shared_formula_count.saturating_add(1);
        if self.shared_formula_count > MAX_XLS_SHARED_FORMULAS {
            return Err(Error::io(format!(
                "XLS shared/array formula count exceeds maximum allowed limit of {MAX_XLS_SHARED_FORMULAS}"
            )));
        }
        let added_bytes = 64usize.saturating_add(indexed_span_entries.saturating_mul(16));
        self.shared_formula_index_bytes =
            self.shared_formula_index_bytes.saturating_add(added_bytes);
        if self.shared_formula_index_bytes > self.shared_formula_budget {
            return Err(Error::io(format!(
                "XLS shared formula index allocation ({} bytes) exceeds maximum allowed budget of {} bytes",
                self.shared_formula_index_bytes, self.shared_formula_budget
            )));
        }
        Ok(())
    }

    fn check_shared_formula_scan_work(&self, sheet_work: usize) -> Result<()> {
        let total = self.shared_formula_scan_work.saturating_add(sheet_work);
        if total > MAX_XLS_SHARED_FORMULA_SCAN_WORK {
            return Err(Error::io(format!(
                "XLS unindexed shared formula lookup work ({total}) exceeds maximum allowed limit of {MAX_XLS_SHARED_FORMULA_SCAN_WORK}"
            )));
        }
        Ok(())
    }

    fn commit_shared_formula_scan_work(&mut self, sheet_work: usize) -> Result<()> {
        self.shared_formula_scan_work = self.shared_formula_scan_work.saturating_add(sheet_work);
        if self.shared_formula_scan_work > MAX_XLS_SHARED_FORMULA_SCAN_WORK {
            return Err(Error::io(format!(
                "XLS unindexed shared formula lookup work ({}) exceeds maximum allowed limit of {MAX_XLS_SHARED_FORMULA_SCAN_WORK}",
                self.shared_formula_scan_work
            )));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
struct BiffFormulaBudgetCtx {
    is_pre_biff8: bool,
    max_lbl_bytes: usize,
    max_sheet_name_bytes: usize,
}

#[derive(Clone, Copy, Debug, Default)]
struct BiffFormulaCost {
    expanded_bytes: usize,
    shift_work_bytes: usize,
}

fn is_biff_shared_formula_cell(rgce: &[u8]) -> bool {
    let Some(cce) = read_u16_le_at(rgce, 0).map(usize::from) else {
        return false;
    };
    cce > 0 && rgce.len() >= 2usize.saturating_add(cce) && rgce.get(2) == Some(&0x01)
}

fn analyze_biff8_ptg_attr(
    rest: &[u8],
    stack: &[usize],
    estimated: usize,
    shift_work: &mut usize,
    space_inserts: &mut usize,
) -> Result<Option<(usize, usize)>> {
    let Some(&eptg) = rest.first() else {
        return Ok(None);
    };
    match eptg {
        0x01 | 0x02 | 0x08 | 0x20 | 0x21 => Ok(Some((3, 0))),
        0x04 => {
            let Some(n) = read_u16_le_at(rest, 1).map(|v| usize::from(v) + 1) else {
                return Ok(None);
            };
            Ok(Some((3usize.saturating_add(n.saturating_mul(2)), 0)))
        }
        0x10 => {
            let start = stack.last().copied().unwrap_or(0);
            *shift_work = shift_work.saturating_add(estimated.saturating_sub(start));
            Ok(Some((3, 5)))
        }
        0x40 | 0x41 => {
            let Some(&cch_u8) = rest.get(2) else {
                return Ok(None);
            };
            let cch = usize::from(cch_u8);
            *space_inserts = space_inserts.saturating_add(cch);
            if *space_inserts > MAX_BIFF_FORMULA_SPACE_INSERTS {
                return Err(Error::io(format!(
                    "XLS formula PtgAttrSpace repeat count exceeds maximum allowed limit of {MAX_BIFF_FORMULA_SPACE_INSERTS}"
                )));
            }
            let start = stack.last().copied().unwrap_or(0);
            let tail = estimated.saturating_sub(start);
            let quadratic = cch.saturating_mul(cch.saturating_sub(1)) / 2;
            let moved = cch.saturating_mul(tail).saturating_add(quadratic);
            *shift_work = shift_work.saturating_add(moved);
            Ok(Some((3, cch)))
        }
        _ => Ok(None),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "models BIFF8 formula opcodes and stack shift work to match calamine::xls::parse_formula"
)]
fn analyze_biff8_formula(
    rgce_with_cce: &[u8],
    ctx: BiffFormulaBudgetCtx,
) -> Result<BiffFormulaCost> {
    let Some(cce) = read_u16_le_at(rgce_with_cce, 0).map(usize::from) else {
        return Ok(BiffFormulaCost {
            expanded_bytes: 80,
            shift_work_bytes: 0,
        });
    };
    if cce > MAX_BIFF_FORMULA_RGCE_BYTES {
        return Err(Error::io(format!(
            "XLS formula token length ({cce} bytes) exceeds maximum allowed limit of {MAX_BIFF_FORMULA_RGCE_BYTES} bytes"
        )));
    }
    let Some(mut tokens) = rgce_with_cce.get(2..2usize.saturating_add(cce)) else {
        return Ok(BiffFormulaCost {
            expanded_bytes: 80,
            shift_work_bytes: 0,
        });
    };
    let fallback_per_byte = ctx
        .max_lbl_bytes
        .max(ctx.max_sheet_name_bytes)
        .max(255)
        .div_ceil(4)
        .max(8);
    let mut estimated = 0usize;
    let mut shift_work = 0usize;
    let mut space_inserts = 0usize;
    let mut stack: Vec<usize> = Vec::new();

    while let Some((&ptg, rest)) = tokens.split_first() {
        let (advance, added) = match ptg {
            0x01 => {
                stack.push(estimated);
                (4usize, 0usize)
            }
            0x03..=0x11 => {
                let e2 = stack.pop().unwrap_or(0);
                shift_work = shift_work.saturating_add(estimated.saturating_sub(e2));
                (0, 2)
            }
            0x12 | 0x13 => {
                let start = stack.last().copied().unwrap_or(0);
                shift_work = shift_work.saturating_add(estimated.saturating_sub(start));
                (0, 1)
            }
            0x14 => (0, 1),
            0x15 => {
                let start = stack.last().copied().unwrap_or(0);
                shift_work = shift_work.saturating_add(estimated.saturating_sub(start));
                (0, 2)
            }
            0x16 => {
                stack.push(estimated);
                (0, 0)
            }
            0x17 => {
                stack.push(estimated);
                let Some(&cch_u8) = rest.first() else {
                    return Ok(BiffFormulaCost {
                        expanded_bytes: estimated.saturating_add(80),
                        shift_work_bytes: shift_work,
                    });
                };
                let cch = usize::from(cch_u8);
                if ctx.is_pre_biff8 {
                    (1 + cch, cch.saturating_mul(4).saturating_add(2))
                } else {
                    let Some(&flags) = rest.get(1) else {
                        return Ok(BiffFormulaCost {
                            expanded_bytes: estimated.saturating_add(80),
                            shift_work_bytes: shift_work,
                        });
                    };
                    let char_width = if (flags & 0x01) != 0 { 2 } else { 1 };
                    (
                        2usize.saturating_add(cch.saturating_mul(char_width)),
                        cch.saturating_mul(6).saturating_add(2),
                    )
                }
            }
            0x18 => (5, 0),
            0x19 => {
                let Some((adv, add)) = analyze_biff8_ptg_attr(
                    rest,
                    &stack,
                    estimated,
                    &mut shift_work,
                    &mut space_inserts,
                )?
                else {
                    return Ok(BiffFormulaCost {
                        expanded_bytes: estimated
                            .saturating_add(rest.len().saturating_mul(fallback_per_byte).max(80)),
                        shift_work_bytes: shift_work,
                    });
                };
                (adv, add)
            }
            0x1C => {
                stack.push(estimated);
                (1, 13)
            }
            0x1D => {
                stack.push(estimated);
                (1, 5)
            }
            0x1E => {
                stack.push(estimated);
                (2, 5)
            }
            0x1F => {
                stack.push(estimated);
                (8, 24)
            }
            0x20 | 0x40 | 0x60 => {
                stack.push(estimated);
                (7, 10)
            }
            0x21 | 0x41 | 0x61 => {
                if let Some(&start) = stack.first() {
                    shift_work = shift_work.saturating_add(estimated.saturating_sub(start));
                    stack.truncate(1);
                } else {
                    stack.push(estimated);
                }
                (2, 24)
            }
            0x22 | 0x42 | 0x62 => {
                let argc = rest.first().map_or(0, |&b| usize::from(b));
                let start_idx = stack.len().saturating_sub(argc);
                let start = if argc == 0 {
                    estimated
                } else {
                    stack.get(start_idx).copied().unwrap_or(0)
                };
                shift_work = shift_work.saturating_add(estimated.saturating_sub(start));
                stack.truncate(start_idx);
                stack.push(start);
                (3, 24)
            }
            // PtgName: expands to the full `Lbl` defined name string.
            0x23 | 0x43 | 0x63 => {
                stack.push(estimated);
                (4, ctx.max_lbl_bytes.max(5))
            }
            0x24 | 0x44 | 0x64 | 0x2C | 0x4C | 0x6C | 0x2A | 0x4A | 0x6A => {
                stack.push(estimated);
                (if ctx.is_pre_biff8 { 3 } else { 4 }, 16)
            }
            0x25 | 0x45 | 0x65 | 0x2D | 0x4D | 0x6D | 0x2B | 0x4B | 0x6B => {
                stack.push(estimated);
                (if ctx.is_pre_biff8 { 6 } else { 8 }, 32)
            }
            0x26..=0x28 | 0x46..=0x48 | 0x66..=0x68 => (6, 0),
            0x29 | 0x49 | 0x69 => (2, 0),
            0x39 | 0x59 => {
                stack.push(estimated);
                (6, 12)
            }
            // 3D sheet references expand the referenced sheet name (possibly quoted).
            0x3A | 0x5A | 0x7A | 0x3C | 0x5C | 0x7C => {
                stack.push(estimated);
                (6, ctx.max_sheet_name_bytes + 16)
            }
            0x3B | 0x5B | 0x7B | 0x3D | 0x5D | 0x7D => {
                stack.push(estimated);
                (10, ctx.max_sheet_name_bytes + 32)
            }
            _ => {
                return Ok(BiffFormulaCost {
                    expanded_bytes: estimated
                        .saturating_add(rest.len().saturating_mul(fallback_per_byte).max(80)),
                    shift_work_bytes: shift_work,
                });
            }
        };
        estimated = estimated.saturating_add(added);
        if estimated > MAX_SINGLE_FORMULA_EXPANDED_BYTES {
            return Err(Error::io(format!(
                "XLS expanded formula size ({estimated} bytes) exceeds maximum allowed limit of {MAX_SINGLE_FORMULA_EXPANDED_BYTES} bytes"
            )));
        }
        if shift_work > MAX_SINGLE_FORMULA_SHIFT_BYTES {
            return Err(Error::io(format!(
                "XLS formula shift work ({shift_work} bytes) exceeds maximum allowed limit of {MAX_SINGLE_FORMULA_SHIFT_BYTES} bytes"
            )));
        }
        let Some(next) = rest.get(advance..) else {
            return Ok(BiffFormulaCost {
                expanded_bytes: estimated.saturating_add(80),
                shift_work_bytes: shift_work,
            });
        };
        tokens = next;
    }

    Ok(BiffFormulaCost {
        expanded_bytes: estimated,
        shift_work_bytes: shift_work,
    })
}

fn validate_biff8_label_sst(
    payload: &[u8],
    sst_byte_lens: &[usize],
    totals: &mut Biff8ScanTotals,
) -> Result<()> {
    if payload.len() < 10 {
        return Err(Error::io(format!(
            "Truncated XLS LABELSST record: expected at least 10 bytes, found {}",
            payload.len()
        )));
    }
    totals.charge_cells(1)?;
    let idx = usize::try_from(read_u32_le_at(payload, 6).unwrap_or(u32::MAX)).unwrap_or(usize::MAX);
    let &str_bytes = sst_byte_lens.get(idx).ok_or_else(|| {
        Error::io(format!(
            "Invalid XLS LABELSST string index {idx} (SST length {})",
            sst_byte_lens.len()
        ))
    })?;
    totals.charge_strings(str_bytes, "SST string data")
}

fn validate_biff8_merge_cells(payload: &[u8], totals: &mut Biff8ScanTotals) -> Result<()> {
    let count_u16 = read_u16_le_at(payload, 0).ok_or_else(|| {
        Error::io(format!(
            "Truncated XLS MergeCells record: expected at least 2 bytes, found {}",
            payload.len()
        ))
    })?;
    let count = usize::from(count_u16);
    let required_len = 2usize.saturating_add(count.saturating_mul(8));
    if count > 8_191 || payload.len() < required_len {
        return Err(Error::io(format!(
            "Invalid XLS MergeCells record: count {count} exceeds payload length {}",
            payload.len()
        )));
    }
    totals.charge_cells(count)
}

#[expect(
    clippy::too_many_lines,
    reason = "scans BIFF8 worksheet records with cell, string, and shared-formula shift budgets"
)]
fn scan_biff8_worksheet(
    sheet_stream: &[u8],
    sst_byte_lens: &[usize],
    formula_ctx: BiffFormulaBudgetCtx,
    totals: &mut Biff8ScanTotals,
) -> Result<()> {
    let mut pos = 0usize;
    let mut seen_sheet_bof = false;
    let mut substream_depth = 0usize;
    // BIFF8 `RefU` columns are 8-bit (`0..=255`). Track the maximum expanded formula size per
    // column across `ShrFmla`/`Array` records and the shared-formula cell count per column so
    // `ShrFmla` records placed after `FORMULA` records are still charged accurately.
    let mut col_max_shared_formula_bytes = [0usize; 256];
    let mut col_max_shared_formula_shift_bytes = [0usize; 256];
    let mut col_shared_formula_cells = [0usize; 256];
    let mut unindexed_shared_formulas = 0usize;
    let mut total_shared_formula_cells = 0usize;

    while let Some(rec) = next_biff_record(sheet_stream, &mut pos) {
        totals.charge_records(1usize.saturating_add(rec.cont.len()))?;
        if substream_depth > 0 {
            match rec.rec_id {
                0x0809 => substream_depth = substream_depth.saturating_add(1),
                0x000A => substream_depth = substream_depth.saturating_sub(1),
                _ => {}
            }
            continue;
        }
        match rec.rec_id {
            // BOF (MS-XLS 2.4.21): first BOF belongs to this sheet; nested BOFs skip embedded substreams.
            0x0809 => {
                if seen_sheet_bof {
                    substream_depth = substream_depth.saturating_add(1);
                } else {
                    seen_sheet_bof = true;
                }
            }
            // Worksheet top-level EOF ends this worksheet.
            0x000A => break,
            // LABELSST (0x00FD): references SST string by 32-bit index at bytes 6..10.
            0x00FD => validate_biff8_label_sst(rec.payload, sst_byte_lens, totals)?,
            // MergeCells (0x00E5): 2-byte count + `count` 8-byte Ref8U entries.
            0x00E5 => validate_biff8_merge_cells(rec.payload, totals)?,
            // LABEL (0x0204) / RSTRING (0x00D6): inline string with 16-bit char count at bytes 6..8.
            0x0204 | 0x00D6 if rec.payload.len() >= 8 => {
                totals.charge_cells(1)?;
                let char_count = usize::from(read_u16_le_at(rec.payload, 6).unwrap_or(0));
                totals.charge_strings(char_count.saturating_mul(3), "inline string data")?;
            }
            // STRING (0x0207): cached formula string result with 16-bit char count at bytes 0..2.
            0x0207 if rec.payload.len() >= 2 => {
                totals.charge_cells(1)?;
                let char_count = usize::from(read_u16_le_at(rec.payload, 0).unwrap_or(0));
                totals.charge_strings(char_count.saturating_mul(3), "formula string data")?;
            }
            // MULRK (0x00BD): range of RK cells across col_first..=col_last.
            0x00BD if rec.payload.len() >= 6 => {
                let col_first = read_u16_le_at(rec.payload, 2).unwrap_or(0);
                let col_last = read_u16_le_at(rec.payload, rec.payload.len() - 2).unwrap_or(0);
                if let Some(diff) = col_last.checked_sub(col_first) {
                    totals.charge_cells(usize::from(diff).saturating_add(1))?;
                }
            }
            // FORMULA (0x0006): charge inline formula expansion immediately and record
            // shared-formula cells for per-column `ShrFmla`/`Array` expansion and
            // `SharedFormulaIndex::find` unindexed scan-work charging.
            0x0006 => {
                totals.charge_cells(1)?;
                if let Some(rgce) = rec.payload.get(20..) {
                    if is_biff_shared_formula_cell(rgce) {
                        total_shared_formula_cells = total_shared_formula_cells.saturating_add(1);
                        totals.check_shared_formula_scan_work(
                            unindexed_shared_formulas.saturating_mul(total_shared_formula_cells),
                        )?;
                        let col = read_u16_le_at(rec.payload, 2).unwrap_or(u16::MAX);
                        if let Some(slot) = col_shared_formula_cells.get_mut(usize::from(col)) {
                            *slot = slot.saturating_add(1);
                        }
                    } else {
                        let cost = analyze_biff8_formula(rgce, formula_ctx)?;
                        totals.charge_strings(cost.expanded_bytes, "formula string data")?;
                        totals.charge_formula_shift_work(cost.shift_work_bytes)?;
                    }
                }
            }
            // ShrFmla (0x04BC, formula at offset 8) / Array (0x0221, formula at offset 12).
            // Both insert into `calamine`'s `shared_formulas` and `SharedFormulaIndex`.
            0x04BC | 0x0221 => {
                let fmla_offset = if rec.rec_id == 0x04BC { 8 } else { 12 };
                if let (Some(&col_first), Some(&col_last), Some(rgce)) = (
                    rec.payload.get(4),
                    rec.payload.get(5),
                    rec.payload.get(fmla_offset..),
                ) && !rgce.is_empty()
                {
                    let col_diff = col_last.checked_sub(col_first);
                    let indexed_span_entries = col_diff
                        .filter(|&diff| diff < XLS_SHARED_FORMULA_INDEXED_MAX_SPAN)
                        .map_or(0, |diff| usize::from(diff).saturating_add(1));
                    totals.charge_shared_formula(indexed_span_entries)?;
                    if col_diff.is_some_and(|diff| diff >= XLS_SHARED_FORMULA_INDEXED_MAX_SPAN) {
                        unindexed_shared_formulas = unindexed_shared_formulas.saturating_add(1);
                        totals.check_shared_formula_scan_work(
                            unindexed_shared_formulas.saturating_mul(total_shared_formula_cells),
                        )?;
                    }
                    let cost = analyze_biff8_formula(rgce, formula_ctx)?;
                    for col in col_first..=col_last {
                        let col_idx = usize::from(col);
                        if let Some(slot) = col_max_shared_formula_bytes.get_mut(col_idx) {
                            *slot = (*slot).max(cost.expanded_bytes);
                        }
                        if let Some(slot) = col_max_shared_formula_shift_bytes.get_mut(col_idx) {
                            *slot = (*slot).max(cost.shift_work_bytes);
                        }
                    }
                }
            }
            // NUMBER (0x0203), BOOLERR (0x0205), RK (0x027E)
            0x0203 | 0x0205 | 0x027E => {
                totals.charge_cells(1)?;
            }
            _ => {}
        }
    }

    totals.commit_shared_formula_scan_work(
        unindexed_shared_formulas.saturating_mul(total_shared_formula_cells),
    )?;

    for (count, (max_bytes, max_shift)) in col_shared_formula_cells.into_iter().zip(
        col_max_shared_formula_bytes
            .into_iter()
            .zip(col_max_shared_formula_shift_bytes),
    ) {
        if count > 0 {
            if max_bytes > 0 {
                totals.charge_strings(
                    count.saturating_mul(max_bytes),
                    "shared formula string data",
                )?;
            }
            if max_shift > 0 {
                totals.charge_formula_shift_work(count.saturating_mul(max_shift))?;
            }
        }
    }
    Ok(())
}

/// Mirrors `calamine::xls::Xls::parse_workbook`'s two-phase BIFF8 layout:
/// Phase 1 scans Workbook Globals from offset 0 up to the first `EOF (0x000A)` to collect the
/// `SST (0x00FC)`, `Lbl (0x0018)` max name length, and all `BoundSheet8 (0x0085)` `lbPlyPos`
/// offsets.
/// Phase 2 scans `&stream[lbPlyPos..]` for every `BoundSheet8` entry (including aliased or
/// mid-record offsets) up to its top-level worksheet `EOF (0x000A)`, accumulating cell, record,
/// and string/formula byte budgets across all sheets.
#[cfg(test)]
fn scan_biff8_sst_and_labels(stream: &[u8]) -> Result<()> {
    scan_biff8_sst_and_labels_with_limit(stream, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
}

fn scan_biff8_sst_and_labels_with_limit(stream: &[u8], max_uncompressed_bytes: u64) -> Result<()> {
    let mut pos = 0usize;
    let mut sst_byte_lens: Vec<usize> = Vec::new();
    let mut sheet_offsets: Vec<usize> = Vec::new();
    let mut is_pre_biff8 = false;
    let mut lbl_count = 0usize;
    let mut lbl_name_bytes = 0usize;
    let mut max_lbl_bytes = 0usize;
    let mut max_sheet_name_bytes = 0usize;
    let mut totals = Biff8ScanTotals::new(max_uncompressed_bytes);

    // Phase 1: Workbook Globals up to the first EOF (0x000A).
    while let Some(rec) = next_biff_record(stream, &mut pos) {
        totals.charge_records(1usize.saturating_add(rec.cont.len()))?;
        match rec.rec_id {
            0x000A => break,
            0x0809 if rec.payload.len() >= 2 => {
                let biff_version = read_u16_le_at(rec.payload, 0).unwrap_or(0x0600);
                let dt = read_u16_le_at(rec.payload, 2).unwrap_or(0);
                is_pre_biff8 = matches!(
                    biff_version,
                    0x0200 | 0x0002 | 0x0007 | 0x0300 | 0x0400 | 0x0500
                ) || (biff_version == 0 && dt == 0x1000);
            }
            // Lbl (0x0018): defined name length `cch` at byte 3 (up to 255 chars -> 765 UTF-8 bytes).
            0x0018 if rec.payload.len() >= 14 => {
                lbl_count = lbl_count.saturating_add(1);
                if lbl_count > MAX_XLSB_DEFINED_NAMES {
                    return Err(Error::io(format!(
                        "XLS defined name count exceeds maximum allowed limit of {MAX_XLSB_DEFINED_NAMES}"
                    )));
                }
                let cch = usize::from(rec.payload.get(3).copied().unwrap_or(0));
                let name_bytes = cch.saturating_mul(3);
                max_lbl_bytes = max_lbl_bytes.max(name_bytes);
                lbl_name_bytes = lbl_name_bytes.saturating_add(name_bytes);
            }
            0x0085 if rec.payload.len() >= 6 => {
                let sheet_pos = usize::try_from(read_u32_le_at(rec.payload, 0).unwrap_or(u32::MAX))
                    .unwrap_or(usize::MAX);
                if sheet_pos >= stream.len() {
                    return Err(Error::io(format!(
                        "Invalid XLS BoundSheet8 offset ({sheet_pos}) past end of workbook stream"
                    )));
                }
                if sheet_offsets.len() >= MAX_XLS_SHEETS {
                    return Err(Error::io(format!(
                        "XLS workbook sheet count exceeds maximum allowed limit of {MAX_XLS_SHEETS}"
                    )));
                }
                if let Some(&name_cch) = rec.payload.get(6) {
                    // Sheet names in 3D formula references may be quoted with doubled `'`.
                    max_sheet_name_bytes = max_sheet_name_bytes
                        .max(usize::from(name_cch).saturating_mul(6).saturating_add(2));
                }
                sheet_offsets.push(sheet_pos);
            }
            0x00FC => {
                if rec.payload.len() < 8 {
                    return Err(Error::io(format!(
                        "Truncated XLS SST record: expected at least 8 bytes, found {}",
                        rec.payload.len()
                    )));
                }
                // `calamine::xls::parse_sst` emits an empty string on an empty CONTINUE (0x003C)
                // chunk, shifting all subsequent SST indices by +1. Reject empty CONTINUE chunks.
                if rec.cont.iter().any(|chunk| chunk.is_empty()) {
                    return Err(Error::io(
                        "Invalid XLS SST record: empty CONTINUE chunk is not permitted",
                    ));
                }
                let mut chunks: Vec<&[u8]> = Vec::with_capacity(1 + rec.cont.len());
                chunks.push(rec.payload.get(8..).unwrap_or_default());
                chunks.extend_from_slice(&rec.cont);
                sst_byte_lens = parse_biff8_sst_lengths(&chunks)?;
            }
            _ => {}
        }
    }

    if lbl_count > 0 {
        let lbl_total_bytes = lbl_count
            .saturating_mul(max_sheet_name_bytes.saturating_add(48))
            .saturating_add(lbl_name_bytes);
        totals.charge_strings(lbl_total_bytes, "defined name data")?;
    }

    let formula_ctx = BiffFormulaBudgetCtx {
        is_pre_biff8,
        max_lbl_bytes,
        max_sheet_name_bytes,
    };

    // Phase 2: Scan every BoundSheet8 worksheet at its `lbPlyPos` offset.
    for sheet_pos in sheet_offsets {
        let Some(sheet_stream) = stream.get(sheet_pos..) else {
            return Err(Error::io(format!(
                "Invalid XLS BoundSheet8 offset ({sheet_pos}) past end of workbook stream"
            )));
        };
        scan_biff8_worksheet(sheet_stream, &sst_byte_lens, formula_ctx, &mut totals)?;
    }

    Ok(())
}

struct Biff8SstCursor<'a> {
    chunks: &'a [&'a [u8]],
    ci: usize,
    off: usize,
}

impl Biff8SstCursor<'_> {
    fn has_remaining(&mut self) -> bool {
        while let Some(&chunk) = self.chunks.get(self.ci) {
            if self.off < chunk.len() {
                return true;
            }
            self.ci += 1;
            self.off = 0;
        }
        false
    }

    fn read_exact(&mut self, dst: &mut [u8]) -> bool {
        let mut filled = 0usize;
        while filled < dst.len() {
            let Some(&chunk) = self.chunks.get(self.ci) else {
                return false;
            };
            let avail = chunk.len().saturating_sub(self.off);
            if avail == 0 {
                self.ci += 1;
                self.off = 0;
                continue;
            }
            let take = (dst.len() - filled).min(avail);
            if let (Some(src), Some(target)) = (
                chunk.get(self.off..self.off + take),
                dst.get_mut(filled..filled + take),
            ) {
                target.copy_from_slice(src);
            } else {
                return false;
            }
            self.off += take;
            filled += take;
        }
        true
    }

    fn skip_bytes(&mut self, mut count: usize) -> bool {
        while count > 0 {
            let Some(&chunk) = self.chunks.get(self.ci) else {
                return false;
            };
            let avail = chunk.len().saturating_sub(self.off);
            if avail == 0 {
                self.ci += 1;
                self.off = 0;
                continue;
            }
            let take = count.min(avail);
            self.off += take;
            count -= take;
        }
        true
    }
}

fn parse_biff8_sst_lengths(chunks: &[&[u8]]) -> Result<Vec<usize>> {
    let mut lengths = Vec::new();
    let mut total_sst_bytes = 0usize;
    let mut cursor = Biff8SstCursor {
        chunks,
        ci: 0,
        off: 0,
    };

    // Match `calamine::xls::parse_sst`, which ignores `cstUnique` and parses strings until all
    // SST + CONTINUE bytes are consumed.
    while cursor.has_remaining() {
        if lengths.len() >= MAX_WORKBOOK_CELLS {
            return Err(Error::io(format!(
                "XLS SST unique string count exceeds maximum allowed limit of {MAX_WORKBOOK_CELLS}"
            )));
        }
        let mut hdr = [0u8; 3];
        if !cursor.read_exact(&mut hdr) {
            break;
        }
        let mut chars_left = usize::from(read_u16_le_at(&hdr, 0).unwrap_or(0));
        let flags = hdr[2];
        let mut is_utf16 = (flags & 0x01) != 0;
        let has_ext = (flags & 0x04) != 0;
        let has_rich = (flags & 0x08) != 0;

        let rich_runs = if has_rich {
            let mut b = [0u8; 2];
            if !cursor.read_exact(&mut b) {
                break;
            }
            usize::from(read_u16_le_at(&b, 0).unwrap_or(0))
        } else {
            0
        };
        let ext_len = if has_ext {
            let mut b = [0u8; 4];
            if !cursor.read_exact(&mut b) {
                break;
            }
            let raw_ext = read_u32_le_at(&b, 0).unwrap_or(0);
            if (raw_ext & 0x8000_0000) != 0 {
                return Err(Error::io("Invalid negative ExtRst length in XLS SST"));
            }
            usize::try_from(raw_ext).unwrap_or(0)
        } else {
            0
        };

        let mut str_bytes = 0usize;
        while chars_left > 0 {
            let Some(&chunk) = cursor.chunks.get(cursor.ci) else {
                break;
            };
            let char_width = if is_utf16 { 2 } else { 1 };
            let avail_chars = chunk.len().saturating_sub(cursor.off) / char_width;
            if avail_chars == 0 {
                cursor.ci += 1;
                cursor.off = 0;
                if let Some(&next_chunk) = cursor.chunks.get(cursor.ci)
                    && let Some(&cont_flag) = next_chunk.first()
                {
                    is_utf16 = (cont_flag & 0x01) != 0;
                    cursor.off = 1;
                }
                continue;
            }
            let take_chars = chars_left.min(avail_chars);
            // Charge worst-case UTF-8 byte expansion (3 bytes per UTF-16 code unit, 2 per Latin-1).
            let utf8_mult = if is_utf16 { 3 } else { 2 };
            str_bytes = str_bytes.saturating_add(take_chars.saturating_mul(utf8_mult));
            cursor.off += take_chars * char_width;
            chars_left -= take_chars;
        }
        total_sst_bytes = total_sst_bytes.saturating_add(str_bytes);
        if total_sst_bytes > MAX_WORKBOOK_STRING_BYTES {
            return Err(Error::io(format!(
                "XLS SST string table size exceeds maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
            )));
        }
        lengths.push(str_bytes);
        if !cursor.skip_bytes(rich_runs.saturating_mul(4).saturating_add(ext_len)) {
            break;
        }
    }
    Ok(lengths)
}

const MAX_XLSB_STYLE_ENTRIES: usize = 100_000;
const MAX_XLSB_DEFINED_NAMES: usize = 100_000;
const MAX_XLSB_SHEET_NAME_BYTES: usize = 64 * 1024;
const MAX_XLSX_STYLE_ENTRIES: usize = 65_536;

/// Mirrors `calamine::utils::normalize_zip_path` byte-for-byte: converts `\` to `/` and
/// lowercases ASCII bytes without CP437 decoding or stripping leading slashes.
fn normalize_zip_path_bytes(path: &[u8]) -> Vec<u8> {
    path.iter()
        .map(|&byte| match byte {
            b'\\' => b'/',
            _ => byte.to_ascii_lowercase(),
        })
        .collect()
}

fn strip_leading_zip_slashes(path: &[u8]) -> &[u8] {
    let start = path
        .iter()
        .position(|&byte| byte != b'/' && byte != b'\\')
        .unwrap_or(path.len());
    path.get(start..).unwrap_or_default()
}

fn read_biff12_type(data: &[u8], pos: &mut usize) -> Result<Option<u16>> {
    let Some(&b0) = data.get(*pos) else {
        return Ok(None);
    };
    *pos += 1;
    let rec_type = if (b0 & 0x80) != 0 {
        let &b1 = data
            .get(*pos)
            .ok_or_else(|| Error::io("Truncated BIFF12 record type header in XLSB"))?;
        *pos += 1;
        u16::from(b0 & 0x7F) | (u16::from(b1 & 0x7F) << 7)
    } else {
        u16::from(b0)
    };
    Ok(Some(rec_type))
}

fn read_biff12_payload<'a>(data: &'a [u8], pos: &mut usize, rec_type: u16) -> Result<&'a [u8]> {
    let mut b = *data
        .get(*pos)
        .ok_or_else(|| Error::io("Truncated BIFF12 record length header in XLSB"))?;
    *pos += 1;
    let mut len = usize::from(b & 0x7F);
    for shift in 1..4usize {
        if (b & 0x80) == 0 {
            break;
        }
        b = *data
            .get(*pos)
            .ok_or_else(|| Error::io("Truncated BIFF12 record length varint in XLSB"))?;
        *pos += 1;
        len = len.saturating_add(usize::from(b & 0x7F) << (7 * shift));
    }
    let end = pos
        .checked_add(len)
        .ok_or_else(|| Error::io("BIFF12 record length overflow in XLSB"))?;
    let payload = data.get(*pos..end).ok_or_else(|| {
        Error::io(format!(
            "Truncated BIFF12 record 0x{rec_type:04X}: declared length {len} exceeds remaining bytes"
        ))
    })?;
    *pos = end;
    Ok(payload)
}

fn read_biff12_record<'a>(data: &'a [u8], pos: &mut usize) -> Result<Option<(u16, &'a [u8])>> {
    let Some(rec_type) = read_biff12_type(data, pos)? else {
        return Ok(None);
    };
    let payload = read_biff12_payload(data, pos, rec_type)?;
    Ok(Some((rec_type, payload)))
}

fn validate_biff12_wide_str(slice: &[u8], context: &str) -> Result<(usize, usize)> {
    let cch_u32 = read_u32_le_at(slice, 0)
        .ok_or_else(|| Error::io(format!("Truncated BIFF12 wide string header in {context}")))?;
    let cch = usize::try_from(cch_u32)
        .map_err(|_err| Error::io(format!("Oversized BIFF12 wide string length in {context}")))?;
    let total = cch
        .checked_mul(2)
        .and_then(|bytes| bytes.checked_add(4))
        .ok_or_else(|| {
            Error::io(format!(
                "Overflowing BIFF12 wide string length in {context}"
            ))
        })?;
    if slice.len() < total {
        return Err(Error::io(format!(
            "Truncated BIFF12 wide string in {context}: needs {total} bytes, found {}",
            slice.len()
        )));
    }
    Ok((total, cch))
}

fn scan_xlsb_styles_bin_calamine_loop(data: &[u8]) -> Result<()> {
    // Mirror `calamine::Xlsb::read_styles`, which does not consume bodies of unmatched
    // records in its outer loop, ensuring no unaligned byte sequence can trigger a panic or OOM.
    let mut scan = 0usize;
    let mut steps = 0usize;
    while let Some(rec_type) = read_biff12_type(data, &mut scan)? {
        steps = steps.saturating_add(1);
        if steps > MAX_XLS_RECORDS_SCANNED {
            return Err(Error::io(format!(
                "XLSB styles scan exceeds maximum allowed limit of {MAX_XLS_RECORDS_SCANNED}"
            )));
        }
        match rec_type {
            0x0267 => {
                let payload = read_biff12_payload(data, &mut scan, rec_type)?;
                let count_u32 = read_u32_le_at(payload, 0).ok_or_else(|| {
                    Error::io("Truncated XLSB BrtBeginFmts record: expected at least 4 bytes")
                })?;
                let count = usize::try_from(count_u32).unwrap_or(usize::MAX);
                if count > MAX_XLSB_STYLE_ENTRIES {
                    return Err(Error::io(format!(
                        "XLSB BrtBeginFmts count ({count}) exceeds maximum allowed limit of {MAX_XLSB_STYLE_ENTRIES}"
                    )));
                }
                for _ in 0..count {
                    loop {
                        let Some((inner_type, inner_payload)) =
                            read_biff12_record(data, &mut scan)?
                        else {
                            return Err(Error::io("Unexpected EOF reading XLSB BrtFmt records"));
                        };
                        if inner_type == 0x002C {
                            let str_slice = inner_payload.get(2..).ok_or_else(|| {
                                Error::io("Truncated XLSB BrtFmt record: expected at least 2 bytes")
                            })?;
                            let _ = validate_biff12_wide_str(str_slice, "XLSB BrtFmt")?;
                            break;
                        }
                    }
                }
            }
            0x0269 => {
                let payload = read_biff12_payload(data, &mut scan, rec_type)?;
                let count_u32 = read_u32_le_at(payload, 0).ok_or_else(|| {
                    Error::io("Truncated XLSB BrtBeginCellXFs record: expected at least 4 bytes")
                })?;
                let count = usize::try_from(count_u32).unwrap_or(usize::MAX);
                if count > MAX_XLSB_STYLE_ENTRIES {
                    return Err(Error::io(format!(
                        "XLSB BrtBeginCellXFs count ({count}) exceeds maximum allowed limit of {MAX_XLSB_STYLE_ENTRIES}"
                    )));
                }
                for _ in 0..count {
                    loop {
                        let Some((inner_type, inner_payload)) =
                            read_biff12_record(data, &mut scan)?
                        else {
                            return Err(Error::io("Unexpected EOF reading XLSB BrtXF records"));
                        };
                        if inner_type == 0x002F {
                            if inner_payload.len() < 4 {
                                return Err(Error::io(
                                    "Truncated XLSB BrtXF record: expected at least 4 bytes",
                                ));
                            }
                            break;
                        }
                    }
                }
                break;
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_xlsb_styles_bin(data: &[u8], total_records: &mut usize) -> Result<()> {
    // Pass 1: Verify strict BIFF12 record framing and minimum payload lengths across the stream.
    let mut pos = 0usize;
    while let Some((rec_type, payload)) = read_biff12_record(data, &mut pos)? {
        *total_records = total_records.saturating_add(1);
        if *total_records > MAX_XLS_RECORDS_SCANNED {
            return Err(Error::io(format!(
                "XLSB BIFF12 record count exceeds maximum allowed limit of {MAX_XLS_RECORDS_SCANNED}"
            )));
        }
        match rec_type {
            0x0267 | 0x0269 => {
                // BrtBeginFmts | BrtBeginCellXFs
                let count_u32 = read_u32_le_at(payload, 0).ok_or_else(|| {
                    Error::io(format!(
                        "Truncated XLSB styles record 0x{rec_type:04X}: expected at least 4 bytes"
                    ))
                })?;
                let count = usize::try_from(count_u32).unwrap_or(usize::MAX);
                if count > MAX_XLSB_STYLE_ENTRIES {
                    return Err(Error::io(format!(
                        "XLSB styles count ({count}) exceeds maximum allowed limit of {MAX_XLSB_STYLE_ENTRIES}"
                    )));
                }
            }
            0x002C => {
                // BrtFmt: 2-byte fmt_code followed by wide_str.
                let str_slice = payload.get(2..).ok_or_else(|| {
                    Error::io(format!(
                        "Truncated XLSB BrtFmt record: expected at least 2 bytes, found {}",
                        payload.len()
                    ))
                })?;
                let _ = validate_biff12_wide_str(str_slice, "XLSB BrtFmt")?;
            }
            0x002F => {
                // BrtXF: `calamine::Xlsb::read_styles` indexes `&buf[2..4]`.
                if payload.len() < 4 {
                    return Err(Error::io(format!(
                        "Truncated XLSB BrtXF record: expected at least 4 bytes, found {}",
                        payload.len()
                    )));
                }
            }
            _ => {}
        }
    }

    scan_xlsb_styles_bin_calamine_loop(data)
}

fn validate_xlsb_shared_strings_bin(data: &[u8], total_records: &mut usize) -> Result<()> {
    let mut pos = 0usize;
    let mut in_future_block = false;
    let mut expected_items: Option<usize> = None;
    let mut seen_items = 0usize;
    let mut total_string_bytes = 0usize;

    while let Some((rec_type, payload)) = read_biff12_record(data, &mut pos)? {
        *total_records = total_records.saturating_add(1);
        if *total_records > MAX_XLS_RECORDS_SCANNED {
            return Err(Error::io(format!(
                "XLSB BIFF12 record count exceeds maximum allowed limit of {MAX_XLS_RECORDS_SCANNED}"
            )));
        }
        // Mirror `calamine::Xlsb::read_shared_strings`:
        // Phase 1 scans for the first `BrtBeginSst (0x009F)` with `bounds = &[]` (does NOT skip
        // `0x0023..0x0024` future blocks prior to `0x009F`).
        let Some(expected) = expected_items else {
            if rec_type == 0x009F {
                // BrtBeginSst: 4-byte cstTotal + 4-byte cstUnique.
                let unique_u32 = read_u32_le_at(payload, 4).ok_or_else(|| {
                    Error::io(format!(
                        "Truncated XLSB BrtBeginSst record: expected at least 8 bytes, found {}",
                        payload.len()
                    ))
                })?;
                let unique = usize::try_from(unique_u32).unwrap_or(usize::MAX);
                if unique > MAX_WORKBOOK_CELLS {
                    return Err(Error::io(format!(
                        "XLSB shared string count ({unique}) exceeds maximum allowed limit of {MAX_WORKBOOK_CELLS}"
                    )));
                }
                expected_items = Some(unique);
            }
            continue;
        };

        // Phase 2 reads `expected` `BrtSSTItem (0x0013)` records while skipping `0x0023..0x0024`.
        if seen_items >= expected {
            continue;
        }
        if in_future_block {
            if rec_type == 0x0024 {
                in_future_block = false;
            }
            continue;
        }
        match rec_type {
            0x0023 => in_future_block = true,
            0x0013 => {
                // BrtSSTItem: 1-byte flags + wide_str. Reject truncated payloads so
                // `calamine::Xlsb::read_shared_strings` cannot panic or reuse stale buffer bytes.
                let str_slice = payload.get(1..).ok_or_else(|| {
                    Error::io(format!(
                        "Truncated XLSB BrtSSTItem record: expected at least 1 byte, found {}",
                        payload.len()
                    ))
                })?;
                let (_, cch) = validate_biff12_wide_str(str_slice, "XLSB BrtSSTItem")?;
                seen_items = seen_items.saturating_add(1);
                if seen_items > MAX_WORKBOOK_CELLS {
                    return Err(Error::io(format!(
                        "XLSB shared string item count exceeds maximum allowed limit of {MAX_WORKBOOK_CELLS}"
                    )));
                }
                total_string_bytes = total_string_bytes.saturating_add(cch.saturating_mul(3));
                if total_string_bytes > MAX_WORKBOOK_STRING_BYTES {
                    return Err(Error::io(format!(
                        "XLSB shared string table exceeds maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
                    )));
                }
            }
            _ => {}
        }
    }

    if let Some(expected) = expected_items
        && seen_items < expected
    {
        return Err(Error::io(format!(
            "Truncated XLSB sharedStrings.bin: expected {expected} BrtSSTItem records, found {seen_items}"
        )));
    }
    Ok(())
}

fn decode_utf16le_lossy(bytes: &[u8]) -> String {
    char::decode_utf16(
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[lo, hi]| u16::from(lo) | (u16::from(hi) << 8)),
    )
    .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
    .collect()
}

#[expect(
    clippy::too_many_lines,
    reason = "models BIFF12 formula opcodes and stack shift work to match calamine::xlsb::parse_formula_at_depth"
)]
fn analyze_biff12_formula(
    mut tokens: &[u8],
    max_name_bytes: usize,
    max_sheet_name_bytes: usize,
    depth: usize,
) -> Result<BiffFormulaCost> {
    if depth > 64 {
        return Err(Error::io(
            "XLSB BrtName formula nesting depth exceeds maximum allowed limit of 64",
        ));
    }
    let mut estimated = 0usize;
    let mut shift_work = 0usize;
    let mut stack: Vec<usize> = Vec::new();

    while let Some((&ptg, rest)) = tokens.split_first() {
        let (advance, added) = match ptg {
            0x3A | 0x5A | 0x7A | 0x3C | 0x5C | 0x7C => {
                stack.push(estimated);
                (8usize, max_sheet_name_bytes.saturating_add(24))
            }
            0x3B | 0x5B | 0x7B | 0x3D | 0x5D | 0x7D => {
                stack.push(estimated);
                (14, max_sheet_name_bytes.saturating_add(40))
            }
            0x01 => {
                stack.push(estimated);
                (4, 0)
            }
            0x03..=0x11 => {
                let e2 = stack.pop().unwrap_or(0);
                shift_work = shift_work.saturating_add(estimated.saturating_sub(e2));
                (0, 2)
            }
            0x12 | 0x13 => {
                let start = stack.last().copied().unwrap_or(0);
                shift_work = shift_work.saturating_add(estimated.saturating_sub(start));
                (0, 1)
            }
            0x14 => (0, 1),
            0x15 => {
                let start = stack.last().copied().unwrap_or(0);
                shift_work = shift_work.saturating_add(estimated.saturating_sub(start));
                (0, 2)
            }
            0x16 => {
                stack.push(estimated);
                (0, 0)
            }
            0x17 => {
                stack.push(estimated);
                let Some(cch) = read_u16_le_at(rest, 0).map(usize::from) else {
                    break;
                };
                (
                    2usize.saturating_add(cch.saturating_mul(2)),
                    cch.saturating_mul(6).saturating_add(2),
                )
            }
            0x18 => {
                stack.push(estimated);
                match rest.first().copied() {
                    Some(0x19) => (13, 0),
                    Some(0x1D) => (5, 0),
                    _ => break,
                }
            }
            0x19 => match rest.first().copied() {
                Some(0x01 | 0x02 | 0x08 | 0x20 | 0x21 | 0x40 | 0x41 | 0x80) => (3, 0),
                Some(0x04) => {
                    let Some(n) = read_u16_le_at(rest, 1).map(|v| usize::from(v) + 1) else {
                        break;
                    };
                    (3usize.saturating_add(n.saturating_mul(2)), 0)
                }
                Some(0x10) => {
                    let start = stack.last().copied().unwrap_or(0);
                    shift_work = shift_work.saturating_add(estimated.saturating_sub(start));
                    (3, 5)
                }
                _ => break,
            },
            0x1C => {
                stack.push(estimated);
                (1, 13)
            }
            0x1D => {
                stack.push(estimated);
                (1, 5)
            }
            0x1E => {
                stack.push(estimated);
                (2, 5)
            }
            0x1F => {
                stack.push(estimated);
                (8, 24)
            }
            0x20 | 0x40 | 0x60 => {
                stack.push(estimated);
                (14, 0)
            }
            0x21 | 0x41 | 0x61 => {
                if let Some(&start) = stack.first() {
                    shift_work = shift_work.saturating_add(estimated.saturating_sub(start));
                    stack.truncate(1);
                } else {
                    stack.push(estimated);
                }
                (2, 24)
            }
            0x22 | 0x42 | 0x62 => {
                let argc = rest.first().map_or(0, |&b| usize::from(b));
                let start_idx = stack.len().saturating_sub(argc);
                let start = if argc == 0 {
                    estimated
                } else {
                    stack.get(start_idx).copied().unwrap_or(0)
                };
                shift_work = shift_work.saturating_add(estimated.saturating_sub(start));
                stack.truncate(start_idx);
                stack.push(start);
                (3, 24)
            }
            0x23 | 0x43 | 0x63 => {
                stack.push(estimated);
                (4, max_name_bytes)
            }
            0x24 | 0x44 | 0x64 | 0x2C | 0x4C | 0x6C | 0x2A | 0x4A | 0x6A | 0x39 | 0x59 | 0x79 => {
                stack.push(estimated);
                (6, 16)
            }
            0x25 | 0x45 | 0x65 | 0x2D | 0x4D | 0x6D | 0x2B | 0x4B | 0x6B => {
                stack.push(estimated);
                (12, 32)
            }
            0x26..=0x29 | 0x46..=0x49 | 0x66..=0x69 => {
                let prefix = if matches!(ptg, 0x29 | 0x49 | 0x69) {
                    0usize
                } else {
                    4
                };
                let Some(cce) = read_u16_le_at(rest, prefix).map(usize::from) else {
                    break;
                };
                let sub_start = prefix.saturating_add(2);
                let Some(sub_end) = sub_start.checked_add(cce) else {
                    break;
                };
                let Some(sub) = rest.get(sub_start..sub_end) else {
                    break;
                };
                let sub_cost =
                    analyze_biff12_formula(sub, max_name_bytes, max_sheet_name_bytes, depth + 1)?;
                stack.push(estimated);
                shift_work = shift_work.saturating_add(sub_cost.shift_work_bytes);
                (sub_end, sub_cost.expanded_bytes)
            }
            _ => break,
        };

        estimated = estimated.saturating_add(added);
        if estimated > MAX_SINGLE_FORMULA_EXPANDED_BYTES {
            return Err(Error::io(format!(
                "XLSB BrtName expanded formula size ({estimated} bytes) exceeds maximum allowed limit of {MAX_SINGLE_FORMULA_EXPANDED_BYTES} bytes"
            )));
        }
        if shift_work > MAX_SINGLE_FORMULA_SHIFT_BYTES {
            return Err(Error::io(format!(
                "XLSB BrtName formula shift work ({shift_work} bytes) exceeds maximum allowed limit of {MAX_SINGLE_FORMULA_SHIFT_BYTES} bytes"
            )));
        }
        let Some(next) = rest.get(advance..) else {
            break;
        };
        tokens = next;
    }

    Ok(BiffFormulaCost {
        expanded_bytes: estimated,
        shift_work_bytes: shift_work,
    })
}

#[derive(Clone, Copy, Debug, Default)]
struct XlsbExternalLinkStats {
    uncompressed_bytes: u64,
    record_count: usize,
    sup_tabs_string_bytes: usize,
}

#[derive(Clone, Copy, Debug, Default)]
struct XlsbWorksheetStats {
    uncompressed_bytes: u64,
    record_count: usize,
}

struct XlsbWorkbookBudgetCtx<'a, RS> {
    archive: &'a mut ZipArchive<RS>,
    rels: &'a BTreeMap<String, String>,
    worksheet_stats: &'a mut HashMap<Vec<u8>, XlsbWorksheetStats>,
    zip_entries: &'a HashMap<Vec<u8>, (usize, u64)>,
    seen_sheet_names: HashSet<String>,
    max_uncompressed_bytes: u64,
    cumulative_referenced_bytes: &'a mut u64,
    referenced_records: &'a mut usize,
    max_sheet_name_bytes: &'a mut usize,
    total_string_bytes: &'a mut usize,
    total_formula_shift_bytes: &'a mut usize,
}

fn validate_xlsb_brt_name<RS>(
    payload: &[u8],
    defined_names_count: &mut usize,
    max_name_bytes: &mut usize,
    ctx: &mut XlsbWorkbookBudgetCtx<'_, RS>,
) -> Result<()> {
    *defined_names_count = defined_names_count.saturating_add(1);
    if *defined_names_count > MAX_XLSB_DEFINED_NAMES {
        return Err(Error::io(format!(
            "XLSB defined name count exceeds maximum allowed limit of {MAX_XLSB_DEFINED_NAMES}"
        )));
    }
    let name_slice = payload.get(9..).ok_or_else(|| {
        Error::io("Truncated XLSB BrtName record: expected at least 9 header bytes")
    })?;
    let (str_len, cch) = validate_biff12_wide_str(name_slice, "XLSB BrtName")?;
    let name_bytes = cch.saturating_mul(3);
    *max_name_bytes = (*max_name_bytes).max(name_bytes);
    let rgce_len_offset = 9usize
        .checked_add(str_len)
        .ok_or_else(|| Error::io("Overflowing XLSB BrtName rgce offset"))?;
    let rgce_len = read_u32_le_at(payload, rgce_len_offset)
        .and_then(|v| usize::try_from(v).ok())
        .ok_or_else(|| Error::io("Truncated XLSB BrtName rgce length"))?;
    if rgce_len > MAX_BIFF_FORMULA_RGCE_BYTES {
        return Err(Error::io(format!(
            "XLSB BrtName formula token length ({rgce_len} bytes) exceeds maximum allowed limit of {MAX_BIFF_FORMULA_RGCE_BYTES} bytes"
        )));
    }
    let rgce_start = rgce_len_offset
        .checked_add(4)
        .ok_or_else(|| Error::io("Overflowing XLSB BrtName rgce start"))?;
    let rgce_end = rgce_start
        .checked_add(rgce_len)
        .ok_or_else(|| Error::io("Overflowing XLSB BrtName rgce end"))?;
    let rgce = payload
        .get(rgce_start..rgce_end)
        .ok_or_else(|| Error::io("Truncated XLSB BrtName formula payload"))?;

    let cost = analyze_biff12_formula(rgce, *max_name_bytes, *ctx.max_sheet_name_bytes, 0)?;
    *ctx.total_formula_shift_bytes = ctx
        .total_formula_shift_bytes
        .saturating_add(cost.shift_work_bytes);
    if *ctx.total_formula_shift_bytes > MAX_WORKBOOK_FORMULA_SHIFT_BYTES {
        return Err(Error::io(format!(
            "XLSB defined name cumulative formula shift work exceeds maximum allowed limit of {MAX_WORKBOOK_FORMULA_SHIFT_BYTES} bytes"
        )));
    }
    *ctx.total_string_bytes = ctx
        .total_string_bytes
        .saturating_add(name_bytes)
        .saturating_add(cost.expanded_bytes);
    if *ctx.total_string_bytes > MAX_WORKBOOK_STRING_BYTES {
        return Err(Error::io(format!(
            "XLSB defined name data exceeds maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
        )));
    }
    Ok(())
}

fn validate_xlsb_bundle_sheet<RS: Read + Seek>(
    payload: &[u8],
    sheet_count: &mut usize,
    total_records: &mut usize,
    ctx: &mut XlsbWorkbookBudgetCtx<'_, RS>,
) -> Result<()> {
    // BrtBundleSh: state(4) + tab_id(4) + rel_len(4) + rel_id(2*rel_len) + name(wide_str).
    if payload.len() < 12 {
        return Err(Error::io(format!(
            "Truncated XLSB BrtBundleSh record: expected at least 12 bytes, found {}",
            payload.len()
        )));
    }
    let rel_len = read_u32_le_at(payload, 8).unwrap_or(0xFFFF_FFFF);
    if rel_len == 0xFFFF_FFFF {
        return Ok(());
    }
    let rel_bytes = usize::try_from(rel_len)
        .ok()
        .and_then(|n| n.checked_mul(2))
        .ok_or_else(|| Error::io("Overflowing XLSB BrtBundleSh rel_id length"))?;
    let name_offset = 12usize
        .checked_add(rel_bytes)
        .ok_or_else(|| Error::io("Overflowing XLSB BrtBundleSh name offset"))?;
    let rel_slice = payload
        .get(12..name_offset)
        .ok_or_else(|| Error::io("Truncated XLSB BrtBundleSh relationship id payload"))?;
    let name_slice = payload
        .get(name_offset..)
        .ok_or_else(|| Error::io("Truncated XLSB BrtBundleSh relationship id payload"))?;
    let (str_len, cch) = validate_biff12_wide_str(name_slice, "XLSB BrtBundleSh")?;
    let raw_bytes = cch.saturating_mul(3);
    if raw_bytes > MAX_XLSB_SHEET_NAME_BYTES {
        return Err(Error::io(format!(
            "XLSB sheet name length ({raw_bytes} bytes) exceeds maximum allowed limit of {MAX_XLSB_SHEET_NAME_BYTES} bytes"
        )));
    }
    let sheet_name = decode_utf16le_lossy(name_slice.get(4..str_len).unwrap_or_default());
    if !ctx.seen_sheet_names.insert(sheet_name) {
        return Err(Error::io(
            "Invalid XLSB workbook.bin: duplicate sheet name is not permitted",
        ));
    }
    let quoted_bytes = cch.saturating_mul(6).saturating_add(16);
    *ctx.max_sheet_name_bytes = (*ctx.max_sheet_name_bytes).max(quoted_bytes);
    *ctx.total_string_bytes = ctx
        .total_string_bytes
        .saturating_add(raw_bytes.saturating_mul(2))
        .saturating_add(rel_bytes);
    if *ctx.total_string_bytes > MAX_WORKBOOK_STRING_BYTES {
        return Err(Error::io(format!(
            "XLSB workbook sheet names exceed maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
        )));
    }
    *sheet_count = sheet_count.saturating_add(1);
    if *sheet_count > MAX_XLS_SHEETS {
        return Err(Error::io(format!(
            "XLSB workbook sheet count exceeds maximum allowed limit of {MAX_XLS_SHEETS}"
        )));
    }

    let rel_id = decode_utf16le_lossy(rel_slice);
    if let Some(target) = ctx.rels.get(&rel_id) {
        let target_key = normalize_zip_path_bytes(format!("xl/{target}").as_bytes());
        let stats = if let Some(&cached) = ctx.worksheet_stats.get(&target_key) {
            Some(cached)
        } else if let Some(&(entry_idx, _)) = ctx.zip_entries.get(&target_key) {
            let data = read_zip_entry_bounded(ctx.archive, entry_idx, ctx.max_uncompressed_bytes)?;
            let data_len_u64 = u64::try_from(data.len()).unwrap_or(u64::MAX);
            let ws_records = validate_xlsb_worksheet_bin(&data, total_records)?;
            let computed = XlsbWorksheetStats {
                uncompressed_bytes: data_len_u64,
                record_count: ws_records,
            };
            ctx.worksheet_stats.insert(target_key, computed);
            Some(computed)
        } else {
            None
        };
        if let Some(stats) = stats {
            *ctx.cumulative_referenced_bytes = ctx
                .cumulative_referenced_bytes
                .saturating_add(stats.uncompressed_bytes);
            if *ctx.cumulative_referenced_bytes > ctx.max_uncompressed_bytes {
                return Err(Error::io(format!(
                    "XLSB cumulative worksheet size ({} bytes) exceeds maximum allowed limit of {} bytes",
                    *ctx.cumulative_referenced_bytes, ctx.max_uncompressed_bytes
                )));
            }
            *ctx.referenced_records = ctx.referenced_records.saturating_add(stats.record_count);
            if *ctx.referenced_records > MAX_XLS_RECORDS_SCANNED {
                return Err(Error::io(format!(
                    "XLSB cumulative worksheet record count exceeds maximum allowed limit of {MAX_XLS_RECORDS_SCANNED}"
                )));
            }
        }
    }
    Ok(())
}

fn validate_xlsb_extern_sheet(
    payload: &[u8],
    total_cxti: &mut usize,
    max_sheet_name_bytes: usize,
    total_string_bytes: &mut usize,
) -> Result<()> {
    // BrtExternSheet: cxti(4) + rgxti(12 * cxti).
    let cxti_u32 = read_u32_le_at(payload, 0).ok_or_else(|| {
        Error::io("Truncated XLSB BrtExternSheet record: expected at least 4 bytes")
    })?;
    let cxti = usize::try_from(cxti_u32).unwrap_or(usize::MAX);
    let max_xti_in_payload = (payload.len() - 4) / 12;
    if cxti > max_xti_in_payload || cxti > MAX_XLSB_STYLE_ENTRIES {
        return Err(Error::io(format!(
            "Invalid XLSB BrtExternSheet count ({cxti}) for payload length {}",
            payload.len()
        )));
    }
    *total_cxti = total_cxti.saturating_add(cxti);
    let extern_bytes = cxti.saturating_mul(max_sheet_name_bytes.max(24));
    *total_string_bytes = total_string_bytes.saturating_add(extern_bytes);
    if *total_string_bytes > MAX_WORKBOOK_STRING_BYTES {
        return Err(Error::io(format!(
            "XLSB BrtExternSheet expanded sheet names exceed maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
        )));
    }
    Ok(())
}

fn validate_xlsb_workbook_bin<RS: Read + Seek>(
    data: &[u8],
    total_records: &mut usize,
    ctx: &mut XlsbWorkbookBudgetCtx<'_, RS>,
) -> Result<()> {
    let mut pos = 0usize;
    let mut sheet_count = 0usize;
    let mut defined_names_count = 0usize;
    let mut max_name_bytes = 0usize;
    let mut total_cxti = 0usize;

    while let Some((rec_type, payload)) = read_biff12_record(data, &mut pos)? {
        *total_records = total_records.saturating_add(1);
        if *total_records > MAX_XLS_RECORDS_SCANNED {
            return Err(Error::io(format!(
                "XLSB BIFF12 record count exceeds maximum allowed limit of {MAX_XLS_RECORDS_SCANNED}"
            )));
        }
        *ctx.referenced_records = ctx.referenced_records.saturating_add(1);
        if *ctx.referenced_records > MAX_XLS_RECORDS_SCANNED {
            return Err(Error::io(format!(
                "XLSB BIFF12 record count exceeds maximum allowed limit of {MAX_XLS_RECORDS_SCANNED}"
            )));
        }
        match rec_type {
            0x0099 => {
                if payload.is_empty() {
                    return Err(Error::io(
                        "Truncated XLSB BrtWbProp record: expected at least 1 byte",
                    ));
                }
            }
            0x009C => validate_xlsb_bundle_sheet(payload, &mut sheet_count, total_records, ctx)?,
            0x016A => validate_xlsb_extern_sheet(
                payload,
                &mut total_cxti,
                *ctx.max_sheet_name_bytes,
                ctx.total_string_bytes,
            )?,
            0x0027 => {
                validate_xlsb_brt_name(
                    payload,
                    &mut defined_names_count,
                    &mut max_name_bytes,
                    ctx,
                )?;
            }
            _ => {}
        }
    }
    if total_cxti.saturating_mul((*ctx.max_sheet_name_bytes).max(24)) > MAX_WORKBOOK_STRING_BYTES {
        return Err(Error::io(format!(
            "XLSB BrtExternSheet expanded sheet names exceed maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
        )));
    }
    Ok(())
}

fn validate_xlsb_worksheet_bin(data: &[u8], total_records: &mut usize) -> Result<usize> {
    let mut pos = 0usize;
    let mut sheet_records = 0usize;
    while let Some((rec_type, payload)) = read_biff12_record(data, &mut pos)? {
        sheet_records = sheet_records.saturating_add(1);
        *total_records = total_records.saturating_add(1);
        if *total_records > MAX_XLS_RECORDS_SCANNED {
            return Err(Error::io(format!(
                "XLSB BIFF12 record count exceeds maximum allowed limit of {MAX_XLS_RECORDS_SCANNED}"
            )));
        }
        let min_len = match rec_type {
            0x0094 | 0x00B0 | 0x0005 | 0x0009 => 16,
            0x0002 | 0x0007 | 0x0010 => 12,
            0x0003 | 0x0004 | 0x000A | 0x000B => 9,
            0x000D | 0x0012 | 0x0006 | 0x0008 => 8,
            0x000E | 0x000F => 5,
            0x0000 | 0x0011 => 4,
            _ => 0,
        };
        if payload.len() < min_len {
            return Err(Error::io(format!(
                "Truncated XLSB worksheet record 0x{rec_type:04X}: expected at least {min_len} bytes, found {}",
                payload.len()
            )));
        }
        match rec_type {
            0x0006 | 0x0008 => {
                if let Some(str_slice) = payload.get(8..) {
                    let _ = validate_biff12_wide_str(str_slice, "XLSB worksheet string cell")?;
                }
            }
            0x0011 => {
                if let Some(str_slice) = payload.get(4..) {
                    let _ =
                        validate_biff12_wide_str(str_slice, "XLSB worksheet short string cell")?;
                }
            }
            _ => {}
        }
    }
    Ok(sheet_records)
}

fn validate_xlsb_external_link_bin(
    data: &[u8],
    total_records: &mut usize,
    max_sheet_name_bytes: &mut usize,
) -> Result<XlsbExternalLinkStats> {
    let mut pos = 0usize;
    let mut part_records = 0usize;
    let mut part_string_bytes = 64usize;
    while let Some((rec_type, payload)) = read_biff12_record(data, &mut pos)? {
        part_records = part_records.saturating_add(1);
        *total_records = total_records.saturating_add(1);
        if *total_records > MAX_XLS_RECORDS_SCANNED {
            return Err(Error::io(format!(
                "XLSB BIFF12 record count exceeds maximum allowed limit of {MAX_XLS_RECORDS_SCANNED}"
            )));
        }
        if rec_type == 0x0167 {
            let count_u32 = read_u32_le_at(payload, 0).ok_or_else(|| {
                Error::io("Truncated XLSB BrtSupTabs record: expected at least 4 bytes")
            })?;
            let count = usize::try_from(count_u32).unwrap_or(usize::MAX);
            if count > MAX_XLS_SHEETS {
                return Err(Error::io(format!(
                    "XLSB BrtSupTabs sheet count ({count}) exceeds maximum allowed limit of {MAX_XLS_SHEETS}"
                )));
            }
            let mut rec_pos = 4usize;
            for _ in 0..count {
                let slice = payload.get(rec_pos..).ok_or_else(|| {
                    Error::io("Truncated XLSB BrtSupTabs record: unexpected end of sheet names")
                })?;
                let (str_len, cch) = validate_biff12_wide_str(slice, "XLSB BrtSupTabs")?;
                let raw_bytes = cch.saturating_mul(3);
                if raw_bytes > MAX_XLSB_SHEET_NAME_BYTES {
                    return Err(Error::io(format!(
                        "XLSB external sheet name length ({raw_bytes} bytes) exceeds maximum allowed limit of {MAX_XLSB_SHEET_NAME_BYTES} bytes"
                    )));
                }
                let quoted_bytes = cch.saturating_mul(6).saturating_add(16);
                *max_sheet_name_bytes = (*max_sheet_name_bytes).max(quoted_bytes);
                part_string_bytes = part_string_bytes
                    .saturating_add(raw_bytes)
                    .saturating_add(24);
                if part_string_bytes > MAX_WORKBOOK_STRING_BYTES {
                    return Err(Error::io(format!(
                        "XLSB external sheet names exceed maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
                    )));
                }
                rec_pos = rec_pos.saturating_add(str_len);
            }
        }
    }
    Ok(XlsbExternalLinkStats {
        uncompressed_bytes: u64::try_from(data.len()).unwrap_or(u64::MAX),
        record_count: part_records,
        sup_tabs_string_bytes: part_string_bytes,
    })
}

fn read_zip_entry_bounded<RS: Read + Seek>(
    archive: &mut ZipArchive<RS>,
    idx: usize,
    limit_bytes: u64,
) -> Result<Vec<u8>> {
    let entry = archive
        .by_index(idx)
        .map_err(|error| Error::io(format!("Invalid ZIP spreadsheet entry: {error}")))?;
    let mut limited = entry.take(limit_bytes.saturating_add(1));
    let mut buf = Vec::new();
    limited
        .read_to_end(&mut buf)
        .map_err(|error| Error::io(format!("Corrupt ZIP spreadsheet entry: {error}")))?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > limit_bytes {
        return Err(Error::io(format!(
            "XLSB BIFF12 part exceeds maximum allowed size of {limit_bytes} bytes"
        )));
    }
    Ok(buf)
}

#[derive(Clone, Copy, Debug)]
enum XlsbPartKind {
    Workbook,
    Styles,
    SharedStrings,
    Worksheet,
    ExternalLink,
}

fn classify_xlsb_biff12_part(normalized_lower_name: &[u8]) -> Option<XlsbPartKind> {
    if normalized_lower_name == b"xl/workbook.bin" {
        return Some(XlsbPartKind::Workbook);
    }
    if normalized_lower_name == b"xl/styles.bin" {
        return Some(XlsbPartKind::Styles);
    }
    if normalized_lower_name == b"xl/sharedstrings.bin" {
        return Some(XlsbPartKind::SharedStrings);
    }
    if normalized_lower_name.ends_with(b"/")
        || normalized_lower_name
            .windows(b"/_rels/".len())
            .any(|window| window == b"/_rels/")
    {
        return None;
    }
    if normalized_lower_name.starts_with(b"xl/worksheets/")
        || normalized_lower_name.starts_with(b"xl/chartsheets/")
        || normalized_lower_name.starts_with(b"xl/dialogsheets/")
        || normalized_lower_name.starts_with(b"xl/macrosheets/")
    {
        return Some(XlsbPartKind::Worksheet);
    }
    if normalized_lower_name.starts_with(b"xl/externallinks/") {
        return Some(XlsbPartKind::ExternalLink);
    }
    None
}

fn parse_xlsb_workbook_rels<RS: Read + Seek>(
    archive: &mut ZipArchive<RS>,
    rels_idx: Option<usize>,
    max_uncompressed_bytes: u64,
) -> Result<BTreeMap<String, String>> {
    let Some(idx) = rels_idx else {
        return Ok(BTreeMap::new());
    };
    let mut reader = open_xlsx_xml_reader(archive, idx, max_uncompressed_bytes)?;
    let mut buf = Vec::with_capacity(256);
    let mut rels: BTreeMap<String, String> = BTreeMap::new();
    let mut seen_end_relationships = false;

    loop {
        buf.clear();
        if reader.buffer_position() > max_uncompressed_bytes {
            return Err(Error::io(format!(
                "XLSB workbook.bin.rels exceeds maximum allowed size of {max_uncompressed_bytes} bytes"
            )));
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.local_name().as_ref() == "Relationship" => {
                if seen_end_relationships {
                    return Err(Error::io(
                        "Invalid XLSB workbook.bin.rels: unexpected <Relationship> after </Relationships>",
                    ));
                }
                if rels.len() >= MAX_XLSX_STYLE_ENTRIES {
                    return Err(Error::io(format!(
                        "XLSB workbook relationship count exceeds maximum allowed limit of {MAX_XLSX_STYLE_ENTRIES}"
                    )));
                }
                let mut id: Option<String> = None;
                let mut target: Option<String> = None;
                for attr in e.attributes() {
                    let attr = attr.map_err(|error| Error::io(error.to_string()))?;
                    match attr.key.as_ref() {
                        "Id" => {
                            id = Some(attr.value.into_owned());
                        }
                        "Target" => {
                            let decoded = quick_xml::escape::unescape(attr.value.as_ref())
                                .map_err(|error| Error::io(error.to_string()))?;
                            target = Some(decoded.into_owned());
                        }
                        _ => {}
                    }
                }
                if let (Some(rel_id), Some(rel_target)) = (id, target) {
                    rels.insert(rel_id, rel_target);
                }
            }
            Ok(Event::End(e)) if e.local_name().as_ref() == "Relationships" => {
                seen_end_relationships = true;
            }
            Ok(Event::Eof) => break,
            Err(error) => return Err(Error::io(error.to_string())),
            _ => {}
        }
    }
    Ok(rels)
}

#[expect(
    clippy::too_many_lines,
    reason = "prevalidates XLSB BIFF12 parts, workbook.bin.rels external link aliasing, and BrtBundleSh worksheet aliasing"
)]
fn prevalidate_xlsb_archive<RS: Read + Seek>(
    archive: &mut ZipArchive<RS>,
    zip_entries: &HashMap<Vec<u8>, (usize, u64)>,
    max_uncompressed_bytes: u64,
) -> Result<()> {
    let mut non_wb_parts: Vec<(usize, XlsbPartKind, Vec<u8>)> = Vec::new();
    let mut wb_parts: Vec<usize> = Vec::new();
    let mut exact_rels_idx: Option<usize> = None;
    let mut fallback_rels_idx: Option<usize> = None;

    for idx in 0..archive.len() {
        let raw_entry = archive
            .by_index_raw(idx)
            .map_err(|error| Error::io(format!("Invalid ZIP spreadsheet entry: {error}")))?;
        let raw_name = raw_entry.name_raw();
        let cache_key = normalize_zip_path_bytes(raw_name);
        let stripped_lower = strip_leading_zip_slashes(&cache_key);
        if raw_name == b"xl/_rels/workbook.bin.rels" {
            exact_rels_idx = Some(idx);
        } else if stripped_lower == b"xl/_rels/workbook.bin.rels" {
            fallback_rels_idx = Some(idx);
        }
        if let Some(part_kind) = classify_xlsb_biff12_part(stripped_lower) {
            if matches!(part_kind, XlsbPartKind::Workbook) {
                wb_parts.push(idx);
            } else {
                non_wb_parts.push((idx, part_kind, cache_key));
            }
        }
    }

    let xlsb_rels = parse_xlsb_workbook_rels(
        archive,
        exact_rels_idx.or(fallback_rels_idx),
        max_uncompressed_bytes,
    )?;

    // Validate external links, worksheets, styles, and sharedStrings before `workbook.bin` so
    // `BrtSupTabs` sheet-name lengths, external-link aliasing, and worksheet aliasing are all
    // accounted for when validating `workbook.bin`.
    let mut unique_records = 0usize;
    let mut referenced_records = 0usize;
    let mut cumulative_referenced_bytes = 0u64;
    let mut max_sheet_name_bytes = 0usize;
    let mut total_workbook_string_bytes = 0usize;
    let mut total_formula_shift_bytes = 0usize;
    let mut remaining_bytes = max_uncompressed_bytes;
    let mut external_link_stats: HashMap<Vec<u8>, XlsbExternalLinkStats> = HashMap::new();
    let mut worksheet_stats: HashMap<Vec<u8>, XlsbWorksheetStats> = HashMap::new();

    for (idx, part_kind, cache_key) in non_wb_parts {
        let data = read_zip_entry_bounded(archive, idx, remaining_bytes)?;
        let data_len_u64 = u64::try_from(data.len()).unwrap_or(u64::MAX);
        remaining_bytes = remaining_bytes.saturating_sub(data_len_u64);
        match part_kind {
            XlsbPartKind::ExternalLink => {
                let stats = validate_xlsb_external_link_bin(
                    &data,
                    &mut unique_records,
                    &mut max_sheet_name_bytes,
                )?;
                external_link_stats.insert(cache_key, stats);
            }
            XlsbPartKind::Worksheet => {
                let ws_records = validate_xlsb_worksheet_bin(&data, &mut unique_records)?;
                worksheet_stats.insert(
                    cache_key,
                    XlsbWorksheetStats {
                        uncompressed_bytes: data_len_u64,
                        record_count: ws_records,
                    },
                );
            }
            XlsbPartKind::Styles => {
                let before = unique_records;
                validate_xlsb_styles_bin(&data, &mut unique_records)?;
                cumulative_referenced_bytes =
                    cumulative_referenced_bytes.saturating_add(data_len_u64);
                referenced_records =
                    referenced_records.saturating_add(unique_records.saturating_sub(before));
            }
            XlsbPartKind::SharedStrings => {
                let before = unique_records;
                validate_xlsb_shared_strings_bin(&data, &mut unique_records)?;
                cumulative_referenced_bytes =
                    cumulative_referenced_bytes.saturating_add(data_len_u64);
                referenced_records =
                    referenced_records.saturating_add(unique_records.saturating_sub(before));
            }
            XlsbPartKind::Workbook => {}
        }
    }

    // Charge EVERY `externalLinks/*` relationship in `xl/_rels/workbook.bin.rels` because
    // `calamine::Xlsb::read_external_sheet_names` opens and allocates a fresh `Vec<String>` for
    // each relationship entry independently (matching `ZipPathCache::by_path`, including entries
    // containing `/_rels/` or trailing `/`).
    for target in xlsb_rels.values() {
        if !target.starts_with("externalLinks/") {
            continue;
        }
        let target_key = normalize_zip_path_bytes(format!("xl/{target}").as_bytes());
        let stats = if let Some(&cached) = external_link_stats.get(&target_key) {
            Some(cached)
        } else if let Some(&(entry_idx, _)) = zip_entries.get(&target_key) {
            let data = read_zip_entry_bounded(archive, entry_idx, max_uncompressed_bytes)?;
            let computed = validate_xlsb_external_link_bin(
                &data,
                &mut unique_records,
                &mut max_sheet_name_bytes,
            )?;
            external_link_stats.insert(target_key, computed);
            Some(computed)
        } else {
            None
        };
        if let Some(stats) = stats {
            cumulative_referenced_bytes =
                cumulative_referenced_bytes.saturating_add(stats.uncompressed_bytes);
            if cumulative_referenced_bytes > max_uncompressed_bytes {
                return Err(Error::io(format!(
                    "XLSB cumulative external link size ({cumulative_referenced_bytes} bytes) exceeds maximum allowed limit of {max_uncompressed_bytes} bytes"
                )));
            }
            referenced_records = referenced_records.saturating_add(stats.record_count);
            if referenced_records > MAX_XLS_RECORDS_SCANNED {
                return Err(Error::io(format!(
                    "XLSB cumulative external link record count exceeds maximum allowed limit of {MAX_XLS_RECORDS_SCANNED}"
                )));
            }
            total_workbook_string_bytes =
                total_workbook_string_bytes.saturating_add(stats.sup_tabs_string_bytes);
            if total_workbook_string_bytes > MAX_WORKBOOK_STRING_BYTES {
                return Err(Error::io(format!(
                    "XLSB external link aliased sheet names exceed maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
                )));
            }
        }
    }

    for idx in wb_parts {
        let data = read_zip_entry_bounded(archive, idx, remaining_bytes)?;
        let data_len_u64 = u64::try_from(data.len()).unwrap_or(u64::MAX);
        remaining_bytes = remaining_bytes.saturating_sub(data_len_u64);
        cumulative_referenced_bytes = cumulative_referenced_bytes.saturating_add(data_len_u64);
        if cumulative_referenced_bytes > max_uncompressed_bytes {
            return Err(Error::io(format!(
                "XLSB cumulative referenced part size ({cumulative_referenced_bytes} bytes) exceeds maximum allowed limit of {max_uncompressed_bytes} bytes"
            )));
        }
        let mut wb_ctx = XlsbWorkbookBudgetCtx {
            archive,
            rels: &xlsb_rels,
            worksheet_stats: &mut worksheet_stats,
            zip_entries,
            seen_sheet_names: HashSet::new(),
            max_uncompressed_bytes,
            cumulative_referenced_bytes: &mut cumulative_referenced_bytes,
            referenced_records: &mut referenced_records,
            max_sheet_name_bytes: &mut max_sheet_name_bytes,
            total_string_bytes: &mut total_workbook_string_bytes,
            total_formula_shift_bytes: &mut total_formula_shift_bytes,
        };
        validate_xlsb_workbook_bin(&data, &mut unique_records, &mut wb_ctx)?;
    }
    Ok(())
}

fn resolve_xlsx_target_key(xl_path: &str, target: &str) -> Vec<u8> {
    let joined = target
        .strip_prefix('/')
        .map_or_else(|| format!("{xl_path}{target}"), str::to_string);
    normalize_zip_path_bytes(joined.as_bytes())
}

fn open_xlsx_xml_reader<RS: Read + Seek>(
    archive: &mut ZipArchive<RS>,
    entry_index: usize,
    max_bytes: u64,
) -> Result<XmlReader<BufReader<std::io::Take<zip::read::ZipFile<'_, RS>>>>> {
    let entry = archive
        .by_index(entry_index)
        .map_err(|error| Error::io(format!("Invalid ZIP spreadsheet entry: {error}")))?;
    let limited = entry.take(max_bytes.saturating_add(1));
    let mut reader = XmlReader::from_reader(BufReader::new(limited));
    // Mirror `calamine::xlsx::xml_reader`.
    let cfg = reader.config_mut();
    cfg.check_end_names = false;
    cfg.trim_text(false);
    cfg.check_comments = false;
    cfg.expand_empty_elements = true;
    Ok(reader)
}

fn parse_xlsx_package_rels<RS: Read + Seek>(
    archive: &mut ZipArchive<RS>,
    zip_entries: &HashMap<Vec<u8>, (usize, u64)>,
    max_uncompressed_bytes: u64,
) -> Result<(String, String)> {
    let mut xl_path = "xl/".to_string();
    let mut workbook_name = "workbook.xml".to_string();
    let Some(&(idx, _)) = zip_entries.get(b"_rels/.rels".as_slice()) else {
        return Ok((xl_path, workbook_name));
    };
    let mut reader = open_xlsx_xml_reader(archive, idx, max_uncompressed_bytes)?;
    let mut buf = Vec::with_capacity(256);

    // Mirror `calamine::Xlsx::read_package_relationships`: wait for `<Relationships>` first.
    loop {
        buf.clear();
        if reader.buffer_position() > max_uncompressed_bytes {
            return Err(Error::io(format!(
                "XLSX _rels/.rels exceeds maximum allowed size of {max_uncompressed_bytes} bytes"
            )));
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.local_name().as_ref() == "Relationships" => break,
            Ok(Event::Eof) => {
                return Err(Error::io(
                    "Invalid XLSX _rels/.rels: missing <Relationships> element",
                ));
            }
            Err(error) => return Err(Error::io(error.to_string())),
            _ => {}
        }
    }

    let mut document_target: Option<String> = None;
    loop {
        buf.clear();
        if reader.buffer_position() > max_uncompressed_bytes {
            return Err(Error::io(format!(
                "XLSX _rels/.rels exceeds maximum allowed size of {max_uncompressed_bytes} bytes"
            )));
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.local_name().as_ref() == "Relationship" => {
                let mut is_office_doc = false;
                let mut target: Option<String> = None;
                for attr in e.attributes() {
                    let attr = attr.map_err(|error| Error::io(error.to_string()))?;
                    match attr.key.as_ref() {
                        "Type" if attr.value.ends_with("/relationships/officeDocument") => {
                            is_office_doc = true;
                        }
                        "Target" => {
                            let decoded = quick_xml::escape::unescape(attr.value.as_ref())
                                .map_err(|error| Error::io(error.to_string()))?;
                            target = Some(decoded.into_owned());
                        }
                        _ => {}
                    }
                }
                if is_office_doc && let Some(tgt) = target {
                    document_target = Some(tgt);
                }
            }
            Ok(Event::End(e)) if e.local_name().as_ref() == "Relationships" => break,
            Ok(Event::Eof) => {
                return Err(Error::io(
                    "Invalid XLSX _rels/.rels: unclosed <Relationships> element",
                ));
            }
            Err(error) => return Err(Error::io(error.to_string())),
            _ => {}
        }
    }
    if let Some(target) = document_target {
        // Mirror `calamine::Xlsx::read_package_relationships` verbatim: search for `/` WITHOUT
        // normalizing `\` first so `Target="xl\workbook.xml"` resolves to the same `xl_path` and
        // `workbook_name` that `calamine` actually opens.
        let (dir, name) = target
            .rfind('/')
            .map_or(("", target.as_str()), |i| target.split_at(i + 1));
        xl_path = dir.strip_prefix('/').unwrap_or(dir).to_string();
        if !name.is_empty() {
            workbook_name = name.to_string();
        }
    }
    Ok((xl_path, workbook_name))
}

struct XlsxWorkbookRels {
    rels: HashMap<String, String>,
    styles_keys: Vec<Vec<u8>>,
    shared_strings_keys: Vec<Vec<u8>>,
}

fn parse_xlsx_workbook_rels<RS: Read + Seek>(
    archive: &mut ZipArchive<RS>,
    zip_entries: &HashMap<Vec<u8>, (usize, u64)>,
    xl_path: &str,
    workbook_name: &str,
    max_uncompressed_bytes: u64,
) -> Result<XlsxWorkbookRels> {
    let rels_key =
        normalize_zip_path_bytes(format!("{xl_path}_rels/{workbook_name}.rels").as_bytes());
    let Some(&(idx, _)) = zip_entries.get(&rels_key) else {
        return Ok(XlsxWorkbookRels {
            rels: HashMap::new(),
            styles_keys: Vec::new(),
            shared_strings_keys: Vec::new(),
        });
    };
    let mut reader = open_xlsx_xml_reader(archive, idx, max_uncompressed_bytes)?;
    let mut buf = Vec::with_capacity(256);
    let mut rels: HashMap<String, String> = HashMap::new();
    let mut styles_keys: Vec<Vec<u8>> = Vec::new();
    let mut shared_strings_keys: Vec<Vec<u8>> = Vec::new();
    let mut in_relationships = false;
    loop {
        buf.clear();
        if reader.buffer_position() > max_uncompressed_bytes {
            return Err(Error::io(format!(
                "XLSX workbook relationships XML exceeds maximum allowed size of {max_uncompressed_bytes} bytes"
            )));
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.local_name().as_ref() == "Relationships" => {
                in_relationships = true;
            }
            Ok(Event::Start(e)) if e.local_name().as_ref() == "Relationship" => {
                if !in_relationships {
                    return Err(Error::io(
                        "Invalid XLSX workbook relationships XML: <Relationship> outside <Relationships>",
                    ));
                }
                if rels.len() >= MAX_XLSX_STYLE_ENTRIES {
                    return Err(Error::io(format!(
                        "XLSX workbook relationship count exceeds maximum allowed limit of {MAX_XLSX_STYLE_ENTRIES}"
                    )));
                }
                let mut id: Option<String> = None;
                let mut target: Option<String> = None;
                let mut is_styles = false;
                let mut is_shared_strings = false;
                for attr in e.attributes() {
                    let attr = attr.map_err(|error| Error::io(error.to_string()))?;
                    match attr.key.as_ref() {
                        // Match `calamine::Xlsx::read_relationships` raw attribute values directly.
                        "Id" => {
                            id = Some(attr.value.into_owned());
                        }
                        "Target" => {
                            target = Some(attr.value.into_owned());
                        }
                        "Type" if attr.value.ends_with("/relationships/styles") => {
                            is_styles = true;
                        }
                        "Type" if attr.value.ends_with("/relationships/sharedStrings") => {
                            is_shared_strings = true;
                        }
                        _ => {}
                    }
                }
                if let Some(rel_id) = id {
                    let rel_target = target.unwrap_or_default();
                    if is_styles && !rel_target.is_empty() {
                        styles_keys.push(resolve_xlsx_target_key(xl_path, &rel_target));
                    }
                    if is_shared_strings && !rel_target.is_empty() {
                        shared_strings_keys.push(resolve_xlsx_target_key(xl_path, &rel_target));
                    }
                    rels.insert(rel_id, rel_target);
                }
            }
            Ok(Event::End(e)) if e.local_name().as_ref() == "Relationships" => break,
            Ok(Event::Eof) => {
                return Err(Error::io(
                    "Invalid XLSX workbook relationships XML: unclosed <Relationships> element",
                ));
            }
            Err(error) => return Err(Error::io(error.to_string())),
            _ => {}
        }
    }
    Ok(XlsxWorkbookRels {
        rels,
        styles_keys,
        shared_strings_keys,
    })
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum XlsxStylesSection {
    Root,
    NumFmts,
    Fonts,
    Font,
    Fills,
    Fill,
    Borders,
    Border,
    BorderSide(&'static str),
    CellXfs,
    Xf,
}

#[derive(Default)]
struct XlsxStylesStats {
    num_fmt_count: usize,
    font_count: usize,
    fill_count: usize,
    border_count: usize,
    xf_count: usize,
    max_num_fmt_bytes: usize,
    max_font_name_bytes: usize,
}

impl XlsxStylesStats {
    fn check_xf_cloning_budget(&self, style_budget: usize) -> Result<()> {
        let per_xf = self
            .max_num_fmt_bytes
            .saturating_add(self.max_font_name_bytes)
            .saturating_add(64);
        if self.xf_count.saturating_mul(per_xf) > style_budget {
            return Err(Error::io(format!(
                "XLSX styles.xml cellXfs cloning allocation exceeds maximum allowed limit of {style_budget} bytes"
            )));
        }
        Ok(())
    }
}

fn inspect_xlsx_attr_max_len(e: &BytesStart<'_>, attr_name: &str) -> Result<usize> {
    let mut max_len = 0usize;
    for attr in e.attributes() {
        let attr = attr.map_err(|error| Error::io(error.to_string()))?;
        if attr.key.as_ref() == attr_name {
            let decoded = attr
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map_err(|error| Error::io(error.to_string()))?;
            max_len = max_len.max(decoded.len().max(attr.value.len()));
        }
    }
    Ok(max_len)
}

#[expect(
    clippy::too_many_lines,
    reason = "mirrors calamine::Xlsx::read_styles nested section state machine"
)]
fn prevalidate_xlsx_styles_xml<RS: Read + Seek>(
    archive: &mut ZipArchive<RS>,
    entry_index: usize,
    max_uncompressed_bytes: u64,
) -> Result<()> {
    let mut reader = open_xlsx_xml_reader(archive, entry_index, max_uncompressed_bytes)?;
    let style_budget = usize::try_from(max_uncompressed_bytes)
        .unwrap_or(usize::MAX)
        .min(MAX_WORKBOOK_STRING_BYTES);
    let mut buf = Vec::with_capacity(1024);
    let mut section = XlsxStylesSection::Root;
    let mut stats = XlsxStylesStats::default();

    loop {
        buf.clear();
        if reader.buffer_position() > max_uncompressed_bytes {
            return Err(Error::io(format!(
                "XLSX styles.xml exceeds maximum allowed size of {max_uncompressed_bytes} bytes"
            )));
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match (section, e.local_name().as_ref()) {
                (XlsxStylesSection::Root, "numFmts") => section = XlsxStylesSection::NumFmts,
                (XlsxStylesSection::NumFmts, "numFmt") => {
                    stats.num_fmt_count = stats.num_fmt_count.saturating_add(1);
                    if stats.num_fmt_count > MAX_XLSX_STYLE_ENTRIES {
                        return Err(Error::io(format!(
                            "XLSX styles.xml numFmt count exceeds maximum allowed limit of {MAX_XLSX_STYLE_ENTRIES}"
                        )));
                    }
                    let fmt_len = inspect_xlsx_attr_max_len(&e, "formatCode")?;
                    stats.max_num_fmt_bytes = stats.max_num_fmt_bytes.max(fmt_len);
                }
                (XlsxStylesSection::Root, "fonts") => section = XlsxStylesSection::Fonts,
                (XlsxStylesSection::Fonts, "font") => {
                    stats.font_count = stats.font_count.saturating_add(1);
                    if stats.font_count > MAX_XLSX_STYLE_ENTRIES {
                        return Err(Error::io(format!(
                            "XLSX styles.xml font count exceeds maximum allowed limit of {MAX_XLSX_STYLE_ENTRIES}"
                        )));
                    }
                    section = XlsxStylesSection::Font;
                }
                (XlsxStylesSection::Font, "name") => {
                    let name_len = inspect_xlsx_attr_max_len(&e, "val")?;
                    stats.max_font_name_bytes = stats.max_font_name_bytes.max(name_len);
                }
                (XlsxStylesSection::Root, "fills") => section = XlsxStylesSection::Fills,
                (XlsxStylesSection::Fills, "fill") => {
                    stats.fill_count = stats.fill_count.saturating_add(1);
                    if stats.fill_count > MAX_XLSX_STYLE_ENTRIES {
                        return Err(Error::io(format!(
                            "XLSX styles.xml fill count exceeds maximum allowed limit of {MAX_XLSX_STYLE_ENTRIES}"
                        )));
                    }
                    section = XlsxStylesSection::Fill;
                }
                (XlsxStylesSection::Root, "borders") => section = XlsxStylesSection::Borders,
                (XlsxStylesSection::Borders, "border") => {
                    stats.border_count = stats.border_count.saturating_add(1);
                    if stats.border_count > MAX_XLSX_STYLE_ENTRIES {
                        return Err(Error::io(format!(
                            "XLSX styles.xml border count exceeds maximum allowed limit of {MAX_XLSX_STYLE_ENTRIES}"
                        )));
                    }
                    section = XlsxStylesSection::Border;
                }
                (XlsxStylesSection::Border, "left") => {
                    section = XlsxStylesSection::BorderSide("left");
                }
                (XlsxStylesSection::Border, "right") => {
                    section = XlsxStylesSection::BorderSide("right");
                }
                (XlsxStylesSection::Border, "top") => {
                    section = XlsxStylesSection::BorderSide("top");
                }
                (XlsxStylesSection::Border, "bottom") => {
                    section = XlsxStylesSection::BorderSide("bottom");
                }
                (XlsxStylesSection::Border, "diagonal") => {
                    section = XlsxStylesSection::BorderSide("diagonal");
                }
                (XlsxStylesSection::Root, "cellXfs") => section = XlsxStylesSection::CellXfs,
                (XlsxStylesSection::CellXfs, "xf") => {
                    stats.xf_count = stats.xf_count.saturating_add(1);
                    if stats.xf_count > MAX_XLSX_STYLE_ENTRIES {
                        return Err(Error::io(format!(
                            "XLSX styles.xml cellXfs count exceeds maximum allowed limit of {MAX_XLSX_STYLE_ENTRIES}"
                        )));
                    }
                    stats.check_xf_cloning_budget(style_budget)?;
                    section = XlsxStylesSection::Xf;
                }
                _ => {}
            },
            Ok(Event::End(e)) => match (section, e.local_name().as_ref()) {
                (XlsxStylesSection::NumFmts, "numFmts")
                | (XlsxStylesSection::Fonts, "fonts")
                | (XlsxStylesSection::Fills, "fills")
                | (XlsxStylesSection::Borders, "borders")
                | (XlsxStylesSection::CellXfs, "cellXfs") => {
                    section = XlsxStylesSection::Root;
                }
                (XlsxStylesSection::Font, "font") => section = XlsxStylesSection::Fonts,
                (XlsxStylesSection::Fill, "fill") => section = XlsxStylesSection::Fills,
                (XlsxStylesSection::Border, "border") => section = XlsxStylesSection::Borders,
                (XlsxStylesSection::BorderSide(side), end_name) if end_name == side => {
                    section = XlsxStylesSection::Border;
                }
                (XlsxStylesSection::Xf, "xf") => section = XlsxStylesSection::CellXfs,
                (XlsxStylesSection::Root, "styleSheet") => break,
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(error) => return Err(Error::io(error.to_string())),
            _ => {}
        }
    }

    stats.check_xf_cloning_budget(style_budget)
}

fn prevalidate_xlsx_workbook_xml<RS: Read + Seek>(
    archive: &mut ZipArchive<RS>,
    zip_entries: &HashMap<Vec<u8>, (usize, u64)>,
    xl_path: &str,
    workbook_name: &str,
    rels: &HashMap<String, String>,
    max_uncompressed_bytes: u64,
) -> Result<()> {
    let wb_key = normalize_zip_path_bytes(format!("{xl_path}{workbook_name}").as_bytes());
    let Some(&(wb_idx, _)) = zip_entries.get(&wb_key) else {
        return Ok(());
    };
    let mut reader = open_xlsx_xml_reader(archive, wb_idx, max_uncompressed_bytes)?;
    let mut buf = Vec::with_capacity(1024);
    let mut sheet_count = 0usize;
    let mut defined_name_count = 0usize;
    let mut cumulative_sheet_xml_bytes = 0u64;
    let mut defined_name_end_tag: Option<String> = None;
    let mut seen_sheet_names: HashSet<String> = HashSet::new();

    loop {
        buf.clear();
        if reader.buffer_position() > max_uncompressed_bytes {
            return Err(Error::io(format!(
                "XLSX workbook.xml exceeds maximum allowed size of {max_uncompressed_bytes} bytes"
            )));
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::End(e)) if defined_name_end_tag.as_deref() == Some(e.name().as_ref()) => {
                defined_name_end_tag = None;
            }
            Ok(Event::Eof) => break,
            Err(error) => return Err(Error::io(error.to_string())),
            _ if defined_name_end_tag.is_some() => {}
            Ok(Event::Start(e)) if e.local_name().as_ref() == "definedName" => {
                let mut has_name = false;
                for attr in e.attributes() {
                    let attr = attr.map_err(|error| Error::io(error.to_string()))?;
                    if attr.key.as_ref() == "name" {
                        has_name = true;
                        break;
                    }
                }
                if has_name {
                    defined_name_count = defined_name_count.saturating_add(1);
                    if defined_name_count > MAX_XLSB_DEFINED_NAMES {
                        return Err(Error::io(format!(
                            "XLSX workbook definedName count exceeds maximum allowed limit of {MAX_XLSB_DEFINED_NAMES}"
                        )));
                    }
                    defined_name_end_tag = Some(e.name().as_ref().to_string());
                }
            }
            Ok(Event::Start(e)) if e.local_name().as_ref() == "sheet" => {
                sheet_count = sheet_count.saturating_add(1);
                if sheet_count > MAX_XLS_SHEETS {
                    return Err(Error::io(format!(
                        "XLSX workbook sheet count exceeds maximum allowed limit of {MAX_XLS_SHEETS}"
                    )));
                }
                let mut sheet_name = String::new();
                let mut rel_id: Option<String> = None;
                for attr in e.attributes() {
                    let attr = attr.map_err(|error| Error::io(error.to_string()))?;
                    if attr.key.as_ref() == "name" {
                        // Mirror `calamine::Xlsx::read_workbook` XML entity decoding of `name`.
                        let decoded = quick_xml::escape::unescape(attr.value.as_ref())
                            .map_err(|error| Error::io(error.to_string()))?;
                        sheet_name = decoded.into_owned();
                    } else if attr.key.local_name().as_ref() == "id" {
                        // Match `calamine::Xlsx::read_workbook` raw attribute value directly.
                        rel_id = Some(attr.value.into_owned());
                    }
                }
                if !seen_sheet_names.insert(sheet_name) {
                    return Err(Error::io(
                        "Invalid XLSX workbook.xml: duplicate sheet name is not permitted",
                    ));
                }
                if let Some(id) = rel_id
                    && let Some(target) = rels.get(&id)
                {
                    let target_key = resolve_xlsx_target_key(xl_path, target);
                    if let Some(&(_, sheet_bytes)) = zip_entries.get(&target_key) {
                        cumulative_sheet_xml_bytes =
                            cumulative_sheet_xml_bytes.saturating_add(sheet_bytes);
                        if cumulative_sheet_xml_bytes > max_uncompressed_bytes {
                            return Err(Error::io(format!(
                                "XLSX cumulative worksheet XML size ({cumulative_sheet_xml_bytes} bytes) exceeds maximum allowed limit of {max_uncompressed_bytes} bytes"
                            )));
                        }
                    }
                }
            }
            Ok(Event::End(e)) if e.local_name().as_ref() == "workbook" => break,
            _ => {}
        }
    }
    Ok(())
}

fn check_xlsx_shared_strings_budget(
    si_count: usize,
    text_bytes: usize,
    string_budget: usize,
) -> Result<()> {
    if si_count.saturating_mul(24).saturating_add(text_bytes) > string_budget {
        return Err(Error::io(format!(
            "XLSX sharedStrings.xml string table allocation exceeds maximum allowed limit of {string_budget} bytes"
        )));
    }
    Ok(())
}

fn prevalidate_xlsx_shared_strings_xml<RS: Read + Seek>(
    archive: &mut ZipArchive<RS>,
    entry_index: usize,
    max_uncompressed_bytes: u64,
) -> Result<()> {
    let mut reader = open_xlsx_xml_reader(archive, entry_index, max_uncompressed_bytes)?;
    let string_budget = usize::try_from(max_uncompressed_bytes)
        .unwrap_or(usize::MAX)
        .min(MAX_WORKBOOK_STRING_BYTES);
    let mut buf = Vec::with_capacity(1024);

    // Phase 1: Mirror `calamine::Xlsx::read_shared_strings` by seeking `<sst>`.
    loop {
        buf.clear();
        if reader.buffer_position() > max_uncompressed_bytes {
            return Err(Error::io(format!(
                "XLSX sharedStrings.xml exceeds maximum allowed size of {max_uncompressed_bytes} bytes"
            )));
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.local_name().as_ref() == "sst" => break,
            Ok(Event::Eof) => return Ok(()),
            Err(error) => return Err(Error::io(error.to_string())),
            _ => {}
        }
    }

    // Phase 2: Count `<si>` elements and accumulate `<t>` text bytes while mirroring
    // `calamine::xlsx::read_string_with_bufs` nesting so `<sst/>` inside `<si>`/`<t>` cannot
    // prematurely terminate validation.
    let mut si_count = 0usize;
    let mut text_bytes = 0usize;
    let mut si_end_tag: Option<String> = None;
    let mut t_end_tag: Option<String> = None;
    let mut in_rph = false;

    loop {
        buf.clear();
        if reader.buffer_position() > max_uncompressed_bytes {
            return Err(Error::io(format!(
                "XLSX sharedStrings.xml exceeds maximum allowed size of {max_uncompressed_bytes} bytes"
            )));
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::End(e)) if t_end_tag.as_deref() == Some(e.name().as_ref()) => {
                t_end_tag = None;
            }
            Ok(Event::Text(e)) if t_end_tag.is_some() => {
                text_bytes = text_bytes.saturating_add(e.len());
                check_xlsx_shared_strings_budget(si_count, text_bytes, string_budget)?;
            }
            Ok(Event::CData(e)) if t_end_tag.is_some() => {
                text_bytes = text_bytes.saturating_add(e.len());
                check_xlsx_shared_strings_budget(si_count, text_bytes, string_budget)?;
            }
            Ok(Event::GeneralRef(e)) if t_end_tag.is_some() => {
                text_bytes = text_bytes.saturating_add(e.len().max(4));
                check_xlsx_shared_strings_budget(si_count, text_bytes, string_budget)?;
            }
            Ok(Event::Eof) => break,
            Err(error) => return Err(Error::io(error.to_string())),
            _ if t_end_tag.is_some() => {}
            Ok(Event::End(e)) if si_end_tag.as_deref() == Some(e.name().as_ref()) => {
                si_end_tag = None;
                in_rph = false;
            }
            Ok(Event::Start(e)) if si_end_tag.is_some() => {
                if e.local_name().as_ref() == "rPh" {
                    in_rph = true;
                } else if !in_rph && e.local_name().as_ref() == "t" {
                    t_end_tag = Some(e.name().as_ref().to_string());
                }
            }
            Ok(Event::End(e)) if si_end_tag.is_some() && e.local_name().as_ref() == "rPh" => {
                in_rph = false;
            }
            _ if si_end_tag.is_some() => {}
            Ok(Event::Start(e)) if e.local_name().as_ref() == "si" => {
                si_count = si_count.saturating_add(1);
                if si_count > MAX_WORKBOOK_CELLS {
                    return Err(Error::io(format!(
                        "XLSX sharedStrings.xml entry count exceeds maximum allowed limit of {MAX_WORKBOOK_CELLS}"
                    )));
                }
                check_xlsx_shared_strings_budget(si_count, text_bytes, string_budget)?;
                si_end_tag = Some(e.name().as_ref().to_string());
                in_rph = false;
            }
            Ok(Event::End(e)) if e.local_name().as_ref() == "sst" => break,
            _ => {}
        }
    }
    Ok(())
}

fn prevalidate_xlsx_archive<RS: Read + Seek>(
    archive: &mut ZipArchive<RS>,
    zip_entries: &HashMap<Vec<u8>, (usize, u64)>,
    max_uncompressed_bytes: u64,
) -> Result<()> {
    let (xl_path, workbook_name) =
        parse_xlsx_package_rels(archive, zip_entries, max_uncompressed_bytes)?;
    let wb_rels = parse_xlsx_workbook_rels(
        archive,
        zip_entries,
        &xl_path,
        &workbook_name,
        max_uncompressed_bytes,
    )?;

    let mut validated_styles_indices: HashSet<usize> = HashSet::new();
    let default_styles_key = normalize_zip_path_bytes(format!("{xl_path}styles.xml").as_bytes());
    for styles_key in std::iter::once(default_styles_key).chain(wb_rels.styles_keys) {
        if let Some(&(styles_idx, _)) = zip_entries.get(&styles_key)
            && validated_styles_indices.insert(styles_idx)
        {
            prevalidate_xlsx_styles_xml(archive, styles_idx, max_uncompressed_bytes)?;
        }
    }

    let mut validated_shared_strings_indices: HashSet<usize> = HashSet::new();
    let default_shared_strings_key =
        normalize_zip_path_bytes(format!("{xl_path}sharedStrings.xml").as_bytes());
    for sst_key in std::iter::once(default_shared_strings_key).chain(wb_rels.shared_strings_keys) {
        if let Some(&(sst_idx, _)) = zip_entries.get(&sst_key)
            && validated_shared_strings_indices.insert(sst_idx)
        {
            prevalidate_xlsx_shared_strings_xml(archive, sst_idx, max_uncompressed_bytes)?;
        }
    }

    prevalidate_xlsx_workbook_xml(
        archive,
        zip_entries,
        &xl_path,
        &workbook_name,
        &wb_rels.rels,
        max_uncompressed_bytes,
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SpreadsheetKind {
    Xls,
    Xlsx,
    Xlsb,
    Ods,
}

/// Inspects and validates a spreadsheet archive using a single opened [`File`] handle before
/// handing that same handle to `calamine` (eliminating open-by-path TOCTOU).
///
/// Uses `zip::ZipArchive` directly and stream-decompresses every member through a bounded sink to
/// defeat forged Central Directory `uncompressed_size` bombs, prefix bypasses
/// (`archive.offset() > 0`), entry-count bombs, ratio bombs, ODS repeat-count bombs, and XLSB
/// truncated BIFF12 record panics.
fn probe_zip_magic_at(file: &mut File, pos: u64, magic: [u8; 4]) -> Result<bool> {
    file.seek(SeekFrom::Start(pos))?;
    let mut buf = [0u8; 4];
    match file.read_exact(&mut buf) {
        Ok(()) => Ok(buf == magic),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(Error::io(error.to_string())),
    }
}

fn prevalidate_zip64_eocd(
    file: &mut File,
    locator64_offset: u64,
    loc_buf: &[u8; 20],
    max_cd_bytes: u64,
) -> Result<bool> {
    const ZIP64_EOCD_FIXED_SIZE: u64 = 56;
    const ZIP64_EOCD_MIN_RECORD_SIZE: u64 = 44;
    const ZIP64_EOCD_OVERHEAD: u64 = 12;

    let loc_cd_disk = read_u32_le_at(loc_buf, 4).unwrap_or(0);
    let eocd64_offset = read_u64_le_at(loc_buf, 8).unwrap_or(u64::MAX);
    let total_disks = read_u32_le_at(loc_buf, 16).unwrap_or(u32::MAX);
    if total_disks > 1 {
        return Err(Error::io(
            "Invalid ZIP spreadsheet archive: multi-disk ZIP64 archives are not supported",
        ));
    }
    if eocd64_offset >= locator64_offset
        || locator64_offset.saturating_sub(eocd64_offset) < ZIP64_EOCD_FIXED_SIZE
    {
        return Err(Error::io(
            "Invalid ZIP spreadsheet archive: invalid ZIP64 EOCD locator offset",
        ));
    }

    file.seek(SeekFrom::Start(eocd64_offset))?;
    let mut z64_buf = [0u8; 56];
    file.read_exact(&mut z64_buf)?;
    if z64_buf.get(0..4) != Some(b"PK\x06\x06") {
        return Err(Error::io(
            "Invalid ZIP spreadsheet archive: unexpected leading prefix bytes or invalid ZIP64 EOCD offset",
        ));
    }

    let record_size = read_u64_le_at(&z64_buf, 4).unwrap_or(0);
    let disk_number = read_u32_le_at(&z64_buf, 16).unwrap_or(u32::MAX);
    let cd_disk = read_u32_le_at(&z64_buf, 20).unwrap_or(u32::MAX);
    let entries_on_disk = read_u64_le_at(&z64_buf, 24).unwrap_or(u64::MAX);
    let total_entries = read_u64_le_at(&z64_buf, 32).unwrap_or(u64::MAX);
    let cd_size = read_u64_le_at(&z64_buf, 40).unwrap_or(u64::MAX);
    let cd_offset = read_u64_le_at(&z64_buf, 48).unwrap_or(u64::MAX);

    if record_size < ZIP64_EOCD_MIN_RECORD_SIZE
        || eocd64_offset
            .checked_add(ZIP64_EOCD_OVERHEAD)
            .and_then(|v| v.checked_add(record_size))
            != Some(locator64_offset)
    {
        return Err(Error::io(
            "Invalid ZIP spreadsheet archive: inconsistent ZIP64 EOCD record size",
        ));
    }
    if record_size.saturating_sub(ZIP64_EOCD_MIN_RECORD_SIZE) > max_cd_bytes {
        return Err(Error::io(format!(
            "Spreadsheet ZIP64 extensible data sector exceeds maximum allowed limit of {max_cd_bytes} bytes"
        )));
    }
    if disk_number != 0
        || cd_disk != 0
        || cd_disk != loc_cd_disk
        || entries_on_disk != total_entries
    {
        return Err(Error::io(
            "Invalid ZIP spreadsheet archive: multi-disk ZIP64 archives are not supported",
        ));
    }
    if total_entries > u64::try_from(MAX_ZIP_ENTRIES).unwrap_or(u64::MAX) {
        return Err(Error::io(format!(
            "Spreadsheet ZIP archive exceeds maximum entry count of {MAX_ZIP_ENTRIES}"
        )));
    }
    if cd_size > max_cd_bytes {
        return Err(Error::io(format!(
            "Spreadsheet ZIP central directory size ({cd_size} bytes) exceeds maximum allowed limit of {max_cd_bytes} bytes"
        )));
    }
    if cd_offset
        .checked_add(cd_size)
        .is_none_or(|end| end > eocd64_offset)
    {
        return Err(Error::io(
            "Invalid ZIP spreadsheet archive: ZIP64 central directory exceeds EOCD boundary",
        ));
    }

    // `zip`'s `try_candidate` rejects a ZIP64 EOCD (and falls back to earlier EOCDs) unless
    // `eocd64_offset >= total_entries * 46 + cd_offset`, so only treat this candidate as a
    // non-fallback abutting record when `cd_size >= total_entries * 46` holds as well.
    let min_cd_size = total_entries.saturating_mul(46);
    let abuts = cd_offset.checked_add(cd_size) == Some(eocd64_offset)
        && cd_size >= min_cd_size
        && (total_entries == 0 || probe_zip_magic_at(file, cd_offset, *b"PK\x01\x02")?);
    Ok(abuts)
}

fn read_zip64_locator(
    file: &mut File,
    tail: &[u8],
    tail_start: u64,
    locator64_offset: u64,
) -> Result<[u8; 20]> {
    let mut loc_buf = [0u8; 20];
    if locator64_offset >= tail_start {
        let rel = usize::try_from(locator64_offset - tail_start).unwrap_or(usize::MAX);
        if let Some(slice) = tail.get(rel..rel.saturating_add(20)) {
            loc_buf.copy_from_slice(slice);
            return Ok(loc_buf);
        }
    }
    file.seek(SeekFrom::Start(locator64_offset))?;
    file.read_exact(&mut loc_buf)?;
    Ok(loc_buf)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ZipEocdCheck {
    Skip,
    ValidContinue,
    ValidStop,
}

fn check_zip32_eocd_candidate(
    file: &mut File,
    eocd: &[u8],
    eocd_offset: u64,
    max_cd_bytes: u64,
) -> Result<ZipEocdCheck> {
    let disk_num = read_u16_le_at(eocd, 4).unwrap_or(u16::MAX);
    let cd_disk = read_u16_le_at(eocd, 6).unwrap_or(u16::MAX);
    let entries_on_disk = read_u16_le_at(eocd, 8).unwrap_or(u16::MAX);
    let total_entries = read_u16_le_at(eocd, 10).unwrap_or(u16::MAX);
    let cd_size = read_u32_le_at(eocd, 12).unwrap_or(u32::MAX);
    let cd_offset = read_u32_le_at(eocd, 16).unwrap_or(u32::MAX);

    if disk_num != 0 || cd_disk != 0 || entries_on_disk != total_entries {
        return Ok(ZipEocdCheck::Skip);
    }
    if usize::from(total_entries) > MAX_ZIP_ENTRIES {
        return Err(Error::io(format!(
            "Spreadsheet ZIP archive exceeds maximum entry count of {MAX_ZIP_ENTRIES}"
        )));
    }
    let cd_size_u64 = u64::from(cd_size);
    if cd_size_u64 > max_cd_bytes {
        return Err(Error::io(format!(
            "Spreadsheet ZIP central directory size ({cd_size_u64} bytes) exceeds maximum allowed limit of {max_cd_bytes} bytes"
        )));
    }
    let cd_offset_u64 = u64::from(cd_offset);
    if total_entries == 0 {
        return Ok(if cd_offset_u64 <= eocd_offset {
            ZipEocdCheck::ValidStop
        } else {
            ZipEocdCheck::Skip
        });
    }
    if cd_offset_u64 >= eocd_offset {
        return Ok(ZipEocdCheck::Skip);
    }
    // If the central directory abuts this EOCD with a valid CDFH header, `zip` will never
    // fall back past this EOCD candidate, so scanning earlier bytes is unnecessary.
    if let Some(abut_start) = eocd_offset.checked_sub(cd_size_u64)
        && abut_start >= cd_offset_u64
        && probe_zip_magic_at(file, abut_start, *b"PK\x01\x02")?
    {
        return Ok(ZipEocdCheck::ValidStop);
    }
    Ok(ZipEocdCheck::ValidContinue)
}

/// Bounds total ZIP file size and pre-parses ZIP32/ZIP64 End of Central Directory records in
/// reverse order from EOF (matching `zip::ZipArchive::get_metadata`) before `ZipArchive::new`
/// allocates the Central Directory `IndexMap`.
fn prevalidate_zip_central_directory(
    file: &mut File,
    file_len: u64,
    max_uncompressed_bytes: u64,
) -> Result<()> {
    const EOCD_FIXED_SIZE: usize = 22;
    const EOCD_FIXED_SIZE_U64: u64 = 22;
    // Strictly covers `zip::ZipArchive::get_metadata`'s EOCD scan window on 32-bit and 64-bit
    // (`size_of::<Zip32CentralDirectoryEnd>() + size_of::<Magic>() + 65_536 == 65_572` on 64-bit).
    const EOCD_TAIL_MAX: u64 = 65_536 + 128;
    const LOCATOR64_SIZE: u64 = 20;

    let max_zip_file_len = max_uncompressed_bytes
        .saturating_add(MAX_ZIP_OVERHEAD_BYTES)
        .min(
            max_uncompressed_bytes
                .saturating_mul(2)
                .saturating_add(64 * 1024),
        );
    if file_len > max_zip_file_len {
        return Err(Error::io(format!(
            "Spreadsheet ZIP file size ({file_len} bytes) exceeds maximum allowed limit of {max_zip_file_len} bytes"
        )));
    }
    if file_len < EOCD_FIXED_SIZE_U64 {
        return Err(Error::io(
            "Invalid ZIP spreadsheet archive: file is smaller than minimum EOCD record size",
        ));
    }

    let max_cd_bytes = max_uncompressed_bytes.min(MAX_ZIP_CENTRAL_DIR_BYTES);
    let tail_len = usize::try_from(file_len.min(EOCD_TAIL_MAX)).unwrap_or(65_536 + 128);
    let tail_start = file_len.saturating_sub(u64::try_from(tail_len).unwrap_or(0));
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;

    let last_start = tail_len.saturating_sub(EOCD_FIXED_SIZE);
    let mut found_valid_eocd = false;
    for i in (0..=last_start).rev() {
        let Some(eocd) = tail.get(i..i + EOCD_FIXED_SIZE) else {
            continue;
        };
        if eocd.get(0..4) != Some(b"PK\x05\x06") {
            continue;
        }
        let eocd_offset = tail_start.saturating_add(u64::try_from(i).unwrap_or(0));
        let total_entries = read_u16_le_at(eocd, 10).unwrap_or(u16::MAX);
        let cd_size = read_u32_le_at(eocd, 12).unwrap_or(u32::MAX);
        let cd_offset = read_u32_le_at(eocd, 16).unwrap_or(u32::MAX);
        let comment_len = read_u16_le_at(eocd, 20).unwrap_or(u16::MAX);

        if eocd_offset
            .saturating_add(EOCD_FIXED_SIZE_U64)
            .saturating_add(u64::from(comment_len))
            > file_len
        {
            continue;
        }

        let may_be_zip64 =
            total_entries == u16::MAX || cd_size == u32::MAX || cd_offset == u32::MAX;
        if may_be_zip64 && eocd_offset >= LOCATOR64_SIZE {
            let locator64_offset = eocd_offset - LOCATOR64_SIZE;
            let loc_buf = read_zip64_locator(file, &tail, tail_start, locator64_offset)?;
            if loc_buf.get(0..4) == Some(b"PK\x06\x07") {
                if prevalidate_zip64_eocd(file, locator64_offset, &loc_buf, max_cd_bytes)? {
                    return Ok(());
                }
                found_valid_eocd = true;
                continue;
            }
        }

        match check_zip32_eocd_candidate(file, eocd, eocd_offset, max_cd_bytes)? {
            ZipEocdCheck::Skip => {}
            ZipEocdCheck::ValidContinue => found_valid_eocd = true,
            ZipEocdCheck::ValidStop => return Ok(()),
        }
    }

    if !found_valid_eocd {
        return Err(Error::io(
            "Invalid ZIP spreadsheet archive: could not find valid EOCD record",
        ));
    }

    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "prevalidates OLE2/CFB and ZIP spreadsheet archives with streaming decompression byte and ratio budgets"
)]
fn validate_spreadsheet_archive(
    path: &Path,
    max_uncompressed_bytes: u64,
) -> Result<(File, SpreadsheetKind)> {
    let mut file = open_regular_file(path)?;
    let file_len = file.metadata()?.len();
    if file_len >= 8 {
        let mut magic = [0u8; 8];
        file.read_exact(&mut magic)?;
        if magic == OLE2_MAGIC {
            if file_len > max_uncompressed_bytes {
                return Err(Error::io(format!(
                    "Spreadsheet file size ({file_len} bytes) exceeds maximum allowed limit of {max_uncompressed_bytes} bytes"
                )));
            }
            prevalidate_xls_sst_strings(&mut file, file_len, max_uncompressed_bytes)?;
            file.seek(SeekFrom::Start(0))?;
            return Ok((file, SpreadsheetKind::Xls));
        }
    }

    prevalidate_zip_central_directory(&mut file, file_len, max_uncompressed_bytes)?;
    file.seek(SeekFrom::Start(0))?;
    let mut archive = ZipArchive::new(file)
        .map_err(|error| Error::io(format!("Invalid ZIP spreadsheet archive: {error}")))?;
    if archive.offset() != 0 {
        return Err(Error::io(
            "Invalid ZIP spreadsheet archive: unexpected leading prefix bytes before ZIP header"
                .to_string(),
        ));
    }

    let entry_count = archive.len();
    if entry_count > MAX_ZIP_ENTRIES {
        return Err(Error::io(format!(
            "Spreadsheet ZIP archive exceeds maximum entry count of {MAX_ZIP_ENTRIES}"
        )));
    }

    let mut total_uncompressed: u64 = 0;
    let mut ods_content_indices: Vec<usize> = Vec::new();
    let mut has_xlsb_workbook = false;
    let mut xlsx_zip_entries: HashMap<Vec<u8>, (usize, u64)> = HashMap::with_capacity(entry_count);
    let mut sink = [0u8; 8192];
    for idx in 0..entry_count {
        let (comp_size, declared_uncomp, is_ods_content, is_xlsb_workbook, cache_key) = {
            let raw_entry = archive
                .by_index_raw(idx)
                .map_err(|error| Error::io(format!("Invalid ZIP spreadsheet entry: {error}")))?;
            let raw_name = raw_entry.name_raw();
            let cache_key = normalize_zip_path_bytes(raw_name);
            (
                raw_entry.compressed_size(),
                raw_entry.size(),
                raw_name == b"content.xml",
                strip_leading_zip_slashes(&cache_key) == b"xl/workbook.bin",
                cache_key,
            )
        };
        if is_ods_content {
            ods_content_indices.push(idx);
        }
        if is_xlsb_workbook {
            has_xlsb_workbook = true;
        }
        if declared_uncomp >= MIN_RATIO_CHECK_BYTES
            && (comp_size == 0 || declared_uncomp / comp_size > MAX_ZIP_COMPRESSION_RATIO)
        {
            return Err(Error::io(format!(
                "Spreadsheet ZIP entry exceeds maximum compression ratio of {MAX_ZIP_COMPRESSION_RATIO}x"
            )));
        }
        if total_uncompressed.saturating_add(declared_uncomp) > max_uncompressed_bytes {
            return Err(Error::io(format!(
                "Spreadsheet uncompressed size exceeds maximum allowed limit of {max_uncompressed_bytes} bytes"
            )));
        }

        // Stream-decompress the actual member payload so a forged Central Directory
        // `uncompressed_size` cannot bypass ratio or cumulative byte limits.
        let mut entry = archive
            .by_index(idx)
            .map_err(|error| Error::io(format!("Invalid ZIP spreadsheet entry: {error}")))?;
        let mut entry_actual: u64 = 0;
        loop {
            let n = entry
                .read(&mut sink)
                .map_err(|error| Error::io(format!("Corrupt ZIP spreadsheet entry: {error}")))?;
            if n == 0 {
                break;
            }
            let n_u64 = u64::try_from(n).unwrap_or(u64::MAX);
            entry_actual = entry_actual.saturating_add(n_u64);
            total_uncompressed = total_uncompressed.saturating_add(n_u64);
            if total_uncompressed > max_uncompressed_bytes {
                return Err(Error::io(format!(
                    "Spreadsheet actual decompressed size exceeds maximum allowed limit of {max_uncompressed_bytes} bytes"
                )));
            }
            if entry_actual >= MIN_RATIO_CHECK_BYTES
                && (comp_size == 0 || entry_actual / comp_size > MAX_ZIP_COMPRESSION_RATIO)
            {
                return Err(Error::io(format!(
                    "Spreadsheet ZIP entry actual compression ratio exceeds maximum allowed ratio of {MAX_ZIP_COMPRESSION_RATIO}x"
                )));
            }
        }
        xlsx_zip_entries.insert(cache_key, (idx, entry_actual));
    }

    let kind = if !ods_content_indices.is_empty() {
        for idx in ods_content_indices {
            prevalidate_ods_content_xml_entry(&mut archive, idx, max_uncompressed_bytes)?;
        }
        SpreadsheetKind::Ods
    } else if has_xlsb_workbook {
        prevalidate_xlsb_archive(&mut archive, &xlsx_zip_entries, max_uncompressed_bytes)?;
        SpreadsheetKind::Xlsb
    } else {
        prevalidate_xlsx_archive(&mut archive, &xlsx_zip_entries, max_uncompressed_bytes)?;
        SpreadsheetKind::Xlsx
    };

    let mut file = archive.into_inner();
    file.seek(SeekFrom::Start(0))?;
    Ok((file, kind))
}

const fn cell_string_bytes(value: &Data) -> usize {
    match value {
        Data::String(s)
        | Data::DateTimeIso(s)
        | Data::DurationIso(s)
        | Data::Error(CellErrorType::Other(s)) => s.len(),
        _ => 0,
    }
}

fn charge_string_bytes(
    remaining_string_bytes: &mut usize,
    value: &Data,
    sheet_name: &str,
) -> Result<()> {
    let bytes = cell_string_bytes(value);
    if bytes > *remaining_string_bytes {
        return Err(Error::io(format!(
            "Spreadsheet worksheet '{sheet_name}' cumulative string data exceeds maximum allowed limit of {MAX_WORKBOOK_STRING_BYTES} bytes"
        )));
    }
    *remaining_string_bytes = remaining_string_bytes.saturating_sub(bytes);
    Ok(())
}

fn read_xlsx_sheet_bounded<RS: Read + Seek>(
    xlsx: &mut Xlsx<RS>,
    sheet_name: &str,
    remaining_cells: usize,
    remaining_string_bytes: &mut usize,
) -> Result<(Range<Data>, usize)> {
    let mut reader = match xlsx.worksheet_cells_reader(sheet_name) {
        Ok(reader) => reader,
        Err(XlsxError::NotAWorksheet(_)) => return Ok((Range::empty(), 0)),
        Err(error) => return Err(Error::io(error.to_string())),
    };

    let mut cells: Vec<((u32, u32), Data)> = Vec::new();
    let mut bounds: Option<(u32, u32, u32, u32)> = None;

    while let Some(cell) = reader
        .next_cell()
        .map_err(|error| Error::io(error.to_string()))?
    {
        let value = Data::from(cell.get_value().clone());
        if matches!(value, Data::Empty) {
            continue;
        }
        if cells.len() >= remaining_cells {
            return Err(Error::io(format!(
                "Spreadsheet worksheet '{sheet_name}' cell count exceeds maximum allowed limit of {MAX_WORKBOOK_CELLS} cells"
            )));
        }
        charge_string_bytes(remaining_string_bytes, &value, sheet_name)?;
        let (row, col) = cell.get_position();
        let (min_r, min_c, max_r, max_c) = match bounds {
            Some((mr, mc, xr, xc)) => (mr.min(row), mc.min(col), xr.max(row), xc.max(col)),
            None => (row, col, row, col),
        };
        let height = usize::try_from(max_r.saturating_sub(min_r))
            .unwrap_or(usize::MAX)
            .saturating_add(1);
        let width = usize::try_from(max_c.saturating_sub(min_c))
            .unwrap_or(usize::MAX)
            .saturating_add(1);
        let dense_cells = height.saturating_mul(width);
        if dense_cells > remaining_cells {
            return Err(Error::io(format!(
                "Spreadsheet worksheet '{sheet_name}' cell span ({dense_cells} cells) exceeds maximum allowed limit of {MAX_WORKBOOK_CELLS} cells"
            )));
        }
        bounds = Some((min_r, min_c, max_r, max_c));
        cells.push(((row, col), value));
    }

    let Some((min_r, min_c, max_r, max_c)) = bounds else {
        return Ok((Range::empty(), 0));
    };

    let height = usize::try_from(max_r - min_r).unwrap_or(0) + 1;
    let width = usize::try_from(max_c - min_c).unwrap_or(0) + 1;
    let parsed_count = cells.len();
    let mut range = Range::new((min_r, min_c), (max_r, max_c));
    for (pos, value) in cells {
        range.set_value(pos, value);
    }
    Ok((range, height.saturating_mul(width).max(parsed_count)))
}

fn read_xlsb_sheet_bounded<RS: Read + Seek>(
    xlsb: &mut Xlsb<RS>,
    sheet_name: &str,
    remaining_cells: usize,
    remaining_string_bytes: &mut usize,
) -> Result<(Range<Data>, usize)> {
    if xlsb
        .sheets_metadata()
        .iter()
        .find(|sheet| sheet.name == sheet_name)
        .is_some_and(|sheet| sheet.typ != SheetType::WorkSheet)
    {
        return Ok((Range::empty(), 0));
    }

    let mut reader = xlsb
        .worksheet_cells_reader(sheet_name)
        .map_err(|error| Error::io(error.to_string()))?;

    let mut cells: Vec<((u32, u32), Data)> = Vec::new();
    let mut bounds: Option<(u32, u32, u32, u32)> = None;

    while let Some(cell) = reader
        .next_cell()
        .map_err(|error| Error::io(error.to_string()))?
    {
        let value = Data::from(cell.get_value().clone());
        if matches!(value, Data::Empty) {
            continue;
        }
        if cells.len() >= remaining_cells {
            return Err(Error::io(format!(
                "Spreadsheet worksheet '{sheet_name}' cell count exceeds maximum allowed limit of {MAX_WORKBOOK_CELLS} cells"
            )));
        }
        charge_string_bytes(remaining_string_bytes, &value, sheet_name)?;
        let (row, col) = cell.get_position();
        let (min_r, min_c, max_r, max_c) = match bounds {
            Some((mr, mc, xr, xc)) => (mr.min(row), mc.min(col), xr.max(row), xc.max(col)),
            None => (row, col, row, col),
        };
        let height = usize::try_from(max_r.saturating_sub(min_r))
            .unwrap_or(usize::MAX)
            .saturating_add(1);
        let width = usize::try_from(max_c.saturating_sub(min_c))
            .unwrap_or(usize::MAX)
            .saturating_add(1);
        let dense_cells = height.saturating_mul(width);
        if dense_cells > remaining_cells {
            return Err(Error::io(format!(
                "Spreadsheet worksheet '{sheet_name}' cell span ({dense_cells} cells) exceeds maximum allowed limit of {MAX_WORKBOOK_CELLS} cells"
            )));
        }
        bounds = Some((min_r, min_c, max_r, max_c));
        cells.push(((row, col), value));
    }

    let Some((min_r, min_c, max_r, max_c)) = bounds else {
        return Ok((Range::empty(), 0));
    };

    let height = usize::try_from(max_r - min_r).unwrap_or(0) + 1;
    let width = usize::try_from(max_c - min_c).unwrap_or(0) + 1;
    let parsed_count = cells.len();
    let mut range = Range::new((min_r, min_c), (max_r, max_c));
    for (pos, value) in cells {
        range.set_value(pos, value);
    }
    Ok((range, height.saturating_mul(width).max(parsed_count)))
}

fn unique_table_name(base: &str, seen: &mut HashSet<String>) -> String {
    if seen.insert(base.to_string()) {
        return base.to_string();
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}_{suffix}");
        if seen.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn load_workbook_tables(
    file_name: &str,
    base_table_name: &str,
    has_header: bool,
    skip_rows: usize,
    skip_rows_after_header: usize,
    max_uncompressed_bytes: u64,
) -> Result<Vec<(String, DataFrame)>> {
    let (file, kind) = validate_spreadsheet_archive(Path::new(file_name), max_uncompressed_bytes)?;

    let mut sheets = match kind {
        SpreadsheetKind::Xls => {
            let mut opts = XlsOptions::default();
            opts.max_cells = MAX_WORKBOOK_CELLS;
            let xls = Xls::new_with_options(BufReader::new(file), opts).map_err(Error::io_from)?;
            Sheets::Xls(xls)
        }
        SpreadsheetKind::Xlsx => {
            let xlsx = Xlsx::new(BufReader::new(file)).map_err(Error::io_from)?;
            Sheets::Xlsx(xlsx)
        }
        SpreadsheetKind::Xlsb => {
            let xlsb = Xlsb::new(BufReader::new(file)).map_err(Error::io_from)?;
            Sheets::Xlsb(xlsb)
        }
        SpreadsheetKind::Ods => {
            let ods = Ods::new(BufReader::new(file)).map_err(Error::io_from)?;
            Sheets::Ods(ods)
        }
    };

    let sheet_names = sheets.sheet_names();
    let mut seen_sheet_names: HashSet<&str> = HashSet::with_capacity(sheet_names.len());
    for sheet_name in &sheet_names {
        if !seen_sheet_names.insert(sheet_name.as_str()) {
            return Err(Error::io(format!(
                "Spreadsheet workbook contains duplicate sheet name '{sheet_name}'"
            )));
        }
    }
    let multi_sheet = sheet_names.len() > 1;
    let mut tables = Vec::with_capacity(sheet_names.len());
    let mut seen_table_names: HashSet<String> = HashSet::with_capacity(sheet_names.len());
    let mut remaining_cells = MAX_WORKBOOK_CELLS;
    let mut remaining_string_bytes = MAX_WORKBOOK_STRING_BYTES;

    for sheet_name in &sheet_names {
        let (range, used_cells) = match &mut sheets {
            Sheets::Xlsx(xlsx) => read_xlsx_sheet_bounded(
                xlsx,
                sheet_name,
                remaining_cells,
                &mut remaining_string_bytes,
            )?,
            Sheets::Xlsb(xlsb) => read_xlsb_sheet_bounded(
                xlsb,
                sheet_name,
                remaining_cells,
                &mut remaining_string_bytes,
            )?,
            other => {
                let range = other.worksheet_range(sheet_name).map_err(Error::io_from)?;
                let (h, w) = range.get_size();
                let cells = h.saturating_mul(w);
                if cells > remaining_cells {
                    return Err(Error::io(format!(
                        "Spreadsheet worksheet '{sheet_name}' cell span ({cells} cells) exceeds maximum allowed limit of {MAX_WORKBOOK_CELLS} cells"
                    )));
                }
                for row in range.rows() {
                    for cell in row {
                        charge_string_bytes(&mut remaining_string_bytes, cell, sheet_name)?;
                    }
                }
                (range, cells)
            }
        };
        remaining_cells = remaining_cells.saturating_sub(used_cells);

        if range.is_empty() && multi_sheet {
            continue;
        }
        let data_frame = range_to_dataframe(&range, has_header, skip_rows, skip_rows_after_header)?;

        let raw_table_name = if multi_sheet {
            let sheet_table_suffix: String = sheet_name
                .chars()
                .map(|character| {
                    if character.is_alphanumeric() {
                        character
                    } else {
                        '_'
                    }
                })
                .collect();
            format!("{base_table_name}__{sheet_table_suffix}")
        } else {
            base_table_name.to_string()
        };
        let table_name = unique_table_name(&raw_table_name, &mut seen_table_names);
        tables.push((table_name, data_frame));
    }

    if tables.is_empty() {
        tables.push((base_table_name.to_string(), DataFrame::empty()));
    }

    Ok(tables)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InferredColumnType {
    Empty,
    Bool,
    Int,
    Float,
    String,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "i64::MIN (-2^63) is exactly representable in f64"
)]
const MIN_I64_F64: f64 = i64::MIN as f64;
const MAX_I64_EXCLUSIVE_F64: f64 = -MIN_I64_F64;

fn is_exact_i64(float: f64) -> bool {
    float.is_finite()
        && float.fract() == 0.0
        && (MIN_I64_F64..MAX_I64_EXCLUSIVE_F64).contains(&float)
}

impl InferredColumnType {
    fn observe(self, cell: &Data) -> Self {
        match cell {
            Data::Empty => self,
            Data::Bool(_) => match self {
                Self::Empty | Self::Bool => Self::Bool,
                Self::Int | Self::Float | Self::String => Self::String,
            },
            Data::Int(_) => match self {
                Self::Empty | Self::Int => Self::Int,
                Self::Float => Self::Float,
                Self::Bool | Self::String => Self::String,
            },
            Data::Float(float) => {
                if is_exact_i64(*float) {
                    match self {
                        Self::Empty | Self::Int => Self::Int,
                        Self::Float => Self::Float,
                        Self::Bool | Self::String => Self::String,
                    }
                } else {
                    match self {
                        Self::Empty | Self::Int | Self::Float => Self::Float,
                        Self::Bool | Self::String => Self::String,
                    }
                }
            }
            _ => Self::String,
        }
    }
}

fn range_to_dataframe(
    range: &Range<Data>,
    has_header: bool,
    skip_rows: usize,
    skip_rows_after_header: usize,
) -> Result<DataFrame> {
    let width = range.width();
    let mut header_iter = range.rows().skip(skip_rows);
    let headers: Vec<String> = if has_header {
        let header_row = header_iter
            .next()
            .ok_or_else(|| Error::conversion("No header row found".to_string()))?;
        let mut seen_headers: HashSet<String> = HashSet::with_capacity(header_row.len());
        header_row
            .iter()
            .enumerate()
            .map(|(idx, cell)| {
                let raw = cell.to_string();
                let base = if raw.trim().is_empty() {
                    column_name(idx)
                } else {
                    raw
                };
                unique_table_name(&base, &mut seen_headers)
            })
            .collect()
    } else {
        (0..width).map(column_name).collect()
    };

    if headers.is_empty() {
        return Ok(DataFrame::empty());
    }

    let data_start = skip_rows
        .saturating_add(usize::from(has_header))
        .saturating_add(skip_rows_after_header);
    let col_count = headers.len();

    // Pass 1: infer each column's tightest compatible type and count actual yielded rows so ODS
    // sheets with `table:number-rows-repeated="0"` or capped row counts never mismatch lengths.
    let mut inferred = vec![InferredColumnType::Empty; col_count];
    let mut row_count = 0usize;
    for row in range.rows().skip(data_start) {
        row_count = row_count.saturating_add(1);
        for (col_type, cell) in inferred.iter_mut().zip(row) {
            *col_type = col_type.observe(cell);
        }
    }

    // Pass 2: build typed Polars columns directly without any JSON round-trip.
    let mut columns = Vec::with_capacity(col_count);
    for (col_idx, (header, col_type)) in headers.into_iter().zip(inferred).enumerate() {
        let name = PlSmallStr::from(header);
        let series = build_column_series(name, col_type, col_idx, data_start, row_count, range);
        columns.push(Column::from(series));
    }

    DataFrame::new_infer_height(columns).map_err(Error::io_from)
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "whole-number spreadsheet float cells within i64 bounds are converted to i64"
)]
#[expect(
    clippy::cast_precision_loss,
    reason = "integer spreadsheet cells in mixed int/float columns are promoted to f64"
)]
fn build_column_series(
    name: PlSmallStr,
    col_type: InferredColumnType,
    col_idx: usize,
    data_start: usize,
    row_count: usize,
    range: &Range<Data>,
) -> Series {
    match col_type {
        InferredColumnType::Empty => Series::new_null(name, row_count),
        InferredColumnType::Bool => {
            let mut builder = BooleanChunkedBuilder::new(name, row_count);
            for row in range.rows().skip(data_start) {
                match row.get(col_idx) {
                    Some(Data::Bool(value)) => builder.append_value(*value),
                    _ => builder.append_null(),
                }
            }
            builder.finish().into_series()
        }
        InferredColumnType::Int => {
            let mut builder = PrimitiveChunkedBuilder::<Int64Type>::new(name, row_count);
            for row in range.rows().skip(data_start) {
                match row.get(col_idx) {
                    Some(Data::Int(value)) => builder.append_value(*value),
                    Some(Data::Float(value)) => builder.append_value(*value as i64),
                    _ => builder.append_null(),
                }
            }
            builder.finish().into_series()
        }
        InferredColumnType::Float => {
            let mut builder = PrimitiveChunkedBuilder::<Float64Type>::new(name, row_count);
            for row in range.rows().skip(data_start) {
                match row.get(col_idx) {
                    Some(Data::Float(value)) => builder.append_value(*value),
                    Some(Data::Int(value)) => builder.append_value(*value as f64),
                    _ => builder.append_null(),
                }
            }
            builder.finish().into_series()
        }
        InferredColumnType::String => {
            let mut builder = StringChunkedBuilder::new(name, row_count);
            for row in range.rows().skip(data_start) {
                match row.get(col_idx) {
                    None | Some(Data::Empty) => builder.append_null(),
                    Some(Data::String(value)) => builder.append_value(value.as_str()),
                    Some(Data::Bool(value)) => {
                        builder.append_value(if *value { "true" } else { "false" });
                    }
                    Some(Data::Float(value)) if is_exact_i64(*value) => {
                        builder.append_value((*value as i64).to_string());
                    }
                    Some(other) => builder.append_value(other.to_string()),
                }
            }
            builder.finish().into_series()
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "column % 26 is always in 0..26 and fits in u8"
)]
/// Generate column names the same as Spreadsheets, A-Z, AA-AZ, BA-BZ, etc.
fn column_name(mut column: usize) -> String {
    let mut name = String::new();
    column += 1;
    while column > 0 {
        column -= 1;
        let value = (column % 26) as u8;
        name.insert(0, char::from(b'A' + value));
        column /= 26;
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;
    use calamine::{ExcelDateTime, ExcelDateTimeType};
    use polars::datatypes::DataType;
    use rsql_driver::{ConnectionExt, QueryResultExt, Value};
    use rsql_driver_test_utils::dataset_url;

    fn excel_file_url(path: &Path) -> String {
        Url::from_file_path(path)
            .expect("valid file path")
            .as_str()
            .replacen("file://", "excel://", 1)
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn push_u16_le(buf: &mut Vec<u8>, value: u16) {
        buf.push(u8::try_from(value & 0xFF).expect("low byte"));
        buf.push(u8::try_from(value >> 8).expect("high byte"));
    }

    fn push_u32_le(buf: &mut Vec<u8>, value: u32) {
        buf.push(u8::try_from(value & 0xFF).expect("byte 0"));
        buf.push(u8::try_from((value >> 8) & 0xFF).expect("byte 1"));
        buf.push(u8::try_from((value >> 16) & 0xFF).expect("byte 2"));
        buf.push(u8::try_from(value >> 24).expect("byte 3"));
    }

    fn build_uncompressed_zip_raw(entries: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central_dir = Vec::new();
        for &(name, data) in entries {
            let offset = u32::try_from(out.len()).expect("offset fits u32");
            let crc = crc32(data);
            let size = u32::try_from(data.len()).expect("size fits u32");
            let name_len = u16::try_from(name.len()).expect("name len fits u16");

            push_u32_le(&mut out, 0x0403_4b50);
            push_u16_le(&mut out, 20);
            push_u16_le(&mut out, 0);
            push_u16_le(&mut out, 0);
            push_u16_le(&mut out, 0);
            push_u16_le(&mut out, 0);
            push_u32_le(&mut out, crc);
            push_u32_le(&mut out, size);
            push_u32_le(&mut out, size);
            push_u16_le(&mut out, name_len);
            push_u16_le(&mut out, 0);
            out.extend_from_slice(name);
            out.extend_from_slice(data);

            push_u32_le(&mut central_dir, 0x0201_4b50);
            push_u16_le(&mut central_dir, 20);
            push_u16_le(&mut central_dir, 20);
            push_u16_le(&mut central_dir, 0);
            push_u16_le(&mut central_dir, 0);
            push_u16_le(&mut central_dir, 0);
            push_u16_le(&mut central_dir, 0);
            push_u32_le(&mut central_dir, crc);
            push_u32_le(&mut central_dir, size);
            push_u32_le(&mut central_dir, size);
            push_u16_le(&mut central_dir, name_len);
            push_u16_le(&mut central_dir, 0);
            push_u16_le(&mut central_dir, 0);
            push_u16_le(&mut central_dir, 0);
            push_u16_le(&mut central_dir, 0);
            push_u32_le(&mut central_dir, 0);
            push_u32_le(&mut central_dir, offset);
            central_dir.extend_from_slice(name);
        }
        let cd_offset = u32::try_from(out.len()).expect("cd offset fits u32");
        let cd_size = u32::try_from(central_dir.len()).expect("cd size fits u32");
        let count = u16::try_from(entries.len()).expect("count fits u16");
        out.extend_from_slice(&central_dir);
        push_u32_le(&mut out, 0x0605_4b50);
        push_u16_le(&mut out, 0);
        push_u16_le(&mut out, 0);
        push_u16_le(&mut out, count);
        push_u16_le(&mut out, count);
        push_u32_le(&mut out, cd_size);
        push_u32_le(&mut out, cd_offset);
        push_u16_le(&mut out, 0);
        out
    }

    fn build_uncompressed_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let raw_entries: Vec<(&[u8], &[u8])> = entries
            .iter()
            .map(|&(name, data)| (name.as_bytes(), data))
            .collect();
        build_uncompressed_zip_raw(&raw_entries)
    }

    fn write_multi_sheet_xlsx(path: &Path) {
        let content_types = r#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#;
        let rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
        let workbook = r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="Sheet 1" sheetId="1" r:id="rId1"/>
    <sheet name="Data-2" sheetId="2" r:id="rId2"/>
  </sheets>
</workbook>"#;
        let wb_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
</Relationships>"#;
        let sheet1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>id</t></is></c></row>
    <row r="2"><c r="A2"><v>10</v></c></row>
  </sheetData>
</worksheet>"#;
        let sheet2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>val</t></is></c></row>
    <row r="2"><c r="A2"><v>20</v></c></row>
  </sheetData>
</worksheet>"#;
        let bytes = build_uncompressed_zip(&[
            ("[Content_Types].xml", content_types.as_bytes()),
            ("_rels/.rels", rels.as_bytes()),
            ("xl/workbook.xml", workbook.as_bytes()),
            ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
            ("xl/worksheets/sheet1.xml", sheet1.as_bytes()),
            ("xl/worksheets/sheet2.xml", sheet2.as_bytes()),
        ]);
        std::fs::write(path, bytes).expect("write xlsx");
    }

    #[test]
    fn test_driver_metadata_and_file_type() {
        let driver = Driver;
        let plain_text = FileType::from_bytes(b"hello world");
        assert_eq!(TypedDriver::identifier(&driver), "excel");
        assert_eq!(rsql_driver::Driver::identifier(&driver), "excel");
        let xlsx_types = FileType::from_media_type(
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        );
        assert_ne!(xlsx_types.len(), 0);
        assert!(
            xlsx_types
                .iter()
                .any(|ft| TypedDriver::supports_file_type(&driver, ft))
        );
        assert!(!TypedDriver::supports_file_type(&driver, plain_text));
        assert!(!rsql_driver::Driver::supports_file_type(
            &driver, plain_text
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_connect_single_and_multi_sheet_and_params() {
        let base_url = dataset_url("excel", "users.xlsx");
        let driver = Driver;

        let url_with_params = format!(
            "{base_url}?has_header=true&skip_rows=0&skip_rows_after_header=0&infer_schema_length=50"
        );
        let mut conn = rsql_driver::Driver::connect(&driver, &url_with_params)
            .await
            .expect("connect");
        assert!(conn.url().contains("infer_schema_length=50"));
        let mut res = conn
            .query("SELECT id, name FROM users ORDER BY id", ())
            .await
            .expect("query");
        let row = res
            .next()
            .await
            .expect("row")
            .expect("some")
            .to_owned_values()
            .expect("owned");
        assert_eq!(
            row,
            vec![Value::I64(1), Value::String("John Doe".to_string())]
        );
        drop(res);
        conn.close().await.expect("close");

        let url_no_header = format!(
            "{base_url}?has_header=false&infer_schema_length=0&skip_rows=1&skip_rows_after_header=0"
        );
        let mut conn2 = rsql_driver::Driver::connect(&driver, &url_no_header)
            .await
            .expect("no header");
        assert!(conn2.url().contains("has_header=false"));
        let mut res2 = conn2.query("SELECT A, B FROM users", ()).await.expect("q2");
        assert!(res2.next().await.expect("r1").is_some());
        drop(res2);
        conn2.close().await.expect("close2");

        let tmp = std::env::temp_dir().join(format!("rsql_multi_{}.xlsx", std::process::id()));
        write_multi_sheet_xlsx(&tmp);
        let multi_url = excel_file_url(&tmp);
        let mut mconn = rsql_driver::Driver::connect(&driver, &multi_url)
            .await
            .expect("multi connect");
        let stem = tmp.file_stem().expect("stem").to_string_lossy();
        let mut r1 = mconn
            .query(&format!("SELECT id FROM {stem}__Sheet_1"), ())
            .await
            .expect("sheet1");
        assert_eq!(
            r1.next()
                .await
                .expect("s1")
                .expect("row")
                .to_owned_values()
                .expect("vals"),
            vec![Value::I64(10)]
        );
        drop(r1);
        let mut r2 = mconn
            .query(&format!("SELECT val FROM {stem}__Data_2"), ())
            .await
            .expect("sheet2");
        assert_eq!(
            r2.next()
                .await
                .expect("s2")
                .expect("row")
                .to_owned_values()
                .expect("vals"),
            vec![Value::I64(20)]
        );
        drop(r2);
        mconn.close().await.expect("close multi");
        drop(std::fs::remove_file(&tmp));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_connect_errors() {
        let base_url = dataset_url("excel", "users.xlsx");
        let driver = Driver;
        assert!(
            rsql_driver::Driver::connect(&driver, "not a url")
                .await
                .is_err()
        );
        assert!(
            rsql_driver::Driver::connect(&driver, &format!("{base_url}?skip_rows=abc"))
                .await
                .is_err()
        );
        assert!(
            rsql_driver::Driver::connect(
                &driver,
                &format!("{base_url}?skip_rows_after_header=xyz")
            )
            .await
            .is_err()
        );
        assert!(
            rsql_driver::Driver::connect(&driver, &format!("{base_url}?infer_schema_length=bad"))
                .await
                .is_err()
        );
        assert!(
            rsql_driver::Driver::connect(&driver, "excel:///nonexistent/path/missing.xlsx")
                .await
                .is_err()
        );
    }

    #[test]
    fn test_is_exact_i64_and_column_name() {
        assert!(is_exact_i64(0.0));
        assert!(is_exact_i64(42.0));
        assert!(is_exact_i64(-100.0));
        assert!(is_exact_i64(MIN_I64_F64));
        assert!(!is_exact_i64(MAX_I64_EXCLUSIVE_F64));
        assert!(!is_exact_i64(1.5));
        assert!(!is_exact_i64(f64::NAN));
        assert!(!is_exact_i64(f64::INFINITY));
        assert!(!is_exact_i64(f64::NEG_INFINITY));
        assert!(!is_exact_i64(1e20));

        assert_eq!(column_name(0), "A");
        assert_eq!(column_name(25), "Z");
        assert_eq!(column_name(26), "AA");
        assert_eq!(column_name(27), "AB");
        assert_eq!(column_name(51), "AZ");
        assert_eq!(column_name(52), "BA");
        assert_eq!(column_name(701), "ZZ");
        assert_eq!(column_name(702), "AAA");
    }

    #[test]
    fn test_inferred_column_type_observe_matrix() {
        use InferredColumnType as T;
        let cases = [
            (T::Empty, Data::Empty, T::Empty),
            (T::Int, Data::Empty, T::Int),
            (T::Empty, Data::Bool(true), T::Bool),
            (T::Bool, Data::Bool(false), T::Bool),
            (T::Int, Data::Bool(true), T::String),
            (T::Float, Data::Bool(true), T::String),
            (T::String, Data::Bool(true), T::String),
            (T::Empty, Data::Int(1), T::Int),
            (T::Int, Data::Int(2), T::Int),
            (T::Float, Data::Int(3), T::Float),
            (T::Bool, Data::Int(4), T::String),
            (T::String, Data::Int(5), T::String),
            (T::Empty, Data::Float(10.0), T::Int),
            (T::Int, Data::Float(20.0), T::Int),
            (T::Float, Data::Float(30.0), T::Float),
            (T::Bool, Data::Float(40.0), T::String),
            (T::String, Data::Float(50.0), T::String),
            (T::Empty, Data::Float(1.5), T::Float),
            (T::Int, Data::Float(1.5), T::Float),
            (T::Float, Data::Float(2.5), T::Float),
            (T::Bool, Data::Float(1.5), T::String),
            (T::String, Data::Float(1.5), T::String),
            (T::Empty, Data::String("hi".to_string()), T::String),
            (
                T::Int,
                Data::DateTime(ExcelDateTime::new(
                    45_000.0,
                    ExcelDateTimeType::DateTime,
                    false,
                )),
                T::String,
            ),
            (T::Float, Data::Error(CellErrorType::NA), T::String),
        ];
        for (initial, cell, expected) in cases {
            assert_eq!(initial.observe(&cell), expected);
        }
    }

    #[test]
    fn test_range_to_dataframe_all_types_and_edge_cases() {
        let empty_range: Range<Data> = Range::empty();
        assert!(range_to_dataframe(&empty_range, true, 0, 0).is_err());
        let empty_df = range_to_dataframe(&empty_range, false, 0, 0).expect("empty df");
        assert_eq!(empty_df.width(), 0);

        let mut range: Range<Data> = Range::new((0, 0), (6, 4));
        // Row 0: headers
        range.set_value((0, 0), Data::String("empty_col".to_string()));
        range.set_value((0, 1), Data::String("bool_col".to_string()));
        range.set_value((0, 2), Data::String("int_col".to_string()));
        range.set_value((0, 3), Data::String("float_col".to_string()));
        range.set_value((0, 4), Data::String("str_col".to_string()));

        // Row 1
        range.set_value((1, 1), Data::Bool(true));
        range.set_value((1, 2), Data::Int(10));
        range.set_value((1, 3), Data::Float(1.5));
        range.set_value((1, 4), Data::String("hello".to_string()));

        // Row 2
        range.set_value((2, 1), Data::Bool(false));
        range.set_value((2, 2), Data::Float(20.0));
        range.set_value((2, 3), Data::Int(2));
        range.set_value((2, 4), Data::Bool(true));

        // Row 3 (empty cells for nulls in typed cols, false bool in str col)
        range.set_value((3, 4), Data::Bool(false));

        // Row 4 (exact i64 float in str col)
        range.set_value((4, 4), Data::Float(42.0));

        // Row 5 (non-exact float in str col)
        range.set_value((5, 4), Data::Float(3.25));

        // Row 6 (error cell in str col)
        range.set_value((6, 4), Data::Error(CellErrorType::NA));

        let df = range_to_dataframe(&range, true, 0, 0).expect("df");
        assert_eq!(df.height(), 6);
        assert_eq!(df.width(), 5);
        assert_eq!(df.column("empty_col").expect("c0").dtype(), &DataType::Null);
        assert_eq!(
            df.column("bool_col").expect("c1").dtype(),
            &DataType::Boolean
        );
        assert_eq!(df.column("int_col").expect("c2").dtype(), &DataType::Int64);
        assert_eq!(
            df.column("float_col").expect("c3").dtype(),
            &DataType::Float64
        );
        assert_eq!(df.column("str_col").expect("c4").dtype(), &DataType::String);

        // Verify has_header=false with skip_rows generates A..E columns
        let df_no_header = range_to_dataframe(&range, false, 1, 0).expect("no header df");
        assert_eq!(df_no_header.height(), 6);
        assert_eq!(
            df_no_header.column("A").expect("A").dtype(),
            &DataType::Null
        );
        assert_eq!(
            df_no_header.column("B").expect("B").dtype(),
            &DataType::Boolean
        );
        assert_eq!(
            df_no_header.column("C").expect("C").dtype(),
            &DataType::Int64
        );
        assert_eq!(
            df_no_header.column("D").expect("D").dtype(),
            &DataType::Float64
        );
        assert_eq!(
            df_no_header.column("E").expect("E").dtype(),
            &DataType::String
        );

        // Verify null cell in String column as well
        let mut range2: Range<Data> = Range::new((0, 0), (2, 0));
        range2.set_value((0, 0), Data::String("s".to_string()));
        range2.set_value((1, 0), Data::String("a".to_string()));
        range2.set_value((2, 0), Data::Empty);
        let df2 = range_to_dataframe(&range2, true, 0, 0).expect("df2");
        assert_eq!(df2.column("s").expect("s").null_count(), 1);

        // Verify skip_rows and skip_rows_after_header
        let df_skipped = range_to_dataframe(&range, true, 0, 2).expect("skipped");
        assert_eq!(df_skipped.height(), 4);
    }

    #[test]
    fn test_zip_validation_rejects_prepended_bytes_and_ods_repeat_bombs() {
        use std::io::Write as _;

        // Build a minimal valid ZIP in memory
        let mut raw_zip = Vec::new();
        {
            let cursor = std::io::Cursor::new(&mut raw_zip);
            let mut writer = zip::ZipWriter::new(cursor);
            let opts = zip::write::SimpleFileOptions::default();
            writer.start_file("xl/workbook.xml", opts).expect("start");
            writer.write_all(b"<workbook/>").expect("write");
            writer.finish().expect("finish")
        };

        // Prepended bytes before ZIP header (non-zero archive offset) must be rejected
        let mut prepended = b"PREPEND_BYTES".to_vec();
        prepended.extend_from_slice(&raw_zip);
        let pid = std::process::id();
        let prepended_path = std::env::temp_dir().join(format!("rsql_excel_prepended_{pid}.xlsx"));
        std::fs::write(&prepended_path, &prepended).expect("write prepended");
        let err = validate_spreadsheet_archive(
            &prepended_path,
            DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES,
        )
        .expect_err("prepended ZIP must be rejected");
        std::fs::remove_file(&prepended_path).expect("cleanup");
        assert!(err.to_string().contains("leading prefix bytes"));

        // ODS repeat-count amplification bomb must be rejected before calamine expands it
        let mut ods_bomb = Vec::new();
        {
            let cursor = std::io::Cursor::new(&mut ods_bomb);
            let mut writer = zip::ZipWriter::new(cursor);
            let opts = zip::write::SimpleFileOptions::default();
            writer.start_file("content.xml", opts).expect("start");
            writer
                .write_all(
                    br#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Sheet1">
      <table:table-row table:number-rows-repeated="100000">
        <table:table-cell table:number-columns-repeated="1000" office:value-type="string"><text:p>x</text:p></table:table-cell>
      </table:table-row>
    </table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#,
                )
                .expect("write content.xml");
            writer.finish().expect("finish")
        };
        let ods_path = std::env::temp_dir().join(format!("rsql_excel_bomb_{pid}.ods"));
        std::fs::write(&ods_path, &ods_bomb).expect("write ods");
        let err =
            validate_spreadsheet_archive(&ods_path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                .expect_err("ODS repeat bomb must be rejected");
        std::fs::remove_file(&ods_path).expect("cleanup");
        assert!(err.to_string().contains("ODS spreadsheet"));

        // Cumulative string byte budget rejects oversized string cells
        let mut budget = 10usize;
        charge_string_bytes(&mut budget, &Data::String("123456".to_string()), "S1")
            .expect("within budget");
        let err = charge_string_bytes(&mut budget, &Data::String("12345".to_string()), "S1")
            .expect_err("over string byte budget");
        assert!(err.to_string().contains("cumulative string data"));
    }

    #[test]
    fn test_ods_whitespace_only_repeated_cells_rejected_and_empty_pretty_cells_allowed() {
        use std::io::Write as _;

        let pid = std::process::id();
        // 1. Whitespace-only repeated string cells (4096 spaces * 20 cols * 1000 rows = ~81.9 MiB > 64 MiB)
        let spaces = " ".repeat(4096);
        let ws_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Sheet1">
      <table:table-row table:number-rows-repeated="1000">
        <table:table-cell table:number-columns-repeated="20" office:value-type="string"><text:p>{spaces}</text:p></table:table-cell>
      </table:table-row>
    </table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#
        );
        let mut ws_ods = Vec::new();
        {
            let cursor = std::io::Cursor::new(&mut ws_ods);
            let mut writer = zip::ZipWriter::new(cursor);
            let opts = zip::write::SimpleFileOptions::default();
            writer.start_file("content.xml", opts).expect("start");
            writer.write_all(ws_xml.as_bytes()).expect("write");
            writer.finish().expect("finish")
        };
        let ws_path = std::env::temp_dir().join(format!("rsql_excel_ods_ws_{pid}.ods"));
        std::fs::write(&ws_path, &ws_ods).expect("write ws ods");
        let err =
            validate_spreadsheet_archive(&ws_path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                .expect_err("whitespace-only repeated ODS string bomb must be rejected");
        std::fs::remove_file(&ws_path).expect("cleanup");
        assert!(err.to_string().contains("ODS spreadsheet"));

        // 2. Pretty-printed empty trailing repeated cells without value-type must not be falsely rejected.
        let pretty_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Sheet1">
      <table:table-row>
        <table:table-cell office:value-type="string"><text:p>ok</text:p></table:table-cell>
        <table:table-cell table:number-columns-repeated="16383">
        </table:table-cell>
      </table:table-row>
      <table:table-row table:number-rows-repeated="100000">
        <table:table-cell table:number-columns-repeated="16384">
        </table:table-cell>
      </table:table-row>
    </table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#;
        let mut pretty_ods = Vec::new();
        {
            let cursor = std::io::Cursor::new(&mut pretty_ods);
            let mut writer = zip::ZipWriter::new(cursor);
            let opts = zip::write::SimpleFileOptions::default();
            writer.start_file("content.xml", opts).expect("start");
            writer.write_all(pretty_xml.as_bytes()).expect("write");
            writer.finish().expect("finish")
        };
        let pretty_path = std::env::temp_dir().join(format!("rsql_excel_ods_pretty_{pid}.ods"));
        std::fs::write(&pretty_path, &pretty_ods).expect("write pretty ods");
        let res =
            validate_spreadsheet_archive(&pretty_path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES);
        std::fs::remove_file(&pretty_path).expect("cleanup");
        assert!(res.is_ok(), "pretty-printed empty ODS cells should pass");
    }

    fn write_u16_le(slice: &mut [u8], value: u16) {
        assert!(slice.len() >= 2);
        slice[0] = u8::try_from(value & 0xFF).expect("low byte");
        slice[1] = u8::try_from(value >> 8).expect("high byte");
    }

    fn write_u32_le(slice: &mut [u8], value: u32) {
        assert!(slice.len() >= 4);
        slice[0] = u8::try_from(value & 0xFF).expect("byte 0");
        slice[1] = u8::try_from((value >> 8) & 0xFF).expect("byte 1");
        slice[2] = u8::try_from((value >> 16) & 0xFF).expect("byte 2");
        slice[3] = u8::try_from(value >> 24).expect("byte 3");
    }

    fn push_biff_record(out: &mut Vec<u8>, rec_id: u16, payload: &[u8]) {
        push_u16_le(out, rec_id);
        push_u16_le(out, u16::try_from(payload.len()).expect("len fits u16"));
        out.extend_from_slice(payload);
    }

    fn build_boundsheet8_payload(lb_ply_pos: u32, name: &str) -> Vec<u8> {
        let mut payload = Vec::with_capacity(8 + name.len());
        push_u32_le(&mut payload, lb_ply_pos);
        payload.push(0x00); // visible
        payload.push(0x00); // worksheet
        payload.push(u8::try_from(name.len()).expect("short sheet name"));
        payload.push(0x00); // Latin-1 flags
        payload.extend_from_slice(name.as_bytes());
        payload
    }

    fn build_biff8_sst_bomb_stream(label_count: u32, insert_dummy_sst_after_eof: bool) -> Vec<u8> {
        let mut stream = Vec::new();
        // SST + CONTINUE with 1 Latin-1 string of 16,000 chars -> 32,000 worst-case UTF-8 bytes.
        let mut sst = Vec::new();
        push_u32_le(&mut sst, label_count);
        push_u32_le(&mut sst, 1);
        push_u16_le(&mut sst, 16_000);
        sst.push(0x00);
        sst.extend(std::iter::repeat_n(b'A', 8_000));
        push_biff_record(&mut stream, 0x00FC, &sst);
        let mut cont = vec![0x00u8];
        cont.extend(std::iter::repeat_n(b'A', 8_000));
        push_biff_record(&mut stream, 0x003C, &cont);
        // BoundSheet8 (0x0085) pointing to the worksheet right after Globals EOF (patched below).
        let bs_payload_off = stream.len() + 4;
        push_biff_record(&mut stream, 0x0085, &build_boundsheet8_payload(0, "S1"));
        // Globals EOF (0x000A)
        push_biff_record(&mut stream, 0x000A, &[]);
        // Patch BoundSheet8 lbPlyPos to the worksheet start offset.
        let sheet_start = u32::try_from(stream.len()).expect("sheet offset fits u32");
        write_u32_le(&mut stream[bs_payload_off..bs_payload_off + 4], sheet_start);
        // Optional dummy SST record placed inside worksheet after Globals EOF (must be ignored!)
        if insert_dummy_sst_after_eof {
            push_biff_record(&mut stream, 0x00FC, &[0u8; 8]);
        }
        // `label_count` LABELSST records referencing index 0.
        let mut label_sst = [0u8; 10];
        write_u32_le(&mut label_sst[6..10], 0);
        for _ in 0..label_count {
            push_biff_record(&mut stream, 0x00FD, &label_sst);
        }
        push_biff_record(&mut stream, 0x000A, &[]);
        stream
    }

    struct TestCfbDirEntry<'a> {
        name: &'a str,
        obj_type: u8,
        left_sib: u32,
        right_sib: u32,
        child: u32,
        start_sector: u32,
        stream_len: u32,
    }

    fn encode_cfb_dir_entry(entry: &TestCfbDirEntry<'_>) -> [u8; 128] {
        let mut buf = [0u8; 128];
        let mut utf16: Vec<u16> = entry.name.encode_utf16().collect();
        utf16.push(0);
        for (i, &unit) in utf16.iter().enumerate() {
            write_u16_le(&mut buf[i * 2..i * 2 + 2], unit);
        }
        let name_len = u16::try_from(utf16.len() * 2).expect("name len");
        write_u16_le(&mut buf[64..66], name_len);
        buf[66] = entry.obj_type;
        buf[67] = 1; // Black
        write_u32_le(&mut buf[68..72], entry.left_sib);
        write_u32_le(&mut buf[72..76], entry.right_sib);
        write_u32_le(&mut buf[76..80], entry.child);
        write_u32_le(&mut buf[116..120], entry.start_sector);
        write_u32_le(&mut buf[120..124], entry.stream_len);
        buf
    }

    /// Builds a minimal v3 (512-byte sector) CFB image with sector 0 = FAT, sector 1 = Directory,
    /// and subsequent sectors holding the given stream payloads.
    fn build_test_cfb_v3(
        dir_entries: &[TestCfbDirEntry<'_>],
        stream_payloads: &[(u32, &[u8])],
        mini_cutoff: u32,
    ) -> Vec<u8> {
        const SECTOR_SIZE: usize = 512;
        let mut max_end_sector = 2u32; // sector 0 = FAT, sector 1 = Directory
        for &(start, data) in stream_payloads {
            let count = u32::try_from(data.len().div_ceil(SECTOR_SIZE).max(1)).expect("sectors");
            max_end_sector = max_end_sector.max(start + count);
        }
        let total_sectors = usize::try_from(max_end_sector).expect("total sectors");
        assert!(
            total_sectors <= 128,
            "test helper expects streams fitting in single FAT sector (<= 128 sectors)"
        );

        let mut img = vec![0u8; (1 + total_sectors) * SECTOR_SIZE];
        // Header (bytes 0..512)
        img[0..8].copy_from_slice(&OLE2_MAGIC);
        write_u16_le(&mut img[24..26], 0x003E); // minor version
        write_u16_le(&mut img[26..28], 0x0003); // v3
        write_u16_le(&mut img[28..30], 0xFFFE); // little-endian BOM
        write_u16_le(&mut img[30..32], 9); // sector_shift = 9 (512)
        write_u16_le(&mut img[32..34], 6); // mini_sector_shift = 6 (64)
        write_u32_le(&mut img[44..48], 1); // num_fat_sectors = 1
        write_u32_le(&mut img[48..52], 1); // first_dir_sector = 1
        write_u32_le(&mut img[56..60], mini_cutoff);
        write_u32_le(&mut img[60..64], CFB_ENDOFCHAIN); // first_minifat_sector
        write_u32_le(&mut img[68..72], CFB_ENDOFCHAIN); // first_difat_sector
        // Initial DIFAT array: sector 0 holds FAT, rest FREESECT
        write_u32_le(&mut img[76..80], 0);
        for i in 1..109 {
            let off = 76 + i * 4;
            write_u32_le(&mut img[off..off + 4], CFB_FREESECT);
        }

        // FAT in sector 0 (offset 512..1024)
        let mut fat = [CFB_FREESECT; 128];
        fat[0] = 0xFFFF_FFFD; // FATSECT
        fat[1] = CFB_ENDOFCHAIN; // Directory sector
        for &(start, data) in stream_payloads {
            let count = data.len().div_ceil(SECTOR_SIZE).max(1);
            let start_idx = usize::try_from(start).expect("start");
            for i in 0..count {
                let sec = start_idx + i;
                fat[sec] = if i + 1 < count {
                    u32::try_from(sec + 1).expect("next sec")
                } else {
                    CFB_ENDOFCHAIN
                };
            }
            let data_off = (1 + start_idx) * SECTOR_SIZE;
            img[data_off..data_off + data.len()].copy_from_slice(data);
        }
        for (i, &val) in fat.iter().enumerate() {
            let off = SECTOR_SIZE + i * 4;
            write_u32_le(&mut img[off..off + 4], val);
        }

        // Directory in sector 1 (offset 1024..1536, up to 4 entries)
        for (i, entry) in dir_entries.iter().enumerate() {
            let off = 2 * SECTOR_SIZE + i * 128;
            img[off..off + 128].copy_from_slice(&encode_cfb_dir_entry(entry));
        }

        img
    }

    fn validate_temp_xls(name: &str, bytes: &[u8]) -> Result<(File, SpreadsheetKind)> {
        let path = std::env::temp_dir().join(format!("rsql_xls_{name}_{}.xls", std::process::id()));
        std::fs::write(&path, bytes)?;
        let res = validate_spreadsheet_archive(&path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES);
        drop(std::fs::remove_file(&path));
        res
    }

    #[test]
    fn test_xls_biff8_dummy_sst_after_globals_eof_ignored() {
        // 2,200 * 32,000 = 70,400,000 > 64 MiB even with a dummy 0x00FC after Globals EOF.
        let post_eof_bomb = build_biff8_sst_bomb_stream(2_200, true);
        let err = scan_biff8_sst_and_labels(&post_eof_bomb)
            .expect_err("dummy SST after globals EOF must not bypass SST budget");
        assert!(err.to_string().contains("cumulative SST string data"));
    }

    #[test]
    fn test_xls_cfb_directory_precedence_and_nested_isolation() {
        // 2,200 * 32,000 = 70,400,000 > 64 MiB, compact enough (~46 KiB) to fit in a single FAT sector.
        let compact_bomb = build_biff8_sst_bomb_stream(2_200, false);
        let bomb_len = u32::try_from(compact_bomb.len()).expect("bomb len");
        let harmless = b"harmless";
        let harmless_len = u32::try_from(harmless.len()).expect("len");
        let root_entry = TestCfbDirEntry {
            name: "Root Entry",
            obj_type: 5,
            left_sib: CFB_NO_STREAM,
            right_sib: CFB_NO_STREAM,
            child: 1,
            start_sector: CFB_ENDOFCHAIN,
            stream_len: 0,
        };

        // 1. Root "Book" appears earlier than root "Workbook": must prefer "Workbook".
        let book_before_wb = build_test_cfb_v3(
            &[
                root_entry,
                TestCfbDirEntry {
                    name: "Book",
                    obj_type: 2,
                    left_sib: CFB_NO_STREAM,
                    right_sib: 2,
                    child: CFB_NO_STREAM,
                    start_sector: 2,
                    stream_len: harmless_len,
                },
                TestCfbDirEntry {
                    name: "Workbook",
                    obj_type: 2,
                    left_sib: CFB_NO_STREAM,
                    right_sib: CFB_NO_STREAM,
                    child: CFB_NO_STREAM,
                    start_sector: 3,
                    stream_len: bomb_len,
                },
            ],
            &[(2, harmless), (3, &compact_bomb)],
            CFB_MINI_STREAM_CUTOFF,
        );
        let err = validate_temp_xls("book_wb", &book_before_wb)
            .expect_err("root Workbook must take precedence over earlier root Book");
        assert!(err.to_string().contains("cumulative SST string data"));

        // 2. Nested "/sub/Workbook" appears earlier than root "/Workbook": must ignore nested entry.
        let nested_before_root = build_test_cfb_v3(
            &[
                TestCfbDirEntry {
                    name: "Root Entry",
                    obj_type: 5,
                    left_sib: CFB_NO_STREAM,
                    right_sib: CFB_NO_STREAM,
                    child: 1,
                    start_sector: CFB_ENDOFCHAIN,
                    stream_len: 0,
                },
                TestCfbDirEntry {
                    name: "sub",
                    obj_type: 1, // Storage
                    left_sib: CFB_NO_STREAM,
                    right_sib: 3,
                    child: 2,
                    start_sector: 0,
                    stream_len: 0,
                },
                TestCfbDirEntry {
                    name: "Workbook", // nested /sub/Workbook
                    obj_type: 2,
                    left_sib: CFB_NO_STREAM,
                    right_sib: CFB_NO_STREAM,
                    child: CFB_NO_STREAM,
                    start_sector: 2,
                    stream_len: harmless_len,
                },
                TestCfbDirEntry {
                    name: "Workbook", // root /Workbook
                    obj_type: 2,
                    left_sib: CFB_NO_STREAM,
                    right_sib: CFB_NO_STREAM,
                    child: CFB_NO_STREAM,
                    start_sector: 3,
                    stream_len: bomb_len,
                },
            ],
            &[(2, harmless), (3, &compact_bomb)],
            CFB_MINI_STREAM_CUTOFF,
        );
        let err = validate_temp_xls("nested_wb", &nested_before_root)
            .expect_err("nested /sub/Workbook must not shadow root /Workbook");
        assert!(err.to_string().contains("cumulative SST string data"));
    }

    #[test]
    fn test_xls_cfb_directory_cycle_and_inflated_mini_cutoff_rejected() {
        let compact_bomb = build_biff8_sst_bomb_stream(2_200, false);
        let bomb_len = u32::try_from(compact_bomb.len()).expect("bomb len");

        // 1. Cycle in root directory sibling tree is rejected cleanly without infinite loop.
        let cyclic_dir = build_test_cfb_v3(
            &[
                TestCfbDirEntry {
                    name: "Root Entry",
                    obj_type: 5,
                    left_sib: CFB_NO_STREAM,
                    right_sib: CFB_NO_STREAM,
                    child: 1,
                    start_sector: CFB_ENDOFCHAIN,
                    stream_len: 0,
                },
                TestCfbDirEntry {
                    name: "Workbook",
                    obj_type: 2,
                    left_sib: 1, // self-cycle
                    right_sib: CFB_NO_STREAM,
                    child: CFB_NO_STREAM,
                    start_sector: 2,
                    stream_len: bomb_len,
                },
            ],
            &[(2, &compact_bomb)],
            CFB_MINI_STREAM_CUTOFF,
        );
        let err = validate_temp_xls("cycle", &cyclic_dir)
            .expect_err("cyclic CFB root sibling tree must be rejected");
        assert!(err.to_string().contains("cycle"));

        // 2. Inflated mini_cutoff in CFB header (> 4096) must be rejected instead of skipping SST scan.
        let inflated_cutoff = build_test_cfb_v3(
            &[
                TestCfbDirEntry {
                    name: "Root Entry",
                    obj_type: 5,
                    left_sib: CFB_NO_STREAM,
                    right_sib: CFB_NO_STREAM,
                    child: 1,
                    start_sector: CFB_ENDOFCHAIN,
                    stream_len: 0,
                },
                TestCfbDirEntry {
                    name: "Workbook",
                    obj_type: 2,
                    left_sib: CFB_NO_STREAM,
                    right_sib: CFB_NO_STREAM,
                    child: CFB_NO_STREAM,
                    start_sector: 2,
                    stream_len: bomb_len,
                },
            ],
            &[(2, &compact_bomb)],
            16 * 1024 * 1024,
        );
        let err = validate_temp_xls("cutoff", &inflated_cutoff)
            .expect_err("inflated CFB mini_cutoff must be rejected");
        assert!(err.to_string().contains("mini stream cutoff"));
    }

    fn build_ods_zip_from_xml(xml: &str) -> Vec<u8> {
        use std::io::Write as _;

        let mut ods = Vec::new();
        {
            let cursor = std::io::Cursor::new(&mut ods);
            let mut writer = zip::ZipWriter::new(cursor);
            let opts = zip::write::SimpleFileOptions::default();
            writer.start_file("content.xml", opts).expect("start");
            writer.write_all(xml.as_bytes()).expect("write");
            writer.finish().expect("finish")
        };
        ods
    }

    #[test]
    fn test_ods_leading_repeated_empty_columns_read_row_bomb_rejected() {
        let pid = std::process::id();

        // 1. 400 rows each with 16,383 leading repeated empty columns + 1 non-empty cell at col
        //    16,383: `dense_cell_span` is only 400 cells, but `calamine::ods::read_row` eagerly
        //    pushes 400 * 16,384 = 6,553,600 cells (> MAX_WORKBOOK_CELLS = 5,000,000).
        let row_non_empty = concat!(
            r#"<table:table-row>"#,
            r#"<table:table-cell table:number-columns-repeated="16383"/>"#,
            r#"<table:table-cell office:value-type="float" office:value="1"/>"#,
            r#"</table:table-row>"#,
        );
        let mut rows_xml = String::with_capacity(row_non_empty.len() * 400);
        for _ in 0..400 {
            rows_xml.push_str(row_non_empty);
        }
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Sheet1">{rows_xml}</table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#
        );
        let path = std::env::temp_dir().join(format!("rsql_ods_leading_empty_{pid}.ods"));
        std::fs::write(&path, build_ods_zip_from_xml(&xml)).expect("write ods");
        let err = validate_spreadsheet_archive(&path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("leading repeated empty columns bomb must be rejected");
        std::fs::remove_file(&path).expect("cleanup");
        assert!(err.to_string().contains("materialized cells"));

        // 2. 400 rows each with TWO empty cells (`16383` repeated empty + trailing empty cell):
        //    `calamine::ods::read_row` flushes the 16,383 leading empties on the second empty cell,
        //    pushing 400 * 16,383 = 6,553,200 empty cells even with dense_cell_span == 0.
        let row_two_empties = concat!(
            r#"<table:table-row>"#,
            r#"<table:table-cell table:number-columns-repeated="16383"/>"#,
            r#"<table:table-cell/>"#,
            r#"</table:table-row>"#,
        );
        let mut empty_rows_xml = String::with_capacity(row_two_empties.len() * 400);
        for _ in 0..400 {
            empty_rows_xml.push_str(row_two_empties);
        }
        let empty_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Sheet1">{empty_rows_xml}</table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#
        );
        let empty_path = std::env::temp_dir().join(format!("rsql_ods_two_empty_{pid}.ods"));
        std::fs::write(&empty_path, build_ods_zip_from_xml(&empty_xml)).expect("write ods");
        let err =
            validate_spreadsheet_archive(&empty_path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                .expect_err("all-empty flushed leading columns bomb must be rejected");
        std::fs::remove_file(&empty_path).expect("cleanup");
        assert!(err.to_string().contains("materialized cells"));
    }

    #[test]
    fn test_ods_repeated_text_p_newline_bomb_rejected() {
        let pid = std::process::id();
        // 10,000 self-closing `<text:p/>` elements produce 9,999 '\n' bytes per cell;
        // repeated across 100 columns * 100 rows = ~99.99 MB (> 64 MiB MAX_WORKBOOK_STRING_BYTES).
        let paragraphs = "<text:p/>".repeat(10_000);
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Sheet1">
      <table:table-row table:number-rows-repeated="100">
        <table:table-cell table:number-columns-repeated="100" office:value-type="string">{paragraphs}</table:table-cell>
      </table:table-row>
    </table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#
        );
        let path = std::env::temp_dir().join(format!("rsql_ods_text_p_bomb_{pid}.ods"));
        std::fs::write(&path, build_ods_zip_from_xml(&xml)).expect("write ods");
        let err = validate_spreadsheet_archive(&path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("repeated <text:p/> newline amplification bomb must be rejected");
        std::fs::remove_file(&path).expect("cleanup");
        assert!(err.to_string().contains("string/formula data"));
    }

    #[test]
    fn test_xls_biff8_boundsheet8_mid_record_hiding_and_multi_sheet_aliasing_rejected() {
        // Bypass A: Worksheet hidden inside an unknown BIFF record (0x9999) payload after Globals
        // EOF, referenced directly by `BoundSheet8::lbPlyPos`.
        let mut hidden_sheet = Vec::new();
        push_biff_record(&mut hidden_sheet, 0x0809, &[0x00, 0x06, 0x10, 0x00]); // Worksheet BOF
        let mut label_sst = [0u8; 10];
        write_u32_le(&mut label_sst[6..10], 0);
        // 2,200 * 32,000 = 70,400,000 bytes > 64 MiB
        for _ in 0..2_200u32 {
            push_biff_record(&mut hidden_sheet, 0x00FD, &label_sst);
        }
        push_biff_record(&mut hidden_sheet, 0x000A, &[]); // Worksheet EOF

        let mut bypass_a = Vec::new();
        let mut sst = Vec::new();
        push_u32_le(&mut sst, 2_200);
        push_u32_le(&mut sst, 0); // Also verify cstUnique == 0 cannot hide SST entries!
        push_u16_le(&mut sst, 16_000);
        sst.push(0x00);
        sst.extend(std::iter::repeat_n(b'A', 8_000));
        push_biff_record(&mut bypass_a, 0x00FC, &sst);
        let mut cont = vec![0x00u8];
        cont.extend(std::iter::repeat_n(b'A', 8_000));
        push_biff_record(&mut bypass_a, 0x003C, &cont);
        let bs_a_off = bypass_a.len() + 4;
        push_biff_record(
            &mut bypass_a,
            0x0085,
            &build_boundsheet8_payload(0, "Hidden"),
        );
        push_biff_record(&mut bypass_a, 0x000A, &[]); // Globals EOF
        // Wrap the worksheet inside an unknown record 0x9999 with a 2-byte prefix before BOF.
        let mut wrapper_payload = vec![0xDE, 0xAD];
        let hidden_offset = u32::try_from(bypass_a.len() + 4 + wrapper_payload.len())
            .expect("hidden offset fits u32");
        wrapper_payload.extend_from_slice(&hidden_sheet);
        push_biff_record(&mut bypass_a, 0x9999, &wrapper_payload);
        write_u32_le(&mut bypass_a[bs_a_off..bs_a_off + 4], hidden_offset);

        let err = scan_biff8_sst_and_labels(&bypass_a).expect_err(
            "worksheet hidden inside unknown record payload must be caught via lbPlyPos",
        );
        assert!(err.to_string().contains("cumulative SST string data"));

        // Bypass B: 100 BoundSheet8 entries all aliasing the SAME ~3.2 MiB worksheet ->
        // 320 MiB total (> 64 MiB MAX_WORKBOOK_STRING_BYTES) while a single sheet is well under limit.
        let mut bypass_b = Vec::new();
        push_biff_record(&mut bypass_b, 0x00FC, &sst);
        push_biff_record(&mut bypass_b, 0x003C, &cont);
        let mut bs_offsets = Vec::with_capacity(100);
        for i in 0..100u32 {
            bs_offsets.push(bypass_b.len() + 4);
            let name = format!("S{i}");
            push_biff_record(&mut bypass_b, 0x0085, &build_boundsheet8_payload(0, &name));
        }
        push_biff_record(&mut bypass_b, 0x000A, &[]); // Globals EOF
        let shared_sheet_pos = u32::try_from(bypass_b.len()).expect("offset fits u32");
        for off in bs_offsets {
            write_u32_le(&mut bypass_b[off..off + 4], shared_sheet_pos);
        }
        // Single worksheet with 100 LABELSST (~3.2 MiB) -> 100 sheets * 3.2 MiB = 320 MiB > 64 MiB.
        push_biff_record(&mut bypass_b, 0x0809, &[0x00, 0x06, 0x10, 0x00]);
        for _ in 0..100u32 {
            push_biff_record(&mut bypass_b, 0x00FD, &label_sst);
        }
        push_biff_record(&mut bypass_b, 0x000A, &[]);

        let err = scan_biff8_sst_and_labels(&bypass_b)
            .expect_err("multi-sheet BoundSheet8 aliasing bomb must be rejected");
        assert!(err.to_string().contains("cumulative SST string data"));
    }

    #[test]
    fn test_ods_nameless_table_wrapper_does_not_bypass_prevalidation() {
        let pid = std::process::id();

        // 1. Nameless outer `<table:table>` wrapping an inner named `<table:table table:name="Bomb">`.
        //    `calamine` ignores nameless `<table:table>` and parses `"Bomb"`, so prevalidation must too.
        let wrapped_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:spreadsheet>
    <table:table>
      <table:table table:name="Bomb">
        <table:table-row table:number-rows-repeated="100000">
          <table:table-cell table:number-columns-repeated="1000" office:value-type="string"><text:p>x</text:p></table:table-cell>
        </table:table-row>
      </table:table>
    </table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#;
        let path1 = std::env::temp_dir().join(format!("rsql_ods_nameless_wrap_{pid}.ods"));
        std::fs::write(&path1, build_ods_zip_from_xml(wrapped_xml)).expect("write ods");
        let err = validate_spreadsheet_archive(&path1, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("nameless outer <table:table> must not mask inner named bomb table");
        std::fs::remove_file(&path1).expect("cleanup");
        assert!(err.to_string().contains("ODS spreadsheet"));

        // 2. Named outer `<table:table table:name="Outer">` with a direct inner `<table:table>`
        //    containing bomb rows (`calamine::ods::read_table` ignores the inner start tag and
        //    still parses its `<table:table-row>` children).
        let nested_in_named_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Outer">
      <table:table>
        <table:table-row table:number-rows-repeated="100000">
          <table:table-cell table:number-columns-repeated="1000" office:value-type="string"><text:p>x</text:p></table:table-cell>
        </table:table-row>
      </table:table>
    </table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#;
        let path2 = std::env::temp_dir().join(format!("rsql_ods_nested_in_named_{pid}.ods"));
        std::fs::write(&path2, build_ods_zip_from_xml(nested_in_named_xml)).expect("write ods");
        let err = validate_spreadsheet_archive(&path2, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("direct inner <table:table> inside named table must not mask bomb rows");
        std::fs::remove_file(&path2).expect("cleanup");
        assert!(err.to_string().contains("ODS spreadsheet"));
    }

    #[test]
    fn test_xls_cfb_difat_zero_count_differential_and_unmapped_sector_rejected() {
        const SECTOR_SIZE: usize = 512;
        let compact_bomb = build_biff8_sst_bomb_stream(2_200, false);
        let bomb_sectors = compact_bomb.len().div_ceil(SECTOR_SIZE);
        let wb_start = 128usize; // Lives in FAT sector #1 (entries 128..255), reached ONLY via DIFAT!
        let total_sectors = wb_start + bomb_sectors;

        let mut img = vec![0u8; (1 + total_sectors) * SECTOR_SIZE];
        img[0..8].copy_from_slice(&OLE2_MAGIC);
        write_u16_le(&mut img[24..26], 0x003E);
        write_u16_le(&mut img[26..28], 0x0003);
        write_u16_le(&mut img[28..30], 0xFFFE);
        write_u16_le(&mut img[30..32], 9);
        write_u16_le(&mut img[32..34], 6);
        write_u32_le(&mut img[44..48], 2); // num_fat_sectors = 2
        write_u32_le(&mut img[48..52], 1); // first_dir_sector = 1
        write_u32_le(&mut img[56..60], CFB_MINI_STREAM_CUTOFF);
        write_u32_le(&mut img[60..64], CFB_ENDOFCHAIN);
        write_u32_le(&mut img[68..72], 2); // first_difat_sector = 2
        write_u32_le(&mut img[72..76], 0); // Forged num_difat_sectors = 0!
        // Initial 109 DIFAT entries all set to 0 (permissive `cfb` skips duplicate 0s and continues
        // into `first_difat_sector`!).
        for i in 0..109 {
            let off = 76 + i * 4;
            write_u32_le(&mut img[off..off + 4], 0);
        }

        // Sector 0: FAT #0 (covers sectors 0..127)
        let mut fat0 = [CFB_FREESECT; 128];
        fat0[0] = 0xFFFF_FFFD; // FATSECT
        fat0[1] = CFB_ENDOFCHAIN; // Directory
        fat0[2] = 0xFFFF_FFFC; // DIFSECT
        fat0[3] = 0xFFFF_FFFD; // FATSECT #1
        for (i, &v) in fat0.iter().enumerate() {
            let off = SECTOR_SIZE + i * 4;
            write_u32_le(&mut img[off..off + 4], v);
        }

        // Sector 1: Directory (Root Entry + Workbook starting at sector 128)
        let dir_entries = [
            TestCfbDirEntry {
                name: "Root Entry",
                obj_type: 5,
                left_sib: CFB_NO_STREAM,
                right_sib: CFB_NO_STREAM,
                child: 1,
                start_sector: CFB_ENDOFCHAIN,
                stream_len: 0,
            },
            TestCfbDirEntry {
                name: "Workbook",
                obj_type: 2,
                left_sib: CFB_NO_STREAM,
                right_sib: CFB_NO_STREAM,
                child: CFB_NO_STREAM,
                start_sector: u32::try_from(wb_start).expect("start"),
                stream_len: u32::try_from(compact_bomb.len()).expect("len"),
            },
        ];
        for (i, entry) in dir_entries.iter().enumerate() {
            let off = 2 * SECTOR_SIZE + i * 128;
            img[off..off + 128].copy_from_slice(&encode_cfb_dir_entry(entry));
        }

        // Sector 2: DIFAT sector pointing to FAT #1 at sector 3, terminated by ENDOFCHAIN
        let difat_off = 3 * SECTOR_SIZE;
        write_u32_le(&mut img[difat_off..difat_off + 4], 3);
        for i in 1..127 {
            let off = difat_off + i * 4;
            write_u32_le(&mut img[off..off + 4], CFB_FREESECT);
        }
        write_u32_le(
            &mut img[difat_off + 127 * 4..difat_off + 128 * 4],
            CFB_ENDOFCHAIN,
        );

        // Sector 3: FAT #1 (covers sectors 128..255) chaining the Workbook stream
        let mut fat1 = [CFB_FREESECT; 128];
        for (i, slot) in fat1.iter_mut().enumerate().take(bomb_sectors) {
            *slot = if i + 1 < bomb_sectors {
                u32::try_from(wb_start + i + 1).expect("next")
            } else {
                CFB_ENDOFCHAIN
            };
        }
        let fat1_off = 4 * SECTOR_SIZE;
        for (i, &v) in fat1.iter().enumerate() {
            let off = fat1_off + i * 4;
            write_u32_le(&mut img[off..off + 4], v);
        }

        // Copy Workbook payload at sector 128
        let wb_file_off = (1 + wb_start) * SECTOR_SIZE;
        img[wb_file_off..wb_file_off + compact_bomb.len()].copy_from_slice(&compact_bomb);

        let err = validate_temp_xls("difat_zero_count", &img)
            .expect_err("DIFAT chain with num_difat_sectors == 0 must still be walked and scanned");
        assert!(err.to_string().contains("cumulative SST string data"));

        // Also verify `read_chain` returns Err (instead of silently truncating) on unmapped sector.
        let mut unmapped_img = img;
        write_u32_le(&mut unmapped_img[68..72], CFB_ENDOFCHAIN); // Drop DIFAT so sector 128 is unmapped
        let err = validate_temp_xls("unmapped_sector", &unmapped_img)
            .expect_err("unmapped FAT sector must return Err instead of silently truncating");
        assert!(err.to_string().contains("unmapped in FAT"));
    }

    fn push_biff12_record(out: &mut Vec<u8>, rec_type: u16, payload: &[u8]) {
        if rec_type < 0x80 {
            out.push(u8::try_from(rec_type).expect("7-bit type"));
        } else {
            out.push(u8::try_from((rec_type & 0x7F) | 0x80).expect("low type byte"));
            out.push(u8::try_from((rec_type >> 7) & 0x7F).expect("high type byte"));
        }
        let mut len = payload.len();
        loop {
            let byte = u8::try_from(len & 0x7F).expect("7-bit len");
            len >>= 7;
            if len == 0 {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
        out.extend_from_slice(payload);
    }

    fn encode_biff12_wide_str(s: &str) -> Vec<u8> {
        let units: Vec<u16> = s.encode_utf16().collect();
        let mut out = Vec::with_capacity(4 + units.len() * 2);
        push_u32_le(&mut out, u32::try_from(units.len()).expect("len"));
        for u in units {
            push_u16_le(&mut out, u);
        }
        out
    }

    fn build_minimal_valid_xlsb_parts() -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>, String) {
        // xl/_rels/workbook.bin.rels
        let wb_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.bin"/>
</Relationships>"#
            .to_string();

        // xl/workbook.bin: BrtWbProp(0x0099), BrtBundleSh(0x009C), BrtEndBundleShs(0x0090), BrtEndBook(0x0084)
        let mut wb = Vec::new();
        push_biff12_record(&mut wb, 0x0099, &[0x00]);
        let mut sheet_rec = Vec::new();
        push_u32_le(&mut sheet_rec, 0); // visible
        push_u32_le(&mut sheet_rec, 1); // tab id
        sheet_rec.extend_from_slice(&encode_biff12_wide_str("rId1"));
        sheet_rec.extend_from_slice(&encode_biff12_wide_str("Sheet1"));
        push_biff12_record(&mut wb, 0x009C, &sheet_rec);
        push_biff12_record(&mut wb, 0x0090, &[]);
        push_biff12_record(&mut wb, 0x0084, &[]);

        // xl/styles.bin: BrtBeginStyleSheet, BrtBeginFmts(1), BrtFmt, BrtEndFmts, BrtBeginCellXFs(1), BrtXF, BrtEndCellXFs
        let mut styles = Vec::new();
        push_biff12_record(&mut styles, 0x0116, &[]);
        let mut one = Vec::new();
        push_u32_le(&mut one, 1);
        push_biff12_record(&mut styles, 0x0267, &one);
        let mut fmt = Vec::new();
        push_u16_le(&mut fmt, 164);
        fmt.extend_from_slice(&encode_biff12_wide_str("0.00"));
        push_biff12_record(&mut styles, 0x002C, &fmt);
        push_biff12_record(&mut styles, 0x0268, &[]);
        push_biff12_record(&mut styles, 0x0269, &one);
        let mut xf = vec![0u8; 16];
        write_u16_le(&mut xf[2..4], 0);
        push_biff12_record(&mut styles, 0x002F, &xf);
        push_biff12_record(&mut styles, 0x026A, &[]);

        // xl/sharedStrings.bin: BrtBeginSst(1, 1), BrtSSTItem("id"), BrtEndSst
        let mut sst = Vec::new();
        let mut sst_hdr = Vec::new();
        push_u32_le(&mut sst_hdr, 1);
        push_u32_le(&mut sst_hdr, 1);
        push_biff12_record(&mut sst, 0x009F, &sst_hdr);
        let mut sst_item = vec![0u8];
        sst_item.extend_from_slice(&encode_biff12_wide_str("id"));
        push_biff12_record(&mut sst, 0x0013, &sst_item);
        push_biff12_record(&mut sst, 0x00A0, &[]);

        // xl/worksheets/sheet1.bin: BrtWsDim, BrtBeginSheetData, Row0(A1="id"), Row1(A2=42), BrtEndSheetData
        let mut sheet = Vec::new();
        let mut dim = Vec::new();
        push_u32_le(&mut dim, 0);
        push_u32_le(&mut dim, 1);
        push_u32_le(&mut dim, 0);
        push_u32_le(&mut dim, 0);
        push_biff12_record(&mut sheet, 0x0094, &dim);
        push_biff12_record(&mut sheet, 0x0091, &[]);
        // Row 0: A1 = SST index 0 ("id")
        let mut row0 = Vec::new();
        push_u32_le(&mut row0, 0);
        push_biff12_record(&mut sheet, 0x0000, &row0);
        let mut cell_isst = Vec::new();
        push_u32_le(&mut cell_isst, 0); // col 0
        push_u32_le(&mut cell_isst, 0); // style 0
        push_u32_le(&mut cell_isst, 0); // isst 0
        push_biff12_record(&mut sheet, 0x0007, &cell_isst);
        // Row 1: A2 = integer RK 42 -> (42 << 2) | 2
        let mut row1 = Vec::new();
        push_u32_le(&mut row1, 1);
        push_biff12_record(&mut sheet, 0x0000, &row1);
        let mut cell_rk = Vec::new();
        push_u32_le(&mut cell_rk, 0); // col 0
        push_u32_le(&mut cell_rk, 0); // style 0
        push_u32_le(&mut cell_rk, (42u32 << 2) | 0x02);
        push_biff12_record(&mut sheet, 0x0002, &cell_rk);
        push_biff12_record(&mut sheet, 0x0092, &[]);

        (wb, styles, sst, sheet, wb_rels)
    }

    #[test]
    fn test_xlsb_truncated_biff12_records_rejected_without_panic() {
        let pid = std::process::id();
        let (wb, styles, sst, sheet, wb_rels) = build_minimal_valid_xlsb_parts();

        // 1. Truncated BrtFmt (0x002C, 1 byte < 2 bytes) in xl/styles.bin
        let mut bad_fmt_styles = Vec::new();
        let mut one = Vec::new();
        push_u32_le(&mut one, 1);
        push_biff12_record(&mut bad_fmt_styles, 0x0267, &one);
        push_biff12_record(&mut bad_fmt_styles, 0x002C, &[0x01]);
        let zip1 = build_uncompressed_zip(&[
            ("xl/workbook.bin", &wb),
            ("xl/_rels/workbook.bin.rels", wb_rels.as_bytes()),
            ("xl/styles.bin", &bad_fmt_styles),
            ("xl/sharedStrings.bin", &sst),
            ("xl/worksheets/sheet1.bin", &sheet),
        ]);
        let path1 = std::env::temp_dir().join(format!("rsql_xlsb_trunc_fmt_{pid}.xlsb"));
        std::fs::write(&path1, zip1).expect("write");
        let err = validate_spreadsheet_archive(&path1, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("truncated BrtFmt must return Err without panic");
        std::fs::remove_file(&path1).expect("cleanup");
        assert!(err.to_string().contains("BrtFmt"));

        // 2. Truncated BrtXF (0x002F, 2 bytes < 4 bytes) in xl/styles.bin
        let mut bad_xf_styles = Vec::new();
        push_biff12_record(&mut bad_xf_styles, 0x0269, &one);
        push_biff12_record(&mut bad_xf_styles, 0x002F, &[0x00, 0x00]);
        let zip2 = build_uncompressed_zip(&[
            ("xl/workbook.bin", &wb),
            ("xl/_rels/workbook.bin.rels", wb_rels.as_bytes()),
            ("xl/styles.bin", &bad_xf_styles),
            ("xl/sharedStrings.bin", &sst),
            ("xl/worksheets/sheet1.bin", &sheet),
        ]);
        let path2 = std::env::temp_dir().join(format!("rsql_xlsb_trunc_xf_{pid}.xlsb"));
        std::fs::write(&path2, zip2).expect("write");
        let err = validate_spreadsheet_archive(&path2, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("truncated BrtXF must return Err without panic");
        std::fs::remove_file(&path2).expect("cleanup");
        assert!(err.to_string().contains("BrtXF"));

        // 3. Truncated BrtSSTItem (0x0013, 0 bytes < 1 byte) in xl/sharedStrings.bin
        let mut bad_sst = Vec::new();
        let mut sst_hdr = Vec::new();
        push_u32_le(&mut sst_hdr, 1);
        push_u32_le(&mut sst_hdr, 1);
        push_biff12_record(&mut bad_sst, 0x009F, &sst_hdr);
        push_biff12_record(&mut bad_sst, 0x0013, &[]);
        let zip3 = build_uncompressed_zip(&[
            ("xl/workbook.bin", &wb),
            ("xl/_rels/workbook.bin.rels", wb_rels.as_bytes()),
            ("xl/styles.bin", &styles),
            ("xl/sharedStrings.bin", &bad_sst),
            ("xl/worksheets/sheet1.bin", &sheet),
        ]);
        let path3 = std::env::temp_dir().join(format!("rsql_xlsb_trunc_sst_{pid}.xlsb"));
        std::fs::write(&path3, zip3).expect("write");
        let err = validate_spreadsheet_archive(&path3, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("truncated BrtSSTItem must return Err without panic");
        std::fs::remove_file(&path3).expect("cleanup");
        assert!(err.to_string().contains("BrtSSTItem"));

        // 4. Truncated BIFF12 wide_str inside BrtSSTItem (claims 100 chars, provides 2 bytes)
        let mut bad_sst_ws = Vec::new();
        push_biff12_record(&mut bad_sst_ws, 0x009F, &sst_hdr);
        let mut trunc_ws = vec![0u8];
        push_u32_le(&mut trunc_ws, 100);
        trunc_ws.extend_from_slice(&[b'A', 0]);
        push_biff12_record(&mut bad_sst_ws, 0x0013, &trunc_ws);
        let zip4 = build_uncompressed_zip(&[
            ("xl/workbook.bin", &wb),
            ("xl/_rels/workbook.bin.rels", wb_rels.as_bytes()),
            ("xl/styles.bin", &styles),
            ("xl/sharedStrings.bin", &bad_sst_ws),
            ("xl/worksheets/sheet1.bin", &sheet),
        ]);
        let path4 = std::env::temp_dir().join(format!("rsql_xlsb_trunc_ws_{pid}.xlsb"));
        std::fs::write(&path4, zip4).expect("write");
        let err = validate_spreadsheet_archive(&path4, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("truncated wide_str in BrtSSTItem must return Err without panic");
        std::fs::remove_file(&path4).expect("cleanup");
        assert!(err.to_string().contains("wide string"));
    }

    fn build_255_char_lbl_payload() -> Vec<u8> {
        let mut lbl = vec![0u8; 14];
        lbl[3] = 255; // cch = 255 chars
        write_u16_le(&mut lbl[4..6], 0); // cce = 0
        lbl.push(0x00); // Latin-1 flags
        lbl.extend(std::iter::repeat_n(b'N', 255));
        lbl
    }

    fn build_mini_stream_cfb_v3(mini_wb: &[u8]) -> Vec<u8> {
        const SECTOR_SIZE: usize = 512;
        const MINI_SECTOR_SIZE: usize = 64;

        let mini_sectors = mini_wb.len().div_ceil(MINI_SECTOR_SIZE);
        let root_stream_bytes = mini_sectors * MINI_SECTOR_SIZE;
        let root_reg_sectors = root_stream_bytes.div_ceil(SECTOR_SIZE);
        let total_sectors = 3 + root_reg_sectors;
        let mut cfb = vec![0u8; (1 + total_sectors) * SECTOR_SIZE];
        cfb[0..8].copy_from_slice(&OLE2_MAGIC);
        write_u16_le(&mut cfb[24..26], 0x003E);
        write_u16_le(&mut cfb[26..28], 0x0003);
        write_u16_le(&mut cfb[28..30], 0xFFFE);
        write_u16_le(&mut cfb[30..32], 9);
        write_u16_le(&mut cfb[32..34], 6); // mini_sector_shift = 6 (64 B)
        write_u32_le(&mut cfb[44..48], 1);
        write_u32_le(&mut cfb[48..52], 1);
        write_u32_le(&mut cfb[56..60], CFB_MINI_STREAM_CUTOFF);
        write_u32_le(&mut cfb[60..64], 2); // first_minifat_sector = 2
        write_u32_le(&mut cfb[64..68], 1);
        write_u32_le(&mut cfb[68..72], CFB_ENDOFCHAIN);
        write_u32_le(&mut cfb[76..80], 0);
        for i in 1..109 {
            let off = 76 + i * 4;
            write_u32_le(&mut cfb[off..off + 4], CFB_FREESECT);
        }

        let mut fat = [CFB_FREESECT; 128];
        fat[0] = 0xFFFF_FFFD;
        fat[1] = CFB_ENDOFCHAIN;
        fat[2] = CFB_ENDOFCHAIN;
        for (i, slot) in fat.iter_mut().skip(3).enumerate().take(root_reg_sectors) {
            *slot = if i + 1 < root_reg_sectors {
                u32::try_from(3 + i + 1).expect("next")
            } else {
                CFB_ENDOFCHAIN
            };
        }
        for (i, &v) in fat.iter().enumerate() {
            let off = SECTOR_SIZE + i * 4;
            write_u32_le(&mut cfb[off..off + 4], v);
        }

        let dir_entries = [
            TestCfbDirEntry {
                name: "Root Entry",
                obj_type: 5,
                left_sib: CFB_NO_STREAM,
                right_sib: CFB_NO_STREAM,
                child: 1,
                start_sector: 3,
                stream_len: u32::try_from(root_stream_bytes).expect("root mini-stream len"),
            },
            TestCfbDirEntry {
                name: "Workbook",
                obj_type: 2,
                left_sib: CFB_NO_STREAM,
                right_sib: CFB_NO_STREAM,
                child: CFB_NO_STREAM,
                start_sector: 0,
                stream_len: u32::try_from(mini_wb.len()).expect("mini wb len"),
            },
        ];
        for (i, entry) in dir_entries.iter().enumerate() {
            let off = 2 * SECTOR_SIZE + i * 128;
            cfb[off..off + 128].copy_from_slice(&encode_cfb_dir_entry(entry));
        }

        let mut minifat = [CFB_FREESECT; 128];
        for (i, slot) in minifat.iter_mut().enumerate().take(mini_sectors) {
            *slot = if i + 1 < mini_sectors {
                u32::try_from(i + 1).expect("next mini")
            } else {
                CFB_ENDOFCHAIN
            };
        }
        for (i, &v) in minifat.iter().enumerate() {
            let off = 3 * SECTOR_SIZE + i * 4;
            write_u32_le(&mut cfb[off..off + 4], v);
        }

        let root_off = 4 * SECTOR_SIZE;
        cfb[root_off..root_off + mini_wb.len()].copy_from_slice(mini_wb);
        cfb
    }

    #[test]
    fn test_xls_shrfmla_lbl_expansion_bomb_rejected() {
        // 1. ShrFmla + Lbl expansion bomb: 1 Lbl with 255-char name (765 worst-case UTF-8 bytes)
        //    + 1 ShrFmla with 40 PtgName + 39 PtgAdd (~30.7 KiB expanded per cell, below the 32 KiB
        //    single-formula cap) + 2,500 FORMULA cells carrying PtgExp (placed BEFORE ShrFmla!)
        //    -> ~76.7 MiB > 64 MiB.
        let lbl = build_255_char_lbl_payload();
        let mut shrfmla_stream = Vec::new();
        push_biff_record(&mut shrfmla_stream, 0x0809, &[0x00, 0x06, 0x05, 0x00]);
        push_biff_record(&mut shrfmla_stream, 0x0018, &lbl);
        let bs_off = shrfmla_stream.len() + 4;
        push_biff_record(
            &mut shrfmla_stream,
            0x0085,
            &build_boundsheet8_payload(0, "S1"),
        );
        push_biff_record(&mut shrfmla_stream, 0x000A, &[]);
        let ws_start = u32::try_from(shrfmla_stream.len()).expect("ws start");
        write_u32_le(&mut shrfmla_stream[bs_off..bs_off + 4], ws_start);

        push_biff_record(&mut shrfmla_stream, 0x0809, &[0x00, 0x06, 0x10, 0x00]);
        for row in 0..2_500u16 {
            let mut fmla = vec![0u8; 20];
            write_u16_le(&mut fmla[0..2], row);
            write_u16_le(&mut fmla[2..4], 0);
            push_u16_le(&mut fmla, 5);
            fmla.extend_from_slice(&[0x01, 0x00, 0x00, 0x00, 0x00]);
            push_biff_record(&mut shrfmla_stream, 0x0006, &fmla);
        }
        let mut rgce = Vec::new();
        for i in 0..40usize {
            rgce.push(0x43);
            push_u32_le(&mut rgce, 1);
            if i > 0 {
                rgce.push(0x03);
            }
        }
        let mut shrfmla = vec![0u8; 8];
        write_u16_le(&mut shrfmla[0..2], 0);
        write_u16_le(&mut shrfmla[2..4], 2_499);
        shrfmla[4] = 0;
        shrfmla[5] = 0;
        push_u16_le(&mut shrfmla, u16::try_from(rgce.len()).expect("cce"));
        shrfmla.extend_from_slice(&rgce);
        push_biff_record(&mut shrfmla_stream, 0x04BC, &shrfmla);
        push_biff_record(&mut shrfmla_stream, 0x000A, &[]);

        let err = scan_biff8_sst_and_labels(&shrfmla_stream)
            .expect_err("ShrFmla + Lbl expansion bomb must be rejected");
        assert!(err.to_string().contains("shared formula string data"));

        // 2. Normal spreadsheet with a 255-char Lbl AND 1,000 shared `=A1+B1` formulas passes!
        let mut normal_stream = Vec::new();
        push_biff_record(&mut normal_stream, 0x0809, &[0x00, 0x06, 0x05, 0x00]);
        push_biff_record(&mut normal_stream, 0x0018, &lbl);
        let normal_bs_off = normal_stream.len() + 4;
        push_biff_record(
            &mut normal_stream,
            0x0085,
            &build_boundsheet8_payload(0, "S1"),
        );
        push_biff_record(&mut normal_stream, 0x000A, &[]);
        let normal_ws_start = u32::try_from(normal_stream.len()).expect("ws start");
        write_u32_le(
            &mut normal_stream[normal_bs_off..normal_bs_off + 4],
            normal_ws_start,
        );
        push_biff_record(&mut normal_stream, 0x0809, &[0x00, 0x06, 0x10, 0x00]);
        for row in 0..1_000u16 {
            let mut fmla = vec![0u8; 20];
            write_u16_le(&mut fmla[0..2], row);
            write_u16_le(&mut fmla[2..4], 2);
            push_u16_le(&mut fmla, 5);
            fmla.extend_from_slice(&[0x01, 0x00, 0x00, 0x02, 0x00]);
            push_biff_record(&mut normal_stream, 0x0006, &fmla);
        }
        let small_rgce = [0x4C, 0, 0, 0, 0, 0x4C, 0, 0, 1, 0, 0x03];
        let mut small_shrfmla = vec![0u8; 8];
        write_u16_le(&mut small_shrfmla[0..2], 0);
        write_u16_le(&mut small_shrfmla[2..4], 999);
        small_shrfmla[4] = 2;
        small_shrfmla[5] = 2;
        push_u16_le(
            &mut small_shrfmla,
            u16::try_from(small_rgce.len()).expect("len"),
        );
        small_shrfmla.extend_from_slice(&small_rgce);
        push_biff_record(&mut normal_stream, 0x04BC, &small_shrfmla);
        push_biff_record(&mut normal_stream, 0x000A, &[]);
        scan_biff8_sst_and_labels(&normal_stream)
            .expect("normal workbook with small ShrFmla formulas should pass");
    }

    #[test]
    fn test_xls_mini_stream_aliased_boundsheet_bomb_rejected() {
        // Mini-stream (< 4096 bytes) Workbook with 180 aliased BoundSheet8 entries amplifying a
        // Lbl + ShrFmla (~30.7 KiB/cell * 18 cells * 180 sheets ~= 99.4 MiB > 64 MiB).
        let lbl = build_255_char_lbl_payload();
        let mut mini_wb = Vec::new();
        push_biff_record(&mut mini_wb, 0x0809, &[0x00, 0x06, 0x05, 0x00]);
        push_biff_record(&mut mini_wb, 0x0018, &lbl);
        let mut mini_bs_offsets = Vec::with_capacity(180);
        for _ in 0..180u32 {
            mini_bs_offsets.push(mini_wb.len() + 4);
            push_biff_record(&mut mini_wb, 0x0085, &build_boundsheet8_payload(0, "S"));
        }
        push_biff_record(&mut mini_wb, 0x000A, &[]);
        let mini_ws_start = u32::try_from(mini_wb.len()).expect("ws start");
        for off in mini_bs_offsets {
            write_u32_le(&mut mini_wb[off..off + 4], mini_ws_start);
        }
        push_biff_record(&mut mini_wb, 0x0809, &[0x00, 0x06, 0x10, 0x00]);
        for row in 0..18u16 {
            let mut fmla = vec![0u8; 20];
            write_u16_le(&mut fmla[0..2], row);
            write_u16_le(&mut fmla[2..4], 0);
            push_u16_le(&mut fmla, 5);
            fmla.extend_from_slice(&[0x01, 0x00, 0x00, 0x00, 0x00]);
            push_biff_record(&mut mini_wb, 0x0006, &fmla);
        }
        let mut mini_rgce = Vec::new();
        for i in 0..40usize {
            mini_rgce.push(0x43);
            push_u32_le(&mut mini_rgce, 1);
            if i > 0 {
                mini_rgce.push(0x03);
            }
        }
        let mut mini_shrfmla = vec![0u8; 8];
        write_u16_le(&mut mini_shrfmla[0..2], 0);
        write_u16_le(&mut mini_shrfmla[2..4], 17);
        mini_shrfmla[4] = 0;
        mini_shrfmla[5] = 0;
        push_u16_le(
            &mut mini_shrfmla,
            u16::try_from(mini_rgce.len()).expect("cce"),
        );
        mini_shrfmla.extend_from_slice(&mini_rgce);
        push_biff_record(&mut mini_wb, 0x04BC, &mini_shrfmla);
        push_biff_record(&mut mini_wb, 0x000A, &[]);
        assert!(
            mini_wb.len() < usize::try_from(CFB_MINI_STREAM_CUTOFF).expect("4096"),
            "mini-stream workbook must be < 4096 bytes (actual {})",
            mini_wb.len()
        );

        let cfb = build_mini_stream_cfb_v3(&mini_wb);
        let err = validate_temp_xls("mini_stream_bomb", &cfb).expect_err(
            "mini-stream (< 4 KiB) aliased BoundSheet8 bomb must be scanned and rejected",
        );
        assert!(err.to_string().contains("shared formula string data"));
    }

    #[test]
    fn test_zip_backslash_and_leading_slash_paths_classified_for_xlsb_and_ods() {
        let pid = std::process::id();
        let (wb, styles, sst, sheet, wb_rels) = build_minimal_valid_xlsb_parts();

        // 1. Valid Windows-zipped XLSB archive using backslash path separators (`xl\workbook.bin`,
        //    `xl\styles.bin`, `xl\sharedStrings.bin`, `xl\worksheets\sheet1.bin`).
        let xlsb_backslash = build_uncompressed_zip(&[
            (r"xl\workbook.bin", &wb),
            ("xl/_rels/workbook.bin.rels", wb_rels.as_bytes()),
            (r"xl\styles.bin", &styles),
            (r"xl\sharedStrings.bin", &sst),
            (r"xl\worksheets\sheet1.bin", &sheet),
        ]);
        let xlsb_path = std::env::temp_dir().join(format!("rsql_xlsb_backslash_{pid}.xlsb"));
        std::fs::write(&xlsb_path, xlsb_backslash).expect("write xlsb");
        let (_file, kind) =
            validate_spreadsheet_archive(&xlsb_path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                .expect("valid backslash-separated XLSB must pass validation");
        assert_eq!(kind, SpreadsheetKind::Xlsb);

        // Verify end-to-end loading through `load_workbook_tables` succeeds and reads the cell value.
        let tables = load_workbook_tables(
            &xlsb_path.to_string_lossy(),
            "tbl",
            true,
            0,
            0,
            DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES,
        )
        .expect("backslash-separated XLSB must load cleanly");
        std::fs::remove_file(&xlsb_path).expect("cleanup");
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].1.height(), 1);

        // 2. Leading-slash XLSB path (`/xl/workbook.bin`) is classified as Xlsb.
        let xlsb_leading_slash = build_uncompressed_zip(&[("/xl/workbook.bin", &wb)]);
        let slash_path = std::env::temp_dir().join(format!("rsql_xlsb_slash_{pid}.xlsb"));
        std::fs::write(&slash_path, xlsb_leading_slash).expect("write");
        let (_file, kind) =
            validate_spreadsheet_archive(&slash_path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                .expect("leading-slash XLSB must pass validation");
        std::fs::remove_file(&slash_path).expect("cleanup");
        assert_eq!(kind, SpreadsheetKind::Xlsb);

        // 3. Exact `content.xml` routes to Ods, whereas backslash-prefixed `\content.xml` does not
        //    misroute to Ods (matching `calamine::Ods::new`'s exact `"content.xml"` lookup).
        let valid_ods_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Sheet1">
      <table:table-row><table:table-cell office:value-type="string"><text:p>ok</text:p></table:table-cell></table:table-row>
    </table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#;
        let ods_exact = build_uncompressed_zip(&[("content.xml", valid_ods_xml.as_bytes())]);
        let ods_exact_path = std::env::temp_dir().join(format!("rsql_ods_exact_{pid}.ods"));
        std::fs::write(&ods_exact_path, ods_exact).expect("write ods");
        let (_file, kind) = validate_spreadsheet_archive(
            &ods_exact_path,
            DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES,
        )
        .expect("exact content.xml ODS must pass validation");
        std::fs::remove_file(&ods_exact_path).expect("cleanup");
        assert_eq!(kind, SpreadsheetKind::Ods);

        let ods_backslash = build_uncompressed_zip(&[(r"\content.xml", valid_ods_xml.as_bytes())]);
        let ods_path = std::env::temp_dir().join(format!("rsql_ods_backslash_{pid}.ods"));
        std::fs::write(&ods_path, ods_backslash).expect("write ods");
        let (_file, kind) =
            validate_spreadsheet_archive(&ods_path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                .expect("non-exact backslash content.xml must not misroute to Ods");
        std::fs::remove_file(&ods_path).expect("cleanup");
        assert_ne!(kind, SpreadsheetKind::Ods);
    }

    #[test]
    fn test_xls_merge_cells_truncation_overflow_and_aliased_budget_rejected() {
        let build_ws_stream = |merge_payload: &[u8], sheet_copies: usize, repeats: usize| {
            let mut stream = Vec::new();
            push_biff_record(&mut stream, 0x0809, &[0x00, 0x06, 0x05, 0x00]);
            let mut bs_offsets = Vec::with_capacity(sheet_copies);
            for i in 0..sheet_copies {
                bs_offsets.push(stream.len() + 4);
                let name = format!("S{i}");
                push_biff_record(&mut stream, 0x0085, &build_boundsheet8_payload(0, &name));
            }
            push_biff_record(&mut stream, 0x000A, &[]);
            let ws_start = u32::try_from(stream.len()).expect("ws start");
            for off in bs_offsets {
                write_u32_le(&mut stream[off..off + 4], ws_start);
            }
            push_biff_record(&mut stream, 0x0809, &[0x00, 0x06, 0x10, 0x00]);
            for _ in 0..repeats {
                push_biff_record(&mut stream, 0x00E5, merge_payload);
            }
            push_biff_record(&mut stream, 0x000A, &[]);
            stream
        };

        // 1. Truncated MergeCells (< 2 bytes) must be rejected without panic.
        for bad in [&[][..], &[0x01u8][..]] {
            let s = build_ws_stream(bad, 1, 1);
            let err = scan_biff8_sst_and_labels(&s)
                .expect_err("truncated MergeCells (0x00E5) must be rejected");
            assert!(err.to_string().contains("MergeCells"));
        }

        // 2. Overflowing count (> 8191) and short payload for declared count must be rejected.
        let mut overflow_cnt = Vec::new();
        push_u16_le(&mut overflow_cnt, 8_192);
        let err = scan_biff8_sst_and_labels(&build_ws_stream(&overflow_cnt, 1, 1))
            .expect_err("MergeCells count > 8191 must be rejected");
        assert!(err.to_string().contains("MergeCells"));

        let mut short_payload = vec![0u8; 10];
        write_u16_le(&mut short_payload[0..2], 10); // needs 82 bytes, has 10
        let err = scan_biff8_sst_and_labels(&build_ws_stream(&short_payload, 1, 1))
            .expect_err("MergeCells payload shorter than 2 + count * 8 must be rejected");
        assert!(err.to_string().contains("MergeCells"));

        // 3. Aliased MergeCells budget overflow: 600 aliased sheets * 10 records * 1,000 entries
        //    = 6,000,000 > MAX_WORKBOOK_CELLS (5,000,000).
        let mut valid_big_merge = vec![0u8; 2 + 1_000 * 8];
        write_u16_le(&mut valid_big_merge[0..2], 1_000);
        let err = scan_biff8_sst_and_labels(&build_ws_stream(&valid_big_merge, 600, 10))
            .expect_err("aliased MergeCells exceeding MAX_WORKBOOK_CELLS must be rejected");
        assert!(err.to_string().contains("cell count exceeds"));

        // 4. Valid small MergeCells record passes cleanly.
        let mut valid_small = vec![0u8; 10];
        write_u16_le(&mut valid_small[0..2], 1);
        scan_biff8_sst_and_labels(&build_ws_stream(&valid_small, 1, 1))
            .expect("valid MergeCells record should pass");
    }

    #[test]
    fn test_xls_sst_empty_continue_and_oob_labelsst_rejected() {
        // 1. SST with an empty CONTINUE (0x003C) shifting subsequent string to index 1 in calamine.
        let mut stream = Vec::new();
        let mut sst_hdr = Vec::new();
        push_u32_le(&mut sst_hdr, 1);
        push_u32_le(&mut sst_hdr, 2);
        push_biff_record(&mut stream, 0x00FC, &sst_hdr);
        push_biff_record(&mut stream, 0x003C, &[]); // empty CONTINUE!
        let mut real_cont = Vec::new();
        push_u16_le(&mut real_cont, 4);
        real_cont.push(0x00);
        real_cont.extend_from_slice(b"BOMB");
        push_biff_record(&mut stream, 0x003C, &real_cont);
        let bs_off = stream.len() + 4;
        push_biff_record(&mut stream, 0x0085, &build_boundsheet8_payload(0, "S1"));
        push_biff_record(&mut stream, 0x000A, &[]);
        let ws_start = u32::try_from(stream.len()).expect("ws start");
        write_u32_le(&mut stream[bs_off..bs_off + 4], ws_start);
        push_biff_record(&mut stream, 0x0809, &[0x00, 0x06, 0x10, 0x00]);
        let mut label_sst = [0u8; 10];
        write_u32_le(&mut label_sst[6..10], 1);
        push_biff_record(&mut stream, 0x00FD, &label_sst);
        push_biff_record(&mut stream, 0x000A, &[]);

        let err = scan_biff8_sst_and_labels(&stream)
            .expect_err("empty CONTINUE chunk in XLS SST must be rejected");
        assert!(err.to_string().contains("empty CONTINUE"));

        // 2. LABELSST referencing an out-of-bounds SST index must be rejected (not silently ignored).
        let mut oob_stream = Vec::new();
        let mut one_sst = Vec::new();
        push_u32_le(&mut one_sst, 1);
        push_u32_le(&mut one_sst, 1);
        push_u16_le(&mut one_sst, 2);
        one_sst.push(0x00);
        one_sst.extend_from_slice(b"ok");
        push_biff_record(&mut oob_stream, 0x00FC, &one_sst);
        let oob_bs_off = oob_stream.len() + 4;
        push_biff_record(&mut oob_stream, 0x0085, &build_boundsheet8_payload(0, "S1"));
        push_biff_record(&mut oob_stream, 0x000A, &[]);
        let oob_ws_start = u32::try_from(oob_stream.len()).expect("ws start");
        write_u32_le(&mut oob_stream[oob_bs_off..oob_bs_off + 4], oob_ws_start);
        push_biff_record(&mut oob_stream, 0x0809, &[0x00, 0x06, 0x10, 0x00]);
        let mut oob_label = [0u8; 10];
        write_u32_le(&mut oob_label[6..10], 1); // SST has length 1 -> index 1 is OOB!
        push_biff_record(&mut oob_stream, 0x00FD, &oob_label);
        push_biff_record(&mut oob_stream, 0x000A, &[]);

        let err = scan_biff8_sst_and_labels(&oob_stream)
            .expect_err("out-of-bounds LABELSST index must be rejected");
        assert!(err.to_string().contains("LABELSST string index"));
    }

    #[test]
    fn test_xlsb_shared_strings_future_block_before_begin_sst_rejected() {
        let pid = std::process::id();
        let (wb, styles, _sst, sheet, wb_rels) = build_minimal_valid_xlsb_parts();

        // Wrap BrtBeginSst (0x009F) + truncated stale-buffer BrtSSTItem (0x0013) inside
        // 0x0023..0x0024: calamine scans for 0x009F with `bounds = &[]`, so prevalidation must
        // NOT enter `in_future_block` before seeing 0x009F.
        let mut bomb_sst = Vec::new();
        push_biff12_record(&mut bomb_sst, 0x0023, &[]);
        let mut sst_hdr = Vec::new();
        push_u32_le(&mut sst_hdr, 1);
        push_u32_le(&mut sst_hdr, 1);
        push_biff12_record(&mut bomb_sst, 0x009F, &sst_hdr);
        let mut bad_item = vec![0u8];
        push_u32_le(&mut bad_item, 1_000_000); // truncated wide_str!
        push_biff12_record(&mut bomb_sst, 0x0013, &bad_item);
        push_biff12_record(&mut bomb_sst, 0x0024, &[]);

        let zip_bytes = build_uncompressed_zip(&[
            ("xl/workbook.bin", &wb),
            ("xl/_rels/workbook.bin.rels", wb_rels.as_bytes()),
            ("xl/styles.bin", &styles),
            ("xl/sharedStrings.bin", &bomb_sst),
            ("xl/worksheets/sheet1.bin", &sheet),
        ]);
        let path = std::env::temp_dir().join(format!("rsql_xlsb_future_sst_{pid}.xlsb"));
        std::fs::write(&path, zip_bytes).expect("write");
        let err = validate_spreadsheet_archive(&path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("BrtBeginSst + BrtSSTItem bomb inside 0x0023..0x0024 must be rejected");
        std::fs::remove_file(&path).expect("cleanup");
        assert!(err.to_string().contains("wide string"));
    }

    #[test]
    fn test_xlsb_extern_sheet_amplification_and_xml_worksheet_bypass_rejected() {
        let pid = std::process::id();
        let (wb, styles, sst, sheet, wb_rels) = build_minimal_valid_xlsb_parts();

        // 1. BrtBundleSh (20,000-char sheet name -> ~120 KiB quoted) + BrtExternSheet
        //    (cxti = 1,000 -> ~120 MiB > 64 MiB MAX_WORKBOOK_STRING_BYTES).
        let mut amp_wb = Vec::new();
        push_biff12_record(&mut amp_wb, 0x0099, &[0x00]);
        let mut big_sh = Vec::new();
        push_u32_le(&mut big_sh, 0);
        push_u32_le(&mut big_sh, 1);
        big_sh.extend_from_slice(&encode_biff12_wide_str("rId1"));
        big_sh.extend_from_slice(&encode_biff12_wide_str(&"'".repeat(20_000)));
        push_biff12_record(&mut amp_wb, 0x009C, &big_sh);
        push_biff12_record(&mut amp_wb, 0x0090, &[]);
        let mut ext_sh = Vec::with_capacity(4 + 1_000 * 12);
        push_u32_le(&mut ext_sh, 1_000);
        ext_sh.resize(4 + 1_000 * 12, 0);
        push_biff12_record(&mut amp_wb, 0x016A, &ext_sh);
        push_biff12_record(&mut amp_wb, 0x0084, &[]);

        let amp_zip = build_uncompressed_zip(&[
            ("xl/workbook.bin", &amp_wb),
            ("xl/_rels/workbook.bin.rels", wb_rels.as_bytes()),
            ("xl/styles.bin", &styles),
            ("xl/sharedStrings.bin", &sst),
            ("xl/worksheets/sheet1.bin", &sheet),
        ]);
        let path1 = std::env::temp_dir().join(format!("rsql_xlsb_extern_amp_{pid}.xlsb"));
        std::fs::write(&path1, amp_zip).expect("write");
        let err = validate_spreadsheet_archive(&path1, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("BrtBundleSh + BrtExternSheet amplification bomb must be rejected");
        std::fs::remove_file(&path1).expect("cleanup");
        assert!(err.to_string().contains("BrtExternSheet"));

        // 2. BrtSupTabs external sheet name amplification (even when externalLink appears AFTER
        //    workbook.bin in the ZIP archive!).
        let mut ext_link = Vec::new();
        let mut sup_tabs = Vec::new();
        push_u32_le(&mut sup_tabs, 1);
        sup_tabs.extend_from_slice(&encode_biff12_wide_str(&"'".repeat(20_000)));
        push_biff12_record(&mut ext_link, 0x0167, &sup_tabs);

        let mut wb_with_ext = Vec::new();
        push_biff12_record(&mut wb_with_ext, 0x0099, &[0x00]);
        let mut small_sh = Vec::new();
        push_u32_le(&mut small_sh, 0);
        push_u32_le(&mut small_sh, 1);
        small_sh.extend_from_slice(&encode_biff12_wide_str("rId1"));
        small_sh.extend_from_slice(&encode_biff12_wide_str("S1"));
        push_biff12_record(&mut wb_with_ext, 0x009C, &small_sh);
        push_biff12_record(&mut wb_with_ext, 0x0090, &[]);
        push_biff12_record(&mut wb_with_ext, 0x016A, &ext_sh);
        push_biff12_record(&mut wb_with_ext, 0x0084, &[]);

        let ext_zip = build_uncompressed_zip(&[
            ("xl/workbook.bin", &wb_with_ext),
            ("xl/_rels/workbook.bin.rels", wb_rels.as_bytes()),
            ("xl/externalLinks/externalLink1.bin", &ext_link),
            ("xl/worksheets/sheet1.bin", &sheet),
        ]);
        let path2 = std::env::temp_dir().join(format!("rsql_xlsb_suptabs_amp_{pid}.xlsb"));
        std::fs::write(&path2, ext_zip).expect("write");
        let err = validate_spreadsheet_archive(&path2, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("BrtSupTabs + BrtExternSheet amplification bomb must be rejected");
        std::fs::remove_file(&path2).expect("cleanup");
        assert!(err.to_string().contains("BrtExternSheet"));

        // 3. `.xml`-named BIFF12 worksheet (`xl/worksheets/sheet1.xml`) with truncated BrtWsDim
        //    (0x0094) header bomb inside an XLSB archive must NOT be skipped!
        let mut bad_ws = Vec::new();
        push_biff12_record(&mut bad_ws, 0x0094, &[0u8; 4]); // BrtWsDim requires 16 bytes
        let xml_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;
        let xml_ws_zip = build_uncompressed_zip(&[
            ("xl/workbook.bin", &wb),
            ("xl/_rels/workbook.bin.rels", xml_rels.as_bytes()),
            ("xl/styles.bin", &styles),
            ("xl/sharedStrings.bin", &sst),
            ("xl/worksheets/sheet1.xml", &bad_ws),
        ]);
        let path3 = std::env::temp_dir().join(format!("rsql_xlsb_xml_ws_{pid}.xlsb"));
        std::fs::write(&path3, xml_ws_zip).expect("write");
        let err = validate_spreadsheet_archive(&path3, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("xl/worksheets/sheet1.xml BIFF12 bomb in XLSB must be validated");
        std::fs::remove_file(&path3).expect("cleanup");
        assert!(err.to_string().contains("0x0094"));
    }

    #[test]
    fn test_ods_nested_table_cell_expand_empty_differential_rejected() {
        let pid = std::process::id();
        let big_str = "A".repeat(10_000);
        // Exact nested `<table:table-cell>` bomb payload that previously bypassed prevalidation
        // when `expand_empty_elements` was false.
        let nested_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Sheet1">
      <table:table-row>
        <table:table-cell office:value-type="string"><table:table-cell/><table:table-cell table:number-columns-repeated="16383" office:string-value="{big_str}"/></table:table-cell>
      </table:table-row>
    </table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#
        );
        let path1 = std::env::temp_dir().join(format!("rsql_ods_nested_cell_{pid}.ods"));
        std::fs::write(&path1, build_ods_zip_from_xml(&nested_xml)).expect("write ods");
        let err = validate_spreadsheet_archive(&path1, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("nested <table:table-cell> bomb must be rejected");
        std::fs::remove_file(&path1).expect("cleanup");
        assert!(err.to_string().contains("nested table-cell"));

        // Nested `<table:table-cell>` hidden inside a `<table:table>` inside a cell must also fail.
        let wrapped_nested_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Sheet1">
      <table:table-row>
        <table:table-cell office:value-type="string"><table:table><table:table-cell/></table:table><table:table-cell table:number-columns-repeated="16383" office:string-value="{big_str}"/></table:table-cell>
      </table:table-row>
    </table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#
        );
        let path2 = std::env::temp_dir().join(format!("rsql_ods_nested_tbl_cell_{pid}.ods"));
        std::fs::write(&path2, build_ods_zip_from_xml(&wrapped_nested_xml)).expect("write ods");
        let err = validate_spreadsheet_archive(&path2, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("table-wrapped nested <table:table-cell> bomb must be rejected");
        std::fs::remove_file(&path2).expect("cleanup");
        assert!(err.to_string().contains("nested table-cell"));
    }

    #[test]
    fn test_xlsx_styles_xf_cloning_bomb_rejected() {
        let pid = std::process::id();
        let pkg_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
        let wb_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>"#;
        let simple_wb = r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="S1" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;
        let simple_sheet = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData/></worksheet>"#;

        // 1. xl/styles.xml <xf> cloning bomb: 1 MiB formatCode * 100 <xf> = 100 MiB > 64 MiB.
        let huge_fmt = "0".repeat(1_048_576);
        let xfs = r#"<xf numFmtId="164"/>"#.repeat(100);
        let bomb_styles = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <numFmts count="1"><numFmt numFmtId="164" formatCode="{huge_fmt}"/></numFmts>
  <cellXfs count="100">{xfs}</cellXfs>
</styleSheet>"#
        );
        let styles_zip = build_uncompressed_zip(&[
            ("_rels/.rels", pkg_rels.as_bytes()),
            ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
            ("xl/workbook.xml", simple_wb.as_bytes()),
            ("xl/styles.xml", bomb_styles.as_bytes()),
            ("xl/worksheets/sheet1.xml", simple_sheet.as_bytes()),
        ]);
        let path1 = std::env::temp_dir().join(format!("rsql_xlsx_styles_bomb_{pid}.xlsx"));
        std::fs::write(&path1, styles_zip).expect("write");
        let err = validate_spreadsheet_archive(&path1, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("XLSX styles.xml <xf> formatCode cloning bomb must be rejected");
        std::fs::remove_file(&path1).expect("cleanup");
        assert!(err.to_string().contains("cellXfs cloning"));

        // 2. xl/styles.xml font <name val="..."/> cloning bomb: 1 MiB font name * 100 <xf>.
        let font_xfs = r#"<xf fontId="0"/>"#.repeat(100);
        let font_bomb_styles = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><name val="{huge_fmt}"/></font></fonts>
  <cellXfs count="100">{font_xfs}</cellXfs>
</styleSheet>"#
        );
        let font_zip = build_uncompressed_zip(&[
            ("_rels/.rels", pkg_rels.as_bytes()),
            ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
            ("xl/workbook.xml", simple_wb.as_bytes()),
            ("xl/styles.xml", font_bomb_styles.as_bytes()),
            ("xl/worksheets/sheet1.xml", simple_sheet.as_bytes()),
        ]);
        let path2 = std::env::temp_dir().join(format!("rsql_xlsx_font_bomb_{pid}.xlsx"));
        std::fs::write(&path2, font_zip).expect("write");
        let err = validate_spreadsheet_archive(&path2, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("XLSX styles.xml <xf> font name cloning bomb must be rejected");
        std::fs::remove_file(&path2).expect("cleanup");
        assert!(err.to_string().contains("cellXfs cloning"));

        // 3. xl/styles.xml exceeding MAX_XLSX_STYLE_ENTRIES (65,537 <xf/> entries).
        let many_xfs = "<xf/>".repeat(MAX_XLSX_STYLE_ENTRIES + 1);
        let excess_xf_styles = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <cellXfs>{many_xfs}</cellXfs>
</styleSheet>"#
        );
        let excess_xf_zip = build_uncompressed_zip(&[
            ("_rels/.rels", pkg_rels.as_bytes()),
            ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
            ("xl/workbook.xml", simple_wb.as_bytes()),
            ("xl/styles.xml", excess_xf_styles.as_bytes()),
            ("xl/worksheets/sheet1.xml", simple_sheet.as_bytes()),
        ]);
        let path3 = std::env::temp_dir().join(format!("rsql_xlsx_excess_xf_{pid}.xlsx"));
        std::fs::write(&path3, excess_xf_zip).expect("write");
        let err = validate_spreadsheet_archive(&path3, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("XLSX styles.xml exceeding MAX_XLSX_STYLE_ENTRIES must be rejected");
        std::fs::remove_file(&path3).expect("cleanup");
        assert!(err.to_string().contains("cellXfs count exceeds"));
    }

    #[test]
    fn test_xlsx_workbook_aliased_and_excess_sheets_rejected() {
        use std::fmt::Write as _;

        let pid = std::process::id();
        let pkg_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
        let wb_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;
        let simple_sheet = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData/></worksheet>"#;

        // 1. xl/workbook.xml aliased-sheet amplification bomb: 500 <sheet> entries aliasing one
        //    600 KiB worksheet = 300 MiB > 256 MiB DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES.
        let mut aliased_sheets = String::new();
        for i in 1..=500usize {
            write!(
                aliased_sheets,
                r#"<sheet name="S{i}" sheetId="{i}" r:id="rId1"/>"#
            )
            .expect("write aliased sheet xml");
        }
        let aliased_wb = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>{aliased_sheets}</sheets>
</workbook>"#
        );
        let padded_sheet = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><!-- {} --><sheetData/></worksheet>"#,
            " ".repeat(600 * 1024)
        );
        let aliased_zip = build_uncompressed_zip(&[
            ("_rels/.rels", pkg_rels.as_bytes()),
            ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
            ("xl/workbook.xml", aliased_wb.as_bytes()),
            ("xl/worksheets/sheet1.xml", padded_sheet.as_bytes()),
        ]);
        let path1 = std::env::temp_dir().join(format!("rsql_xlsx_aliased_sheets_{pid}.xlsx"));
        std::fs::write(&path1, aliased_zip).expect("write");
        let err = validate_spreadsheet_archive(&path1, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("XLSX aliased-sheet XML amplification bomb must be rejected");
        std::fs::remove_file(&path1).expect("cleanup");
        assert!(err.to_string().contains("cumulative worksheet XML size"));

        // 2. xl/workbook.xml exceeding MAX_XLS_SHEETS (10,001 <sheet> entries) must be rejected.
        let mut too_many_sheets = String::new();
        for i in 1..=(MAX_XLS_SHEETS + 1) {
            write!(
                too_many_sheets,
                r#"<sheet name="S{i}" sheetId="{i}" r:id="rId1"/>"#
            )
            .expect("write excess sheet xml");
        }
        let excess_wb = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>{too_many_sheets}</sheets>
</workbook>"#
        );
        let excess_zip = build_uncompressed_zip(&[
            ("_rels/.rels", pkg_rels.as_bytes()),
            ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
            ("xl/workbook.xml", excess_wb.as_bytes()),
            ("xl/worksheets/sheet1.xml", simple_sheet.as_bytes()),
        ]);
        let path2 = std::env::temp_dir().join(format!("rsql_xlsx_excess_sheets_{pid}.xlsx"));
        std::fs::write(&path2, excess_zip).expect("write");
        let err = validate_spreadsheet_archive(&path2, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("XLSX workbook exceeding MAX_XLS_SHEETS must be rejected");
        std::fs::remove_file(&path2).expect("cleanup");
        assert!(err.to_string().contains("sheet count exceeds"));
    }

    #[test]
    fn test_xlsx_styles_and_workbook_state_machine_bypasses_rejected() {
        use std::fmt::Write as _;

        let pid = std::process::id();
        let pkg_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
        let wb_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;
        let simple_wb = r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="S1" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;
        let simple_sheet = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData/></worksheet>"#;
        let huge_fmt = "0".repeat(1_048_576);
        let xfs = r#"<xf numFmtId="164"/>"#.repeat(100);

        // 1. `<styleSheet/>` inside `<cellXfs>` must NOT prematurely exit styles prevalidation.
        let bypass_stylesheet_in_cellxfs = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <numFmts count="1"><numFmt numFmtId="164" formatCode="{huge_fmt}"/></numFmts>
  <cellXfs count="100"><styleSheet/>{xfs}</cellXfs>
</styleSheet>"#
        );
        let zip1 = build_uncompressed_zip(&[
            ("_rels/.rels", pkg_rels.as_bytes()),
            ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
            ("xl/workbook.xml", simple_wb.as_bytes()),
            ("xl/styles.xml", bypass_stylesheet_in_cellxfs.as_bytes()),
            ("xl/worksheets/sheet1.xml", simple_sheet.as_bytes()),
        ]);
        let path1 = std::env::temp_dir().join(format!("rsql_xlsx_bypass_ss_{pid}.xlsx"));
        std::fs::write(&path1, zip1).expect("write");
        let err = validate_spreadsheet_archive(&path1, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("<styleSheet/> inside <cellXfs> must not bypass styles prevalidation");
        std::fs::remove_file(&path1).expect("cleanup");
        assert!(err.to_string().contains("cellXfs cloning"));

        // 2. `<cellXfs/>` inside `<xf>` must NOT reset section to Root.
        let bypass_cellxfs_in_xf = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <numFmts count="1"><numFmt numFmtId="164" formatCode="{huge_fmt}"/></numFmts>
  <cellXfs count="101"><xf numFmtId="0"><cellXfs/></xf>{xfs}</cellXfs>
</styleSheet>"#
        );
        let zip2 = build_uncompressed_zip(&[
            ("_rels/.rels", pkg_rels.as_bytes()),
            ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
            ("xl/workbook.xml", simple_wb.as_bytes()),
            ("xl/styles.xml", bypass_cellxfs_in_xf.as_bytes()),
            ("xl/worksheets/sheet1.xml", simple_sheet.as_bytes()),
        ]);
        let path2 = std::env::temp_dir().join(format!("rsql_xlsx_bypass_xf_{pid}.xlsx"));
        std::fs::write(&path2, zip2).expect("write");
        let err = validate_spreadsheet_archive(&path2, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("<cellXfs/> inside <xf> must not bypass styles prevalidation");
        std::fs::remove_file(&path2).expect("cleanup");
        assert!(err.to_string().contains("cellXfs cloning"));

        // 3. `<workbook/>` inside `<definedName name="x">` must NOT prematurely exit workbook scan.
        let mut aliased_sheets = String::new();
        for i in 1..=500usize {
            write!(
                aliased_sheets,
                r#"<sheet name="S{i}" sheetId="{i}" r:id="rId1"/>"#
            )
            .expect("write sheet");
        }
        let padded_sheet = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><!-- {} --><sheetData/></worksheet>"#,
            " ".repeat(600 * 1024)
        );
        let bypass_wb_in_defined_name = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <definedNames><definedName name="trap"><workbook/></definedName></definedNames>
  <sheets>{aliased_sheets}</sheets>
</workbook>"#
        );
        let zip3 = build_uncompressed_zip(&[
            ("_rels/.rels", pkg_rels.as_bytes()),
            ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
            ("xl/workbook.xml", bypass_wb_in_defined_name.as_bytes()),
            ("xl/worksheets/sheet1.xml", padded_sheet.as_bytes()),
        ]);
        let path3 = std::env::temp_dir().join(format!("rsql_xlsx_bypass_dn_{pid}.xlsx"));
        std::fs::write(&path3, zip3).expect("write");
        let err = validate_spreadsheet_archive(&path3, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("<workbook/> inside <definedName> must not bypass workbook prevalidation");
        std::fs::remove_file(&path3).expect("cleanup");
        assert!(err.to_string().contains("cumulative worksheet XML size"));
    }

    #[test]
    fn test_xlsx_rels_backslash_trailing_and_entity_bypasses_rejected() {
        use std::fmt::Write as _;

        let pid = std::process::id();
        let assert_rejected = |tag: &str, entries: &[(&str, &[u8])], needle: &str| {
            let path = std::env::temp_dir().join(format!("rsql_xlsx_{tag}_{pid}.xlsx"));
            std::fs::write(&path, build_uncompressed_zip(entries)).expect("write");
            let err =
                validate_spreadsheet_archive(&path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                    .expect_err(tag);
            std::fs::remove_file(&path).expect("cleanup");
            assert!(err.to_string().contains(needle), "{tag}: {err}");
        };

        let pkg_rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#;
        let wb_rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#;
        let simple_wb = r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="S1" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
        let simple_sheet = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData/></worksheet>"#;
        let bomb_styles = format!(
            r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><numFmts count="1"><numFmt numFmtId="164" formatCode="{}"/></numFmts><cellXfs count="100">{}</cellXfs></styleSheet>"#,
            "0".repeat(1_048_576),
            r#"<xf numFmtId="164"/>"#.repeat(100)
        );
        let mut aliased_sheets = String::new();
        for i in 1..=500usize {
            write!(
                aliased_sheets,
                r#"<sheet name="S{i}" sheetId="{i}" r:id="rId1"/>"#
            )
            .expect("write sheet");
        }
        let aliased_wb = format!(
            r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets>{aliased_sheets}</sheets></workbook>"#
        );
        let padded_sheet = format!(
            r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><!-- {} --><sheetData/></worksheet>"#,
            " ".repeat(600 * 1024)
        );

        // 1. `_rels/.rels` with `Target="xl\workbook.xml"` (backslash!) sets `xl_path = ""` in
        //    calamine, opening root `styles.xml` and `_rels/xl/workbook.xml.rels`.
        let backslash_pkg_rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl\workbook.xml"/></Relationships>"#;
        assert_rejected(
            "bslash_rels",
            &[
                ("_rels/.rels", backslash_pkg_rels.as_bytes()),
                ("_rels/xl/workbook.xml.rels", wb_rels.as_bytes()),
                ("xl/workbook.xml", simple_wb.as_bytes()),
                ("styles.xml", bomb_styles.as_bytes()),
                ("worksheets/sheet1.xml", simple_sheet.as_bytes()),
            ],
            "cellXfs cloning",
        );

        // 2. Trailing `<Relationship>` after `</Relationships>` in `_rels/.rels` and
        //    `workbook.xml.rels` must be ignored (matching `calamine`'s early break).
        let trailing_pkg_rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="benign/workbook.xml"/>"#;
        assert_rejected(
            "trail_pkg",
            &[
                ("_rels/.rels", trailing_pkg_rels.as_bytes()),
                ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
                ("xl/workbook.xml", simple_wb.as_bytes()),
                ("xl/styles.xml", bomb_styles.as_bytes()),
                ("xl/worksheets/sheet1.xml", simple_sheet.as_bytes()),
            ],
            "cellXfs cloning",
        );

        let trailing_wb_rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/big.xml"/></Relationships><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/tiny.xml"/>"#;
        assert_rejected(
            "trail_wb",
            &[
                ("_rels/.rels", pkg_rels.as_bytes()),
                ("xl/_rels/workbook.xml.rels", trailing_wb_rels.as_bytes()),
                ("xl/workbook.xml", aliased_wb.as_bytes()),
                ("xl/worksheets/big.xml", padded_sheet.as_bytes()),
                ("xl/worksheets/tiny.xml", simple_sheet.as_bytes()),
            ],
            "cumulative worksheet XML size",
        );

        // 3. XML entity differential in `workbook.xml.rels`: `Id="rId&#49;"` must NOT overwrite
        //    raw `Id="rId1"` (matching `calamine`'s raw attribute matching).
        let entity_wb_rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/big.xml"/><Relationship Id="rId&#49;" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/tiny.xml"/></Relationships>"#;
        assert_rejected(
            "entity_wb",
            &[
                ("_rels/.rels", pkg_rels.as_bytes()),
                ("xl/_rels/workbook.xml.rels", entity_wb_rels.as_bytes()),
                ("xl/workbook.xml", aliased_wb.as_bytes()),
                ("xl/worksheets/big.xml", padded_sheet.as_bytes()),
                ("xl/worksheets/tiny.xml", simple_sheet.as_bytes()),
            ],
            "cumulative worksheet XML size",
        );
    }

    #[test]
    fn test_xlsb_external_link_aliasing_bomb_rejected() {
        use std::fmt::Write as _;

        let pid = std::process::id();
        let (wb, styles, sst, sheet, _wb_rels) = build_minimal_valid_xlsb_parts();

        // 1. Single `externalLink1.bin` containing ~84 KiB of `BrtSupTabs` sheet names, aliased
        //    by 1,000 `externalLinks/externalLink1.bin` relationships -> ~84 MiB > 64 MiB.
        let mut ext_link = Vec::new();
        let mut sup_tabs = Vec::new();
        push_u32_le(&mut sup_tabs, 8);
        let sheet_name = "S".repeat(3_500);
        for _ in 0..8 {
            sup_tabs.extend_from_slice(&encode_biff12_wide_str(&sheet_name));
        }
        push_biff12_record(&mut ext_link, 0x0167, &sup_tabs);

        let mut rels_xml = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.bin"/>"#,
        );
        for i in 2..=1_001usize {
            write!(
                rels_xml,
                r#"<Relationship Id="rId{i}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLink" Target="externalLinks/externalLink1.bin"/>"#
            )
            .expect("write rel");
        }
        rels_xml.push_str("</Relationships>");

        let zip_bytes = build_uncompressed_zip(&[
            ("xl/workbook.bin", &wb),
            ("xl/_rels/workbook.bin.rels", rels_xml.as_bytes()),
            ("xl/styles.bin", &styles),
            ("xl/sharedStrings.bin", &sst),
            ("xl/worksheets/sheet1.bin", &sheet),
            ("xl/externalLinks/externalLink1.bin", &ext_link),
        ]);
        let path1 = std::env::temp_dir().join(format!("rsql_xlsb_ext_alias_{pid}.xlsb"));
        std::fs::write(&path1, zip_bytes).expect("write");
        let err = validate_spreadsheet_archive(&path1, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("1,000 aliased XLSB externalLinks relationships must be rejected");
        std::fs::remove_file(&path1).expect("cleanup");
        assert!(err.to_string().contains("external link"));

        // 2. Trailing `<Relationship>` after `</Relationships>` in `workbook.bin.rels` is rejected.
        let trailing_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.bin"/>
</Relationships>
<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLink" Target="externalLinks/externalLink1.bin"/>"#;
        let zip2 = build_uncompressed_zip(&[
            ("xl/workbook.bin", &wb),
            ("xl/_rels/workbook.bin.rels", trailing_rels.as_bytes()),
            ("xl/styles.bin", &styles),
            ("xl/sharedStrings.bin", &sst),
            ("xl/worksheets/sheet1.bin", &sheet),
        ]);
        let path2 = std::env::temp_dir().join(format!("rsql_xlsb_trail_rels_{pid}.xlsb"));
        std::fs::write(&path2, zip2).expect("write");
        let err = validate_spreadsheet_archive(&path2, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("trailing <Relationship> after </Relationships> in XLSB must be rejected");
        std::fs::remove_file(&path2).expect("cleanup");
        assert!(err.to_string().contains("after </Relationships>"));
    }

    #[test]
    fn test_xlsx_with_chartsheet_and_dialogsheet_loads_cleanly() {
        let pid = std::process::id();
        let pkg_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
        let wb_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/chartsheet" Target="chartsheets/sheet1.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/dialogsheet" Target="dialogsheets/sheet1.xml"/>
</Relationships>"#;
        let wb_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="Data" sheetId="1" r:id="rId1"/>
    <sheet name="Chart1" sheetId="2" r:id="rId2"/>
    <sheet name="Dialog1" sheetId="3" r:id="rId3"/>
  </sheets>
</workbook>"#;
        let sheet_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="inlineStr"><is><t>id</t></is></c>
      <c r="B1" t="inlineStr"><is><t>val</t></is></c>
    </row>
    <row r="2">
      <c r="A2"><v>42</v></c>
      <c r="B2" t="inlineStr"><is><t>hello</t></is></c>
    </row>
  </sheetData>
</worksheet>"#;
        let chartsheet_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<chartsheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"/>"#;
        let dialogsheet_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<dialogsheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"/>"#;

        let zip_bytes = build_uncompressed_zip(&[
            ("_rels/.rels", pkg_rels.as_bytes()),
            ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
            ("xl/workbook.xml", wb_xml.as_bytes()),
            ("xl/worksheets/sheet1.xml", sheet_xml.as_bytes()),
            ("xl/chartsheets/sheet1.xml", chartsheet_xml.as_bytes()),
            ("xl/dialogsheets/sheet1.xml", dialogsheet_xml.as_bytes()),
        ]);
        let path = std::env::temp_dir().join(format!("rsql_xlsx_chartsheet_{pid}.xlsx"));
        std::fs::write(&path, zip_bytes).expect("write xlsx");

        let tables = load_workbook_tables(
            &path.to_string_lossy(),
            "book",
            true,
            0,
            0,
            DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES,
        )
        .expect("valid xlsx containing chartsheet and dialogsheet tabs must load cleanly");
        std::fs::remove_file(&path).expect("cleanup");

        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].0, "book__Data");
        assert_eq!(tables[0].1.height(), 1);
    }

    #[test]
    fn test_xlsb_aliased_worksheet_bomb_rejected() {
        let pid = std::process::id();
        let (_wb, styles, sst, mut big_sheet, wb_rels) = build_minimal_valid_xlsb_parts();

        // Pad `sheet1.bin` to ~300 KiB using harmless unknown records so 1,000 aliased
        // `BrtBundleSh` entries referencing `rId1` total ~300 MiB > 256 MiB.
        let pad_payload = vec![0u8; 300 * 1024];
        push_biff12_record(&mut big_sheet, 0x0199, &pad_payload);

        let mut aliased_wb = Vec::new();
        push_biff12_record(&mut aliased_wb, 0x0099, &[0x00]);
        for i in 1..=1_000u32 {
            let mut sh = Vec::new();
            push_u32_le(&mut sh, 0);
            push_u32_le(&mut sh, i);
            sh.extend_from_slice(&encode_biff12_wide_str("rId1"));
            sh.extend_from_slice(&encode_biff12_wide_str(&format!("S{i}")));
            push_biff12_record(&mut aliased_wb, 0x009C, &sh);
        }
        push_biff12_record(&mut aliased_wb, 0x0090, &[]);
        push_biff12_record(&mut aliased_wb, 0x0084, &[]);

        let zip_bytes = build_uncompressed_zip(&[
            ("xl/workbook.bin", &aliased_wb),
            ("xl/_rels/workbook.bin.rels", wb_rels.as_bytes()),
            ("xl/styles.bin", &styles),
            ("xl/sharedStrings.bin", &sst),
            ("xl/worksheets/sheet1.bin", &big_sheet),
        ]);
        let path = std::env::temp_dir().join(format!("rsql_xlsb_alias_ws_{pid}.xlsb"));
        std::fs::write(&path, zip_bytes).expect("write");
        let err = validate_spreadsheet_archive(&path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("1,000 aliased BrtBundleSh worksheets exceeding byte limit must fail");
        std::fs::remove_file(&path).expect("cleanup");
        assert!(err.to_string().contains("cumulative worksheet size"));
    }

    #[test]
    fn test_biff_formula_quadratic_shift_bombs_rejected() {
        let pid = std::process::id();
        let (_wb, styles, sst, sheet, wb_rels) = build_minimal_valid_xlsb_parts();

        // 1. XLSB `BrtName` with oversized rgce (> MAX_BIFF_FORMULA_RGCE_BYTES = 8,192).
        let build_xlsb_brt_name_zip = |rgce: &[u8]| {
            let mut wb = Vec::new();
            push_biff12_record(&mut wb, 0x0099, &[0x00]);
            let mut sh = Vec::new();
            push_u32_le(&mut sh, 0);
            push_u32_le(&mut sh, 1);
            sh.extend_from_slice(&encode_biff12_wide_str("rId1"));
            sh.extend_from_slice(&encode_biff12_wide_str("S1"));
            push_biff12_record(&mut wb, 0x009C, &sh);
            push_biff12_record(&mut wb, 0x0090, &[]);

            let mut name_rec = vec![0u8; 9];
            name_rec.extend_from_slice(&encode_biff12_wide_str("BombName"));
            push_u32_le(&mut name_rec, u32::try_from(rgce.len()).expect("rgce len"));
            name_rec.extend_from_slice(rgce);
            push_biff12_record(&mut wb, 0x0027, &name_rec);
            push_biff12_record(&mut wb, 0x0084, &[]);

            build_uncompressed_zip(&[
                ("xl/workbook.bin", &wb),
                ("xl/_rels/workbook.bin.rels", wb_rels.as_bytes()),
                ("xl/styles.bin", &styles),
                ("xl/sharedStrings.bin", &sst),
                ("xl/worksheets/sheet1.bin", &sheet),
            ])
        };

        let mut huge_parens = vec![0x1E, 0x01, 0x00]; // PtgInt(1)
        huge_parens.resize(MAX_BIFF_FORMULA_RGCE_BYTES + 100, 0x15); // > 8192 PtgParen
        let path1 = std::env::temp_dir().join(format!("rsql_xlsb_paren_len_{pid}.xlsb"));
        std::fs::write(&path1, build_xlsb_brt_name_zip(&huge_parens)).expect("write");
        let err = validate_spreadsheet_archive(&path1, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("oversized XLSB BrtName rgce must be rejected");
        std::fs::remove_file(&path1).expect("cleanup");
        assert!(err.to_string().contains("formula token length"));

        // 2. XLSB `BrtName` <= 8,192 bytes packed with `PtgParen (0x15)` causing quadratic shift.
        let mut quad_parens = vec![0x1E, 0x01, 0x00];
        quad_parens.extend(std::iter::repeat_n(0x15u8, 3_000));
        let path2 = std::env::temp_dir().join(format!("rsql_xlsb_paren_quad_{pid}.xlsb"));
        std::fs::write(&path2, build_xlsb_brt_name_zip(&quad_parens)).expect("write");
        let err = validate_spreadsheet_archive(&path2, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("XLSB BrtName PtgParen quadratic shift bomb must be rejected");
        std::fs::remove_file(&path2).expect("cleanup");
        assert!(err.to_string().contains("formula shift work"));

        // 3. XLS `ShrFmla` `PtgAttrSpace (0x19 0x40 0x00 0xFF)` bomb: 10 tokens = 2,550 spaces
        //    (> MAX_BIFF_FORMULA_SPACE_INSERTS = 2,048).
        let build_xls_shrfmla_stream = |rgce: &[u8], formula_rows: u16| {
            let mut stream = Vec::new();
            push_biff_record(&mut stream, 0x0809, &[0x00, 0x06, 0x05, 0x00]);
            let bs_off = stream.len() + 4;
            push_biff_record(&mut stream, 0x0085, &build_boundsheet8_payload(0, "S1"));
            push_biff_record(&mut stream, 0x000A, &[]);
            let ws_start = u32::try_from(stream.len()).expect("ws start");
            write_u32_le(&mut stream[bs_off..bs_off + 4], ws_start);
            push_biff_record(&mut stream, 0x0809, &[0x00, 0x06, 0x10, 0x00]);
            for row in 0..formula_rows {
                let mut fmla = vec![0u8; 20];
                write_u16_le(&mut fmla[0..2], row);
                write_u16_le(&mut fmla[2..4], 0);
                push_u16_le(&mut fmla, 5);
                fmla.extend_from_slice(&[0x01, 0x00, 0x00, 0x00, 0x00]);
                push_biff_record(&mut stream, 0x0006, &fmla);
            }
            let mut shrfmla = vec![0u8; 8];
            write_u16_le(&mut shrfmla[0..2], 0);
            write_u16_le(&mut shrfmla[2..4], formula_rows.saturating_sub(1));
            shrfmla[4] = 0;
            shrfmla[5] = 0;
            push_u16_le(&mut shrfmla, u16::try_from(rgce.len()).expect("cce"));
            shrfmla.extend_from_slice(rgce);
            push_biff_record(&mut stream, 0x04BC, &shrfmla);
            push_biff_record(&mut stream, 0x000A, &[]);
            stream
        };

        let mut space_bomb_rgce = vec![0x1E, 0x01, 0x00]; // PtgInt(1)
        for _ in 0..10 {
            space_bomb_rgce.extend_from_slice(&[0x19, 0x40, 0x00, 0xFF]);
        }
        let err = scan_biff8_sst_and_labels(&build_xls_shrfmla_stream(&space_bomb_rgce, 10))
            .expect_err("XLS ShrFmla PtgAttrSpace bomb must be rejected");
        assert!(err.to_string().contains("PtgAttrSpace"));

        // 4. XLS `ShrFmla` below per-formula space cap (8 * 255 = 2,040 spaces, ~2.08 MiB shift
        //    per cell) referenced by 40 cells (~83 MiB > 64 MiB cumulative shift cap) is rejected.
        let mut cum_space_rgce = vec![0x1E, 0x01, 0x00];
        for _ in 0..8 {
            cum_space_rgce.extend_from_slice(&[0x19, 0x40, 0x00, 0xFF]);
        }
        let err = scan_biff8_sst_and_labels(&build_xls_shrfmla_stream(&cum_space_rgce, 40))
            .expect_err("XLS ShrFmla cumulative PtgAttrSpace shift bomb must be rejected");
        assert!(err.to_string().contains("formula shift work"));

        // 5. XLS `ShrFmla` oversized `cce` (> 8,192 bytes) is rejected.
        let oversized_rgce = vec![0x15u8; MAX_BIFF_FORMULA_RGCE_BYTES + 1];
        let err = scan_biff8_sst_and_labels(&build_xls_shrfmla_stream(&oversized_rgce, 1))
            .expect_err("XLS ShrFmla exceeding MAX_BIFF_FORMULA_RGCE_BYTES must be rejected");
        assert!(err.to_string().contains("formula token length"));
    }

    #[test]
    fn test_xlsb_with_chartsheet_and_dialogsheet_loads_cleanly() {
        let pid = std::process::id();
        let (_wb, styles, sst, sheet, _wb_rels) = build_minimal_valid_xlsb_parts();

        let wb_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.bin"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/chartsheet" Target="chartsheets/sheet1.bin"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/dialogsheet" Target="dialogsheets/sheet1.bin"/>
</Relationships>"#;

        let mut wb = Vec::new();
        push_biff12_record(&mut wb, 0x0099, &[0x00]);
        for (tab_id, rel_id, name) in [
            (1u32, "rId1", "Data"),
            (2, "rId2", "Chart1"),
            (3, "rId3", "Dialog1"),
        ] {
            let mut sh = Vec::new();
            push_u32_le(&mut sh, 0);
            push_u32_le(&mut sh, tab_id);
            sh.extend_from_slice(&encode_biff12_wide_str(rel_id));
            sh.extend_from_slice(&encode_biff12_wide_str(name));
            push_biff12_record(&mut wb, 0x009C, &sh);
        }
        push_biff12_record(&mut wb, 0x0090, &[]);
        push_biff12_record(&mut wb, 0x0084, &[]);

        // Chartsheets and dialogsheets have valid BIFF12 framing but lack `BrtWsDim` / `BrtBeginSheetData`.
        let mut non_ws_sheet = Vec::new();
        push_biff12_record(&mut non_ws_sheet, 0x0081, &[]);
        push_biff12_record(&mut non_ws_sheet, 0x0082, &[]);

        let zip_bytes = build_uncompressed_zip(&[
            ("xl/workbook.bin", &wb),
            ("xl/_rels/workbook.bin.rels", wb_rels.as_bytes()),
            ("xl/styles.bin", &styles),
            ("xl/sharedStrings.bin", &sst),
            ("xl/worksheets/sheet1.bin", &sheet),
            ("xl/chartsheets/sheet1.bin", &non_ws_sheet),
            ("xl/dialogsheets/sheet1.bin", &non_ws_sheet),
        ]);
        let path = std::env::temp_dir().join(format!("rsql_xlsb_chartsheet_{pid}.xlsb"));
        std::fs::write(&path, zip_bytes).expect("write xlsb");

        let tables = load_workbook_tables(
            &path.to_string_lossy(),
            "book",
            true,
            0,
            0,
            DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES,
        )
        .expect("valid xlsb containing chartsheet and dialogsheet tabs must load cleanly");
        std::fs::remove_file(&path).expect("cleanup");

        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].0, "book__Data");
        assert_eq!(tables[0].1.height(), 1);
    }

    #[test]
    fn test_xls_lbl_defined_name_oom_bomb_rejected() {
        let minimal_lbl = [0u8; 14];

        // 1. Count cap: > MAX_XLSB_DEFINED_NAMES (100,001) `Lbl` records rejected immediately.
        let mut count_stream = Vec::new();
        push_biff_record(&mut count_stream, 0x0809, &[0x00, 0x06, 0x05, 0x00]);
        for _ in 0..=MAX_XLSB_DEFINED_NAMES {
            push_biff_record(&mut count_stream, 0x0018, &minimal_lbl);
        }
        push_biff_record(&mut count_stream, 0x000A, &[]);
        let err = scan_biff8_sst_and_labels(&count_stream)
            .expect_err("excess XLS Lbl records must be rejected");
        assert!(err.to_string().contains("defined name count"));

        // 2. Sheet-name expansion amplification below count cap: 50,000 `Lbl` records placed
        //    BEFORE a 255-char `BoundSheet8` name -> 50,000 * (1,532 + 48) = 79 MiB > 64 MiB.
        let mut amp_stream = Vec::new();
        push_biff_record(&mut amp_stream, 0x0809, &[0x00, 0x06, 0x05, 0x00]);
        for _ in 0..50_000usize {
            push_biff_record(&mut amp_stream, 0x0018, &minimal_lbl);
        }
        let bs_off = amp_stream.len() + 4;
        let long_sheet_name = "S".repeat(255);
        push_biff_record(
            &mut amp_stream,
            0x0085,
            &build_boundsheet8_payload(0, &long_sheet_name),
        );
        push_biff_record(&mut amp_stream, 0x000A, &[]);
        let ws_start = u32::try_from(amp_stream.len()).expect("ws start");
        write_u32_le(&mut amp_stream[bs_off..bs_off + 4], ws_start);
        push_biff_record(&mut amp_stream, 0x0809, &[0x00, 0x06, 0x10, 0x00]);
        push_biff_record(&mut amp_stream, 0x000A, &[]);

        let err = scan_biff8_sst_and_labels(&amp_stream)
            .expect_err("XLS Lbl sheet-name expansion OOM bomb must be rejected");
        assert!(err.to_string().contains("defined name data"));
    }

    #[test]
    fn test_biff_ptg_func_stack_desync_and_biff8_single_formula_cap_rejected() {
        let pid = std::process::id();
        let lbl = build_255_char_lbl_payload();

        // Build a formula that stays under `MAX_SINGLE_FORMULA_EXPANDED_BYTES` (32 KiB) while
        // collapsing `[0, ~26.8 KiB, ..., ...]` via `PtgFunc (0x41, iftab=29 INDEX, 4 args)`
        // before applying 500 `PtgUplus (0x12)` tokens (~13.4 MiB shift > 4 MiB).
        let mut ptg_func_shift_rgce = Vec::new();
        for i in 0..35usize {
            ptg_func_shift_rgce.push(0x43); // PtgName
            push_u32_le(&mut ptg_func_shift_rgce, 1);
            if i > 0 {
                ptg_func_shift_rgce.push(0x03); // PtgAdd
            }
        }
        for _ in 0..3 {
            ptg_func_shift_rgce.extend_from_slice(&[0x1E, 0x01, 0x00]); // PtgInt(1)
        }
        ptg_func_shift_rgce.extend_from_slice(&[0x41, 29, 0]); // PtgFunc(INDEX, 4 args)
        ptg_func_shift_rgce.extend(std::iter::repeat_n(0x12u8, 500)); // 500 x PtgUplus

        let build_xls_formula_stream = |rgce: &[u8]| {
            let mut stream = Vec::new();
            push_biff_record(&mut stream, 0x0809, &[0x00, 0x06, 0x05, 0x00]);
            push_biff_record(&mut stream, 0x0018, &lbl);
            let bs_off = stream.len() + 4;
            push_biff_record(&mut stream, 0x0085, &build_boundsheet8_payload(0, "S1"));
            push_biff_record(&mut stream, 0x000A, &[]);
            let ws_start = u32::try_from(stream.len()).expect("ws start");
            write_u32_le(&mut stream[bs_off..bs_off + 4], ws_start);
            push_biff_record(&mut stream, 0x0809, &[0x00, 0x06, 0x10, 0x00]);
            let mut fmla = vec![0u8; 20];
            push_u16_le(&mut fmla, u16::try_from(rgce.len()).expect("cce"));
            fmla.extend_from_slice(rgce);
            push_biff_record(&mut stream, 0x0006, &fmla);
            push_biff_record(&mut stream, 0x000A, &[]);
            stream
        };

        // 1. XLS `PtgFunc` + `PtgUplus` shift bomb rejected via stack collapse.
        let err = scan_biff8_sst_and_labels(&build_xls_formula_stream(&ptg_func_shift_rgce))
            .expect_err("XLS PtgFunc + PtgUplus shift bomb must be rejected");
        assert!(err.to_string().contains("formula shift work"));

        // 2. XLS single formula exceeding MAX_SINGLE_FORMULA_EXPANDED_BYTES (32 KiB) rejected.
        let mut huge_single_rgce = Vec::new();
        for i in 0..50usize {
            huge_single_rgce.push(0x43);
            push_u32_le(&mut huge_single_rgce, 1);
            if i > 0 {
                huge_single_rgce.push(0x03);
            }
        }
        let err = scan_biff8_sst_and_labels(&build_xls_formula_stream(&huge_single_rgce))
            .expect_err("XLS single formula exceeding 32 KiB expansion cap must be rejected");
        assert!(err.to_string().contains("expanded formula size"));

        // 3. XLSB `BrtName` `PtgFunc` + `PtgUplus` shift bomb rejected via stack collapse.
        let (_wb, styles, sst, sheet, wb_rels) = build_minimal_valid_xlsb_parts();
        let mut wb = Vec::new();
        push_biff12_record(&mut wb, 0x0099, &[0x00]);
        let mut sh = Vec::new();
        push_u32_le(&mut sh, 0);
        push_u32_le(&mut sh, 1);
        sh.extend_from_slice(&encode_biff12_wide_str("rId1"));
        sh.extend_from_slice(&encode_biff12_wide_str("S1"));
        push_biff12_record(&mut wb, 0x009C, &sh);
        push_biff12_record(&mut wb, 0x0090, &[]);

        // BrtName #1 establishes a 255-char defined name (`max_name_bytes = 765`).
        let mut long_name_rec = vec![0u8; 9];
        long_name_rec.extend_from_slice(&encode_biff12_wide_str(&"N".repeat(255)));
        push_u32_le(&mut long_name_rec, 0);
        push_biff12_record(&mut wb, 0x0027, &long_name_rec);

        // BrtName #2 runs the `PtgFunc` + `PtgUplus` shift bomb referencing BrtName #1.
        let mut bomb_name_rec = vec![0u8; 9];
        bomb_name_rec.extend_from_slice(&encode_biff12_wide_str("Bomb"));
        push_u32_le(
            &mut bomb_name_rec,
            u32::try_from(ptg_func_shift_rgce.len()).expect("rgce len"),
        );
        bomb_name_rec.extend_from_slice(&ptg_func_shift_rgce);
        push_biff12_record(&mut wb, 0x0027, &bomb_name_rec);
        push_biff12_record(&mut wb, 0x0084, &[]);

        let zip_bytes = build_uncompressed_zip(&[
            ("xl/workbook.bin", &wb),
            ("xl/_rels/workbook.bin.rels", wb_rels.as_bytes()),
            ("xl/styles.bin", &styles),
            ("xl/sharedStrings.bin", &sst),
            ("xl/worksheets/sheet1.bin", &sheet),
        ]);
        let path = std::env::temp_dir().join(format!("rsql_xlsb_ptgfunc_shift_{pid}.xlsb"));
        std::fs::write(&path, zip_bytes).expect("write");
        let err = validate_spreadsheet_archive(&path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("XLSB BrtName PtgFunc + PtgUplus shift bomb must be rejected");
        std::fs::remove_file(&path).expect("cleanup");
        assert!(err.to_string().contains("formula shift work"));
    }

    #[test]
    fn test_xlsx_shared_strings_oom_bomb_rejected() {
        let pid = std::process::id();
        let pkg_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
        let wb_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="customStrings.xml"/>
</Relationships>"#;
        let simple_wb = r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="S1" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;
        let simple_sheet = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData/></worksheet>"#;

        // 50,000 `<si/>` entries = ~250 KiB XML (< 1 MiB uncompressed budget), but
        // 50,000 * 24 bytes = 1.2 MiB > 1 MiB budget; include `<si><sst/></si>` first to prove
        // embedded `<sst/>` inside `<si>` cannot terminate sharedStrings prevalidation early.
        let bomb_sst = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><si><sst/></si>{}</sst>"#,
            "<si/>".repeat(50_000)
        );

        // 1. Default `xl/sharedStrings.xml` path rejected before `calamine::Xlsx::new`.
        let zip1 = build_uncompressed_zip(&[
            ("_rels/.rels", pkg_rels.as_bytes()),
            ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
            ("xl/workbook.xml", simple_wb.as_bytes()),
            ("xl/worksheets/sheet1.xml", simple_sheet.as_bytes()),
            ("xl/sharedStrings.xml", bomb_sst.as_bytes()),
        ]);
        let path1 = std::env::temp_dir().join(format!("rsql_xlsx_sst_bomb_{pid}.xlsx"));
        std::fs::write(&path1, zip1).expect("write");
        let err = validate_spreadsheet_archive(&path1, 1024 * 1024)
            .expect_err("high-count <si/> xl/sharedStrings.xml must be rejected");
        std::fs::remove_file(&path1).expect("cleanup");
        assert!(err.to_string().contains("sharedStrings.xml"));

        // 2. Non-default `/relationships/sharedStrings` rel target (`xl/customStrings.xml`) also validated.
        let zip2 = build_uncompressed_zip(&[
            ("_rels/.rels", pkg_rels.as_bytes()),
            ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
            ("xl/workbook.xml", simple_wb.as_bytes()),
            ("xl/worksheets/sheet1.xml", simple_sheet.as_bytes()),
            ("xl/customStrings.xml", bomb_sst.as_bytes()),
        ]);
        let path2 = std::env::temp_dir().join(format!("rsql_xlsx_sst_rel_bomb_{pid}.xlsx"));
        std::fs::write(&path2, zip2).expect("write");
        let err = validate_spreadsheet_archive(&path2, 1024 * 1024)
            .expect_err("high-count <si/> via sharedStrings relationship must be rejected");
        std::fs::remove_file(&path2).expect("cleanup");
        assert!(err.to_string().contains("sharedStrings.xml"));

        // 3. Valid `xl/sharedStrings.xml` passes cleanly.
        let valid_sst = r#"<?xml version="1.0" encoding="UTF-8"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><si><t>hello</t></si><si><t>world</t></si></sst>"#;
        let zip3 = build_uncompressed_zip(&[
            ("_rels/.rels", pkg_rels.as_bytes()),
            ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
            ("xl/workbook.xml", simple_wb.as_bytes()),
            ("xl/worksheets/sheet1.xml", simple_sheet.as_bytes()),
            ("xl/sharedStrings.xml", valid_sst.as_bytes()),
        ]);
        let path3 = std::env::temp_dir().join(format!("rsql_xlsx_sst_valid_{pid}.xlsx"));
        std::fs::write(&path3, zip3).expect("write");
        let _ = validate_spreadsheet_archive(&path3, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect("valid sharedStrings.xml must pass");
        std::fs::remove_file(&path3).expect("cleanup");
    }

    #[test]
    fn test_xlsb_rels_and_trailing_slash_external_link_validated() {
        let pid = std::process::id();
        let (_wb, styles, sst, sheet, _wb_rels) = build_minimal_valid_xlsb_parts();

        // External link hidden under `/_rels/` or trailing `/` with oversized `BrtSupTabs`
        // sheet name + `BrtExternSheet` must be resolved and rejected (never dummy-fallback).
        let mut ext_link = Vec::new();
        let mut sup_tabs = Vec::new();
        push_u32_le(&mut sup_tabs, 1);
        sup_tabs.extend_from_slice(&encode_biff12_wide_str(&"'".repeat(20_000)));
        push_biff12_record(&mut ext_link, 0x0167, &sup_tabs);

        let mut ext_sh = Vec::with_capacity(4 + 1_000 * 12);
        push_u32_le(&mut ext_sh, 1_000);
        ext_sh.resize(4 + 1_000 * 12, 0);
        let mut wb_with_ext = Vec::new();
        push_biff12_record(&mut wb_with_ext, 0x0099, &[0x00]);
        let mut small_sh = Vec::new();
        push_u32_le(&mut small_sh, 0);
        push_u32_le(&mut small_sh, 1);
        small_sh.extend_from_slice(&encode_biff12_wide_str("rId1"));
        small_sh.extend_from_slice(&encode_biff12_wide_str("S1"));
        push_biff12_record(&mut wb_with_ext, 0x009C, &small_sh);
        push_biff12_record(&mut wb_with_ext, 0x0090, &[]);
        push_biff12_record(&mut wb_with_ext, 0x016A, &ext_sh);
        push_biff12_record(&mut wb_with_ext, 0x0084, &[]);

        for (tag, target, zip_name) in [
            (
                "ext_rels",
                "externalLinks/_rels/ext1.bin",
                "xl/externalLinks/_rels/ext1.bin",
            ),
            (
                "ext_slash",
                "externalLinks/ext1.bin/",
                "xl/externalLinks/ext1.bin/",
            ),
        ] {
            let rels = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.bin"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLink" Target="{target}"/>
</Relationships>"#
            );
            let zip_bytes = build_uncompressed_zip(&[
                ("xl/workbook.bin", &wb_with_ext),
                ("xl/_rels/workbook.bin.rels", rels.as_bytes()),
                ("xl/styles.bin", &styles),
                ("xl/sharedStrings.bin", &sst),
                ("xl/worksheets/sheet1.bin", &sheet),
                (zip_name, &ext_link),
            ]);
            let path = std::env::temp_dir().join(format!("rsql_xlsb_{tag}_{pid}.xlsb"));
            std::fs::write(&path, zip_bytes).expect("write");
            let err =
                validate_spreadsheet_archive(&path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                    .expect_err(tag);
            std::fs::remove_file(&path).expect("cleanup");
            assert!(err.to_string().contains("BrtExternSheet"), "{tag}: {err}");
        }
    }

    #[test]
    fn test_xlsb_rels_and_trailing_slash_worksheet_validated() {
        let pid = std::process::id();
        let (wb, styles, sst, sheet, wb_rels) = build_minimal_valid_xlsb_parts();

        // 1. Worksheet hidden under `/_rels/` or trailing `/` with truncated `BrtWsDim` (0x0094)
        //    must be validated and rejected.
        let mut bad_ws = Vec::new();
        push_biff12_record(&mut bad_ws, 0x0094, &[0u8; 4]);
        for (tag, target, zip_name) in [
            (
                "ws_rels",
                "worksheets/_rels/sheet1.bin",
                "xl/worksheets/_rels/sheet1.bin",
            ),
            (
                "ws_slash",
                "worksheets/sheet1.bin/",
                "xl/worksheets/sheet1.bin/",
            ),
        ] {
            let rels = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="{target}"/>
</Relationships>"#
            );
            let zip_bytes = build_uncompressed_zip(&[
                ("xl/workbook.bin", &wb),
                ("xl/_rels/workbook.bin.rels", rels.as_bytes()),
                ("xl/styles.bin", &styles),
                ("xl/sharedStrings.bin", &sst),
                (zip_name, &bad_ws),
            ]);
            let path = std::env::temp_dir().join(format!("rsql_xlsb_{tag}_{pid}.xlsb"));
            std::fs::write(&path, zip_bytes).expect("write");
            let err =
                validate_spreadsheet_archive(&path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                    .expect_err(tag);
            std::fs::remove_file(&path).expect("cleanup");
            assert!(err.to_string().contains("0x0094"), "{tag}: {err}");
        }

        // 2. Valid XLSB with unreferenced XML worksheet `.rels` and directory entry still loads.
        let sheet_rels_xml = r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"/>"#;
        let valid_zip = build_uncompressed_zip(&[
            ("xl/workbook.bin", &wb),
            ("xl/_rels/workbook.bin.rels", wb_rels.as_bytes()),
            ("xl/styles.bin", &styles),
            ("xl/sharedStrings.bin", &sst),
            ("xl/worksheets/", &[]),
            (
                "xl/worksheets/_rels/sheet1.bin.rels",
                sheet_rels_xml.as_bytes(),
            ),
            ("xl/worksheets/sheet1.bin", &sheet),
        ]);
        let valid_path = std::env::temp_dir().join(format!("rsql_xlsb_valid_rels_{pid}.xlsb"));
        std::fs::write(&valid_path, valid_zip).expect("write");
        let tables = load_workbook_tables(
            &valid_path.to_string_lossy(),
            "tbl",
            true,
            0,
            0,
            DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES,
        )
        .expect("valid XLSB with unreferenced worksheet .rels and directory entry must load");
        std::fs::remove_file(&valid_path).expect("cleanup");
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].1.height(), 1);
    }

    #[test]
    fn test_duplicate_sheet_names_rejected_across_formats() {
        let pid = std::process::id();

        // 1. XLSX literal duplicate sheet names and XML-entity equivalent sheet names rejected.
        let pkg_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
        let wb_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
</Relationships>"#;
        let simple_sheet = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData/></worksheet>"#;

        for (tag, sheets_xml) in [
            (
                "xlsx_dup_literal",
                r#"<sheet name="S" sheetId="1" r:id="rId1"/><sheet name="S" sheetId="2" r:id="rId2"/>"#,
            ),
            (
                "xlsx_dup_entity",
                r#"<sheet name="A&amp;B" sheetId="1" r:id="rId1"/><sheet name="A&#38;B" sheetId="2" r:id="rId2"/>"#,
            ),
        ] {
            let wb_xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>{sheets_xml}</sheets>
</workbook>"#
            );
            let zip_bytes = build_uncompressed_zip(&[
                ("_rels/.rels", pkg_rels.as_bytes()),
                ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
                ("xl/workbook.xml", wb_xml.as_bytes()),
                ("xl/worksheets/sheet1.xml", simple_sheet.as_bytes()),
                ("xl/worksheets/sheet2.xml", simple_sheet.as_bytes()),
            ]);
            let path = std::env::temp_dir().join(format!("rsql_{tag}_{pid}.xlsx"));
            std::fs::write(&path, zip_bytes).expect("write");
            let err =
                validate_spreadsheet_archive(&path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                    .expect_err(tag);
            std::fs::remove_file(&path).expect("cleanup");
            assert!(
                err.to_string().contains("duplicate sheet name"),
                "{tag}: {err}"
            );
        }

        // 2. XLSB duplicate sheet names rejected.
        let (_wb, styles, sst, sheet, _wb_rels) = build_minimal_valid_xlsb_parts();
        let xlsb_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.bin"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.bin"/>
</Relationships>"#;
        let mut dup_xlsb_wb = Vec::new();
        push_biff12_record(&mut dup_xlsb_wb, 0x0099, &[0x00]);
        for (tab_id, rel_id) in [(1u32, "rId1"), (2, "rId2")] {
            let mut sh = Vec::new();
            push_u32_le(&mut sh, 0);
            push_u32_le(&mut sh, tab_id);
            sh.extend_from_slice(&encode_biff12_wide_str(rel_id));
            sh.extend_from_slice(&encode_biff12_wide_str("DupSheet"));
            push_biff12_record(&mut dup_xlsb_wb, 0x009C, &sh);
        }
        push_biff12_record(&mut dup_xlsb_wb, 0x0090, &[]);
        push_biff12_record(&mut dup_xlsb_wb, 0x0084, &[]);
        let xlsb_zip = build_uncompressed_zip(&[
            ("xl/workbook.bin", &dup_xlsb_wb),
            ("xl/_rels/workbook.bin.rels", xlsb_rels.as_bytes()),
            ("xl/styles.bin", &styles),
            ("xl/sharedStrings.bin", &sst),
            ("xl/worksheets/sheet1.bin", &sheet),
            ("xl/worksheets/sheet2.bin", &sheet),
        ]);
        let xlsb_path = std::env::temp_dir().join(format!("rsql_xlsb_dup_sheet_{pid}.xlsb"));
        std::fs::write(&xlsb_path, xlsb_zip).expect("write");
        let err =
            validate_spreadsheet_archive(&xlsb_path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                .expect_err("duplicate sheet names in XLSB must be rejected");
        std::fs::remove_file(&xlsb_path).expect("cleanup");
        assert!(err.to_string().contains("duplicate sheet name"));

        // 3. ODS duplicate table names rejected.
        let dup_ods_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Dup"><table:table-row><table:table-cell/></table:table-row></table:table>
    <table:table table:name="Dup"><table:table-row><table:table-cell/></table:table-row></table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#;
        let ods_path = std::env::temp_dir().join(format!("rsql_ods_dup_table_{pid}.ods"));
        std::fs::write(&ods_path, build_ods_zip_from_xml(dup_ods_xml)).expect("write");
        let err =
            validate_spreadsheet_archive(&ods_path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                .expect_err("duplicate table names in ODS must be rejected");
        std::fs::remove_file(&ods_path).expect("cleanup");
        assert!(err.to_string().contains("duplicate table name"));
    }

    #[test]
    fn test_ods_style_table_properties_quadratic_bomb_rejected() {
        let pid = std::process::id();

        // 1. Oversized `style:name` (> MAX_ODS_STYLE_NAME_BYTES = 16 KiB) rejected immediately.
        let oversized_name = "S".repeat(MAX_ODS_STYLE_NAME_BYTES + 1);
        let oversized_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0">
  <office:automatic-styles><style:style style:name="{oversized_name}"><style:table-properties/></style:style></office:automatic-styles>
  <office:body><office:spreadsheet><table:table table:name="Sheet1"/></office:spreadsheet></office:body>
</office:document-content>"#
        );
        let path1 = std::env::temp_dir().join(format!("rsql_ods_style_oversized_{pid}.ods"));
        std::fs::write(&path1, build_ods_zip_from_xml(&oversized_xml)).expect("write");
        let err = validate_spreadsheet_archive(&path1, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("oversized ODS style:name must be rejected");
        std::fs::remove_file(&path1).expect("cleanup");
        assert!(err.to_string().contains("style:name"));

        // 2. Sticky `<style:style style:name="16KiB"/>` persisting past `</style:style>` and
        //    `<table:named-expressions><style:style/></table:named-expressions>` + 5,000 repeated
        //    `<style:table-properties/>` (~80 MiB > 64 MiB MAX_WORKBOOK_STRING_BYTES) rejected.
        let max_name = "X".repeat(MAX_ODS_STYLE_NAME_BYTES);
        let props = "<style:table-properties/>".repeat(5_000);
        let quad_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0">
  <office:automatic-styles>
    <style:style style:name="{max_name}"/>
    <table:named-expressions><style:style/></table:named-expressions>
    {props}
  </office:automatic-styles>
  <office:body><office:spreadsheet><table:table table:name="Sheet1"/></office:spreadsheet></office:body>
</office:document-content>"#
        );
        let path2 = std::env::temp_dir().join(format!("rsql_ods_style_quad_{pid}.ods"));
        std::fs::write(&path2, build_ods_zip_from_xml(&quad_xml)).expect("write");
        let err = validate_spreadsheet_archive(&path2, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect_err("ODS sticky style:name + repeated style:table-properties bomb must fail");
        std::fs::remove_file(&path2).expect("cleanup");
        assert!(err.to_string().contains("table-properties"));

        // 3. Valid ODS with normal style and `<style:table-properties table:display="true"/>` passes.
        let valid_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:automatic-styles>
    <style:style style:name="ta1"><style:table-properties table:display="true"/></style:style>
  </office:automatic-styles>
  <office:body><office:spreadsheet>
    <table:table table:name="Sheet1" table:style-name="ta1">
      <table:table-row><table:table-cell office:value-type="string"><text:p>ok</text:p></table:table-cell></table:table-row>
    </table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#;
        let path3 = std::env::temp_dir().join(format!("rsql_ods_style_valid_{pid}.ods"));
        std::fs::write(&path3, build_ods_zip_from_xml(valid_xml)).expect("write");
        let _ = validate_spreadsheet_archive(&path3, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
            .expect("valid ODS with table-properties style must pass");
        std::fs::remove_file(&path3).expect("cleanup");
    }

    fn build_minimal_valid_biff8_workbook() -> Vec<u8> {
        let mut stream = Vec::new();
        // Workbook Globals BOF (0x0809, BIFF8 = 0x0600, type = 0x0005, 16-byte payload)
        let mut globals_bof = [0u8; 16];
        write_u16_le(&mut globals_bof[0..2], 0x0600);
        write_u16_le(&mut globals_bof[2..4], 0x0005);
        push_biff_record(&mut stream, 0x0809, &globals_bof);
        let bs_off = stream.len() + 4;
        push_biff_record(&mut stream, 0x0085, &build_boundsheet8_payload(0, "Sheet1"));
        push_biff_record(&mut stream, 0x000A, &[]); // Globals EOF

        let ws_start = u32::try_from(stream.len()).expect("ws start");
        write_u32_le(&mut stream[bs_off..bs_off + 4], ws_start);

        // Worksheet BOF (0x0809, BIFF8 = 0x0600, type = 0x0010, 16-byte payload)
        let mut ws_bof = [0u8; 16];
        write_u16_le(&mut ws_bof[0..2], 0x0600);
        write_u16_le(&mut ws_bof[2..4], 0x0010);
        push_biff_record(&mut stream, 0x0809, &ws_bof);

        // Row 0, Col 0: LABEL (0x0204) = "val"
        let mut hdr_label = Vec::new();
        push_u16_le(&mut hdr_label, 0);
        push_u16_le(&mut hdr_label, 0);
        push_u16_le(&mut hdr_label, 0);
        push_u16_le(&mut hdr_label, 3);
        hdr_label.push(0x00);
        hdr_label.extend_from_slice(b"val");
        push_biff_record(&mut stream, 0x0204, &hdr_label);

        // Row 1, Col 0: NUMBER (0x0203) = 42.0
        let mut num = Vec::new();
        push_u16_le(&mut num, 1);
        push_u16_le(&mut num, 0);
        push_u16_le(&mut num, 0);
        let bits = 42.0f64.to_bits();
        push_u32_le(&mut num, u32::try_from(bits & 0xFFFF_FFFF).expect("lo"));
        push_u32_le(&mut num, u32::try_from(bits >> 32).expect("hi"));
        push_biff_record(&mut stream, 0x0203, &num);

        push_biff_record(&mut stream, 0x000A, &[]); // Worksheet EOF
        // Pad to >= 4096 bytes so the Workbook stream lives in regular FAT sectors.
        stream.resize(4096, 0);
        stream
    }

    fn build_truncated_merge_cells_biff8_workbook() -> Vec<u8> {
        let mut panic_wb = Vec::new();
        let mut globals_bof = [0u8; 16];
        write_u16_le(&mut globals_bof[0..2], 0x0600);
        write_u16_le(&mut globals_bof[2..4], 0x0005);
        push_biff_record(&mut panic_wb, 0x0809, &globals_bof);
        let bs_off = panic_wb.len() + 4;
        push_biff_record(&mut panic_wb, 0x0085, &build_boundsheet8_payload(0, "S1"));
        push_biff_record(&mut panic_wb, 0x000A, &[]);
        let ws_start = u32::try_from(panic_wb.len()).expect("ws start");
        write_u32_le(&mut panic_wb[bs_off..bs_off + 4], ws_start);
        let mut ws_bof = [0u8; 16];
        write_u16_le(&mut ws_bof[0..2], 0x0600);
        write_u16_le(&mut ws_bof[2..4], 0x0010);
        push_biff_record(&mut panic_wb, 0x0809, &ws_bof);
        push_biff_record(&mut panic_wb, 0x00E5, &[0x01]); // truncated MergeCells
        push_biff_record(&mut panic_wb, 0x000A, &[]);
        panic_wb.resize(4096, 0);
        panic_wb
    }

    #[test]
    fn test_xls_cfb_root_sibling_workbook_bypass_rejected_without_panic() {
        let pid = std::process::id();
        let panic_wb = build_truncated_merge_cells_biff8_workbook();
        let panic_wb_len = u32::try_from(panic_wb.len()).expect("len");
        let decoy_wb = build_minimal_valid_biff8_workbook();
        let decoy_wb_len = u32::try_from(decoy_wb.len()).expect("decoy len");

        let mk_root = |left_sib: u32, right_sib: u32, child: u32| TestCfbDirEntry {
            name: "Root Entry",
            obj_type: 5,
            left_sib,
            right_sib,
            child,
            start_sector: CFB_ENDOFCHAIN,
            stream_len: 0,
        };
        let mk_wb = |start_sector: u32, stream_len: u32| TestCfbDirEntry {
            name: "Workbook",
            obj_type: 2,
            left_sib: CFB_NO_STREAM,
            right_sib: CFB_NO_STREAM,
            child: CFB_NO_STREAM,
            start_sector,
            stream_len,
        };
        let assert_load_rejected = |tag: &str, cfb: &[u8]| {
            let path = std::env::temp_dir().join(format!("rsql_xls_{tag}_{pid}.xls"));
            std::fs::write(&path, cfb).expect("write");
            let err = load_workbook_tables(
                &path.to_string_lossy(),
                "tbl",
                true,
                0,
                0,
                DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES,
            )
            .expect_err(tag);
            std::fs::remove_file(&path).expect("cleanup");
            assert!(err.to_string().contains("sibling"), "{tag}: {err}");
        };

        // 1. "Workbook" placed at `root.left_sibling` with `root.child == CFB_NO_STREAM`.
        let left_sib_only = build_test_cfb_v3(
            &[
                mk_root(1, CFB_NO_STREAM, CFB_NO_STREAM),
                mk_wb(2, panic_wb_len),
            ],
            &[(2, &panic_wb)],
            CFB_MINI_STREAM_CUTOFF,
        );
        assert_load_rejected("root_left_sib", &left_sib_only);

        // 2. Decoy harmless "Workbook" under `root.child` + malicious "Workbook" at `root.left_sibling`.
        let decoy_and_left_sib = build_test_cfb_v3(
            &[
                mk_root(2, CFB_NO_STREAM, 1),
                mk_wb(2, decoy_wb_len),
                mk_wb(10, panic_wb_len),
            ],
            &[(2, &decoy_wb), (10, &panic_wb)],
            CFB_MINI_STREAM_CUTOFF,
        );
        assert_load_rejected("root_decoy_sib", &decoy_and_left_sib);

        // 3. Non-NO_STREAM `root.right_sibling` is also rejected cleanly.
        let right_sib = build_test_cfb_v3(
            &[
                mk_root(CFB_NO_STREAM, 1, CFB_NO_STREAM),
                mk_wb(2, decoy_wb_len),
            ],
            &[(2, &decoy_wb)],
            CFB_MINI_STREAM_CUTOFF,
        );
        assert_load_rejected("root_right_sib", &right_sib);
    }

    #[test]
    fn test_xls_cfb_header_difat_free_sector_followed_by_zero_padding_accepted() {
        let pid = std::process::id();
        let valid_wb = build_minimal_valid_biff8_workbook();
        let valid_wb_len = u32::try_from(valid_wb.len()).expect("len");

        let mut cfb = build_test_cfb_v3(
            &[
                TestCfbDirEntry {
                    name: "Root Entry",
                    obj_type: 5,
                    left_sib: CFB_NO_STREAM,
                    right_sib: CFB_NO_STREAM,
                    child: 1,
                    start_sector: CFB_ENDOFCHAIN,
                    stream_len: 0,
                },
                TestCfbDirEntry {
                    name: "Workbook",
                    obj_type: 2,
                    left_sib: CFB_NO_STREAM,
                    right_sib: CFB_NO_STREAM,
                    child: CFB_NO_STREAM,
                    start_sector: 2,
                    stream_len: valid_wb_len,
                },
            ],
            &[(2, &valid_wb)],
            CFB_MINI_STREAM_CUTOFF,
        );
        // Header DIFAT: slot 0 = 0 (FAT sector), slot 1 = FREE_SECTOR, slots 2..109 = 0x00000000
        // (legacy zero-padded trailing header DIFAT slots after FREE_SECTOR).
        write_u32_le(&mut cfb[76..80], 0);
        write_u32_le(&mut cfb[80..84], CFB_FREESECT);
        for i in 2..109 {
            let off = 76 + i * 4;
            write_u32_le(&mut cfb[off..off + 4], 0);
        }

        let path = std::env::temp_dir().join(format!("rsql_xls_difat_zero_pad_{pid}.xls"));
        std::fs::write(&path, &cfb).expect("write");
        let tables = load_workbook_tables(
            &path.to_string_lossy(),
            "legacy",
            true,
            0,
            0,
            DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES,
        )
        .expect("legacy XLS with FREE_SECTOR followed by zero-padded header DIFAT must load");
        std::fs::remove_file(&path).expect("cleanup");
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].1.height(), 1);
        assert_eq!(
            tables[0]
                .1
                .column("val")
                .expect("val col")
                .i64()
                .expect("i64")
                .get(0),
            Some(42)
        );
    }

    #[test]
    fn test_ods_zero_repeated_row_with_empty_column_loads_without_shape_mismatch() {
        let pid = std::process::id();
        let mimetype = b"application/vnd.oasis.opendocument.spreadsheet";
        let manifest = br#"<?xml version="1.0" encoding="UTF-8"?>
<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0"/>"#;

        // 1. Mixed empty + non-empty columns with a `table:number-rows-repeated="0"` row:
        //    calamine produces `range.height() == 3` while `range.rows()` yields only 2 rows.
        //    `range_to_dataframe` must NOT fail with ShapeMismatch or fabricate phantom NULL rows.
        let content_mixed = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Sheet1">
      <table:table-row>
        <table:table-cell office:value-type="string"><text:p>id</text:p></table:table-cell>
        <table:table-cell office:value-type="string"><text:p>empty_col</text:p></table:table-cell>
      </table:table-row>
      <table:table-row table:number-rows-repeated="0">
        <table:table-cell office:value-type="float" office:value="99"/>
        <table:table-cell/>
      </table:table-row>
      <table:table-row>
        <table:table-cell office:value-type="float" office:value="42"/>
        <table:table-cell/>
      </table:table-row>
    </table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#;
        let zip_mixed = build_uncompressed_zip(&[
            ("mimetype", mimetype),
            ("META-INF/manifest.xml", manifest),
            ("content.xml", content_mixed.as_bytes()),
        ]);
        let path1 = std::env::temp_dir().join(format!("rsql_ods_row_repeat_zero_{pid}.ods"));
        std::fs::write(&path1, zip_mixed).expect("write");
        let tables = load_workbook_tables(
            &path1.to_string_lossy(),
            "zero_rep",
            true,
            0,
            0,
            DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES,
        )
        .expect("ODS with table:number-rows-repeated=\"0\" and empty column must load cleanly");
        std::fs::remove_file(&path1).expect("cleanup");
        assert_eq!(tables.len(), 1);
        let df = &tables[0].1;
        assert_eq!(df.height(), 1, "must not fabricate phantom NULL rows");
        assert_eq!(df.width(), 2);
        assert_eq!(
            df.column("id").expect("id").i64().expect("i64").get(0),
            Some(42)
        );
        assert_eq!(df.column("empty_col").expect("empty_col").len(), 1);
        assert_eq!(
            df.column("empty_col").expect("empty_col").dtype(),
            &DataType::Null
        );

        // 2. All data rows repeated 0 times with an empty column -> height 0 (no phantom NULLs).
        let content_empty_data = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Sheet1">
      <table:table-row>
        <table:table-cell office:value-type="string"><text:p>only_header</text:p></table:table-cell>
      </table:table-row>
      <table:table-row table:number-rows-repeated="0">
        <table:table-cell office:value-type="float" office:value="7"/>
      </table:table-row>
    </table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#;
        let zip_empty_data = build_uncompressed_zip(&[
            ("mimetype", mimetype),
            ("META-INF/manifest.xml", manifest),
            ("content.xml", content_empty_data.as_bytes()),
        ]);
        let path2 = std::env::temp_dir().join(format!("rsql_ods_row_repeat_zero_all_{pid}.ods"));
        std::fs::write(&path2, zip_empty_data).expect("write");
        let tables2 = load_workbook_tables(
            &path2.to_string_lossy(),
            "zero_rep_all",
            true,
            0,
            0,
            DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES,
        )
        .expect("ODS with only 0-repeated data rows must load cleanly");
        std::fs::remove_file(&path2).expect("cleanup");
        assert_eq!(tables2.len(), 1);
        assert_eq!(
            tables2[0].1.height(),
            0,
            "0-repeated data rows must yield 0 rows, not phantom NULL rows"
        );
    }

    #[test]
    fn test_xls_shared_formula_oom_and_quadratic_cpu_bombs_rejected() {
        let build_ws = |sheet_copies: usize, ws_body: &[u8]| {
            let mut stream = Vec::new();
            push_biff_record(&mut stream, 0x0809, &[0x00, 0x06, 0x05, 0x00]);
            let mut bs_offs = Vec::with_capacity(sheet_copies);
            for i in 0..sheet_copies {
                bs_offs.push(stream.len() + 4);
                let name = format!("S{i}");
                push_biff_record(&mut stream, 0x0085, &build_boundsheet8_payload(0, &name));
            }
            push_biff_record(&mut stream, 0x000A, &[]);
            let ws_start = u32::try_from(stream.len()).expect("ws start");
            for off in bs_offs {
                write_u32_le(&mut stream[off..off + 4], ws_start);
            }
            push_biff_record(&mut stream, 0x0809, &[0x00, 0x06, 0x10, 0x00]);
            stream.extend_from_slice(ws_body);
            push_biff_record(&mut stream, 0x000A, &[]);
            stream
        };
        let push_shrfmla = |buf: &mut Vec<u8>, rec_id: u16, col_first: u8, col_last: u8| {
            let header_len = if rec_id == 0x04BC { 8 } else { 12 };
            let mut payload = vec![0u8; header_len];
            payload[4] = col_first;
            payload[5] = col_last;
            // Minimal valid formula: cce=3, PtgInt(1)
            push_u16_le(&mut payload, 3);
            payload.extend_from_slice(&[0x1E, 0x01, 0x00]);
            push_biff_record(buf, rec_id, &payload);
        };
        let push_ptg_exp_cell = |buf: &mut Vec<u8>, row: u16, col: u16| {
            let mut fmla = vec![0u8; 20];
            write_u16_le(&mut fmla[0..2], row);
            write_u16_le(&mut fmla[2..4], col);
            push_u16_le(&mut fmla, 5);
            fmla.extend_from_slice(&[0x01, 0x00, 0x00, 0x00, 0x00]);
            push_biff_record(buf, 0x0006, &fmla);
        };

        // 1. `ShrFmla` indexed span OOM (`col_first = 0, col_last = 63` -> 64 spans/record =
        //    `64 + 64 * 16 = 1,088` bytes/record): 100 records (~108.8 KiB) rejected under 64 KiB
        //    budget, and `Array (0x0221)` similarly rejected.
        for (label, rec_id) in [("ShrFmla", 0x04BCu16), ("Array", 0x0221u16)] {
            let mut ws = Vec::new();
            for _ in 0..100 {
                push_shrfmla(&mut ws, rec_id, 0, 63);
            }
            let stream = build_ws(1, &ws);
            let err = scan_biff8_sst_and_labels_with_limit(&stream, 64 * 1024)
                .expect_err("indexed span OOM must be rejected under 64 KiB budget");
            assert!(
                err.to_string().contains("shared formula index allocation"),
                "{label}: {err}"
            );
        }

        // 2. Quadratic CPU bomb via unindexed `ShrFmla` (`col_last - col_first == 64 >= 64`)
        //    combined with `PtgExp` cells (including `col = 300 >= 256`), tested in BOTH orders
        //    (`ShrFmla` before `FORMULA` and `FORMULA` before `ShrFmla`) plus `Array (0x0221)`.
        let mut ws_shr_first = Vec::new();
        for _ in 0..2_001 {
            push_shrfmla(&mut ws_shr_first, 0x04BC, 0, 64);
        }
        for row in 0..2_001u16 {
            push_ptg_exp_cell(&mut ws_shr_first, row, 300);
        }
        let err = scan_biff8_sst_and_labels(&build_ws(1, &ws_shr_first))
            .expect_err("unindexed ShrFmla before PtgExp cells (>4M scans) must be rejected");
        assert!(err.to_string().contains("unindexed shared formula lookup"));

        let mut ws_cells_first = Vec::new();
        for row in 0..2_001u16 {
            push_ptg_exp_cell(&mut ws_cells_first, row, 300);
        }
        for _ in 0..2_001 {
            push_shrfmla(&mut ws_cells_first, 0x0221, 0, 100);
        }
        let err = scan_biff8_sst_and_labels(&build_ws(1, &ws_cells_first))
            .expect_err("PtgExp cells before unindexed Array (>4M scans) must be rejected");
        assert!(err.to_string().contains("unindexed shared formula lookup"));

        // 3. Aliased multi-sheet quadratic scan bomb: each sheet is under 4M (500 * 500 = 250k),
        //    but 20 aliased sheets total 5M > 4M -> rejected.
        let mut ws_aliased = Vec::new();
        for _ in 0..500 {
            push_shrfmla(&mut ws_aliased, 0x04BC, 0, 64);
        }
        for row in 0..500u16 {
            push_ptg_exp_cell(&mut ws_aliased, row, 0);
        }
        let err = scan_biff8_sst_and_labels(&build_ws(20, &ws_aliased))
            .expect_err("aliased sheets cumulative unindexed scan work > 4M must be rejected");
        assert!(err.to_string().contains("unindexed shared formula lookup"));

        // 4. Normal workbook with a handful of shared formulas passes cleanly.
        let mut ws_ok = Vec::new();
        push_shrfmla(&mut ws_ok, 0x04BC, 0, 3);
        for row in 0..10u16 {
            push_ptg_exp_cell(&mut ws_ok, row, 0);
        }
        scan_biff8_sst_and_labels_with_limit(&build_ws(1, &ws_ok), 64 * 1024)
            .expect("normal small shared formula worksheet must pass");
    }

    fn build_test_eocd32(entries: u16, cd_size: u32, cd_offset: u32, comment: &[u8]) -> Vec<u8> {
        let mut eocd = Vec::with_capacity(22 + comment.len());
        push_u32_le(&mut eocd, 0x0605_4b50);
        push_u16_le(&mut eocd, 0);
        push_u16_le(&mut eocd, 0);
        push_u16_le(&mut eocd, entries);
        push_u16_le(&mut eocd, entries);
        push_u32_le(&mut eocd, cd_size);
        push_u32_le(&mut eocd, cd_offset);
        push_u16_le(
            &mut eocd,
            u16::try_from(comment.len()).expect("comment len"),
        );
        eocd.extend_from_slice(comment);
        eocd
    }

    fn append_test_zip64_eocd(out: &mut Vec<u8>, entries: u64, cd_size: u64, cd_offset: u64) {
        let push_u64_le = |buf: &mut Vec<u8>, value: u64| {
            push_u32_le(buf, u32::try_from(value & 0xFFFF_FFFF).expect("lo32"));
            push_u32_le(buf, u32::try_from(value >> 32).expect("hi32"));
        };
        let eocd64_offset = u64::try_from(out.len()).expect("offset");
        push_u32_le(out, 0x0606_4b50);
        push_u64_le(out, 44);
        push_u16_le(out, 45);
        push_u16_le(out, 45);
        push_u32_le(out, 0);
        push_u32_le(out, 0);
        push_u64_le(out, entries);
        push_u64_le(out, entries);
        push_u64_le(out, cd_size);
        push_u64_le(out, cd_offset);
        push_u32_le(out, 0x0706_4b50);
        push_u32_le(out, 0);
        push_u64_le(out, eocd64_offset);
        push_u32_le(out, 1);
        out.extend_from_slice(&build_test_eocd32(u16::MAX, u32::MAX, u32::MAX, &[]));
    }

    #[test]
    fn test_zip_oversized_file_and_forged_eocd_rejected_before_zip_archive_alloc() {
        let pid = std::process::id();
        let build_zip64_tail = |entries: u64, cd_size: u64, cd_offset: u64| -> Vec<u8> {
            let mut out = Vec::new();
            push_u32_le(&mut out, 0x0201_4b50);
            out.extend_from_slice(&[0u8; 42]);
            append_test_zip64_eocd(&mut out, entries, cd_size, cd_offset);
            out
        };

        // 1. Oversized ZIP file relative to small `max_decompressed_bytes` (1 MiB -> max file
        //    length ~2.06 MiB; 3 MiB file rejected immediately).
        let big_path = std::env::temp_dir().join(format!("rsql_zip_big_file_{pid}.xlsx"));
        std::fs::write(&big_path, vec![0u8; 3 * 1024 * 1024]).expect("write");
        let err = validate_spreadsheet_archive(&big_path, 1024 * 1024)
            .expect_err("3 MiB ZIP must be rejected under 1 MiB max_decompressed_bytes");
        std::fs::remove_file(&big_path).expect("cleanup");
        assert!(err.to_string().contains("ZIP file size"));

        // 2. Forged ZIP32 EOCD claiming > MAX_ZIP_ENTRIES (20,000 entries) on a tiny file.
        let mut forged_entries = b"PK\x01\x02".to_vec();
        forged_entries.extend_from_slice(&[0u8; 42]);
        forged_entries.extend_from_slice(&build_test_eocd32(20_000, 20_000 * 46, 0, &[]));
        let entries_path = std::env::temp_dir().join(format!("rsql_zip_forged_entries_{pid}.xlsx"));
        std::fs::write(&entries_path, forged_entries).expect("write");
        let err =
            validate_spreadsheet_archive(&entries_path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                .expect_err(
                    "forged EOCD > MAX_ZIP_ENTRIES must be rejected before ZipArchive::new",
                );
        std::fs::remove_file(&entries_path).expect("cleanup");
        assert!(err.to_string().contains("maximum entry count"));

        // 3. Forged ZIP32 EOCD claiming oversized Central Directory (32 MiB > 16 MiB cap).
        let mut forged_cd = b"PK\x01\x02".to_vec();
        forged_cd.extend_from_slice(&[0u8; 42]);
        forged_cd.extend_from_slice(&build_test_eocd32(10, 32 * 1024 * 1024, 0, &[]));
        let cd_path = std::env::temp_dir().join(format!("rsql_zip_forged_cd_{pid}.xlsx"));
        std::fs::write(&cd_path, forged_cd).expect("write");
        let err =
            validate_spreadsheet_archive(&cd_path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                .expect_err("forged EOCD oversized central directory must be rejected");
        std::fs::remove_file(&cd_path).expect("cleanup");
        assert!(err.to_string().contains("central directory size"));

        // 4. Forged ZIP64 EOCD claiming 5,000,000 entries / 235 MiB CD rejected before alloc.
        let z64_bomb = build_zip64_tail(5_000_000, 235 * 1024 * 1024, 0);
        let z64_path = std::env::temp_dir().join(format!("rsql_zip64_forged_{pid}.xlsx"));
        std::fs::write(&z64_path, &z64_bomb).expect("write");
        let err =
            validate_spreadsheet_archive(&z64_path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                .expect_err("forged ZIP64 EOCD 5M entries must be rejected");
        std::fs::remove_file(&z64_path).expect("cleanup");
        assert!(err.to_string().contains("maximum entry count"));

        // 5. Cloaked ZIP64 5M-entry EOCD hidden behind a trailing non-abutting fake EOCD inside
        //    the comment is STILL rejected (reverse scan does not stop at non-abutting decoy).
        let mut cloaked = z64_bomb;
        let fake_trailing = build_test_eocd32(1, 50, 0, &[]);
        // Patch the ZIP32 EOCD comment length to cover the trailing decoy EOCD.
        let z32_pos = cloaked.len() - 22;
        write_u16_le(
            &mut cloaked[z32_pos + 20..z32_pos + 22],
            u16::try_from(fake_trailing.len()).expect("len"),
        );
        cloaked.extend_from_slice(&fake_trailing);
        let cloaked_path = std::env::temp_dir().join(format!("rsql_zip64_cloaked_{pid}.xlsx"));
        std::fs::write(&cloaked_path, cloaked).expect("write");
        let err =
            validate_spreadsheet_archive(&cloaked_path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                .expect_err("cloaked ZIP64 5M-entry EOCD behind decoy EOCD must be rejected");
        std::fs::remove_file(&cloaked_path).expect("cleanup");
        assert!(err.to_string().contains("maximum entry count"));

        // 6. Cloaked ZIP64 5M-entry EOCD behind a trailing decoy ZIP64 EOCD whose
        //    `cd_size < entries * 46` (which `zip` skips and falls back past) is STILL rejected.
        let mut cloaked_z64 = build_zip64_tail(5_000_000, 235 * 1024 * 1024, 0);
        let z32_pos = cloaked_z64.len() - 22;
        let decoy_cd_offset = u64::try_from(cloaked_z64.len()).expect("decoy cd");
        push_u32_le(&mut cloaked_z64, 0x0201_4b50);
        cloaked_z64.extend_from_slice(&[0u8; 96]); // 100 bytes < 10 * 46
        append_test_zip64_eocd(&mut cloaked_z64, 10, 100, decoy_cd_offset);
        let comment_len = cloaked_z64.len() - (z32_pos + 22);
        write_u16_le(
            &mut cloaked_z64[z32_pos + 20..z32_pos + 22],
            u16::try_from(comment_len).expect("comment len"),
        );
        let cloaked_z64_path =
            std::env::temp_dir().join(format!("rsql_zip64_cloaked_z64_{pid}.xlsx"));
        std::fs::write(&cloaked_z64_path, cloaked_z64).expect("write");
        let err = validate_spreadsheet_archive(
            &cloaked_z64_path,
            DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES,
        )
        .expect_err("cloaked ZIP64 5M-entry EOCD behind undersized decoy ZIP64 EOCD must fail");
        std::fs::remove_file(&cloaked_z64_path).expect("cleanup");
        assert!(err.to_string().contains("maximum entry count"));
    }

    #[test]
    fn test_xlsx_with_auxiliary_content_xml_case_or_slash_routes_to_xlsx() {
        let pid = std::process::id();
        let content_types = br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#;
        let rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
        let wb = br#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;
        let wb_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;
        let sheet1 = br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>v</t></is></c></row>
    <row r="2"><c r="A2"><v>7</v></c></row>
  </sheetData>
</worksheet>"#;

        for (tag, aux_name) in [("upper", "CONTENT.XML"), ("slash", "/content.xml")] {
            let zip_bytes = build_uncompressed_zip(&[
                ("[Content_Types].xml", content_types),
                ("_rels/.rels", rels),
                ("xl/workbook.xml", wb),
                ("xl/_rels/workbook.xml.rels", wb_rels),
                ("xl/worksheets/sheet1.xml", sheet1),
                (aux_name, b"<auxiliary/>"),
            ]);
            let path = std::env::temp_dir().join(format!("rsql_xlsx_aux_{tag}_{pid}.xlsx"));
            std::fs::write(&path, zip_bytes).expect("write");
            let (_file, kind) =
                validate_spreadsheet_archive(&path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                    .expect("XLSX with auxiliary CONTENT.XML must validate");
            assert_eq!(kind, SpreadsheetKind::Xlsx);
            let tables = load_workbook_tables(
                &path.to_string_lossy(),
                "aux",
                true,
                0,
                0,
                DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES,
            )
            .expect("XLSX with auxiliary CONTENT.XML must load cleanly as Xlsx");
            std::fs::remove_file(&path).expect("cleanup");
            assert_eq!(tables.len(), 1);
            assert_eq!(
                tables[0]
                    .1
                    .column("v")
                    .expect("v")
                    .i64()
                    .expect("i64")
                    .get(0),
                Some(7)
            );
        }
    }

    #[test]
    fn test_cp437_zip_entry_name_shadowing_cannot_bypass_xlsx_prevalidation() {
        let pid = std::process::id();

        // XLSX: `xl_é/styles.xml` encoded as UTF-8 (`0xC3 0xA9`) holds a cellXfs cloning bomb,
        // followed by a benign decoy entry whose raw name uses CP437 `0x82` (`'é'`).
        // `calamine::utils::ZipPathCache` matches raw UTF-8 bytes, so prevalidation MUST NOT
        // let the CP437 decoy shadow the UTF-8 bomb.
        let pkg_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl_é/workbook.xml"/>
</Relationships>"#;
        let wb_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="S1" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;
        let wb_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;
        let sheet1 = br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData/></worksheet>"#;
        let big_font_name = "F".repeat(16 * 1024);
        let xfs = r#"<xf fontId="0"/>"#.repeat(5_000);
        let bomb_styles = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><name val="{big_font_name}"/></font></fonts>
  <cellXfs count="5000">{xfs}</cellXfs>
</styleSheet>"#
        );
        let benign_styles =
            br#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"/>"#;

        let xlsx_zip = build_uncompressed_zip_raw(&[
            (b"_rels/.rels", pkg_rels.as_bytes()),
            (b"xl_\xc3\xa9/workbook.xml", wb_xml),
            (b"xl_\xc3\xa9/_rels/workbook.xml.rels", wb_rels),
            (b"xl_\xc3\xa9/worksheets/sheet1.xml", sheet1),
            (b"xl_\xc3\xa9/styles.xml", bomb_styles.as_bytes()),
            (b"xl_\x82/styles.xml", benign_styles),
        ]);
        let xlsx_path = std::env::temp_dir().join(format!("rsql_cp437_xlsx_shadow_{pid}.xlsx"));
        std::fs::write(&xlsx_path, xlsx_zip).expect("write xlsx");
        let err =
            validate_spreadsheet_archive(&xlsx_path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                .expect_err("CP437 decoy styles.xml must not shadow UTF-8 styles.xml bomb");
        std::fs::remove_file(&xlsx_path).expect("cleanup");
        assert!(err.to_string().contains("cellXfs"), "unexpected err: {err}");
    }

    #[test]
    fn test_cp437_zip_entry_name_shadowing_cannot_bypass_xlsb_prevalidation() {
        let pid = std::process::id();
        let (wb, styles, sst, sheet, _wb_rels) = build_minimal_valid_xlsb_parts();

        // 1. XLSB `xl/externalLinks/_rels/é.bin` (UTF-8 `0xC3 0xA9`) holds a `BrtSupTabs` bomb
        //    followed by a benign CP437 `0x82` decoy `xl/externalLinks/_rels/\x82.bin`. Because
        //    `/_rels/` parts bypass eager part classification and resolve through `zip_entries`,
        //    CP437 shadowing would previously skip validating the UTF-8 entry completely.
        let mut bomb_ext_link = Vec::new();
        let mut sup_tabs_payload = Vec::new();
        push_u32_le(&mut sup_tabs_payload, 20_000);
        push_biff12_record(&mut bomb_ext_link, 0x0167, &sup_tabs_payload);

        let xlsb_rels_rels_dir = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.bin"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLink" Target="externalLinks/_rels/é.bin"/>
</Relationships>"#;
        let xlsb_zip1 = build_uncompressed_zip_raw(&[
            (b"xl/workbook.bin", &wb),
            (b"xl/_rels/workbook.bin.rels", xlsb_rels_rels_dir.as_bytes()),
            (b"xl/styles.bin", &styles),
            (b"xl/sharedStrings.bin", &sst),
            (b"xl/worksheets/sheet1.bin", &sheet),
            (b"xl/externalLinks/_rels/\xc3\xa9.bin", &bomb_ext_link),
            (b"xl/externalLinks/_rels/\x82.bin", b""),
        ]);
        let xlsb_path1 =
            std::env::temp_dir().join(format!("rsql_cp437_xlsb_rels_shadow_{pid}.xlsb"));
        std::fs::write(&xlsb_path1, xlsb_zip1).expect("write xlsb");
        let err =
            validate_spreadsheet_archive(&xlsb_path1, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                .expect_err("CP437 decoy must not shadow UTF-8 XLSB externalLinks/_rels/é.bin");
        std::fs::remove_file(&xlsb_path1).expect("cleanup");
        assert!(
            err.to_string().contains("BrtSupTabs"),
            "unexpected err: {err}"
        );

        // 2. XLSB `external_link_stats`: UTF-8 `xl/externalLinks/é.bin` with a 16 KiB sheet name
        //    aliased 2,000 times (~96 MiB > 64 MiB), followed by benign CP437 `xl/externalLinks/\x82.bin`.
        let mut big_ext_link = Vec::new();
        let mut big_sup_tabs = Vec::new();
        push_u32_le(&mut big_sup_tabs, 1);
        big_sup_tabs.extend_from_slice(&encode_biff12_wide_str(&"S".repeat(16 * 1024)));
        push_biff12_record(&mut big_ext_link, 0x0167, &big_sup_tabs);

        let mut alias_rels = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.bin"/>"#,
        );
        for i in 0..2_000usize {
            use std::fmt::Write as _;
            write!(
                alias_rels,
                r#"<Relationship Id="ext{i}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLink" Target="externalLinks/é.bin"/>"#
            )
            .expect("write rel");
        }
        alias_rels.push_str("</Relationships>");

        let xlsb_zip2 = build_uncompressed_zip_raw(&[
            (b"xl/workbook.bin", &wb),
            (b"xl/_rels/workbook.bin.rels", alias_rels.as_bytes()),
            (b"xl/styles.bin", &styles),
            (b"xl/sharedStrings.bin", &sst),
            (b"xl/worksheets/sheet1.bin", &sheet),
            (b"xl/externalLinks/\xc3\xa9.bin", &big_ext_link),
            (b"xl/externalLinks/\x82.bin", b""),
        ]);
        let xlsb_path2 =
            std::env::temp_dir().join(format!("rsql_cp437_xlsb_alias_shadow_{pid}.xlsb"));
        std::fs::write(&xlsb_path2, xlsb_zip2).expect("write xlsb alias");
        let err =
            validate_spreadsheet_archive(&xlsb_path2, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                .expect_err("CP437 decoy must not overwrite external_link_stats for UTF-8 entry");
        std::fs::remove_file(&xlsb_path2).expect("cleanup");
        assert!(
            err.to_string().contains("aliased sheet names"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn test_zip_eocd_tail_scan_gap_and_missing_eocd_rejected() {
        let pid = std::process::id();

        // 1. Forged ZIP64 EOCD claiming 5,400,000 entries placed at `file_len - 65_572` with
        //    `comment_len = 65_535` + 15 trailing bytes (exact 15-byte gap past `65_535 + 22`).
        let mut forged = Vec::new();
        push_u32_le(&mut forged, 0x0201_4b50);
        forged.extend_from_slice(&[0u8; 42]);
        append_test_zip64_eocd(&mut forged, 5_400_000, 5_400_000 * 46, 0);
        let z32_pos = forged.len() - 22;
        write_u16_le(&mut forged[z32_pos + 20..z32_pos + 22], u16::MAX);
        forged.extend(std::iter::repeat_n(b'C', usize::from(u16::MAX)));
        forged.extend_from_slice(&[b'T'; 15]);
        assert_eq!(forged.len() - z32_pos, 65_572);

        let gap_path = std::env::temp_dir().join(format!("rsql_zip64_eocd_gap_{pid}.xlsx"));
        std::fs::write(&gap_path, &forged).expect("write gap zip64");
        let mut gap_file = File::open(&gap_path).expect("open");
        let gap_len = u64::try_from(forged.len()).expect("len");
        let direct_err = prevalidate_zip_central_directory(
            &mut gap_file,
            gap_len,
            DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES,
        )
        .expect_err("ZIP64 EOCD at file_len - 65_572 must be caught before ZipArchive::new");
        drop(gap_file);
        assert!(
            direct_err.to_string().contains("maximum entry count"),
            "unexpected direct err: {direct_err}"
        );
        let err =
            validate_spreadsheet_archive(&gap_path, DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES)
                .expect_err("validate_spreadsheet_archive must reject 65_572-byte tail ZIP64 bomb");
        std::fs::remove_file(&gap_path).expect("cleanup");
        assert!(err.to_string().contains("maximum entry count"));

        // 2. File with NO EOCD signature in the tail returns `Err` from `prevalidate_zip_central_directory`.
        let no_eocd_path = std::env::temp_dir().join(format!("rsql_zip_no_eocd_{pid}.xlsx"));
        std::fs::write(&no_eocd_path, vec![0u8; 100 * 1024]).expect("write zeros");
        let mut no_eocd_file = File::open(&no_eocd_path).expect("open");
        let err = prevalidate_zip_central_directory(
            &mut no_eocd_file,
            100 * 1024,
            DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES,
        )
        .expect_err("file without EOCD in tail must return Err");
        drop(no_eocd_file);
        std::fs::remove_file(&no_eocd_path).expect("cleanup");
        assert!(err.to_string().contains("EOCD"), "unexpected err: {err}");

        // 3. Tiny non-ZIP file (< 22 bytes) also returns `Err` from `prevalidate_zip_central_directory`.
        let tiny_path = std::env::temp_dir().join(format!("rsql_zip_tiny_{pid}.xlsx"));
        std::fs::write(&tiny_path, b"not a zip").expect("write tiny");
        let mut tiny_file = File::open(&tiny_path).expect("open");
        let err = prevalidate_zip_central_directory(
            &mut tiny_file,
            9,
            DEFAULT_MAX_SPREADSHEET_UNCOMPRESSED_BYTES,
        )
        .expect_err("tiny file < 22 bytes must return Err");
        drop(tiny_file);
        std::fs::remove_file(&tiny_path).expect("cleanup");
        assert!(err.to_string().contains("EOCD"), "unexpected err: {err}");
    }

    #[test]
    fn test_cell_string_bytes_counts_other_error_strings() {
        let other = Data::Error(CellErrorType::Other("#CUSTOM_ERROR_PAYLOAD!".to_string()));
        assert_eq!(cell_string_bytes(&other), 22);
        assert_eq!(cell_string_bytes(&Data::Error(CellErrorType::NA)), 0);

        let mut remaining = 25usize;
        charge_string_bytes(&mut remaining, &other, "Sheet1")
            .expect("error payload within remaining budget");
        assert_eq!(remaining, 3);

        let err = charge_string_bytes(
            &mut remaining,
            &Data::Error(CellErrorType::Other("OVER".to_string())),
            "Sheet1",
        )
        .expect_err("error payload exceeding remaining budget must be rejected");
        assert!(err.to_string().contains("cumulative string data"));
    }
}
