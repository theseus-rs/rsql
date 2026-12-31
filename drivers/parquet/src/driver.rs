use file_type::FileType;
use polars::io::SerReader;
use polars::prelude::{
    ArrowDataType, ArrowField, ArrowSchema, IntoLazy, LazyFrame, POLARS_OBJECT_EXTENSION_NAME,
    ParallelStrategy, ParquetReader, PlSmallStr, TimeZone,
};
use polars_parquet::arrow::read::infer_schema;
use polars_parquet::arrow::read::schema::read_schema_from_metadata;
use polars_parquet::parquet::compression::{
    Compression, DecompressionContext, decompress as parquet_decompress,
};
use polars_parquet::parquet::metadata::{ColumnChunkMetadata, ColumnDescriptor, FileMetadata};
use polars_parquet::parquet::read::levels::get_bit_width;
use polars_parquet::parquet::read::read_metadata;
use polars_parquet::parquet::schema::Repetition;
use polars_parquet::parquet::schema::types::{
    GroupConvertedType, GroupLogicalType, ParquetType, PhysicalType, PrimitiveConvertedType,
    PrimitiveLogicalType, PrimitiveType,
};
use polars_sql::SQLContext;
use rsql_driver::{
    Error, Result, TypedDriver, UrlExtension, open_regular_file, parse_bounded_byte_limit,
};
use rsql_driver_polars::Connection;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use url::Url;

const DEFAULT_MAX_PARQUET_BYTES: u64 = 512 * 1024 * 1024;
const MAX_PARQUET_FOOTER_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PARQUET_PAGE_HEADER_BYTES: usize = 1024 * 1024;
const MAX_PARQUET_PAGES: usize = 1_000_000;
const MAX_PARQUET_ROWS: usize = 5_000_000;
const MAX_PARQUET_COLUMNS: usize = 4_096;
const MAX_PARQUET_SCHEMA_ELEMENTS: usize = MAX_PARQUET_COLUMNS * 4;
const MAX_PARQUET_SCHEMA_DEPTH: usize = 64;
const MAX_PARQUET_TIMEZONE_LEN: usize = 128;
const MAX_PARQUET_ROW_GROUPS: usize = 100_000;
const MAX_PARQUET_KV_METADATA: usize = MAX_PARQUET_COLUMNS * 4;
const MAX_PARQUET_KV_METADATA_BYTES: usize = 16 * 1024 * 1024;
const MAX_PARQUET_ENUM_CATEGORIES: usize = 1_000_000;
const MAX_PARQUET_ENCODINGS: usize = 1_024;
const MAX_PARQUET_COMPRESSION_RATIO: u64 = 200;
const MIN_RATIO_CHECK_BYTES: u64 = 1024 * 1024;
const MAX_ZSTD_WINDOW_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ZSTD_FRAMES_PER_PAGE: usize = 1_024;
const ZSTD_MAGIC_NUMBER: u32 = 0xFD2F_B528;
const ZSTD_SKIPPABLE_MAGIC_MASK: u32 = 0xFFFF_FFF0;
const ZSTD_SKIPPABLE_MAGIC_START: u32 = 0x184D_2A50;
const ZSTD_WINDOW_LOG_MIN: u32 = 10;
const ZSTD_WINDOW_LOG_MAX: u32 = 31;
const ZSTD_BLOCK_SIZE_MAX: u64 = 128 * 1024;
const BROTLI_MAX_WINDOW_BITS: u32 = 24;
const BROTLI_RINGBUFFER_SLACK: u64 = 42 + 24;
const BROTLI_DECODER_BUFFER_SIZE: usize = 4096;
const PARQUET_RG_COL_OVERHEAD_BYTES: u64 = 128;
const MAX_DELTA_BLOCK_SIZE: usize = 1_048_576;
const MAX_THRIFT_NESTING_DEPTH: usize = 32;
const PARQUET_MAGIC: &[u8; 4] = b"PAR1";
const ARROW_SCHEMA_META_KEY: &str = "ARROW:schema";
const ARROW_EXTENSION_NAME_KEY: &str = "ARROW:extension:name";
const DTYPE_ENUM_VALUES_LEGACY: &str = "_PL_ENUM_VALUES";
const DTYPE_ENUM_VALUES_NEW: &str = "_PL_ENUM_VALUES2";
const DTYPE_CATEGORICAL_LEGACY: &str = "_PL_CATEGORICAL";
const DTYPE_CATEGORICAL_NEW: &str = "_PL_CATEGORICAL2";
const PARQUET_EMPTY_STRUCT: &str = "_PL_EMPTY_STRUCT";
const PL_KEY: &str = "pl";
const MAINTAIN_PL_TYPE: &str = "maintain_type";
const ENCODING_PLAIN: i32 = 0;
const ENCODING_PLAIN_DICTIONARY: i32 = 2;
const ENCODING_RLE: i32 = 3;
const ENCODING_DELTA_BINARY_PACKED: i32 = 5;
const ENCODING_DELTA_LENGTH_BYTE_ARRAY: i32 = 6;
const ENCODING_DELTA_BYTE_ARRAY: i32 = 7;
const ENCODING_RLE_DICTIONARY: i32 = 8;
const ENCODING_BYTE_STREAM_SPLIT: i32 = 9;

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "parquet"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url)?;
        let file_name = parsed_url.to_file()?.to_string_lossy().to_string();
        let max_bytes = parse_bounded_byte_limit(
            &parsed_url,
            "max_decompressed_bytes",
            DEFAULT_MAX_PARQUET_BYTES,
            DEFAULT_MAX_PARQUET_BYTES,
        )?;
        let table_name = rsql_driver_polars::get_table_name(&file_name)?;

        #[cfg(not(target_family = "wasm"))]
        let lazy_frame =
            tokio::task::spawn_blocking(move || open_and_scan_parquet(&file_name, max_bytes))
                .await
                .map_err(Error::io_from)??;

        #[cfg(target_family = "wasm")]
        let lazy_frame = open_and_scan_parquet(&file_name, max_bytes)?;

        let context = SQLContext::new();
        context.register(table_name.as_str(), lazy_frame);

        Connection::new(url, context).await
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type
            .media_types()
            .contains(&"application/vnd.apache.parquet")
    }
}

struct ThriftCompactReader<'a, R> {
    reader: &'a mut R,
    bytes_read: usize,
    max_bytes: usize,
    kv_bytes_read: usize,
    max_kv_bytes: usize,
}

impl<'a, R: Read> ThriftCompactReader<'a, R> {
    const fn new(reader: &'a mut R, max_bytes: usize, max_kv_bytes: usize) -> Self {
        Self {
            reader,
            bytes_read: 0,
            max_bytes,
            kv_bytes_read: 0,
            max_kv_bytes,
        }
    }

    fn charge_kv_bytes(&mut self, len: usize) -> Result<()> {
        self.kv_bytes_read = self.kv_bytes_read.saturating_add(len);
        if self.kv_bytes_read > self.max_kv_bytes {
            return Err(Error::io(format!(
                "Parquet key_value_metadata total byte size exceeds maximum allowed limit of {} bytes",
                self.max_kv_bytes
            )));
        }
        Ok(())
    }

    const fn remaining_bytes(&self) -> usize {
        self.max_bytes.saturating_sub(self.bytes_read)
    }

    fn read_byte(&mut self) -> Result<u8> {
        if self.bytes_read >= self.max_bytes {
            return Err(Error::io(
                "Parquet Thrift payload exceeds maximum allowed size",
            ));
        }
        let mut b = [0u8; 1];
        self.reader.read_exact(&mut b)?;
        self.bytes_read += 1;
        Ok(b[0])
    }

    fn skip_exact(&mut self, len: usize) -> Result<()> {
        if self.bytes_read.saturating_add(len) > self.max_bytes {
            return Err(Error::io(
                "Parquet Thrift field exceeds maximum allowed size",
            ));
        }
        let mut remaining = len;
        let mut buf = [0u8; 256];
        while remaining > 0 {
            let take = remaining.min(buf.len());
            if let Some(slice) = buf.get_mut(..take) {
                self.reader.read_exact(slice)?;
            }
            self.bytes_read += take;
            remaining -= take;
        }
        Ok(())
    }

    fn read_varint(&mut self) -> Result<u64> {
        let mut result = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.read_byte()?;
            if shift >= 64 || (shift == 63 && b > 1) {
                return Err(Error::io("Overflowing varint in Parquet Thrift payload"));
            }
            result |= u64::from(b & 0x7f) << shift;
            if (b & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
        }
    }

    fn read_zigzag_i16(&mut self) -> Result<i16> {
        let raw = self.read_varint()?;
        let raw16 = u16::try_from(raw)
            .map_err(|_err| Error::io("Overflowing i16 varint in Parquet Thrift payload"))?;
        Ok(((raw16 >> 1).cast_signed()) ^ -((raw16 & 1).cast_signed()))
    }

    fn read_zigzag_i32(&mut self) -> Result<i32> {
        let raw = self.read_varint()?;
        let raw32 = u32::try_from(raw)
            .map_err(|_err| Error::io("Overflowing i32 varint in Parquet Thrift payload"))?;
        Ok(((raw32 >> 1).cast_signed()) ^ -((raw32 & 1).cast_signed()))
    }

    fn read_zigzag_i64(&mut self) -> Result<i64> {
        let raw = self.read_varint()?;
        Ok(((raw >> 1).cast_signed()) ^ -((raw & 1).cast_signed()))
    }

    fn read_field_header(&mut self, last_field_id: &mut i16) -> Result<Option<(i16, u8)>> {
        let header = self.read_byte()?;
        if header == 0 {
            return Ok(None);
        }
        let delta = i16::from(header >> 4);
        let field_type = header & 0x0f;
        if delta == 0 {
            *last_field_id = self.read_zigzag_i16()?;
        } else {
            *last_field_id = last_field_id
                .checked_add(delta)
                .ok_or_else(|| Error::io("Field id overflow in Parquet Thrift payload"))?;
        }
        Ok(Some((*last_field_id, field_type)))
    }

    fn read_list_header(&mut self) -> Result<(u8, usize)> {
        let header = self.read_byte()?;
        let elem_type = header & 0x0f;
        let size_nibble = header >> 4;
        let count = if size_nibble == 0x0f {
            usize::try_from(self.read_varint()?)
                .map_err(|_err| Error::io("Oversized list in Parquet Thrift payload"))?
        } else {
            usize::from(size_nibble)
        };
        if count > self.remaining_bytes() {
            return Err(Error::io(
                "Parquet Thrift list count exceeds remaining byte budget",
            ));
        }
        Ok((elem_type, count))
    }

    fn skip_field(&mut self, type_id: u8, depth: usize) -> Result<()> {
        if depth > MAX_THRIFT_NESTING_DEPTH {
            return Err(Error::io("Parquet Thrift nesting depth exceeded"));
        }
        match type_id {
            // Struct-level BOOLEAN_TRUE / BOOLEAN_FALSE are encoded inline in the field header.
            1 | 2 => Ok(()),
            other => self.skip_non_bool_value(other, depth),
        }
    }

    fn skip_collection_element(&mut self, elem_type: u8, depth: usize) -> Result<()> {
        if depth > MAX_THRIFT_NESTING_DEPTH {
            return Err(Error::io("Parquet Thrift nesting depth exceeded"));
        }
        match elem_type {
            // Reject BOOL element types (1 and 2): `polars-parquet`'s `skip_till_depth` maps
            // `ElementType::Bool` to `FieldType::BooleanTrue` and consumes 0 bytes instead of
            // 1 byte per element, creating a parser differential.
            1 | 2 => Err(Error::io(format!(
                "Unsupported Thrift Compact container element type {elem_type} in Parquet payload"
            ))),
            other => self.skip_non_bool_value(other, depth),
        }
    }

    fn skip_binary_len(&mut self) -> Result<usize> {
        let len = usize::try_from(self.read_varint()?)
            .map_err(|_err| Error::io("Oversized binary field in Parquet Thrift payload"))?;
        self.skip_exact(len)?;
        Ok(len)
    }

    fn skip_binary(&mut self) -> Result<()> {
        let _ = self.skip_binary_len()?;
        Ok(())
    }

    fn skip_non_bool_value(&mut self, type_id: u8, depth: usize) -> Result<()> {
        match type_id {
            // BYTE
            3 => self.skip_exact(1),
            // I16 / I32 / I64 (zigzag varints)
            4..=6 => {
                let _ = self.read_varint()?;
                Ok(())
            }
            // DOUBLE (8 bytes IEEE 754)
            7 => self.skip_exact(8),
            // BINARY / STRING
            8 => self.skip_binary(),
            // LIST: match `polars-parquet`'s `skip_till_depth` byte-for-byte, rejecting
            // BOOL (1 | 2), SET (10), MAP (11), UUID (13), and unknown element types.
            9 => {
                let (elem_type, count) = self.read_list_header()?;
                if count > 0 && !matches!(elem_type, 3..=9 | 12) {
                    return Err(Error::io(format!(
                        "Unsupported Thrift Compact LIST element type {elem_type} in Parquet payload"
                    )));
                }
                for _ in 0..count {
                    self.skip_collection_element(elem_type, depth + 1)?;
                }
                Ok(())
            }
            // STRUCT
            12 => {
                let mut last_field_id: i16 = 0;
                while let Some((_, field_type)) = self.read_field_header(&mut last_field_id)? {
                    self.skip_field(field_type, depth + 1)?;
                }
                Ok(())
            }
            // SET (10), MAP (11), UUID (13), and any other type are rejected to match
            // `polars-parquet`'s `skip_till_depth`.
            other => Err(Error::io(format!(
                "Unsupported Thrift Compact type id {other} in Parquet payload"
            ))),
        }
    }
}

#[derive(Clone, Copy)]
struct ParsedDataPageV1Header {
    num_values: u64,
    encoding: Option<i32>,
    def_level_encoding: Option<i32>,
    rep_level_encoding: Option<i32>,
}

#[derive(Clone, Copy)]
struct ParsedDictionaryPageHeader {
    num_values: u64,
    encoding: Option<i32>,
}

#[derive(Clone, Copy)]
struct ParsedDataPageV2Header {
    num_values: u64,
    num_nulls: u64,
    encoding: Option<i32>,
    def_len: i32,
    rep_len: i32,
    is_compressed: bool,
}

#[derive(Clone, Copy)]
enum ParsedPageKind {
    DataV1(ParsedDataPageV1Header),
    Index,
    Dictionary(ParsedDictionaryPageHeader),
    DataV2(ParsedDataPageV2Header),
}

#[derive(Clone, Copy)]
struct ParsedPageHeader {
    uncompressed_page_size: u64,
    compressed_page_size: u64,
    header_bytes: u64,
    kind: ParsedPageKind,
}

impl ParsedPageHeader {
    const fn dict_num_values(&self) -> Option<u64> {
        match self.kind {
            ParsedPageKind::Dictionary(hdr) => Some(hdr.num_values),
            _ => None,
        }
    }

    const fn data_num_values(&self) -> Option<u64> {
        match self.kind {
            ParsedPageKind::DataV1(hdr) => Some(hdr.num_values),
            ParsedPageKind::DataV2(hdr) => Some(hdr.num_values),
            ParsedPageKind::Index | ParsedPageKind::Dictionary(_) => None,
        }
    }
}

fn prevalidate_empty_struct<R: Read>(
    reader: &mut ThriftCompactReader<'_, R>,
    depth: usize,
) -> Result<()> {
    let mut last_field_id = 0i16;
    while let Some((_, field_type)) = reader.read_field_header(&mut last_field_id)? {
        reader.skip_field(field_type, depth + 1)?;
    }
    Ok(())
}

fn prevalidate_data_page_header<R: Read>(
    reader: &mut ThriftCompactReader<'_, R>,
) -> Result<ParsedDataPageV1Header> {
    let mut last_field_id = 0i16;
    let mut num_values: Option<u64> = None;
    let mut encoding: Option<i32> = None;
    let mut def_level_encoding: Option<i32> = None;
    let mut rep_level_encoding: Option<i32> = None;
    while let Some((field_id, field_type)) = reader.read_field_header(&mut last_field_id)? {
        match (field_id, field_type) {
            (1, 5) => {
                num_values = Some(u64::try_from(reader.read_zigzag_i32()?).map_err(|_err| {
                    Error::io("Invalid negative num_values in Parquet DataPageHeader")
                })?);
            }
            (2, 5) => encoding = Some(reader.read_zigzag_i32()?),
            (3, 5) => def_level_encoding = Some(reader.read_zigzag_i32()?),
            (4, 5) => rep_level_encoding = Some(reader.read_zigzag_i32()?),
            (5, 12) => prevalidate_statistics(reader)?,
            (1..=5, _) => {
                return Err(Error::io(
                    "Invalid field wire type in Parquet DataPageHeader",
                ));
            }
            _ => reader.skip_field(field_type, 1)?,
        }
    }
    let num_values = num_values
        .ok_or_else(|| Error::io("Invalid Parquet DataPageHeader: missing num_values"))?;
    Ok(ParsedDataPageV1Header {
        num_values,
        encoding,
        def_level_encoding,
        rep_level_encoding,
    })
}

fn prevalidate_dictionary_page_header<R: Read>(
    reader: &mut ThriftCompactReader<'_, R>,
) -> Result<ParsedDictionaryPageHeader> {
    let mut last_field_id = 0i16;
    let mut num_values: Option<u64> = None;
    let mut encoding: Option<i32> = None;
    while let Some((field_id, field_type)) = reader.read_field_header(&mut last_field_id)? {
        match (field_id, field_type) {
            (1, 5) => {
                num_values = Some(u64::try_from(reader.read_zigzag_i32()?).map_err(|_err| {
                    Error::io("Invalid negative num_values in Parquet DictionaryPageHeader")
                })?);
            }
            (2, 5) => encoding = Some(reader.read_zigzag_i32()?),
            (3, 1 | 2) => {}
            (1..=3, _) => {
                return Err(Error::io(
                    "Invalid field wire type in Parquet DictionaryPageHeader",
                ));
            }
            _ => reader.skip_field(field_type, 1)?,
        }
    }
    let num_values = num_values
        .ok_or_else(|| Error::io("Invalid Parquet DictionaryPageHeader: missing num_values"))?;
    Ok(ParsedDictionaryPageHeader {
        num_values,
        encoding,
    })
}

fn prevalidate_data_page_header_v2<R: Read>(
    reader: &mut ThriftCompactReader<'_, R>,
) -> Result<ParsedDataPageV2Header> {
    let mut last_field_id = 0i16;
    let mut num_values: Option<u64> = None;
    let mut num_nulls: Option<u64> = None;
    let mut seen_num_rows = false;
    let mut encoding: Option<i32> = None;
    let mut def_len: Option<i32> = None;
    let mut rep_len: Option<i32> = None;
    let mut is_compressed = true;
    while let Some((field_id, field_type)) = reader.read_field_header(&mut last_field_id)? {
        match (field_id, field_type) {
            (1, 5) => {
                num_values = Some(u64::try_from(reader.read_zigzag_i32()?).map_err(|_err| {
                    Error::io("Invalid negative num_values in Parquet DataPageHeaderV2")
                })?);
            }
            (2, 5) => {
                num_nulls = Some(u64::try_from(reader.read_zigzag_i32()?).map_err(|_err| {
                    Error::io("Invalid negative num_nulls in Parquet DataPageHeaderV2")
                })?);
            }
            (3, 5) => {
                if reader.read_zigzag_i32()? < 0 {
                    return Err(Error::io(
                        "Invalid negative num_rows in Parquet DataPageHeaderV2",
                    ));
                }
                seen_num_rows = true;
            }
            (4, 5) => encoding = Some(reader.read_zigzag_i32()?),
            (5, 5) => {
                let len = reader.read_zigzag_i32()?;
                if len < 0 {
                    return Err(Error::io(
                        "Invalid negative definition_levels_byte_length in Parquet DataPageHeaderV2",
                    ));
                }
                def_len = Some(len);
            }
            (6, 5) => {
                let len = reader.read_zigzag_i32()?;
                if len < 0 {
                    return Err(Error::io(
                        "Invalid negative repetition_levels_byte_length in Parquet DataPageHeaderV2",
                    ));
                }
                rep_len = Some(len);
            }
            (7, 1) => is_compressed = true,
            (7, 2) => is_compressed = false,
            (8, 12) => prevalidate_statistics(reader)?,
            (1..=8, _) => {
                return Err(Error::io(
                    "Invalid field wire type in Parquet DataPageHeaderV2",
                ));
            }
            _ => reader.skip_field(field_type, 1)?,
        }
    }
    let num_values = num_values
        .ok_or_else(|| Error::io("Invalid Parquet DataPageHeaderV2: missing num_values"))?;
    let num_nulls = num_nulls
        .ok_or_else(|| Error::io("Invalid Parquet DataPageHeaderV2: missing num_nulls"))?;
    if !seen_num_rows {
        return Err(Error::io(
            "Invalid Parquet DataPageHeaderV2: missing num_rows",
        ));
    }
    if num_nulls > num_values {
        return Err(Error::io(
            "Invalid Parquet DataPageHeaderV2: num_nulls exceeds num_values",
        ));
    }
    let def_len = def_len.ok_or_else(|| {
        Error::io("Invalid Parquet DataPageHeaderV2: missing definition_levels_byte_length")
    })?;
    let rep_len = rep_len.ok_or_else(|| {
        Error::io("Invalid Parquet DataPageHeaderV2: missing repetition_levels_byte_length")
    })?;
    Ok(ParsedDataPageV2Header {
        num_values,
        num_nulls,
        encoding,
        def_len,
        rep_len,
        is_compressed,
    })
}

fn validate_data_page_v2_bounds(v2: &ParsedDataPageV2Header, comp: u64, uncomp: u64) -> Result<()> {
    let levels_sum = v2.def_len.checked_add(v2.rep_len).ok_or_else(|| {
        Error::io("Parquet DataPageHeaderV2 definition/repetition level lengths overflow i32")
    })?;
    let levels_sum_u64 = u64::try_from(levels_sum)
        .map_err(|_err| Error::io("Invalid negative Parquet DataPageHeaderV2 level byte length"))?;
    if levels_sum_u64 > comp || levels_sum_u64 > uncomp {
        return Err(Error::io(
            "Parquet DataPageHeaderV2 level lengths exceed page size",
        ));
    }
    Ok(())
}

/// Parses a Thrift Compact `PageHeader` directly from `reader` without reading page payloads into RAM.
fn read_parquet_page_header<R: Read>(
    reader: &mut R,
    max_header_bytes: usize,
) -> Result<ParsedPageHeader> {
    let mut thrift =
        ThriftCompactReader::new(reader, max_header_bytes, MAX_PARQUET_KV_METADATA_BYTES);
    let mut last_field_id: i16 = 0;
    let mut page_type: Option<i32> = None;
    let mut uncompressed_page_size: Option<i32> = None;
    let mut compressed_page_size: Option<i32> = None;
    let mut data_v1: Option<ParsedDataPageV1Header> = None;
    let mut seen_index_header = false;
    let mut dict_header: Option<ParsedDictionaryPageHeader> = None;
    let mut data_v2: Option<ParsedDataPageV2Header> = None;

    while let Some((field_id, field_type)) = thrift.read_field_header(&mut last_field_id)? {
        match (field_id, field_type) {
            (1, 5) => page_type = Some(thrift.read_zigzag_i32()?),
            (2, 5) => uncompressed_page_size = Some(thrift.read_zigzag_i32()?),
            (3, 5) => compressed_page_size = Some(thrift.read_zigzag_i32()?),
            (4, 5) => {
                let _ = thrift.read_zigzag_i32()?;
            }
            (5, 12) => data_v1 = Some(prevalidate_data_page_header(&mut thrift)?),
            (6, 12) => {
                prevalidate_empty_struct(&mut thrift, 1)?;
                seen_index_header = true;
            }
            (7, 12) => dict_header = Some(prevalidate_dictionary_page_header(&mut thrift)?),
            (8, 12) => data_v2 = Some(prevalidate_data_page_header_v2(&mut thrift)?),
            (1..=8, _) => return Err(Error::io("Invalid field wire type in Parquet PageHeader")),
            _ => thrift.skip_field(field_type, 0)?,
        }
    }

    let page_type =
        page_type.ok_or_else(|| Error::io("Invalid Parquet PageHeader: missing type"))?;
    let uncomp =
        u64::try_from(uncompressed_page_size.ok_or_else(|| {
            Error::io("Invalid Parquet PageHeader: missing uncompressed_page_size")
        })?)
        .map_err(|_err| {
            Error::io("Invalid negative uncompressed_page_size in Parquet PageHeader")
        })?;
    let comp =
        u64::try_from(compressed_page_size.ok_or_else(|| {
            Error::io("Invalid Parquet PageHeader: missing compressed_page_size")
        })?)
        .map_err(|_err| Error::io("Invalid negative compressed_page_size in Parquet PageHeader"))?;

    let kind = match page_type {
        0 => {
            if dict_header.is_some() || data_v2.is_some() || seen_index_header {
                return Err(Error::io(
                    "Invalid Parquet DATA_PAGE header: unexpected non-data subheader field",
                ));
            }
            let hdr = data_v1.ok_or_else(|| {
                Error::io("Invalid Parquet DATA_PAGE header: missing data_page_header")
            })?;
            ParsedPageKind::DataV1(hdr)
        }
        1 => {
            if data_v1.is_some() || dict_header.is_some() || data_v2.is_some() {
                return Err(Error::io(
                    "Invalid Parquet INDEX_PAGE header: unexpected data or dictionary subheader field",
                ));
            }
            ParsedPageKind::Index
        }
        2 => {
            if data_v1.is_some() || data_v2.is_some() || seen_index_header {
                return Err(Error::io(
                    "Invalid Parquet DICTIONARY_PAGE header: unexpected non-dictionary subheader field",
                ));
            }
            let hdr = dict_header.ok_or_else(|| {
                Error::io("Invalid Parquet DICTIONARY_PAGE header: missing dictionary_page_header")
            })?;
            ParsedPageKind::Dictionary(hdr)
        }
        3 => {
            if data_v1.is_some() || dict_header.is_some() || seen_index_header {
                return Err(Error::io(
                    "Invalid Parquet DATA_PAGE_V2 header: unexpected non-v2 subheader field",
                ));
            }
            let hdr = data_v2.ok_or_else(|| {
                Error::io("Invalid Parquet DATA_PAGE_V2 header: missing data_page_header_v2")
            })?;
            validate_data_page_v2_bounds(&hdr, comp, uncomp)?;
            ParsedPageKind::DataV2(hdr)
        }
        other => {
            return Err(Error::io(format!("Unsupported Parquet PageType ({other})")));
        }
    };

    let header_bytes = u64::try_from(thrift.bytes_read).unwrap_or(u64::MAX);
    Ok(ParsedPageHeader {
        uncompressed_page_size: uncomp,
        compressed_page_size: comp,
        header_bytes,
        kind,
    })
}

fn validate_parquet_decimal_params(precision: i32, scale: i32) -> Result<()> {
    if !(1..=38).contains(&precision) || scale < 0 || scale > precision {
        return Err(Error::io(format!(
            "Invalid Parquet Decimal({precision}, {scale}): precision must be in 1..=38 and 0 <= scale <= precision"
        )));
    }
    Ok(())
}

fn prevalidate_decimal_type<R: Read>(reader: &mut ThriftCompactReader<'_, R>) -> Result<()> {
    let mut last_field_id = 0i16;
    let mut scale: Option<i32> = None;
    let mut precision: Option<i32> = None;
    while let Some((field_id, field_type)) = reader.read_field_header(&mut last_field_id)? {
        match (field_id, field_type) {
            (1, 5) => scale = Some(reader.read_zigzag_i32()?),
            (2, 5) => precision = Some(reader.read_zigzag_i32()?),
            (1 | 2, _) => {
                return Err(Error::io("Invalid field wire type in Parquet DecimalType"));
            }
            _ => reader.skip_field(field_type, 3)?,
        }
    }
    let scale = scale.ok_or_else(|| Error::io("Invalid Parquet DecimalType: missing scale"))?;
    let precision =
        precision.ok_or_else(|| Error::io("Invalid Parquet DecimalType: missing precision"))?;
    validate_parquet_decimal_params(precision, scale)
}

fn prevalidate_time_unit<R: Read>(reader: &mut ThriftCompactReader<'_, R>) -> Result<()> {
    let mut last_field_id = 0i16;
    while let Some((field_id, field_type)) = reader.read_field_header(&mut last_field_id)? {
        match (field_id, field_type) {
            (1..=3, 12) => prevalidate_empty_struct(reader, 4)?,
            (1..=3, _) => {
                return Err(Error::io("Invalid field wire type in Parquet TimeUnit"));
            }
            _ => reader.skip_field(field_type, 4)?,
        }
    }
    Ok(())
}

fn prevalidate_time_or_timestamp_type<R: Read>(
    reader: &mut ThriftCompactReader<'_, R>,
) -> Result<()> {
    let mut last_field_id = 0i16;
    while let Some((field_id, field_type)) = reader.read_field_header(&mut last_field_id)? {
        match (field_id, field_type) {
            (1, 1 | 2) => {}
            (2, 12) => prevalidate_time_unit(reader)?,
            (1 | 2, _) => {
                return Err(Error::io(
                    "Invalid field wire type in Parquet TimeType/TimestampType",
                ));
            }
            _ => reader.skip_field(field_type, 3)?,
        }
    }
    Ok(())
}

fn prevalidate_int_type<R: Read>(reader: &mut ThriftCompactReader<'_, R>) -> Result<()> {
    let mut last_field_id = 0i16;
    while let Some((field_id, field_type)) = reader.read_field_header(&mut last_field_id)? {
        match (field_id, field_type) {
            (1, 3) => {
                let _ = reader.read_byte()?;
            }
            (2, 1 | 2) => {}
            (1 | 2, _) => {
                return Err(Error::io("Invalid field wire type in Parquet IntType"));
            }
            _ => reader.skip_field(field_type, 3)?,
        }
    }
    Ok(())
}

fn prevalidate_logical_type<R: Read>(reader: &mut ThriftCompactReader<'_, R>) -> Result<()> {
    let mut last_field_id = 0i16;
    while let Some((field_id, field_type)) = reader.read_field_header(&mut last_field_id)? {
        match (field_id, field_type) {
            (1..=4 | 6 | 11..=15, 12) => prevalidate_empty_struct(reader, 2)?,
            (5, 12) => prevalidate_decimal_type(reader)?,
            (7 | 8, 12) => prevalidate_time_or_timestamp_type(reader)?,
            (10, 12) => prevalidate_int_type(reader)?,
            (1..=8 | 10..=15, _) => {
                return Err(Error::io("Invalid field wire type in Parquet LogicalType"));
            }
            _ => reader.skip_field(field_type, 2)?,
        }
    }
    Ok(())
}

fn prevalidate_single_schema_element<R: Read>(
    reader: &mut ThriftCompactReader<'_, R>,
) -> Result<(bool, Option<i32>)> {
    let mut last_field_id = 0i16;
    let mut physical_type: Option<i32> = None;
    let mut type_length: Option<i32> = None;
    let mut seen_name = false;
    let mut num_children: Option<i32> = None;
    let mut converted_type: Option<i32> = None;
    let mut scale: Option<i32> = None;
    let mut precision: Option<i32> = None;
    while let Some((field_id, field_type)) = reader.read_field_header(&mut last_field_id)? {
        match (field_id, field_type) {
            (1, 5) => {
                physical_type = Some(reader.read_zigzag_i32()?);
            }
            (2, 5) => {
                let len = reader.read_zigzag_i32()?;
                if len < 0 {
                    return Err(Error::io(
                        "Invalid negative type_length in Parquet SchemaElement",
                    ));
                }
                type_length = Some(len);
            }
            (3 | 9, 5) => {
                let _ = reader.read_zigzag_i32()?;
            }
            (4, 8) => {
                reader.skip_binary()?;
                seen_name = true;
            }
            (5, 5) => {
                let n = reader.read_zigzag_i32()?;
                if n < 0 {
                    return Err(Error::io(
                        "Invalid negative num_children in Parquet SchemaElement",
                    ));
                }
                num_children = Some(n);
            }
            (6, 5) => converted_type = Some(reader.read_zigzag_i32()?),
            (7, 5) => scale = Some(reader.read_zigzag_i32()?),
            (8, 5) => precision = Some(reader.read_zigzag_i32()?),
            (10, 12) => prevalidate_logical_type(reader)?,
            (1..=10, _) => {
                return Err(Error::io(
                    "Invalid field wire type in Parquet SchemaElement",
                ));
            }
            _ => reader.skip_field(field_type, 1)?,
        }
    }
    if !seen_name {
        return Err(Error::io("Invalid Parquet SchemaElement: missing name"));
    }
    // `PhysicalType::FIXED_LEN_BYTE_ARRAY` is 7 in Parquet Thrift; zero-length FLBA panics in `polars-parquet`.
    if physical_type == Some(7) && type_length.is_none_or(|len| len <= 0) {
        return Err(Error::io(
            "Invalid Parquet FIXED_LEN_BYTE_ARRAY SchemaElement: type_length must be positive",
        ));
    }
    if let Some(s) = scale
        && s < 0
    {
        return Err(Error::io("Invalid negative scale in Parquet SchemaElement"));
    }
    // `ConvertedType::INTERVAL` is 21 in Parquet Thrift; `polars-core` panics on Arrow `Interval`.
    if converted_type == Some(21) {
        return Err(Error::io(
            "Parquet INTERVAL converted type is not supported",
        ));
    }
    // `ConvertedType::DECIMAL` is 5 in Parquet Thrift.
    if converted_type == Some(5) || precision.is_some() {
        let p = precision
            .ok_or_else(|| Error::io("Invalid Parquet DECIMAL SchemaElement: missing precision"))?;
        validate_parquet_decimal_params(p, scale.unwrap_or(0))?;
    }
    Ok((physical_type.is_some(), num_children))
}

fn prevalidate_schema_elements<R: Read>(reader: &mut ThriftCompactReader<'_, R>) -> Result<()> {
    let (elem_type, count) = reader.read_list_header()?;
    if count == 0 {
        return Err(Error::io("Invalid Parquet footer: empty schema list"));
    }
    if elem_type != 12 {
        return Err(Error::io(
            "Invalid Parquet footer: schema list elements must be structs",
        ));
    }
    if count > MAX_PARQUET_SCHEMA_ELEMENTS {
        return Err(Error::io(format!(
            "Parquet schema element count ({count}) exceeds maximum allowed limit of {MAX_PARQUET_SCHEMA_ELEMENTS}"
        )));
    }
    let mut leaf_columns = 0usize;
    let mut remaining_children_stack: Vec<i32> = Vec::new();
    for idx in 0..count {
        if idx > 0 {
            let Some(parent_remaining) = remaining_children_stack.last_mut() else {
                return Err(Error::io(
                    "Invalid Parquet schema: unexpected extra root SchemaElement",
                ));
            };
            *parent_remaining -= 1;
        }
        let (has_physical_type, num_children) = prevalidate_single_schema_element(reader)?;
        if has_physical_type {
            leaf_columns = leaf_columns.saturating_add(1);
            if leaf_columns > MAX_PARQUET_COLUMNS {
                return Err(Error::io(format!(
                    "Parquet file column count exceeds maximum allowed limit of {MAX_PARQUET_COLUMNS}"
                )));
            }
        }
        if let Some(children) = num_children
            && children > 0
        {
            remaining_children_stack.push(children);
            if remaining_children_stack.len() > MAX_PARQUET_SCHEMA_DEPTH {
                return Err(Error::io(format!(
                    "Parquet schema nesting depth exceeds maximum allowed limit of {MAX_PARQUET_SCHEMA_DEPTH}"
                )));
            }
        } else {
            while remaining_children_stack.last() == Some(&0) {
                let _ = remaining_children_stack.pop();
            }
        }
    }
    if !remaining_children_stack.is_empty() {
        return Err(Error::io(
            "Invalid Parquet schema: truncated children in SchemaElement tree",
        ));
    }
    Ok(())
}

fn prevalidate_key_value_list<R: Read>(
    reader: &mut ThriftCompactReader<'_, R>,
    depth: usize,
) -> Result<()> {
    let (elem_type, count) = reader.read_list_header()?;
    if count > 0 && elem_type != 12 {
        return Err(Error::io(
            "Invalid Parquet key_value_metadata: list elements must be structs",
        ));
    }
    if count > MAX_PARQUET_KV_METADATA {
        return Err(Error::io(format!(
            "Parquet key_value_metadata count ({count}) exceeds maximum allowed limit of {MAX_PARQUET_KV_METADATA}"
        )));
    }
    for _ in 0..count {
        let mut last_field_id = 0i16;
        let mut seen_key = false;
        while let Some((field_id, field_type)) = reader.read_field_header(&mut last_field_id)? {
            match (field_id, field_type) {
                (1, 8) => {
                    let len = reader.skip_binary_len()?;
                    reader.charge_kv_bytes(len)?;
                    seen_key = true;
                }
                (2, 8) => {
                    let len = reader.skip_binary_len()?;
                    reader.charge_kv_bytes(len)?;
                }
                (1 | 2, _) => {
                    return Err(Error::io("Invalid field wire type in Parquet KeyValue"));
                }
                _ => reader.skip_field(field_type, depth + 1)?,
            }
        }
        if !seen_key {
            return Err(Error::io("Invalid Parquet KeyValue: missing key"));
        }
    }
    Ok(())
}

fn prevalidate_column_orders<R: Read>(reader: &mut ThriftCompactReader<'_, R>) -> Result<()> {
    let (elem_type, count) = reader.read_list_header()?;
    if count > 0 && elem_type != 12 {
        return Err(Error::io(
            "Invalid Parquet column_orders: list elements must be structs",
        ));
    }
    if count > MAX_PARQUET_COLUMNS {
        return Err(Error::io(format!(
            "Parquet column_orders count ({count}) exceeds maximum allowed limit of {MAX_PARQUET_COLUMNS}"
        )));
    }
    for _ in 0..count {
        let mut last_field_id = 0i16;
        while let Some((field_id, field_type)) = reader.read_field_header(&mut last_field_id)? {
            match (field_id, field_type) {
                (1 | 2, 12) => prevalidate_empty_struct(reader, 2)?,
                (1 | 2, _) => {
                    return Err(Error::io("Invalid field wire type in Parquet ColumnOrder"));
                }
                _ => reader.skip_field(field_type, 2)?,
            }
        }
    }
    Ok(())
}

fn prevalidate_sorting_columns<R: Read>(reader: &mut ThriftCompactReader<'_, R>) -> Result<()> {
    let (elem_type, count) = reader.read_list_header()?;
    if count > 0 && elem_type != 12 {
        return Err(Error::io(
            "Invalid Parquet footer: sorting_columns list elements must be structs",
        ));
    }
    if count > MAX_PARQUET_COLUMNS {
        return Err(Error::io(format!(
            "Parquet sorting_columns count ({count}) exceeds maximum allowed limit of {MAX_PARQUET_COLUMNS}"
        )));
    }
    for _ in 0..count {
        let mut last_field_id = 0i16;
        while let Some((field_id, field_type)) = reader.read_field_header(&mut last_field_id)? {
            match (field_id, field_type) {
                (1, 5) => {
                    let _ = reader.read_zigzag_i32()?;
                }
                (2 | 3, 1 | 2) => {}
                (1..=3, _) => {
                    return Err(Error::io(
                        "Invalid field wire type in Parquet SortingColumn",
                    ));
                }
                _ => reader.skip_field(field_type, 2)?,
            }
        }
    }
    Ok(())
}

fn prevalidate_statistics<R: Read>(reader: &mut ThriftCompactReader<'_, R>) -> Result<()> {
    let mut last_field_id = 0i16;
    while let Some((field_id, field_type)) = reader.read_field_header(&mut last_field_id)? {
        match (field_id, field_type) {
            (1 | 2 | 5 | 6, 8) => reader.skip_binary()?,
            (3 | 4, 6) => {
                let _ = reader.read_zigzag_i64()?;
            }
            (7 | 8, 1 | 2) => {}
            (1..=8, _) => {
                return Err(Error::io("Invalid field wire type in Parquet Statistics"));
            }
            _ => reader.skip_field(field_type, 4)?,
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "enforces exact Thrift wire types across every ColumnMetaData field ID (1..=15) to match polars-parquet's read_struct_fields!"
)]
fn prevalidate_column_metadata<R: Read>(
    reader: &mut ThriftCompactReader<'_, R>,
    footer_start: u64,
) -> Result<()> {
    let mut last_field_id = 0i16;
    let mut seen_codec = false;
    let mut num_values: Option<u64> = None;
    let mut total_uncompressed_size: Option<u64> = None;
    let mut total_compressed_size: Option<u64> = None;
    let mut data_page_offset: Option<u64> = None;
    let mut dictionary_page_offset: Option<u64> = None;

    while let Some((field_id, field_type)) = reader.read_field_header(&mut last_field_id)? {
        match (field_id, field_type) {
            (1, 5) => {
                let _ = reader.read_zigzag_i32()?;
            }
            (2, 9) => {
                let (elem_type, count) = reader.read_list_header()?;
                if count > 0 && elem_type != 5 {
                    return Err(Error::io(
                        "Invalid Parquet ColumnMetaData encodings list element type",
                    ));
                }
                if count > MAX_PARQUET_ENCODINGS {
                    return Err(Error::io(format!(
                        "Parquet ColumnMetaData encodings count ({count}) exceeds maximum allowed limit of {MAX_PARQUET_ENCODINGS}"
                    )));
                }
                for _ in 0..count {
                    let _ = reader.read_varint()?;
                }
            }
            (3, 9) => {
                let (elem_type, count) = reader.read_list_header()?;
                if count > 0 && elem_type != 8 {
                    return Err(Error::io(
                        "Invalid Parquet ColumnMetaData path_in_schema list element type",
                    ));
                }
                if count > MAX_PARQUET_SCHEMA_DEPTH + 1 {
                    return Err(Error::io(format!(
                        "Parquet ColumnMetaData path_in_schema depth ({count}) exceeds maximum allowed limit"
                    )));
                }
                for _ in 0..count {
                    reader.skip_binary()?;
                }
            }
            (4, 5) => {
                let _ = reader.read_zigzag_i32()?;
                seen_codec = true;
            }
            (5, 6) => {
                let v = reader.read_zigzag_i64()?;
                num_values = Some(u64::try_from(v).map_err(|_err| {
                    Error::io("Invalid negative num_values in Parquet ColumnMetaData")
                })?);
            }
            (6, 6) => {
                let v = reader.read_zigzag_i64()?;
                total_uncompressed_size = Some(u64::try_from(v).map_err(|_err| {
                    Error::io("Invalid negative total_uncompressed_size in Parquet ColumnMetaData")
                })?);
            }
            (7, 6) => {
                let v = reader.read_zigzag_i64()?;
                total_compressed_size = Some(u64::try_from(v).map_err(|_err| {
                    Error::io("Invalid negative total_compressed_size in Parquet ColumnMetaData")
                })?);
            }
            (8, 9) => prevalidate_key_value_list(reader, 4)?,
            (9, 6) => {
                let v = reader.read_zigzag_i64()?;
                data_page_offset = Some(u64::try_from(v).map_err(|_err| {
                    Error::io("Invalid negative data_page_offset in Parquet ColumnMetaData")
                })?);
            }
            (10, 6) => {
                if reader.read_zigzag_i64()? < 0 {
                    return Err(Error::io(
                        "Invalid negative index_page_offset in Parquet ColumnMetaData",
                    ));
                }
            }
            (11, 6) => {
                let v = reader.read_zigzag_i64()?;
                dictionary_page_offset = Some(u64::try_from(v).map_err(|_err| {
                    Error::io("Invalid negative dictionary_page_offset in Parquet ColumnMetaData")
                })?);
            }
            (12, 12) => prevalidate_statistics(reader)?,
            (13, 9) => {
                let (elem_type, count) = reader.read_list_header()?;
                if count > 0 && elem_type != 12 {
                    return Err(Error::io(
                        "Invalid Parquet ColumnMetaData encoding_stats list element type",
                    ));
                }
                if count > MAX_PARQUET_ENCODINGS {
                    return Err(Error::io(format!(
                        "Parquet ColumnMetaData encoding_stats count ({count}) exceeds maximum allowed limit of {MAX_PARQUET_ENCODINGS}"
                    )));
                }
                for _ in 0..count {
                    prevalidate_empty_struct(reader, 4)?;
                }
            }
            (14, 6) => {
                if reader.read_zigzag_i64()? < 0 {
                    return Err(Error::io(
                        "Invalid negative bloom_filter_offset in Parquet ColumnMetaData",
                    ));
                }
            }
            (15, 5) => {
                if reader.read_zigzag_i32()? < 0 {
                    return Err(Error::io(
                        "Invalid negative bloom_filter_length in Parquet ColumnMetaData",
                    ));
                }
            }
            (1..=15, _) => {
                return Err(Error::io(
                    "Invalid field wire type in Parquet ColumnMetaData",
                ));
            }
            _ => reader.skip_field(field_type, 3)?,
        }
    }

    if !seen_codec {
        return Err(Error::io("Invalid Parquet ColumnMetaData: missing codec"));
    }
    let _ = num_values
        .ok_or_else(|| Error::io("Invalid Parquet ColumnMetaData: missing num_values"))?;
    let _ = total_uncompressed_size.ok_or_else(|| {
        Error::io("Invalid Parquet ColumnMetaData: missing total_uncompressed_size")
    })?;
    let comp_size = total_compressed_size.ok_or_else(|| {
        Error::io("Invalid Parquet ColumnMetaData: missing total_compressed_size")
    })?;
    let data_offset = data_page_offset
        .ok_or_else(|| Error::io("Invalid Parquet ColumnMetaData: missing data_page_offset"))?;

    let start_offset = dictionary_page_offset.unwrap_or(data_offset);
    let end_offset = start_offset
        .checked_add(comp_size)
        .ok_or_else(|| Error::io("Parquet column chunk offset + compressed size overflow"))?;
    if start_offset < 4 || end_offset > footer_start {
        return Err(Error::io(
            "Invalid Parquet column chunk: byte range is out of bounds",
        ));
    }
    if data_offset < 4 || data_offset > footer_start {
        return Err(Error::io(
            "Invalid Parquet column chunk: data_page_offset is out of bounds",
        ));
    }
    Ok(())
}

fn prevalidate_column_chunks<R: Read>(
    reader: &mut ThriftCompactReader<'_, R>,
    footer_start: u64,
    total_chunks: &mut usize,
) -> Result<()> {
    let (elem_type, count) = reader.read_list_header()?;
    if count > 0 && elem_type != 12 {
        return Err(Error::io(
            "Invalid Parquet RowGroup: columns list elements must be structs",
        ));
    }
    if count > MAX_PARQUET_COLUMNS {
        return Err(Error::io(format!(
            "Parquet row group column count ({count}) exceeds maximum allowed limit of {MAX_PARQUET_COLUMNS}"
        )));
    }
    *total_chunks = total_chunks.saturating_add(count);
    if *total_chunks > MAX_PARQUET_PAGES {
        return Err(Error::io(format!(
            "Parquet total column chunk count exceeds maximum allowed limit of {MAX_PARQUET_PAGES}"
        )));
    }
    for _ in 0..count {
        let mut last_field_id = 0i16;
        let mut seen_meta = false;
        while let Some((field_id, field_type)) = reader.read_field_header(&mut last_field_id)? {
            match (field_id, field_type) {
                (1, 8) => reader.skip_binary()?,
                (2 | 4 | 6, 6) => {
                    let _ = reader.read_zigzag_i64()?;
                }
                (3, 12) => {
                    prevalidate_column_metadata(reader, footer_start)?;
                    seen_meta = true;
                }
                (5 | 7, 5) => {
                    let _ = reader.read_zigzag_i32()?;
                }
                (1..=7, _) => {
                    return Err(Error::io("Invalid field wire type in Parquet ColumnChunk"));
                }
                _ => reader.skip_field(field_type, 2)?,
            }
        }
        if !seen_meta {
            return Err(Error::io("Invalid Parquet ColumnChunk: missing meta_data"));
        }
    }
    Ok(())
}

fn prevalidate_row_groups<R: Read>(
    reader: &mut ThriftCompactReader<'_, R>,
    footer_start: u64,
) -> Result<()> {
    let (elem_type, count) = reader.read_list_header()?;
    if count > 0 && elem_type != 12 {
        return Err(Error::io(
            "Invalid Parquet footer: row_groups list elements must be structs",
        ));
    }
    if count > MAX_PARQUET_ROW_GROUPS {
        return Err(Error::io(format!(
            "Parquet file row group count ({count}) exceeds maximum allowed limit of {MAX_PARQUET_ROW_GROUPS}"
        )));
    }
    let max_rows_u64 = u64::try_from(MAX_PARQUET_ROWS).unwrap_or(u64::MAX);
    let mut total_rg_rows = 0u64;
    let mut total_chunks = 0usize;

    for _ in 0..count {
        let mut last_field_id = 0i16;
        let mut seen_columns = false;
        while let Some((field_id, field_type)) = reader.read_field_header(&mut last_field_id)? {
            match (field_id, field_type) {
                (1, 9) => {
                    prevalidate_column_chunks(reader, footer_start, &mut total_chunks)?;
                    seen_columns = true;
                }
                (2, 6) => {
                    if reader.read_zigzag_i64()? < 0 {
                        return Err(Error::io(
                            "Invalid negative total_byte_size in Parquet RowGroup",
                        ));
                    }
                }
                (3, 6) => {
                    let rows = u64::try_from(reader.read_zigzag_i64()?).map_err(|_err| {
                        Error::io("Invalid negative num_rows in Parquet RowGroup")
                    })?;
                    total_rg_rows = total_rg_rows.saturating_add(rows);
                    if total_rg_rows > max_rows_u64 {
                        return Err(Error::io(format!(
                            "Parquet file row group rows exceed maximum allowed limit of {MAX_PARQUET_ROWS}"
                        )));
                    }
                }
                (4, 9) => prevalidate_sorting_columns(reader)?,
                (5 | 6, 6) => {
                    let _ = reader.read_zigzag_i64()?;
                }
                (7, 4) => {
                    let _ = reader.read_zigzag_i16()?;
                }
                (1..=7, _) => {
                    return Err(Error::io("Invalid field wire type in Parquet RowGroup"));
                }
                _ => reader.skip_field(field_type, 1)?,
            }
        }
        if !seen_columns {
            return Err(Error::io("Invalid Parquet RowGroup: missing columns"));
        }
    }
    Ok(())
}

/// Pre-scans the Thrift Compact `FileMetaData` footer before invoking `polars-parquet`'s
/// `read_metadata` so negative offsets/sizes, overflowing byte ranges, wire-type mismatches,
/// deeply nested schemas, invalid decimal params, and oversized lists are rejected cleanly
/// instead of panicking inside `polars-parquet` or `polars-core`.
fn prevalidate_parquet_footer_thrift<R: Read>(
    reader: &mut R,
    footer_len: usize,
    footer_start: u64,
    max_kv_bytes: usize,
) -> Result<()> {
    let mut thrift = ThriftCompactReader::new(reader, footer_len, max_kv_bytes);
    let mut last_field_id = 0i16;
    let mut seen_schema = false;
    let mut seen_num_rows = false;
    let mut seen_row_groups = false;
    let max_rows_u64 = u64::try_from(MAX_PARQUET_ROWS).unwrap_or(u64::MAX);

    while let Some((field_id, field_type)) = thrift.read_field_header(&mut last_field_id)? {
        match (field_id, field_type) {
            (1, 5) => {
                let _ = thrift.read_zigzag_i32()?;
            }
            (2, 9) => {
                prevalidate_schema_elements(&mut thrift)?;
                seen_schema = true;
            }
            (3, 6) => {
                let num_rows = u64::try_from(thrift.read_zigzag_i64()?).map_err(|_err| {
                    Error::io("Invalid negative num_rows in Parquet FileMetaData")
                })?;
                if num_rows > max_rows_u64 {
                    return Err(Error::io(format!(
                        "Parquet file row count ({num_rows}) exceeds maximum allowed limit of {MAX_PARQUET_ROWS}"
                    )));
                }
                seen_num_rows = true;
            }
            (4, 9) => {
                prevalidate_row_groups(&mut thrift, footer_start)?;
                seen_row_groups = true;
            }
            (5, 9) => prevalidate_key_value_list(&mut thrift, 1)?,
            (6, 8) => thrift.skip_binary()?,
            (7, 9) => prevalidate_column_orders(&mut thrift)?,
            (1..=7, _) => {
                return Err(Error::io("Invalid field wire type in Parquet FileMetaData"));
            }
            _ => thrift.skip_field(field_type, 0)?,
        }
    }

    if !seen_schema || !seen_num_rows || !seen_row_groups {
        return Err(Error::io(
            "Invalid Parquet FileMetaData: missing required schema, num_rows, or row_groups field",
        ));
    }
    Ok(())
}

const fn is_parquet_decimal_primitive(primitive_type: &PrimitiveType) -> bool {
    matches!(
        (primitive_type.logical_type, primitive_type.converted_type),
        (Some(PrimitiveLogicalType::Decimal(_, _)), _)
            | (_, Some(PrimitiveConvertedType::Decimal(_, _)))
    )
}

fn parquet_primitive_bytes_per_row(primitive_type: &PrimitiveType) -> u64 {
    let is_decimal = is_parquet_decimal_primitive(primitive_type);
    match primitive_type.physical_type {
        PhysicalType::Boolean => 1,
        PhysicalType::Int32 => {
            if is_decimal {
                16
            } else {
                4
            }
        }
        PhysicalType::Float => 4,
        PhysicalType::Int64 => {
            if is_decimal {
                16
            } else {
                8
            }
        }
        PhysicalType::Double | PhysicalType::Int96 => 8,
        PhysicalType::ByteArray => 16,
        PhysicalType::FixedLenByteArray(len) => {
            if is_decimal {
                16
            } else {
                // Polars materializes FixedLenByteArray as BinaryView (16-byte View + payload).
                16u64.saturating_add(u64::try_from(len).unwrap_or(u64::MAX))
            }
        }
    }
}

const fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn decode_base64_standard(input: &str, max_decoded_bytes: usize) -> Result<Vec<u8>> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(Error::io(
            "Invalid Parquet ARROW:schema base64 length (must be a multiple of 4)",
        ));
    }
    let groups = bytes.len() / 4;
    let max_out = groups.saturating_mul(3);
    if max_out > max_decoded_bytes {
        return Err(Error::io(format!(
            "Parquet ARROW:schema decoded size exceeds maximum allowed limit of {max_decoded_bytes} bytes"
        )));
    }
    let mut out = Vec::with_capacity(max_out);
    let (chunks, _) = bytes.as_chunks::<4>();
    for (idx, &[b0, b1, b2, b3]) in chunks.iter().enumerate() {
        let is_last = idx + 1 == groups;
        let v0 = base64_value(b0)
            .ok_or_else(|| Error::io("Invalid character in Parquet ARROW:schema base64"))?;
        let v1 = base64_value(b1)
            .ok_or_else(|| Error::io("Invalid character in Parquet ARROW:schema base64"))?;
        if b2 == b'=' {
            if !is_last || b3 != b'=' || (v1 & 0x0f) != 0 {
                return Err(Error::io("Invalid padding in Parquet ARROW:schema base64"));
            }
            out.push((v0 << 2) | (v1 >> 4));
        } else {
            let v2 = base64_value(b2)
                .ok_or_else(|| Error::io("Invalid character in Parquet ARROW:schema base64"))?;
            if b3 == b'=' {
                if !is_last || (v2 & 0x03) != 0 {
                    return Err(Error::io("Invalid padding in Parquet ARROW:schema base64"));
                }
                out.push((v0 << 2) | (v1 >> 4));
                out.push((v1 << 4) | (v2 >> 2));
            } else {
                let v3 = base64_value(b3)
                    .ok_or_else(|| Error::io("Invalid character in Parquet ARROW:schema base64"))?;
                out.push((v0 << 2) | (v1 >> 4));
                out.push((v1 << 4) | (v2 >> 2));
                out.push((v2 << 6) | v3);
            }
        }
    }
    Ok(out)
}

fn le_u16(bytes: [u8; 2]) -> u16 {
    u16::from(bytes[0]) | (u16::from(bytes[1]) << 8)
}

fn le_u32(bytes: [u8; 4]) -> u32 {
    u32::from(bytes[0])
        | (u32::from(bytes[1]) << 8)
        | (u32::from(bytes[2]) << 16)
        | (u32::from(bytes[3]) << 24)
}

fn le_u64(bytes: [u8; 8]) -> u64 {
    u64::from(bytes[0])
        | (u64::from(bytes[1]) << 8)
        | (u64::from(bytes[2]) << 16)
        | (u64::from(bytes[3]) << 24)
        | (u64::from(bytes[4]) << 32)
        | (u64::from(bytes[5]) << 40)
        | (u64::from(bytes[6]) << 48)
        | (u64::from(bytes[7]) << 56)
}

fn fb_u8(buf: &[u8], off: usize) -> Result<u8> {
    buf.get(off)
        .copied()
        .ok_or_else(|| Error::io("Truncated Arrow schema FlatBuffer in Parquet metadata"))
}

fn fb_u16(buf: &[u8], off: usize) -> Result<u16> {
    let bytes: [u8; 2] = buf
        .get(off..off.saturating_add(2))
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| Error::io("Truncated Arrow schema FlatBuffer in Parquet metadata"))?;
    Ok(le_u16(bytes))
}

fn fb_u32(buf: &[u8], off: usize) -> Result<u32> {
    let bytes: [u8; 4] = buf
        .get(off..off.saturating_add(4))
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| Error::io("Truncated Arrow schema FlatBuffer in Parquet metadata"))?;
    Ok(le_u32(bytes))
}

fn fb_i32(buf: &[u8], off: usize) -> Result<i32> {
    Ok(fb_u32(buf, off)?.cast_signed())
}

#[derive(Clone, Copy)]
struct FbTable<'a> {
    buf: &'a [u8],
    obj_off: usize,
    vtable: &'a [u8],
}

impl<'a> FbTable<'a> {
    fn from_offset(buf: &'a [u8], field_off: usize) -> Result<Self> {
        let rel = usize::try_from(fb_u32(buf, field_off)?)
            .map_err(|_err| Error::io("Arrow schema FlatBuffer offset overflow"))?;
        let obj_off = field_off
            .checked_add(rel)
            .ok_or_else(|| Error::io("Arrow schema FlatBuffer offset overflow"))?;
        let vtable_rel = i64::from(fb_i32(buf, obj_off)?);
        let obj_off_i64 = i64::try_from(obj_off)
            .map_err(|_err| Error::io("Arrow schema FlatBuffer offset overflow"))?;
        let vtable_off = obj_off_i64
            .checked_sub(vtable_rel)
            .and_then(|v| usize::try_from(v).ok())
            .ok_or_else(|| Error::io("Invalid Arrow schema FlatBuffer vtable offset"))?;
        let vtable_size = usize::from(fb_u16(buf, vtable_off)?);
        if vtable_size < 4 || !vtable_size.is_multiple_of(2) {
            return Err(Error::io("Invalid Arrow schema FlatBuffer vtable size"));
        }
        let vtable_end = vtable_off
            .checked_add(vtable_size)
            .ok_or_else(|| Error::io("Arrow schema FlatBuffer vtable overflow"))?;
        let vtable_full = buf
            .get(vtable_off..vtable_end)
            .ok_or_else(|| Error::io("Truncated Arrow schema FlatBuffer vtable"))?;
        let vtable = vtable_full
            .get(4..)
            .ok_or_else(|| Error::io("Invalid Arrow schema FlatBuffer vtable"))?;
        Ok(Self {
            buf,
            obj_off,
            vtable,
        })
    }

    fn field_offset(&self, slot: usize) -> Result<Option<usize>> {
        let pos = slot
            .checked_mul(2)
            .ok_or_else(|| Error::io("Arrow schema FlatBuffer slot overflow"))?;
        let Some(slice) = self.vtable.get(pos..pos.saturating_add(2)) else {
            return Ok(None);
        };
        let rel = le_u16([*slice.first().unwrap_or(&0), *slice.get(1).unwrap_or(&0)]);
        if rel == 0 {
            return Ok(None);
        }
        self.obj_off
            .checked_add(usize::from(rel))
            .map(Some)
            .ok_or_else(|| Error::io("Arrow schema FlatBuffer field offset overflow"))
    }

    fn union_field(&self, slot: usize) -> Result<Option<(u8, usize)>> {
        let pos = slot
            .checked_mul(2)
            .ok_or_else(|| Error::io("Arrow schema FlatBuffer union slot overflow"))?;
        if self.vtable.len() <= pos {
            return Ok(None);
        }
        let Some(slice) = self.vtable.get(pos..pos.saturating_add(4)) else {
            return Err(Error::io("Invalid Arrow schema FlatBuffer union vtable"));
        };
        let tag_rel = usize::from(le_u16([
            *slice.first().unwrap_or(&0),
            *slice.get(1).unwrap_or(&0),
        ]));
        let val_rel = usize::from(le_u16([
            *slice.get(2).unwrap_or(&0),
            *slice.get(3).unwrap_or(&0),
        ]));
        if tag_rel == 0 || val_rel == 0 {
            return Ok(None);
        }
        let tag_off = self
            .obj_off
            .checked_add(tag_rel)
            .ok_or_else(|| Error::io("Arrow schema FlatBuffer union tag offset overflow"))?;
        let val_off = self
            .obj_off
            .checked_add(val_rel)
            .ok_or_else(|| Error::io("Arrow schema FlatBuffer union value offset overflow"))?;
        let tag = fb_u8(self.buf, tag_off)?;
        if tag == 0 {
            return Ok(None);
        }
        Ok(Some((tag, val_off)))
    }

    fn vector_offsets(&self, slot: usize) -> Result<Option<(usize, usize)>> {
        let Some(field_off) = self.field_offset(slot)? else {
            return Ok(None);
        };
        let vec_rel = usize::try_from(fb_u32(self.buf, field_off)?)
            .map_err(|_err| Error::io("Arrow schema FlatBuffer vector offset overflow"))?;
        let vec_off = field_off
            .checked_add(vec_rel)
            .ok_or_else(|| Error::io("Arrow schema FlatBuffer vector offset overflow"))?;
        let count = usize::try_from(fb_u32(self.buf, vec_off)?)
            .map_err(|_err| Error::io("Arrow schema FlatBuffer vector length overflow"))?;
        let elems_start = vec_off
            .checked_add(4)
            .ok_or_else(|| Error::io("Arrow schema FlatBuffer vector start overflow"))?;
        let byte_len = count
            .checked_mul(4)
            .ok_or_else(|| Error::io("Arrow schema FlatBuffer vector byte length overflow"))?;
        let elems_end = elems_start
            .checked_add(byte_len)
            .ok_or_else(|| Error::io("Arrow schema FlatBuffer vector end overflow"))?;
        if elems_end > self.buf.len() {
            return Err(Error::io(
                "Truncated Arrow schema FlatBuffer vector in Parquet metadata",
            ));
        }
        Ok(Some((elems_start, count)))
    }

    fn string_len(&self, slot: usize) -> Result<Option<usize>> {
        let Some(field_off) = self.field_offset(slot)? else {
            return Ok(None);
        };
        let str_rel = usize::try_from(fb_u32(self.buf, field_off)?)
            .map_err(|_err| Error::io("Arrow schema FlatBuffer string offset overflow"))?;
        let str_off = field_off
            .checked_add(str_rel)
            .ok_or_else(|| Error::io("Arrow schema FlatBuffer string offset overflow"))?;
        let len = usize::try_from(fb_u32(self.buf, str_off)?)
            .map_err(|_err| Error::io("Arrow schema FlatBuffer string length overflow"))?;
        let str_end = str_off
            .checked_add(4)
            .and_then(|v| v.checked_add(len))
            .ok_or_else(|| Error::io("Arrow schema FlatBuffer string end overflow"))?;
        if str_end > self.buf.len() {
            return Err(Error::io(
                "Truncated Arrow schema FlatBuffer string in Parquet metadata",
            ));
        }
        Ok(Some(len))
    }
}

struct ArrowSchemaFbBudget {
    total_nodes: usize,
    total_metadata_entries: usize,
    total_string_bytes: u64,
    max_string_bytes: u64,
}

impl ArrowSchemaFbBudget {
    fn charge_string_len(&mut self, len: usize, context: &str) -> Result<()> {
        let len_u64 = u64::try_from(len).unwrap_or(u64::MAX);
        self.total_string_bytes = self.total_string_bytes.saturating_add(len_u64);
        if self.total_string_bytes > self.max_string_bytes {
            return Err(Error::io(format!(
                "Parquet ARROW:schema {context} expanded string size ({} bytes) exceeds maximum allowed limit of {} bytes",
                self.total_string_bytes, self.max_string_bytes
            )));
        }
        Ok(())
    }

    fn charge_kv_vector(
        &mut self,
        buf: &[u8],
        elems_start: usize,
        md_count: usize,
        context: &str,
    ) -> Result<()> {
        self.total_metadata_entries = self.total_metadata_entries.saturating_add(md_count);
        if self.total_metadata_entries > MAX_PARQUET_KV_METADATA {
            return Err(Error::io(format!(
                "Parquet ARROW:schema metadata entry count exceeds maximum allowed limit of {MAX_PARQUET_KV_METADATA}"
            )));
        }
        for i in 0..md_count {
            let kv_off = elems_start.saturating_add(i.saturating_mul(4));
            let kv = FbTable::from_offset(buf, kv_off)?;
            // KeyValue.key is vtable slot 0; KeyValue.value is vtable slot 1.
            if let Some(key_len) = kv.string_len(0)? {
                self.charge_string_len(key_len, context)?;
            }
            if let Some(val_len) = kv.string_len(1)? {
                self.charge_string_len(val_len, context)?;
            }
        }
        Ok(())
    }
}

fn prevalidate_fb_arrow_field(
    field: FbTable<'_>,
    depth: usize,
    budget: &mut ArrowSchemaFbBudget,
) -> Result<()> {
    if depth > MAX_PARQUET_SCHEMA_DEPTH {
        return Err(Error::io(format!(
            "Parquet ARROW:schema nesting depth exceeds maximum allowed limit of {MAX_PARQUET_SCHEMA_DEPTH}"
        )));
    }
    budget.total_nodes = budget.total_nodes.saturating_add(1);
    if budget.total_nodes > MAX_PARQUET_SCHEMA_ELEMENTS {
        return Err(Error::io(format!(
            "Parquet ARROW:schema node count exceeds maximum allowed limit of {MAX_PARQUET_SCHEMA_ELEMENTS}"
        )));
    }
    // Field.name is vtable slot 0.
    if let Some(name_len) = field.string_len(0)? {
        budget.charge_string_len(name_len, "field name")?;
    }
    // Field.custom_metadata is vtable slot 6.
    if let Some((md_start, md_count)) = field.vector_offsets(6)? {
        budget.charge_kv_vector(field.buf, md_start, md_count, "field metadata")?;
    }
    // Field.type is union at vtable slots 2..=3.
    let Some((type_tag, type_val_off)) = field.union_field(2)? else {
        return Err(Error::io(
            "Invalid Parquet ARROW:schema field: missing data type",
        ));
    };
    // Arrow Type union tags: 10 = Timestamp, 11 = Interval, 14 = Union, 22 = RunEndEncoded,
    // 25 = ListView, 26 = LargeListView (22/25/26 panic with `todo!()` in `deserialize_schema`).
    if matches!(type_tag, 11 | 14 | 22 | 25 | 26) || type_tag > 26 {
        return Err(Error::io(format!(
            "Unsupported Arrow IPC type tag ({type_tag}) in Parquet ARROW:schema"
        )));
    }
    if type_tag == 10 {
        let ts_table = FbTable::from_offset(field.buf, type_val_off)?;
        // Timestamp.timezone is vtable slot 1.
        if let Some(tz_len) = ts_table.string_len(1)? {
            if tz_len > MAX_PARQUET_TIMEZONE_LEN {
                return Err(Error::io(format!(
                    "Invalid Parquet ARROW:schema timestamp timezone: length ({tz_len} bytes) exceeds maximum allowed limit of {MAX_PARQUET_TIMEZONE_LEN}"
                )));
            }
            budget.charge_string_len(tz_len, "timestamp timezone")?;
        }
    }
    // Field.children is vtable slot 5.
    if let Some((children_start, child_count)) = field.vector_offsets(5)? {
        if child_count > MAX_PARQUET_SCHEMA_ELEMENTS {
            return Err(Error::io(format!(
                "Parquet ARROW:schema child count ({child_count}) exceeds maximum allowed limit"
            )));
        }
        for i in 0..child_count {
            let child_off = children_start.saturating_add(i.saturating_mul(4));
            let child = FbTable::from_offset(field.buf, child_off)?;
            prevalidate_fb_arrow_field(child, depth + 1, budget)?;
        }
    }
    Ok(())
}

fn prevalidate_arrow_schema_flatbuffer(slice: &[u8], max_string_bytes: u64) -> Result<()> {
    let msg = FbTable::from_offset(slice, 0)?;
    // Message.header is union at vtable slots 1..=2; tag 1 is MessageHeader::Schema.
    let Some((1, schema_field_off)) = msg.union_field(1)? else {
        return Err(Error::io(
            "Invalid Parquet ARROW:schema: message header is not a Schema",
        ));
    };
    let schema = FbTable::from_offset(slice, schema_field_off)?;
    let mut budget = ArrowSchemaFbBudget {
        total_nodes: 0,
        total_metadata_entries: 0,
        total_string_bytes: 0,
        max_string_bytes,
    };
    // Schema.custom_metadata is vtable slot 2.
    if let Some((md_start, md_count)) = schema.vector_offsets(2)? {
        budget.charge_kv_vector(slice, md_start, md_count, "schema metadata")?;
    }
    // Schema.fields is vtable slot 1.
    let Some((fields_start, field_count)) = schema.vector_offsets(1)? else {
        return Err(Error::io(
            "Invalid Parquet ARROW:schema: missing schema fields",
        ));
    };
    if field_count > MAX_PARQUET_COLUMNS {
        return Err(Error::io(format!(
            "Parquet ARROW:schema column count ({field_count}) exceeds maximum allowed limit of {MAX_PARQUET_COLUMNS}"
        )));
    }
    for i in 0..field_count {
        let field_off = fields_start.saturating_add(i.saturating_mul(4));
        let field = FbTable::from_offset(slice, field_off)?;
        prevalidate_fb_arrow_field(field, 0, &mut budget)?;
    }
    Ok(())
}

fn parse_len_prefixed_segment<'a>(input: &'a str, context: &str) -> Result<(&'a str, &'a str)> {
    let (len_str, after_semi) = input
        .split_once(';')
        .ok_or_else(|| Error::io(format!("Invalid {context}: missing ';' delimiter")))?;
    if len_str.is_empty() || !len_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::io(format!("Invalid {context}: non-numeric length")));
    }
    let len = len_str
        .parse::<usize>()
        .map_err(|_err| Error::io(format!("Invalid {context}: length overflow")))?;
    after_semi
        .get(..len)
        .zip(after_semi.get(len..))
        .ok_or_else(|| {
            Error::io(format!(
                "Invalid {context}: length out of bounds or invalid UTF-8 boundary"
            ))
        })
}

struct EnumMetadataBudget {
    total_categories: usize,
    total_estimated_bytes: u64,
    max_bytes: u64,
}

fn validate_polars_enum_metadata(mut rest: &str, budget: &mut EnumMetadataBudget) -> Result<()> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut field_count = 0usize;
    while !rest.is_empty() {
        let (cat, next_rest) = parse_len_prefixed_segment(rest, "Polars enum metadata")?;
        if !seen.insert(cat) {
            return Err(Error::io(
                "Invalid Polars enum metadata: duplicate category value",
            ));
        }
        field_count = field_count.saturating_add(1);
        budget.total_categories = budget.total_categories.saturating_add(1);
        if budget.total_categories > MAX_PARQUET_ENUM_CATEGORIES
            || u32::try_from(field_count).is_err()
        {
            return Err(Error::io(format!(
                "Polars enum metadata cumulative category count exceeds maximum allowed limit of {MAX_PARQUET_ENUM_CATEGORIES}"
            )));
        }
        let cat_mem = 64u64.saturating_add(u64::try_from(cat.len()).unwrap_or(u64::MAX));
        budget.total_estimated_bytes = budget.total_estimated_bytes.saturating_add(cat_mem);
        if budget.total_estimated_bytes > budget.max_bytes {
            return Err(Error::io(format!(
                "Polars enum metadata cumulative memory estimate ({} bytes) exceeds maximum allowed budget of {} bytes",
                budget.total_estimated_bytes, budget.max_bytes
            )));
        }
        rest = next_rest;
    }
    Ok(())
}

fn validate_polars_categorical_metadata(cat_md: &str) -> Result<()> {
    let (_, after_name) = parse_len_prefixed_segment(cat_md, "Polars categorical metadata name")?;
    let (_, after_ns) =
        parse_len_prefixed_segment(after_name, "Polars categorical metadata namespace")?;
    let (physical, _) = after_ns.split_once(';').ok_or_else(|| {
        Error::io("Invalid Polars categorical metadata: missing physical type delimiter")
    })?;
    // Only "u32" is safe: "u8"/"u16" share process-global `CATEGORIES_REGISTRY` mappings that
    // overflow and panic via `.unwrap()` after 255 / 65,535 distinct values.
    if physical != "u32" {
        return Err(Error::io(format!(
            "Invalid Polars categorical metadata: unsupported physical type '{physical}'"
        )));
    }
    Ok(())
}

fn has_polars_cat_or_enum_meta(field: &ArrowField) -> bool {
    field.metadata.as_deref().is_some_and(|md| {
        md.contains_key(DTYPE_ENUM_VALUES_NEW)
            || md.contains_key(DTYPE_ENUM_VALUES_LEGACY)
            || md.contains_key(DTYPE_CATEGORICAL_NEW)
            || md.contains_key(DTYPE_CATEGORICAL_LEGACY)
    })
}

fn validate_parquet_arrow_field_metadata(
    field: &ArrowField,
    depth: usize,
    enum_budget: &mut EnumMetadataBudget,
) -> Result<()> {
    let Some(md) = field.metadata.as_deref() else {
        return Ok(());
    };
    if let Some(ext_name) = md.get(ARROW_EXTENSION_NAME_KEY) {
        if ext_name.as_str() == POLARS_OBJECT_EXTENSION_NAME {
            return Err(Error::io(
                "Unsupported Polars Python object extension type in Parquet ARROW:schema",
            ));
        }
        return Err(Error::io(format!(
            "Unsupported Arrow extension metadata '{ext_name}' in Parquet ARROW:schema"
        )));
    }
    if md.get(PL_KEY).map(PlSmallStr::as_str) == Some(MAINTAIN_PL_TYPE) {
        return Err(Error::io(
            "Unsupported 'pl=maintain_type' metadata in Parquet ARROW:schema",
        ));
    }
    if md.contains_key(PARQUET_EMPTY_STRUCT)
        && (depth > 0
            || !matches!(&field.dtype, ArrowDataType::Struct(fields) if fields.is_empty()))
    {
        return Err(Error::io(
            "Invalid Parquet ARROW:schema _PL_EMPTY_STRUCT metadata: only supported on top-level empty Struct fields",
        ));
    }
    if let Some(enum_md) = md.get(DTYPE_ENUM_VALUES_NEW) {
        validate_polars_enum_metadata(enum_md.as_str(), enum_budget)?;
    }
    if let Some(enum_md) = md.get(DTYPE_ENUM_VALUES_LEGACY) {
        validate_polars_enum_metadata(enum_md.as_str(), enum_budget)?;
    }
    if let Some(cat_md) = md.get(DTYPE_CATEGORICAL_NEW) {
        validate_polars_categorical_metadata(cat_md.as_str())?;
    }
    if has_polars_cat_or_enum_meta(field)
        && let ArrowDataType::Dictionary(key_type, value_type, _) = &field.dtype
    {
        let index_dtype = ArrowDataType::from(*key_type);
        if !matches!(
            index_dtype,
            ArrowDataType::UInt8 | ArrowDataType::UInt16 | ArrowDataType::UInt32
        ) || !matches!(value_type.as_ref(), ArrowDataType::Utf8View)
        {
            return Err(Error::io(
                "Invalid Parquet ARROW:schema Polars enum/categorical dictionary key or value type",
            ));
        }
    }
    Ok(())
}

fn validate_parquet_arrow_dtype(
    dtype: &ArrowDataType,
    depth: usize,
    enum_budget: &mut EnumMetadataBudget,
) -> Result<()> {
    if depth > MAX_PARQUET_SCHEMA_DEPTH {
        return Err(Error::io(format!(
            "Parquet ARROW:schema nesting depth exceeds maximum allowed limit of {MAX_PARQUET_SCHEMA_DEPTH}"
        )));
    }
    match dtype {
        ArrowDataType::Extension(_) => Err(Error::io(
            "Unsupported Arrow Extension data type in Parquet ARROW:schema",
        )),
        ArrowDataType::Unknown => Err(Error::io(
            "Unsupported Arrow Unknown data type in Parquet ARROW:schema",
        )),
        ArrowDataType::UInt128 => Err(Error::io(
            "Unsupported Arrow UInt128 data type in Parquet ARROW:schema",
        )),
        ArrowDataType::Float16 => Err(Error::io(
            "Unsupported Arrow Float16 data type in Parquet ARROW:schema",
        )),
        ArrowDataType::Interval(_) => Err(Error::io(
            "Unsupported Arrow Interval data type in Parquet ARROW:schema",
        )),
        ArrowDataType::Union(_) => Err(Error::io(
            "Unsupported Arrow Union data type in Parquet ARROW:schema",
        )),
        ArrowDataType::Decimal256(_, _) => Err(Error::io(
            "Unsupported Arrow Decimal256 data type in Parquet ARROW:schema",
        )),
        ArrowDataType::FixedSizeBinary(0) => Err(Error::io(
            "Invalid Parquet ARROW:schema FixedSizeBinary(0): byte width must be positive",
        )),
        ArrowDataType::FixedSizeList(_, 0) => Err(Error::io(
            "Invalid Parquet ARROW:schema FixedSizeList: width must be positive",
        )),
        ArrowDataType::Utf8
        | ArrowDataType::LargeUtf8
        | ArrowDataType::Binary
        | ArrowDataType::LargeBinary
        | ArrowDataType::List(_)
        | ArrowDataType::Map(_, _) => Err(Error::io(
            "Unsupported unconverted Arrow data type in Parquet ARROW:schema",
        )),
        ArrowDataType::Decimal(precision, scale)
        | ArrowDataType::Decimal32(precision, scale)
        | ArrowDataType::Decimal64(precision, scale) => {
            if !(1..=38).contains(precision) || scale > precision {
                return Err(Error::io(format!(
                    "Invalid Parquet ARROW:schema Decimal({precision}, {scale})"
                )));
            }
            Ok(())
        }
        ArrowDataType::Timestamp(_, Some(tz)) => {
            if tz.len() > MAX_PARQUET_TIMEZONE_LEN {
                return Err(Error::io(format!(
                    "Invalid Parquet ARROW:schema timestamp timezone: length ({} bytes) exceeds maximum allowed limit of {MAX_PARQUET_TIMEZONE_LEN}",
                    tz.len()
                )));
            }
            TimeZone::opt_try_new(Some(tz.as_str())).map_err(|error| {
                Error::io(format!(
                    "Invalid Parquet ARROW:schema timestamp timezone '{tz}': {error}"
                ))
            })?;
            Ok(())
        }
        ArrowDataType::Dictionary(key_type, value_type, _) => {
            let index_dtype = ArrowDataType::from(*key_type);
            if matches!(index_dtype, ArrowDataType::Int128 | ArrowDataType::UInt128) {
                return Err(Error::io(
                    "Unsupported 128-bit dictionary key type in Parquet ARROW:schema",
                ));
            }
            if !matches!(value_type.as_ref(), ArrowDataType::Utf8View) {
                return Err(Error::io(
                    "Unsupported non-string dictionary value type in Parquet ARROW:schema",
                ));
            }
            validate_parquet_arrow_dtype(value_type.as_ref(), depth + 1, enum_budget)
        }
        ArrowDataType::LargeList(child) | ArrowDataType::FixedSizeList(child, _) => {
            validate_parquet_arrow_field(child, depth + 1, enum_budget)
        }
        ArrowDataType::Struct(fields) => {
            let mut seen_names: HashSet<&str> = HashSet::with_capacity(fields.len());
            for field in fields {
                if !seen_names.insert(field.name.as_str()) {
                    return Err(Error::io(format!(
                        "Invalid Parquet ARROW:schema Struct: duplicate field name '{}'",
                        field.name
                    )));
                }
                validate_parquet_arrow_field(field, depth + 1, enum_budget)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_parquet_arrow_field(
    field: &ArrowField,
    depth: usize,
    enum_budget: &mut EnumMetadataBudget,
) -> Result<()> {
    validate_parquet_arrow_field_metadata(field, depth, enum_budget)?;
    if matches!(&field.dtype, ArrowDataType::Struct(fields) if fields.is_empty())
        && !field
            .metadata
            .as_deref()
            .is_some_and(|md| md.contains_key(PARQUET_EMPTY_STRUCT))
    {
        return Err(Error::io(
            "Invalid Parquet ARROW:schema empty Struct without _PL_EMPTY_STRUCT metadata",
        ));
    }
    validate_parquet_arrow_dtype(&field.dtype, depth, enum_budget)
}

#[derive(Clone, Copy)]
struct FixedSizeListLeafConstraint {
    width: u64,
    any_nullable_ancestor: bool,
    single_level: bool,
}

#[derive(Clone, Copy, Default)]
struct ParquetLeafConstraint {
    polars_cat_max_dict_values: Option<u64>,
    non_polars_dict_max_values: Option<u64>,
    require_exact_rg_rows: bool,
    fixed_size_list: Option<FixedSizeListLeafConstraint>,
    min_bytes_per_row: u64,
    is_decimal: bool,
}

#[derive(Clone, Copy, Default)]
enum FixedSizeListState {
    #[default]
    None,
    Variable,
    Fixed {
        width: u64,
        depth: usize,
    },
}

#[derive(Clone, Copy, Default)]
struct ArrowCompatScope {
    depth: usize,
    in_struct: bool,
    list_state: FixedSizeListState,
    any_nullable_ancestor: bool,
    consumed_repetition: bool,
}

struct ArrowCompatCtx<'a> {
    leaf_columns: &'a [ColumnDescriptor],
    leaf_cursor: usize,
    constraints: &'a mut [ParquetLeafConstraint],
}

fn mark_parquet_struct_leaves(
    fields: &[ParquetType],
    leaf_columns: &[ColumnDescriptor],
    leaf_cursor: &mut usize,
    in_struct: bool,
    leaf_constraints: &mut [ParquetLeafConstraint],
) {
    for field in fields {
        match field {
            ParquetType::PrimitiveType(_) => {
                if let Some(col_descr) = leaf_columns.get(*leaf_cursor)
                    && let Some(constraint) = leaf_constraints.get_mut(*leaf_cursor)
                    && in_struct
                    && col_descr.descriptor.max_rep_level == 0
                {
                    constraint.require_exact_rg_rows = true;
                }
                *leaf_cursor = leaf_cursor.saturating_add(1);
            }
            ParquetType::GroupType {
                field_info,
                logical_type,
                converted_type,
                fields: children,
            } => {
                let is_list_or_map = field_info.repetition == Repetition::Repeated
                    || matches!(
                        (logical_type, converted_type),
                        (Some(GroupLogicalType::List | GroupLogicalType::Map), _)
                            | (
                                None,
                                Some(
                                    GroupConvertedType::List
                                        | GroupConvertedType::Map
                                        | GroupConvertedType::MapKeyValue
                                )
                            )
                    );
                let child_in_struct = in_struct || !is_list_or_map;
                mark_parquet_struct_leaves(
                    children,
                    leaf_columns,
                    leaf_cursor,
                    child_in_struct,
                    leaf_constraints,
                );
            }
        }
    }
}

fn unwrap_parquet_list_element<'a>(
    pq_type: &'a ParquetType,
    inner_dtype: &ArrowDataType,
) -> Result<(&'a ParquetType, bool)> {
    match pq_type {
        ParquetType::PrimitiveType(p) if p.field_info.repetition == Repetition::Repeated => {
            if inner_dtype.is_nested() {
                return Err(Error::io(
                    "Parquet ARROW:schema nested list element cannot map to a repeated primitive column",
                ));
            }
            Ok((pq_type, true))
        }
        ParquetType::GroupType {
            field_info, fields, ..
        } if field_info.repetition == Repetition::Repeated => {
            if fields.is_empty() {
                return Err(Error::io(
                    "Invalid Parquet repeated list group with no child fields",
                ));
            }
            if matches!(inner_dtype, ArrowDataType::Struct(sf) if sf.len() == fields.len())
                && (fields.len() > 1
                    || matches!(fields.first(), Some(ParquetType::PrimitiveType(_))))
            {
                return Ok((pq_type, true));
            }
            if fields.len() == 1
                && let Some(only) = fields.first()
            {
                return Ok((only, false));
            }
            Err(Error::io(
                "Parquet ARROW:schema list element does not match repeated Parquet group structure",
            ))
        }
        ParquetType::GroupType { fields, .. } => {
            if fields.len() != 1 {
                return Err(Error::io(
                    "Parquet ARROW:schema list group must have exactly one repeated child",
                ));
            }
            let Some(child) = fields.first() else {
                return Err(Error::io("Invalid Parquet list group: missing child"));
            };
            if child.get_field_info().repetition != Repetition::Repeated {
                return Err(Error::io(
                    "Parquet ARROW:schema list child must have REPEATED repetition",
                ));
            }
            match child {
                ParquetType::PrimitiveType(_) => {
                    if inner_dtype.is_nested() {
                        return Err(Error::io(
                            "Parquet ARROW:schema nested list element cannot map to a repeated primitive child",
                        ));
                    }
                    Ok((child, true))
                }
                ParquetType::GroupType {
                    fields: elem_fields,
                    ..
                } => {
                    if elem_fields.is_empty() {
                        return Err(Error::io(
                            "Invalid Parquet list element group with no child fields",
                        ));
                    }
                    if elem_fields.len() == 1 {
                        if matches!(inner_dtype, ArrowDataType::Struct(sf) if sf.len() == 1)
                            && matches!(elem_fields.first(), Some(ParquetType::PrimitiveType(_)))
                        {
                            return Ok((child, true));
                        }
                        if let Some(elem) = elem_fields.first() {
                            return Ok((elem, false));
                        }
                    }
                    if matches!(inner_dtype, ArrowDataType::Struct(sf) if sf.len() == elem_fields.len())
                    {
                        return Ok((child, true));
                    }
                    Err(Error::io(
                        "Parquet ARROW:schema list element does not match Parquet list group children",
                    ))
                }
            }
        }
        ParquetType::PrimitiveType(_) => Err(Error::io(
            "Parquet ARROW:schema list field requires a repeated Parquet list group or column",
        )),
    }
}

fn apply_arrow_leaf_constraints(
    arrow_field: &ArrowField,
    pq_prim: &PrimitiveType,
    scope: ArrowCompatScope,
    ctx: &mut ArrowCompatCtx<'_>,
) -> Result<()> {
    let leaf_idx = ctx.leaf_cursor;
    ctx.leaf_cursor = ctx.leaf_cursor.saturating_add(1);
    let Some(constraint) = ctx.constraints.get_mut(leaf_idx) else {
        return Err(Error::io(
            "Parquet ARROW:schema leaf cursor exceeded Parquet schema leaf count",
        ));
    };
    if scope.depth > 0
        && arrow_field.is_nullable != (pq_prim.field_info.repetition == Repetition::Optional)
    {
        return Err(Error::io(format!(
            "Parquet ARROW:schema nested leaf field '{}' nullability ({}) does not match Parquet repetition ({:?})",
            arrow_field.name, arrow_field.is_nullable, pq_prim.field_info.repetition
        )));
    }
    constraint.min_bytes_per_row = constraint
        .min_bytes_per_row
        .max(arrow_dtype_estimated_bytes_per_row(&arrow_field.dtype));
    if matches!(
        &arrow_field.dtype,
        ArrowDataType::Decimal(_, _)
            | ArrowDataType::Decimal32(_, _)
            | ArrowDataType::Decimal64(_, _)
    ) {
        constraint.is_decimal = true;
    }
    if let ArrowDataType::FixedSizeBinary(arrow_len) = &arrow_field.dtype
        && pq_prim.physical_type != PhysicalType::FixedLenByteArray(*arrow_len)
    {
        return Err(Error::io(
            "Parquet ARROW:schema FixedSizeBinary byte width does not match Parquet FIXED_LEN_BYTE_ARRAY length",
        ));
    }
    if let ArrowDataType::Dictionary(key_type, _, _) = &arrow_field.dtype {
        if pq_prim.physical_type != PhysicalType::ByteArray {
            return Err(Error::io(
                "Parquet ARROW:schema string Dictionary field requires a BYTE_ARRAY Parquet leaf",
            ));
        }
        let index_dtype = ArrowDataType::from(*key_type);
        if has_polars_cat_or_enum_meta(arrow_field) {
            let max_dict_vals = match index_dtype {
                ArrowDataType::UInt8 => u64::from(u8::MAX),
                ArrowDataType::UInt16 => u64::from(u16::MAX),
                ArrowDataType::UInt32 => u64::from(u32::MAX),
                _ => {
                    return Err(Error::io(
                        "Invalid Parquet ARROW:schema Polars enum/categorical dictionary key type",
                    ));
                }
            };
            constraint.polars_cat_max_dict_values = Some(max_dict_vals);
        } else {
            constraint.non_polars_dict_max_values = match index_dtype {
                ArrowDataType::Int8 => Some(u64::try_from(i8::MAX).unwrap_or(127)),
                ArrowDataType::UInt8 => Some(u64::from(u8::MAX)),
                ArrowDataType::Int16 => Some(u64::try_from(i16::MAX).unwrap_or(32_767)),
                ArrowDataType::UInt16 => Some(u64::from(u16::MAX)),
                _ => None,
            };
        }
    }
    if scope.in_struct
        && ctx
            .leaf_columns
            .get(leaf_idx)
            .is_some_and(|col| col.descriptor.max_rep_level == 0)
    {
        constraint.require_exact_rg_rows = true;
    }
    if let FixedSizeListState::Fixed { width, depth } = scope.list_state {
        constraint.fixed_size_list = Some(FixedSizeListLeafConstraint {
            width,
            any_nullable_ancestor: scope.any_nullable_ancestor,
            single_level: depth == 1,
        });
    }
    Ok(())
}

fn validate_arrow_struct_compat(
    arrow_field: &ArrowField,
    fields: &[ArrowField],
    pq_type: &ParquetType,
    scope: ArrowCompatScope,
    ctx: &mut ArrowCompatCtx<'_>,
) -> Result<()> {
    if fields.is_empty() {
        if scope.depth > 0
            || !arrow_field
                .metadata
                .as_deref()
                .is_some_and(|md| md.contains_key(PARQUET_EMPTY_STRUCT))
        {
            return Err(Error::io("Invalid Parquet ARROW:schema empty Struct field"));
        }
        let ParquetType::PrimitiveType(pq_prim) = pq_type else {
            return Err(Error::io(
                "Parquet ARROW:schema _PL_EMPTY_STRUCT requires a non-repeated BOOLEAN Parquet column",
            ));
        };
        if pq_prim.field_info.repetition == Repetition::Repeated
            || pq_prim.physical_type != PhysicalType::Boolean
        {
            return Err(Error::io(
                "Parquet ARROW:schema _PL_EMPTY_STRUCT requires a non-repeated BOOLEAN Parquet column",
            ));
        }
        if arrow_field.is_nullable != (pq_prim.field_info.repetition == Repetition::Optional) {
            return Err(Error::io(format!(
                "Parquet ARROW:schema _PL_EMPTY_STRUCT field '{}' nullability ({}) does not match Parquet repetition ({:?})",
                arrow_field.name, arrow_field.is_nullable, pq_prim.field_info.repetition
            )));
        }
        ctx.leaf_cursor = ctx.leaf_cursor.saturating_add(1);
        return Ok(());
    }
    let ParquetType::GroupType {
        field_info,
        fields: pq_children,
        ..
    } = pq_type
    else {
        return Err(Error::io(
            "Parquet ARROW:schema Struct field requires a matching Parquet group",
        ));
    };
    if !scope.consumed_repetition && field_info.repetition == Repetition::Repeated {
        return Err(Error::io(
            "Parquet ARROW:schema Struct field cannot map to a repeated Parquet group",
        ));
    }
    if arrow_field.is_nullable != (field_info.repetition == Repetition::Optional) {
        return Err(Error::io(format!(
            "Parquet ARROW:schema Struct field '{}' nullability ({}) does not match Parquet repetition ({:?})",
            arrow_field.name, arrow_field.is_nullable, field_info.repetition
        )));
    }
    if pq_children.len() != fields.len() {
        return Err(Error::io(format!(
            "Parquet ARROW:schema Struct field '{}' child count ({}) does not match Parquet group ({})",
            arrow_field.name,
            fields.len(),
            pq_children.len()
        )));
    }
    let next_scope = ArrowCompatScope {
        depth: scope.depth + 1,
        in_struct: true,
        list_state: scope.list_state,
        any_nullable_ancestor: scope.any_nullable_ancestor
            || arrow_field.is_nullable
            || field_info.repetition == Repetition::Optional,
        consumed_repetition: false,
    };
    for (af, pf) in fields.iter().zip(pq_children.iter()) {
        validate_arrow_parquet_compat(af, pf, next_scope, ctx)?;
    }
    Ok(())
}

fn validate_arrow_parquet_compat(
    arrow_field: &ArrowField,
    pq_type: &ParquetType,
    scope: ArrowCompatScope,
    ctx: &mut ArrowCompatCtx<'_>,
) -> Result<()> {
    if scope.depth > MAX_PARQUET_SCHEMA_DEPTH {
        return Err(Error::io(format!(
            "Parquet ARROW:schema nesting depth exceeds maximum allowed limit of {MAX_PARQUET_SCHEMA_DEPTH}"
        )));
    }
    match &arrow_field.dtype {
        ArrowDataType::Struct(fields) => {
            validate_arrow_struct_compat(arrow_field, fields, pq_type, scope, ctx)
        }
        ArrowDataType::LargeList(inner) => {
            let pq_rep = pq_type.get_field_info().repetition;
            if arrow_field.is_nullable != (pq_rep == Repetition::Optional) {
                return Err(Error::io(format!(
                    "Parquet ARROW:schema LargeList field '{}' nullability ({}) does not match Parquet repetition ({pq_rep:?})",
                    arrow_field.name, arrow_field.is_nullable
                )));
            }
            let (elem_pq, elem_consumed_rep) = unwrap_parquet_list_element(pq_type, inner.dtype())?;
            let next_scope = ArrowCompatScope {
                depth: scope.depth + 1,
                in_struct: scope.in_struct,
                list_state: FixedSizeListState::Variable,
                any_nullable_ancestor: true,
                consumed_repetition: elem_consumed_rep,
            };
            validate_arrow_parquet_compat(inner, elem_pq, next_scope, ctx)
        }
        ArrowDataType::FixedSizeList(inner, width) => {
            let width_u64 = u64::try_from(*width)
                .map_err(|_err| Error::io("Parquet ARROW:schema FixedSizeList width overflow"))?;
            if width_u64 == 0 {
                return Err(Error::io(
                    "Invalid Parquet ARROW:schema FixedSizeList: width must be positive",
                ));
            }
            let pq_rep = pq_type.get_field_info().repetition;
            if arrow_field.is_nullable != (pq_rep == Repetition::Optional) {
                return Err(Error::io(format!(
                    "Parquet ARROW:schema FixedSizeList field '{}' nullability ({}) does not match Parquet repetition ({pq_rep:?})",
                    arrow_field.name, arrow_field.is_nullable
                )));
            }
            let (elem_pq, elem_consumed_rep) = unwrap_parquet_list_element(pq_type, inner.dtype())?;
            let next_list_state = match scope.list_state {
                FixedSizeListState::None => FixedSizeListState::Fixed {
                    width: width_u64,
                    depth: 1,
                },
                FixedSizeListState::Fixed {
                    width: outer_width,
                    depth: outer_depth,
                } => FixedSizeListState::Fixed {
                    width: outer_width.checked_mul(width_u64).ok_or_else(|| {
                        Error::io("Parquet ARROW:schema FixedSizeList width overflow")
                    })?,
                    depth: outer_depth + 1,
                },
                FixedSizeListState::Variable => FixedSizeListState::Variable,
            };
            let pq_is_nullable = pq_rep == Repetition::Optional;
            let next_scope = ArrowCompatScope {
                depth: scope.depth + 1,
                in_struct: scope.in_struct,
                list_state: next_list_state,
                any_nullable_ancestor: scope.any_nullable_ancestor
                    || arrow_field.is_nullable
                    || pq_is_nullable,
                consumed_repetition: elem_consumed_rep,
            };
            validate_arrow_parquet_compat(inner, elem_pq, next_scope, ctx)
        }
        _ => {
            let ParquetType::PrimitiveType(pq_prim) = pq_type else {
                return Err(Error::io(
                    "Parquet ARROW:schema primitive field requires a Parquet primitive leaf column",
                ));
            };
            if !scope.consumed_repetition && pq_prim.field_info.repetition == Repetition::Repeated {
                return Err(Error::io(
                    "Parquet ARROW:schema non-list field cannot map to a repeated Parquet primitive",
                ));
            }
            apply_arrow_leaf_constraints(arrow_field, pq_prim, scope, ctx)
        }
    }
}

fn parquet_type_leaf_count(ty: &ParquetType) -> usize {
    match ty {
        ParquetType::PrimitiveType(_) => 1,
        ParquetType::GroupType { fields, .. } => fields.iter().fold(0usize, |acc, f| {
            acc.saturating_add(parquet_type_leaf_count(f))
        }),
    }
}

fn arrow_field_parquet_leaves(field: &ArrowField) -> usize {
    let is_empty_struct = field
        .metadata
        .as_deref()
        .is_some_and(|md| md.contains_key(PARQUET_EMPTY_STRUCT))
        && matches!(&field.dtype, ArrowDataType::Struct(fs) if fs.is_empty());
    if is_empty_struct {
        return 1;
    }
    match &field.dtype {
        ArrowDataType::List(inner)
        | ArrowDataType::LargeList(inner)
        | ArrowDataType::FixedSizeList(inner, _)
        | ArrowDataType::Map(inner, _) => arrow_field_parquet_leaves(inner),
        ArrowDataType::Struct(fields) => fields.iter().fold(0usize, |acc, f| {
            acc.saturating_add(arrow_field_parquet_leaves(f))
        }),
        _ => 1,
    }
}

fn arrow_dtype_estimated_bytes_per_row(dtype: &ArrowDataType) -> u64 {
    match dtype {
        ArrowDataType::Null
        | ArrowDataType::Boolean
        | ArrowDataType::Int8
        | ArrowDataType::UInt8 => 1,
        ArrowDataType::Int16 | ArrowDataType::UInt16 => 2,
        ArrowDataType::Int32
        | ArrowDataType::UInt32
        | ArrowDataType::Float32
        | ArrowDataType::Date32 => 4,
        ArrowDataType::Int128
        | ArrowDataType::Decimal(_, _)
        | ArrowDataType::Decimal32(_, _)
        | ArrowDataType::Decimal64(_, _)
        | ArrowDataType::Utf8View
        | ArrowDataType::BinaryView => 16,
        ArrowDataType::FixedSizeBinary(len) => {
            16u64.saturating_add(u64::try_from(*len).unwrap_or(u64::MAX))
        }
        ArrowDataType::FixedSizeList(child, len) => {
            arrow_dtype_estimated_bytes_per_row(child.dtype())
                .max(1)
                .saturating_mul(u64::try_from(*len).unwrap_or(u64::MAX))
        }
        ArrowDataType::Struct(fields) => fields
            .iter()
            .fold(0u64, |acc, f| {
                acc.saturating_add(arrow_dtype_estimated_bytes_per_row(f.dtype()))
            })
            .max(1),
        _ => 8,
    }
}

fn arrow_fsl_element_width_product(dtype: &ArrowDataType) -> Result<u64> {
    match dtype {
        ArrowDataType::FixedSizeList(child, len) => {
            let width = u64::try_from(*len)
                .map_err(|_err| Error::io("Parquet FixedSizeList width overflow"))?;
            let inner = arrow_fsl_element_width_product(child.dtype())?;
            width
                .checked_mul(inner)
                .ok_or_else(|| Error::io("Parquet FixedSizeList nested width overflow"))
        }
        ArrowDataType::Struct(fields) => {
            let mut sum = 0u64;
            for f in fields {
                sum = sum
                    .checked_add(arrow_fsl_element_width_product(f.dtype())?)
                    .ok_or_else(|| Error::io("Parquet FixedSizeList nested width overflow"))?;
            }
            Ok(sum.max(1))
        }
        _ => Ok(1),
    }
}

fn validate_fixed_size_list_schema_budget(
    dtype: &ArrowDataType,
    max_bytes: u64,
    depth: usize,
) -> Result<()> {
    if depth > MAX_PARQUET_SCHEMA_DEPTH + 1 {
        return Err(Error::io(format!(
            "Parquet schema nesting depth exceeds maximum allowed limit of {MAX_PARQUET_SCHEMA_DEPTH}"
        )));
    }
    let max_rows_u64 = u64::try_from(MAX_PARQUET_ROWS).unwrap_or(u64::MAX);
    match dtype {
        ArrowDataType::FixedSizeList(child, len) => {
            let width = u64::try_from(*len)
                .map_err(|_err| Error::io("Parquet FixedSizeList width overflow"))?;
            if width == 0 {
                return Err(Error::io(
                    "Invalid Parquet FixedSizeList: width must be positive",
                ));
            }
            let slot_elems = arrow_fsl_element_width_product(dtype)?;
            let slot_bytes = arrow_dtype_estimated_bytes_per_row(dtype);
            if width > max_rows_u64 || slot_elems > max_rows_u64 || slot_bytes > max_bytes {
                return Err(Error::io(format!(
                    "Parquet FixedSizeList slot expansion ({slot_elems} elements, {slot_bytes} bytes) exceeds maximum allowed limit"
                )));
            }
            validate_fixed_size_list_schema_budget(child.dtype(), max_bytes, depth + 1)
        }
        ArrowDataType::List(child)
        | ArrowDataType::LargeList(child)
        | ArrowDataType::Map(child, _) => {
            validate_fixed_size_list_schema_budget(child.dtype(), max_bytes, depth + 1)
        }
        ArrowDataType::Struct(fields) => {
            for f in fields {
                validate_fixed_size_list_schema_budget(f.dtype(), max_bytes, depth + 1)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_parquet_arrow_schema_entry(
    encoded: &str,
    parquet_roots_by_name: &HashMap<&str, (&ParquetType, usize, usize)>,
    leaf_columns: &[ColumnDescriptor],
    num_row_groups: usize,
    row_count: u64,
    max_bytes: u64,
    max_kv_bytes: usize,
) -> Result<Vec<ParquetLeafConstraint>> {
    let bytes = decode_base64_standard(encoded, max_kv_bytes)?;
    let Some(prefix) = bytes.get(..4) else {
        return Err(Error::io(
            "Invalid Parquet ARROW:schema metadata: payload shorter than 4 bytes",
        ));
    };
    let slice = if prefix == [0xFF; 4] {
        bytes.get(8..).ok_or_else(|| {
            Error::io(
                "Invalid Parquet ARROW:schema metadata: continuation header shorter than 8 bytes",
            )
        })?
    } else {
        bytes.as_slice()
    };
    let max_fb_string_bytes = u64::try_from(max_kv_bytes).unwrap_or(u64::MAX);
    prevalidate_arrow_schema_flatbuffer(slice, max_fb_string_bytes)?;

    let mut single_meta = BTreeMap::from([(
        PlSmallStr::from_static(ARROW_SCHEMA_META_KEY),
        PlSmallStr::from_str(encoded),
    )]);
    let arrow_schema: ArrowSchema = read_schema_from_metadata(&mut single_meta)
        .map_err(|error| Error::io(format!("Invalid Parquet ARROW:schema metadata: {error}")))?
        .ok_or_else(|| Error::io("Invalid Parquet ARROW:schema metadata: missing schema"))?;
    if arrow_schema.len() > MAX_PARQUET_COLUMNS {
        return Err(Error::io(format!(
            "Parquet ARROW:schema column count ({}) exceeds maximum allowed limit of {MAX_PARQUET_COLUMNS}",
            arrow_schema.len()
        )));
    }
    let rg_cols = num_row_groups.saturating_mul(arrow_schema.len());
    if rg_cols > MAX_PARQUET_PAGES {
        return Err(Error::io(format!(
            "Parquet ARROW:schema row_groups × columns ({rg_cols}) exceeds maximum allowed limit of {MAX_PARQUET_PAGES}"
        )));
    }
    let mut constraints = vec![ParquetLeafConstraint::default(); leaf_columns.len()];
    let mut enum_budget = EnumMetadataBudget {
        total_categories: 0,
        total_estimated_bytes: 0,
        max_bytes,
    };
    let mut est_bytes_per_row = 0u64;
    let mut ghost_columns = 0usize;
    for (name, field) in arrow_schema.iter() {
        validate_parquet_arrow_field(field, 0, &mut enum_budget)?;
        validate_fixed_size_list_schema_budget(field.dtype(), max_bytes, 0)?;
        let mut field_row_bytes = arrow_dtype_estimated_bytes_per_row(field.dtype());
        if let Some(&(pq_type, start_leaf, parquet_leaves)) =
            parquet_roots_by_name.get(name.as_str())
        {
            let expected_leaves = arrow_field_parquet_leaves(field);
            if expected_leaves != parquet_leaves {
                return Err(Error::io(format!(
                    "Parquet ARROW:schema field '{name}' leaf count ({expected_leaves}) does not match Parquet schema ({parquet_leaves})"
                )));
            }
            let mut ctx = ArrowCompatCtx {
                leaf_columns,
                leaf_cursor: start_leaf,
                constraints: &mut constraints,
            };
            validate_arrow_parquet_compat(field, pq_type, ArrowCompatScope::default(), &mut ctx)?;
            if ctx.leaf_cursor != start_leaf.saturating_add(parquet_leaves) {
                return Err(Error::io(format!(
                    "Parquet ARROW:schema field '{name}' structural leaf mapping mismatch"
                )));
            }
        } else {
            ghost_columns = ghost_columns.saturating_add(1);
            field_row_bytes = field_row_bytes.max(8);
        }
        est_bytes_per_row = est_bytes_per_row.saturating_add(field_row_bytes);
    }
    let rg_col_overhead = u64::try_from(rg_cols)
        .unwrap_or(u64::MAX)
        .saturating_mul(PARQUET_RG_COL_OVERHEAD_BYTES);
    let ghost_rg_overhead = u64::try_from(num_row_groups.saturating_mul(ghost_columns))
        .unwrap_or(u64::MAX)
        .saturating_mul(PARQUET_RG_COL_OVERHEAD_BYTES);
    if ghost_rg_overhead > max_bytes {
        return Err(Error::io(format!(
            "Parquet ARROW:schema ghost column overhead ({ghost_rg_overhead} bytes) exceeds maximum allowed budget of {max_bytes} bytes"
        )));
    }
    let est_total = est_bytes_per_row
        .saturating_mul(row_count)
        .saturating_add(rg_col_overhead)
        .saturating_add(enum_budget.total_estimated_bytes);
    if est_total > max_bytes {
        return Err(Error::io(format!(
            "Parquet ARROW:schema estimated decoded size ({est_total} bytes) exceeds maximum allowed budget of {max_bytes} bytes"
        )));
    }
    Ok(constraints)
}

fn validate_parquet_arrow_schema_metadata(
    metadata: &FileMetadata,
    row_count: u64,
    max_bytes: u64,
    max_kv_bytes: usize,
) -> Result<Vec<ParquetLeafConstraint>> {
    let leaf_columns = metadata.schema_descr.columns();
    let num_row_groups = metadata.row_groups.len();
    let mut merged = vec![ParquetLeafConstraint::default(); leaf_columns.len()];
    let mut cursor = 0usize;
    mark_parquet_struct_leaves(
        metadata.schema().fields(),
        leaf_columns,
        &mut cursor,
        false,
        &mut merged,
    );

    let Some(kv_list) = metadata.key_value_metadata() else {
        return Ok(merged);
    };
    let mut parquet_roots_by_name: Option<HashMap<&str, (&ParquetType, usize, usize)>> = None;
    let mut active_arrow_constraints: Option<Vec<ParquetLeafConstraint>> = None;
    for kv in kv_list {
        if kv.key == ARROW_SCHEMA_META_KEY
            && let Some(encoded) = kv.value.as_deref()
        {
            let roots_map = parquet_roots_by_name.get_or_insert_with(|| {
                let mut map = HashMap::new();
                let mut leaf_off = 0usize;
                for f in metadata.schema().fields() {
                    let count = parquet_type_leaf_count(f);
                    let _ = map.insert(f.name(), (f, leaf_off, count));
                    leaf_off = leaf_off.saturating_add(count);
                }
                map
            });
            let entry_constraints = validate_parquet_arrow_schema_entry(
                encoded,
                roots_map,
                leaf_columns,
                num_row_groups,
                row_count,
                max_bytes,
                max_kv_bytes,
            )?;
            // `BTreeMap::from_iter` in `polars-parquet` keeps the last `ARROW:schema` entry.
            active_arrow_constraints = Some(entry_constraints);
        }
    }
    if let Some(arrow_constraints) = active_arrow_constraints {
        for (dst, src) in merged.iter_mut().zip(arrow_constraints.iter()) {
            dst.polars_cat_max_dict_values = src.polars_cat_max_dict_values;
            dst.non_polars_dict_max_values = src.non_polars_dict_max_values;
            dst.require_exact_rg_rows |= src.require_exact_rg_rows;
            dst.fixed_size_list = src.fixed_size_list;
            dst.min_bytes_per_row = dst.min_bytes_per_row.max(src.min_bytes_per_row);
            dst.is_decimal |= src.is_decimal;
        }
    }
    Ok(merged)
}

fn validate_leaf_page_constraints(
    constraint: ParquetLeafConstraint,
    rg_rows_u64: u64,
    col_num_values: u64,
    col_data_page_num_values: u64,
    first_page_dict_num_values: Option<u64>,
    all_data_pages_dict_encoded: bool,
) -> Result<()> {
    if let Some(max_dict_vals) = constraint.polars_cat_max_dict_values {
        let Some(dict_vals) = first_page_dict_num_values else {
            return Err(Error::io(
                "Invalid Parquet Polars categorical/enum column: missing required leading DICTIONARY_PAGE",
            ));
        };
        if dict_vals > max_dict_vals {
            return Err(Error::io(format!(
                "Invalid Parquet Polars categorical/enum dictionary size ({dict_vals}) exceeds key type limit ({max_dict_vals})"
            )));
        }
        if !all_data_pages_dict_encoded {
            return Err(Error::io(
                "Invalid Parquet Polars categorical/enum column: all data pages must be dictionary-encoded",
            ));
        }
    }
    if let Some(max_vals) = constraint.non_polars_dict_max_values {
        if let Some(dict_vals) = first_page_dict_num_values
            && all_data_pages_dict_encoded
        {
            if dict_vals > max_vals {
                return Err(Error::io(format!(
                    "Parquet dictionary page size ({dict_vals}) exceeds narrow dictionary key capacity ({max_vals})"
                )));
            }
        } else if col_num_values > max_vals || col_data_page_num_values > max_vals {
            return Err(Error::io(format!(
                "Parquet dictionary column value count exceeds narrow dictionary key capacity ({max_vals})"
            )));
        }
    }
    if constraint.require_exact_rg_rows
        && (col_data_page_num_values != rg_rows_u64 || col_num_values != rg_rows_u64)
    {
        return Err(Error::io(format!(
            "Invalid Parquet Struct column: leaf value count (metadata={col_num_values}, pages={col_data_page_num_values}) does not match row group row count ({rg_rows_u64})"
        )));
    }
    if let Some(fsl) = constraint.fixed_size_list {
        let expected_full = rg_rows_u64
            .checked_mul(fsl.width)
            .ok_or_else(|| Error::io("Parquet FixedSizeList value count overflow"))?;
        if fsl.any_nullable_ancestor {
            if col_data_page_num_values < rg_rows_u64 || col_data_page_num_values > expected_full {
                return Err(Error::io(format!(
                    "Invalid Parquet FixedSizeList column: value count ({col_data_page_num_values}) is out of bounds for row count ({rg_rows_u64}) and width ({})",
                    fsl.width
                )));
            }
            if fsl.single_level
                && fsl.width > 1
                && !(col_data_page_num_values - rg_rows_u64).is_multiple_of(fsl.width - 1)
            {
                return Err(Error::io(format!(
                    "Invalid Parquet FixedSizeList column: value count ({col_data_page_num_values}) is incompatible with row count ({rg_rows_u64}) and width ({})",
                    fsl.width
                )));
            }
        } else if col_data_page_num_values != expected_full || col_num_values != expected_full {
            return Err(Error::io(format!(
                "Invalid Parquet FixedSizeList column: value count ({col_data_page_num_values}) does not match row_count * width ({expected_full})"
            )));
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum NestedStepKind {
    Primitive,
    List,
    FixedSizeList { width: u64 },
    Struct { group_id: usize },
}

impl NestedStepKind {
    const fn is_repeated(self) -> bool {
        matches!(self, Self::List | Self::FixedSizeList { .. })
    }

    const fn is_required(self) -> bool {
        matches!(self, Self::Struct { .. })
    }

    const fn invalid_num_values(self) -> u64 {
        match self {
            Self::Primitive | Self::Struct { .. } => 1,
            Self::List => 0,
            Self::FixedSizeList { width } => width,
        }
    }
}

#[derive(Clone, Copy)]
struct NestedStep {
    is_nullable: bool,
    kind: NestedStepKind,
}

#[derive(Default)]
struct NestedSchemaPlan {
    leaf_steps: Vec<Vec<NestedStep>>,
    num_struct_groups: usize,
}

fn is_arrow_primitive_top_level(field: &ArrowField) -> bool {
    let is_empty_struct = field
        .metadata
        .as_deref()
        .is_some_and(|md| md.contains_key(PARQUET_EMPTY_STRUCT))
        && matches!(&field.dtype, ArrowDataType::Struct(fs) if fs.is_empty());
    if is_empty_struct {
        return false;
    }
    // Match `polars-parquet`'s `deserialize::is_primitive`, which routes top-level `Dictionary`
    // columns through the flat page decoder rather than `nested::columns_to_iter_recursive`.
    matches!(&field.dtype, ArrowDataType::Dictionary(_, _, _)) || !field.dtype.is_nested()
}

fn collect_nested_steps_for_field(
    field: &ArrowField,
    current_path: &mut Vec<NestedStep>,
    leaf_cursor: &mut usize,
    plan: &mut NestedSchemaPlan,
) -> Result<()> {
    let is_empty_struct = field
        .metadata
        .as_deref()
        .is_some_and(|md| md.contains_key(PARQUET_EMPTY_STRUCT))
        && matches!(&field.dtype, ArrowDataType::Struct(fs) if fs.is_empty());
    if !field.dtype.is_nested() || is_empty_struct {
        current_path.push(NestedStep {
            is_nullable: field.is_nullable,
            kind: NestedStepKind::Primitive,
        });
        if let Some(slot) = plan.leaf_steps.get_mut(*leaf_cursor) {
            slot.clone_from(current_path);
        }
        *leaf_cursor = leaf_cursor.saturating_add(1);
        let _ = current_path.pop();
        return Ok(());
    }
    match &field.dtype {
        ArrowDataType::List(inner)
        | ArrowDataType::LargeList(inner)
        | ArrowDataType::Map(inner, _) => {
            current_path.push(NestedStep {
                is_nullable: field.is_nullable,
                kind: NestedStepKind::List,
            });
            collect_nested_steps_for_field(inner, current_path, leaf_cursor, plan)?;
            let _ = current_path.pop();
        }
        ArrowDataType::FixedSizeList(inner, width) => {
            let width_u64 = u64::try_from(*width)
                .map_err(|_err| Error::io("Parquet FixedSizeList width overflow"))?;
            current_path.push(NestedStep {
                is_nullable: field.is_nullable,
                kind: NestedStepKind::FixedSizeList { width: width_u64 },
            });
            collect_nested_steps_for_field(inner, current_path, leaf_cursor, plan)?;
            let _ = current_path.pop();
        }
        ArrowDataType::Struct(fields) => {
            let group_id = plan.num_struct_groups;
            plan.num_struct_groups = plan.num_struct_groups.saturating_add(1);
            current_path.push(NestedStep {
                is_nullable: field.is_nullable,
                kind: NestedStepKind::Struct { group_id },
            });
            for child in fields {
                collect_nested_steps_for_field(child, current_path, leaf_cursor, plan)?;
            }
            let _ = current_path.pop();
        }
        _ => {
            current_path.push(NestedStep {
                is_nullable: field.is_nullable,
                kind: NestedStepKind::Primitive,
            });
            if let Some(slot) = plan.leaf_steps.get_mut(*leaf_cursor) {
                slot.clone_from(current_path);
            }
            *leaf_cursor = leaf_cursor.saturating_add(1);
            let _ = current_path.pop();
        }
    }
    Ok(())
}

fn build_nested_schema_plan(
    metadata: &FileMetadata,
    arrow_schema: &ArrowSchema,
) -> Result<NestedSchemaPlan> {
    let leaf_count = metadata.schema_descr.columns().len();
    let mut plan = NestedSchemaPlan {
        leaf_steps: vec![Vec::new(); leaf_count],
        num_struct_groups: 0,
    };
    let mut parquet_roots_by_name: HashMap<&str, (usize, usize)> = HashMap::new();
    let mut leaf_off = 0usize;
    for f in metadata.schema().fields() {
        let count = parquet_type_leaf_count(f);
        let _ = parquet_roots_by_name.insert(f.name(), (leaf_off, count));
        leaf_off = leaf_off.saturating_add(count);
    }

    let mut path_scratch = Vec::new();
    for (name, field) in arrow_schema.iter() {
        let Some(&(start_leaf, parquet_leaves)) = parquet_roots_by_name.get(name.as_str()) else {
            continue;
        };
        if is_arrow_primitive_top_level(field) {
            continue;
        }
        let expected_leaves = arrow_field_parquet_leaves(field);
        if expected_leaves != parquet_leaves {
            return Err(Error::io(format!(
                "Parquet schema field '{name}' leaf count ({expected_leaves}) does not match Parquet schema ({parquet_leaves})"
            )));
        }
        path_scratch.clear();
        let mut cursor = start_leaf;
        collect_nested_steps_for_field(field, &mut path_scratch, &mut cursor, &mut plan)?;
    }
    for (col_idx, steps) in plan.leaf_steps.iter().enumerate() {
        if steps.is_empty() {
            continue;
        }
        let Some(col_descr) = metadata.schema_descr.columns().get(col_idx) else {
            continue;
        };
        let mut max_def = 0u16;
        let mut max_rep = 0u16;
        for step in steps {
            max_def = max_def
                .saturating_add(u16::from(step.is_nullable) + u16::from(step.kind.is_repeated()));
            max_rep = max_rep.saturating_add(u16::from(step.kind.is_repeated()));
        }
        let pq_max_def = u16::try_from(col_descr.descriptor.max_def_level).unwrap_or(u16::MAX);
        let pq_max_rep = u16::try_from(col_descr.descriptor.max_rep_level).unwrap_or(u16::MAX);
        let leaf_is_optional =
            col_descr.descriptor.primitive_type.field_info.repetition == Repetition::Optional;
        let arrow_leaf_nullable = steps.last().is_some_and(|s| s.is_nullable);
        if max_def != pq_max_def || max_rep != pq_max_rep || arrow_leaf_nullable != leaf_is_optional
        {
            return Err(Error::io(format!(
                "Parquet nested schema level mismatch: Arrow plan (max_def={max_def}, max_rep={max_rep}, leaf_nullable={arrow_leaf_nullable}) does not match Parquet descriptor (max_def={pq_max_def}, max_rep={pq_max_rep}, leaf_optional={leaf_is_optional})"
            )));
        }
    }
    Ok(plan)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StructGroupObs {
    len: u64,
    has_nulls: bool,
    validity_hash: u64,
    ancestor_hash: u64,
}

const VALIDITY_HASH_BASE: u64 = 0x9e37_79b9_7f4a_7c15;

/// Updates a polynomial rolling hash with `count` identical tokens in O(log count) time.
const fn hash_token_run(hash: u64, count: u64, token: u64) -> u64 {
    let mut base_pow = VALIDITY_HASH_BASE;
    let mut geom_step = 1u64;
    let mut total_pow = 1u64;
    let mut total_geom = 0u64;
    let mut rem = count;
    while rem > 0 {
        if (rem & 1) == 1 {
            total_geom = total_geom.wrapping_mul(base_pow).wrapping_add(geom_step);
            total_pow = total_pow.wrapping_mul(base_pow);
        }
        geom_step = geom_step.wrapping_mul(base_pow.wrapping_add(1));
        base_pow = base_pow.wrapping_mul(base_pow);
        rem >>= 1;
    }
    hash.wrapping_mul(total_pow)
        .wrapping_add(token.wrapping_mul(total_geom))
}

#[derive(Clone, Copy)]
struct NestedPageLeafStats {
    valid_leaf_entries: usize,
    invalid_leaf_entries: u64,
}

const fn is_unspecialized_encoding(encoding: i32) -> bool {
    matches!(
        encoding,
        ENCODING_DELTA_BINARY_PACKED
            | ENCODING_BYTE_STREAM_SPLIT
            | ENCODING_DELTA_LENGTH_BYTE_ARRAY
            | ENCODING_DELTA_BYTE_ARRAY
    )
}

#[derive(Clone, Copy)]
enum RequiredLeafValidityState {
    OptionalLeaf,
    RequiredUnseen,
    RequiredOnlyValidityExtending,
    RequiredOnlyNonExtending,
}

struct NestedLeafTracker<'a> {
    steps: &'a [NestedStep],
    def_levels: Vec<u16>,
    rep_levels: Vec<u16>,
    counts: Vec<u64>,
    level_hash: Vec<u64>,
    struct_validity_hash: Vec<u64>,
    struct_has_nulls: Vec<bool>,
    seen_any_entry: bool,
    max_rep_level: i16,
    required_leaf_validity: RequiredLeafValidityState,
}

impl<'a> NestedLeafTracker<'a> {
    fn new(steps: &'a [NestedStep], max_rep_level: i16, leaf_is_optional: bool) -> Self {
        let depth = steps.len();
        let mut def_levels = Vec::with_capacity(depth + 1);
        let mut rep_levels = Vec::with_capacity(depth + 1);
        def_levels.push(0u16);
        rep_levels.push(0u16);
        for step in steps {
            let def_delta = u16::from(step.is_nullable) + u16::from(step.kind.is_repeated());
            let rep_delta = u16::from(step.kind.is_repeated());
            let prev_def = def_levels.last().copied().unwrap_or(0);
            let prev_rep = rep_levels.last().copied().unwrap_or(0);
            def_levels.push(prev_def.saturating_add(def_delta));
            rep_levels.push(prev_rep.saturating_add(rep_delta));
        }
        Self {
            steps,
            def_levels,
            rep_levels,
            counts: vec![0u64; depth],
            level_hash: vec![0u64; depth],
            struct_validity_hash: vec![0u64; depth],
            struct_has_nulls: vec![false; depth],
            seen_any_entry: false,
            max_rep_level,
            required_leaf_validity: if leaf_is_optional {
                RequiredLeafValidityState::OptionalLeaf
            } else {
                RequiredLeafValidityState::RequiredUnseen
            },
        }
    }

    fn record_page_encoding(&mut self, encoding: i32, stats: NestedPageLeafStats) -> Result<()> {
        if matches!(
            self.required_leaf_validity,
            RequiredLeafValidityState::OptionalLeaf
        ) {
            return Ok(());
        }
        let total_leaf_entries = u64::try_from(stats.valid_leaf_entries)
            .unwrap_or(u64::MAX)
            .saturating_add(stats.invalid_leaf_entries);
        if total_leaf_entries == 0 {
            return Ok(());
        }
        // In `polars-parquet`, `State::new_nested` derives `is_optional` solely from the leaf's
        // Parquet `Repetition::Optional`, and `unspecialized_decode` skips extending `validity` on
        // `(None, None)` pages when `!is_optional` while unconditionally extending `validity` on
        // `(None, Some(page_validity))` pages (e.g. from null OPTIONAL Struct/FixedSizeList
        // ancestors). Across multiple pages in the same column chunk, mixing pages that extend
        // `validity` with pages that do not causes a `validity.len() != values.len()` panic.
        let extends_validity =
            is_unspecialized_encoding(encoding) && stats.invalid_leaf_entries > 0;
        match (self.required_leaf_validity, extends_validity) {
            (RequiredLeafValidityState::RequiredUnseen, true) => {
                self.required_leaf_validity =
                    RequiredLeafValidityState::RequiredOnlyValidityExtending;
            }
            (RequiredLeafValidityState::RequiredUnseen, false) => {
                self.required_leaf_validity = RequiredLeafValidityState::RequiredOnlyNonExtending;
            }
            (RequiredLeafValidityState::RequiredOnlyValidityExtending, false)
            | (RequiredLeafValidityState::RequiredOnlyNonExtending, true) => {
                return Err(Error::io(
                    "Unsupported multi-page nested Parquet column with REQUIRED leaf mixing unspecialized null-ancestor pages and non-validity-extending pages",
                ));
            }
            _ => {}
        }
        Ok(())
    }

    fn check_fsl_slot_boundary(&self, depth: usize) -> Result<()> {
        let Some(step) = self.steps.get(depth) else {
            return Ok(());
        };
        if let NestedStepKind::FixedSizeList { width } = step.kind {
            let cur_slots = self.counts.get(depth).copied().unwrap_or(0);
            let cur_child = self.counts.get(depth + 1).copied().unwrap_or(0);
            let expected_child = cur_slots
                .checked_mul(width)
                .ok_or_else(|| Error::io("Parquet FixedSizeList element count overflow"))?;
            if cur_child != expected_child {
                return Err(Error::io(format!(
                    "Invalid Parquet FixedSizeList column: slot child count ({cur_child}) does not match slots * width ({expected_child})"
                )));
            }
        }
        Ok(())
    }

    fn record_level_event(&mut self, depth: usize, count: u64, is_valid: bool) {
        if count == 0 {
            return;
        }
        let Some(step) = self.steps.get(depth).copied() else {
            return;
        };
        let token = match step.kind {
            NestedStepKind::List => {
                let child_count = self.counts.get(depth + 1).copied().unwrap_or(0);
                child_count
                    .wrapping_mul(2)
                    .wrapping_add(u64::from(is_valid))
                    .wrapping_add(1)
            }
            NestedStepKind::FixedSizeList { .. }
            | NestedStepKind::Struct { .. }
            | NestedStepKind::Primitive => {
                if is_valid {
                    2u64
                } else {
                    1u64
                }
            }
        };
        if let Some(h) = self.level_hash.get_mut(depth) {
            *h = hash_token_run(*h, count, token);
        }
        if matches!(step.kind, NestedStepKind::Struct { .. }) && step.is_nullable {
            if !is_valid && let Some(flag) = self.struct_has_nulls.get_mut(depth) {
                *flag = true;
            }
            if let Some(h) = self.struct_validity_hash.get_mut(depth) {
                *h = hash_token_run(*h, count, token);
            }
        }
    }

    fn handle_invalid_nested_at_depth(
        &mut self,
        depth: usize,
        col_phys_bytes: u64,
        max_bytes: u64,
        total_expanded_decoded_bytes: &mut u64,
    ) -> Result<u64> {
        let max_depth = self.steps.len();
        self.check_fsl_slot_boundary(depth)?;
        self.record_level_event(depth, 1, false);
        if let Some(c) = self.counts.get_mut(depth) {
            *c = c
                .checked_add(1)
                .ok_or_else(|| Error::io("Parquet nested element count overflow"))?;
        }

        let mut num_elements = 1u64;
        for embed_depth in depth..max_depth {
            if embed_depth > depth {
                self.check_fsl_slot_boundary(embed_depth)?;
                self.record_level_event(embed_depth, num_elements, false);
                if let Some(c) = self.counts.get_mut(embed_depth) {
                    *c = c
                        .checked_add(num_elements)
                        .ok_or_else(|| Error::io("Parquet nested element count overflow"))?;
                }
            }
            let embed_num_values = self
                .steps
                .get(embed_depth)
                .map_or(0, |s| s.kind.invalid_num_values());
            num_elements = num_elements
                .checked_mul(embed_num_values)
                .ok_or_else(|| Error::io("Parquet nested null expansion element count overflow"))?;
            if num_elements > max_bytes {
                return Err(Error::io(
                    "Parquet nested null expansion exceeds maximum allowed memory budget",
                ));
            }
            if embed_num_values == 0 {
                break;
            }
        }

        if num_elements > 0 {
            let expanded_bytes = num_elements.saturating_mul(col_phys_bytes.max(1));
            *total_expanded_decoded_bytes =
                total_expanded_decoded_bytes.saturating_add(expanded_bytes);
            if *total_expanded_decoded_bytes > max_bytes {
                return Err(Error::io(format!(
                    "Parquet nested decoded expansion ({total_expanded_decoded_bytes} bytes) exceeds maximum allowed budget of {max_bytes} bytes"
                )));
            }
        }
        Ok(num_elements)
    }

    fn process_page(
        &mut self,
        def_buf: &[u16],
        rep_buf: &[u16],
        col_phys_bytes: u64,
        max_bytes: u64,
        total_expanded_decoded_bytes: &mut u64,
    ) -> Result<NestedPageLeafStats> {
        let max_depth = self.steps.len();
        let mut valid_leaf_entries = 0usize;
        let mut invalid_leaf_entries = 0u64;
        for (&def, &rep) in def_buf.iter().zip(rep_buf.iter()) {
            if !self.seen_any_entry {
                if self.max_rep_level > 0 && rep != 0 {
                    return Err(Error::io(
                        "Invalid Parquet repetition levels: first level in row group must be 0",
                    ));
                }
                self.seen_any_entry = true;
            }
            let mut is_required = false;
            for depth in 0..max_depth {
                let rep_thresh = self.rep_levels.get(depth).copied().unwrap_or(0);
                let def_thresh = self.def_levels.get(depth).copied().unwrap_or(0);
                let Some(step) = self.steps.get(depth).copied() else {
                    break;
                };
                let is_defined_at_this_depth = rep <= rep_thresh && def >= def_thresh;
                let is_valid = !step.is_nullable || def > def_thresh;

                if is_defined_at_this_depth && !is_valid {
                    let invalid_emitted = self.handle_invalid_nested_at_depth(
                        depth,
                        col_phys_bytes,
                        max_bytes,
                        total_expanded_decoded_bytes,
                    )?;
                    invalid_leaf_entries = invalid_leaf_entries.saturating_add(invalid_emitted);
                    break;
                }

                if is_required || is_defined_at_this_depth {
                    self.check_fsl_slot_boundary(depth)?;
                    self.record_level_event(depth, 1, is_valid);
                    if let Some(c) = self.counts.get_mut(depth) {
                        *c = c
                            .checked_add(1)
                            .ok_or_else(|| Error::io("Parquet nested element count overflow"))?;
                    }
                    if depth + 1 == max_depth {
                        let leaf_is_valid = (def != def_thresh) || !step.is_nullable;
                        if leaf_is_valid {
                            valid_leaf_entries = valid_leaf_entries.saturating_add(1);
                        } else {
                            invalid_leaf_entries = invalid_leaf_entries.saturating_add(1);
                        }
                        *total_expanded_decoded_bytes =
                            total_expanded_decoded_bytes.saturating_add(col_phys_bytes.max(1));
                        if *total_expanded_decoded_bytes > max_bytes {
                            return Err(Error::io(format!(
                                "Parquet nested decoded expansion ({total_expanded_decoded_bytes} bytes) exceeds maximum allowed budget of {max_bytes} bytes"
                            )));
                        }
                    }
                }

                is_required = (is_required || is_defined_at_this_depth)
                    && step.kind.is_required()
                    && !is_valid;
            }
        }
        Ok(NestedPageLeafStats {
            valid_leaf_entries,
            invalid_leaf_entries,
        })
    }

    fn compute_ancestor_hash(&self, depth: usize) -> u64 {
        let mut h = 0u64;
        for d in 0..depth {
            let count = self.counts.get(d).copied().unwrap_or(0);
            let lh = self.level_hash.get(d).copied().unwrap_or(0);
            h = h.wrapping_mul(VALIDITY_HASH_BASE).wrapping_add(count);
            h = h.wrapping_mul(VALIDITY_HASH_BASE).wrapping_add(lh);
        }
        h
    }

    fn finalize_row_group(
        &self,
        rg_rows_u64: u64,
        struct_group_obs: &mut [Option<StructGroupObs>],
    ) -> Result<()> {
        let top_len = self.counts.first().copied().unwrap_or(0);
        if top_len != rg_rows_u64 {
            if matches!(
                self.steps.first().map(|s| s.kind),
                Some(NestedStepKind::Struct { .. })
            ) {
                return Err(Error::io(format!(
                    "Invalid Parquet Struct column: top-level struct length ({top_len}) does not match row group row count ({rg_rows_u64})"
                )));
            }
            return Err(Error::io(format!(
                "Invalid Parquet nested column: top-level length ({top_len}) does not match row group row count ({rg_rows_u64})"
            )));
        }
        for (depth, step) in self.steps.iter().enumerate() {
            match step.kind {
                NestedStepKind::FixedSizeList { .. } => {
                    self.check_fsl_slot_boundary(depth)?;
                }
                NestedStepKind::Struct { group_id } => {
                    let struct_len = self.counts.get(depth).copied().unwrap_or(0);
                    let child_len = self.counts.get(depth + 1).copied().unwrap_or(0);
                    if struct_len != child_len {
                        return Err(Error::io(format!(
                            "Invalid Parquet Struct column: child array length ({child_len}) does not match struct length ({struct_len})"
                        )));
                    }
                    let has_nulls = self.struct_has_nulls.get(depth).copied().unwrap_or(false);
                    let obs = StructGroupObs {
                        len: struct_len,
                        has_nulls,
                        validity_hash: if has_nulls {
                            self.struct_validity_hash.get(depth).copied().unwrap_or(0)
                        } else {
                            0
                        },
                        ancestor_hash: self.compute_ancestor_hash(depth),
                    };
                    if let Some(slot) = struct_group_obs.get_mut(group_id) {
                        if let Some(prev) = *slot {
                            if prev != obs {
                                return Err(Error::io(format!(
                                    "Invalid Parquet Struct column: sibling leaf lengths ({} vs {}), validities, or ancestor list boundaries do not match",
                                    prev.len, obs.len
                                )));
                            }
                        } else {
                            *slot = Some(obs);
                        }
                    }
                }
                NestedStepKind::Primitive | NestedStepKind::List => {}
            }
        }
        Ok(())
    }
}

fn read_rle_uleb128(data: &[u8]) -> Result<(u64, usize)> {
    let mut result = 0u64;
    let mut shift = 0u32;
    for (idx, &byte) in data.iter().enumerate() {
        if shift >= 64 || (shift == 63 && byte > 1) {
            return Err(Error::io(
                "Overflowing ULEB128 in Parquet Hybrid-RLE stream",
            ));
        }
        result |= u64::from(byte & 0x7f) << shift;
        if (byte & 0x80) == 0 {
            return Ok((result, idx + 1));
        }
        shift += 7;
    }
    Err(Error::io("Truncated ULEB128 in Parquet Hybrid-RLE stream"))
}

fn decode_hybrid_rle_stream<FRun>(
    data: &[u8],
    bit_width: u32,
    expected_values: usize,
    mut on_run: FRun,
) -> Result<()>
where
    FRun: FnMut(u32, usize) -> Result<()>,
{
    if bit_width > 32 {
        return Err(Error::io(format!(
            "Invalid Parquet Hybrid-RLE bit width ({bit_width}): must be <= 32"
        )));
    }
    if expected_values == 0 {
        return Ok(());
    }
    if bit_width == 0 {
        return on_run(0, expected_values);
    }
    let bw = usize::try_from(bit_width)
        .map_err(|_err| Error::io("Parquet Hybrid-RLE bit width overflow"))?;
    let rle_bytes = usize::try_from(bit_width.div_ceil(8))
        .map_err(|_err| Error::io("Parquet Hybrid-RLE byte width overflow"))?;
    let mask = if bit_width == 32 {
        u32::MAX
    } else {
        (1u32 << bit_width) - 1
    };

    let mut pos = 0usize;
    let mut remaining = expected_values;
    while remaining > 0 {
        let Some(rest) = data.get(pos..) else {
            return Err(Error::io("Truncated Parquet Hybrid-RLE stream"));
        };
        if rest.is_empty() {
            return Err(Error::io(
                "Truncated Parquet Hybrid-RLE stream: fewer values than expected",
            ));
        }
        let (indicator, consumed) = read_rle_uleb128(rest)?;
        pos = pos.saturating_add(consumed);

        if (indicator & 1) == 1 {
            let groups = usize::try_from(indicator >> 1)
                .map_err(|_err| Error::io("Overflowing Parquet bitpacked group count"))?;
            let req_bytes = groups
                .checked_mul(bw)
                .ok_or_else(|| Error::io("Overflowing Parquet bitpacked byte length"))?;
            let avail = data.len().saturating_sub(pos);
            let take_bytes = req_bytes.min(avail);
            let Some(packed) = data.get(pos..pos.saturating_add(take_bytes)) else {
                return Err(Error::io("Truncated Parquet bitpacked run"));
            };
            pos = pos.saturating_add(take_bytes);
            let avail_bits = take_bytes
                .checked_mul(8)
                .ok_or_else(|| Error::io("Overflowing Parquet bitpacked bit length"))?;
            let length = (avail_bits / bw).min(remaining);
            let mut bit_pos = 0usize;
            for _ in 0..length {
                let byte_idx = bit_pos / 8;
                let bit_off = bit_pos % 8;
                let end_byte = bit_pos.saturating_add(bw).div_ceil(8);
                let mut acc = 0u64;
                for b_idx in byte_idx..end_byte {
                    let b = packed.get(b_idx).copied().unwrap_or(0);
                    let shift = b_idx.saturating_sub(byte_idx).saturating_mul(8);
                    acc |= u64::from(b) << shift;
                }
                let shifted = acc >> bit_off;
                let val = (u32::try_from(shifted & u64::from(u32::MAX)).unwrap_or(0)) & mask;
                bit_pos = bit_pos.saturating_add(bw);
                on_run(val, 1)?;
            }
            remaining -= length;
        } else {
            let run_len = usize::try_from(indicator >> 1)
                .map_err(|_err| Error::io("Overflowing Parquet RLE run length"))?;
            let Some(val_slice) = data.get(pos..pos.saturating_add(rle_bytes)) else {
                return Err(Error::io("Truncated Parquet RLE repeated value"));
            };
            pos = pos.saturating_add(rle_bytes);
            let mut bytes = [0u8; 4];
            for (dst, &src) in bytes.iter_mut().zip(val_slice.iter()) {
                *dst = src;
            }
            let value = le_u32(bytes);
            let length = run_len.min(remaining);
            if length > 0 {
                on_run(value, length)?;
            }
            remaining -= length;
        }
    }
    Ok(())
}

fn count_flat_def_levels(data: &[u8], max_def_level: i16, expected_values: usize) -> Result<usize> {
    if max_def_level <= 0 {
        return Ok(expected_values);
    }
    let max_u32 = u32::try_from(max_def_level)
        .map_err(|_err| Error::io("Invalid negative Parquet max_def_level"))?;
    let bw = get_bit_width(max_def_level);
    let mut non_null = 0usize;
    decode_hybrid_rle_stream(data, bw, expected_values, |val, len| {
        if val > max_u32 {
            return Err(Error::io(
                "Invalid Parquet definition level exceeds max_def_level",
            ));
        }
        if val == max_u32 {
            non_null = non_null.saturating_add(len);
        }
        Ok(())
    })?;
    Ok(non_null)
}

fn decode_levels_into(
    data: &[u8],
    max_level: i16,
    expected_values: usize,
    out: &mut Vec<u16>,
) -> Result<()> {
    out.clear();
    if max_level <= 0 {
        out.resize(expected_values, 0);
        return Ok(());
    }
    let max_u32 =
        u32::try_from(max_level).map_err(|_err| Error::io("Invalid negative Parquet max level"))?;
    let bw = get_bit_width(max_level);
    out.reserve(expected_values);
    decode_hybrid_rle_stream(data, bw, expected_values, |val, len| {
        if val > max_u32 {
            return Err(Error::io("Invalid Parquet level value exceeds max_level"));
        }
        let val_u16 =
            u16::try_from(val).map_err(|_err| Error::io("Parquet level value overflows u16"))?;
        out.resize(out.len().saturating_add(len), val_u16);
        Ok(())
    })?;
    if out.len() != expected_values {
        return Err(Error::io(
            "Truncated Parquet level stream: decoded fewer levels than page num_values",
        ));
    }
    Ok(())
}

struct LevelScratch {
    def_buf: Vec<u16>,
    rep_buf: Vec<u16>,
    total_expanded_decoded_bytes: u64,
}

impl LevelScratch {
    const fn new() -> Self {
        Self {
            def_buf: Vec::new(),
            rep_buf: Vec::new(),
            total_expanded_decoded_bytes: 0,
        }
    }
}

struct PageDecompressScratch {
    raw_buf: Vec<u8>,
    decomp_buf: Vec<u8>,
    decomp_ctx: DecompressionContext,
    total_decompress_work_bytes: u64,
}

impl PageDecompressScratch {
    const fn new() -> Self {
        Self {
            raw_buf: Vec::new(),
            decomp_buf: Vec::new(),
            decomp_ctx: DecompressionContext::Unset,
            total_decompress_work_bytes: 0,
        }
    }
}

struct PagePayloadScratch {
    decomp: PageDecompressScratch,
    levels: LevelScratch,
    dict_byte_array_lens: Vec<u32>,
    delta_prefix_lens: Vec<i64>,
    total_dict_logical_bytes: u64,
}

impl PagePayloadScratch {
    const fn new() -> Self {
        Self {
            decomp: PageDecompressScratch::new(),
            levels: LevelScratch::new(),
            dict_byte_array_lens: Vec::new(),
            delta_prefix_lens: Vec::new(),
            total_dict_logical_bytes: 0,
        }
    }
}

struct PageRecord {
    payload_offset: u64,
    header: ParsedPageHeader,
}

struct ParsedZstdFrameHeader {
    needed_bytes: u64,
    fcs: Option<u64>,
    has_checksum: bool,
}

fn parse_zstd_fcs_slice(
    data: &[u8],
    pos: &mut usize,
    fcs_flag: u8,
    single_segment: bool,
) -> Result<Option<u64>> {
    match fcs_flag {
        0 => {
            if single_segment {
                let b = data.get(*pos).copied().ok_or_else(|| {
                    Error::io("Truncated ZSTD frame content size in Parquet page")
                })?;
                *pos = pos.saturating_add(1);
                Ok(Some(u64::from(b)))
            } else {
                Ok(None)
            }
        }
        1 => {
            let bytes: [u8; 2] = data
                .get(*pos..pos.saturating_add(2))
                .and_then(|s| s.try_into().ok())
                .ok_or_else(|| Error::io("Truncated ZSTD frame content size in Parquet page"))?;
            *pos = pos.saturating_add(2);
            Ok(Some(u64::from(le_u16(bytes)).saturating_add(256)))
        }
        2 => {
            let bytes: [u8; 4] = data
                .get(*pos..pos.saturating_add(4))
                .and_then(|s| s.try_into().ok())
                .ok_or_else(|| Error::io("Truncated ZSTD frame content size in Parquet page"))?;
            *pos = pos.saturating_add(4);
            Ok(Some(u64::from(le_u32(bytes))))
        }
        _ => {
            let bytes: [u8; 8] = data
                .get(*pos..pos.saturating_add(8))
                .and_then(|s| s.try_into().ok())
                .ok_or_else(|| Error::io("Truncated ZSTD frame content size in Parquet page"))?;
            *pos = pos.saturating_add(8);
            Ok(Some(le_u64(bytes)))
        }
    }
}

fn parse_zstd_frame_header_slice(
    data: &[u8],
    pos: &mut usize,
    declared_uncompressed: u64,
    max_bytes: u64,
) -> Result<ParsedZstdFrameHeader> {
    let fhd = data
        .get(*pos)
        .copied()
        .ok_or_else(|| Error::io("Truncated ZSTD frame header in Parquet page"))?;
    *pos = pos.saturating_add(1);
    let dict_id_flag = fhd & 0x03;
    let has_checksum = ((fhd >> 2) & 0x01) != 0;
    if ((fhd >> 3) & 0x01) != 0 {
        return Err(Error::io(
            "Invalid ZSTD frame header in Parquet page: reserved bit must be zero",
        ));
    }
    let single_segment = ((fhd >> 5) & 0x01) != 0;
    let fcs_flag = fhd >> 6;

    let header_window_size = if single_segment {
        0u64
    } else {
        let wd = data
            .get(*pos)
            .copied()
            .ok_or_else(|| Error::io("Truncated ZSTD window descriptor in Parquet page"))?;
        *pos = pos.saturating_add(1);
        let window_log = u32::from(wd >> 3) + ZSTD_WINDOW_LOG_MIN;
        if window_log > ZSTD_WINDOW_LOG_MAX {
            return Err(Error::io(
                "Invalid ZSTD frame header in Parquet page: window log exceeds maximum",
            ));
        }
        let base = 1u64 << window_log;
        base.saturating_add((base >> 3).saturating_mul(u64::from(wd & 0x07)))
    };

    let dict_id_len: usize = match dict_id_flag {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 4,
    };
    let next_pos = pos
        .checked_add(dict_id_len)
        .ok_or_else(|| Error::io("ZSTD dictionary id offset overflow in Parquet page"))?;
    if next_pos > data.len() {
        return Err(Error::io("Truncated ZSTD dictionary id in Parquet page"));
    }
    *pos = next_pos;

    let fcs = parse_zstd_fcs_slice(data, pos, fcs_flag, single_segment)?;
    let window_size = if single_segment {
        fcs.unwrap_or(0)
    } else {
        header_window_size
    };

    let block_size_max = window_size.min(ZSTD_BLOCK_SIZE_MAX);
    let eff_window = window_size.max(1u64 << ZSTD_WINDOW_LOG_MIN);
    let block_size = eff_window.min(ZSTD_BLOCK_SIZE_MAX).min(block_size_max);
    let needed_rb = eff_window
        .saturating_add(block_size.saturating_mul(2))
        .saturating_add(64);
    let needed_out = fcs.map_or(needed_rb, |content_size| content_size.min(needed_rb));
    let needed_in = block_size_max.max(4);
    let needed = needed_out.saturating_add(needed_in);

    if let Some(content_size) = fcs {
        if content_size > declared_uncompressed || content_size > max_bytes {
            return Err(Error::io(format!(
                "Parquet ZSTD frame content size ({content_size} bytes) exceeds declared uncompressed length ({declared_uncompressed} bytes) or maximum allowed budget ({max_bytes} bytes)"
            )));
        }
        let window_limit = max_bytes.min(declared_uncompressed.max(MAX_ZSTD_WINDOW_BYTES));
        if window_size > window_limit || needed > max_bytes {
            return Err(Error::io(format!(
                "Parquet ZSTD frame window/decode buffer ({window_size} / {needed} bytes) exceeds maximum allowed limit ({window_limit} / {max_bytes} bytes)"
            )));
        }
    } else {
        let window_limit = max_bytes.min(MAX_ZSTD_WINDOW_BYTES);
        let needed_limit =
            max_bytes.min(declared_uncompressed.saturating_add(MAX_ZSTD_WINDOW_BYTES));
        if window_size > window_limit || needed > needed_limit {
            return Err(Error::io(format!(
                "Parquet ZSTD frame window/decode buffer ({window_size} / {needed} bytes) exceeds maximum allowed limit of {window_limit} bytes"
            )));
        }
    }

    Ok(ParsedZstdFrameHeader {
        needed_bytes: needed,
        fcs,
        has_checksum,
    })
}

fn skip_zstd_frame_blocks_slice(data: &[u8], pos: &mut usize, has_checksum: bool) -> Result<()> {
    loop {
        let bh_bytes: [u8; 3] = data
            .get(*pos..pos.saturating_add(3))
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| Error::io("Truncated ZSTD block header in Parquet page"))?;
        *pos = pos.saturating_add(3);
        let bh =
            u32::from(bh_bytes[0]) | (u32::from(bh_bytes[1]) << 8) | (u32::from(bh_bytes[2]) << 16);
        let last_block = (bh & 1) != 0;
        let block_type = (bh >> 1) & 3;
        let block_size = usize::try_from(bh >> 3)
            .map_err(|_err| Error::io("ZSTD block size overflow in Parquet page"))?;
        if u64::try_from(block_size).unwrap_or(u64::MAX) > ZSTD_BLOCK_SIZE_MAX {
            return Err(Error::io(
                "Invalid ZSTD block size in Parquet page: exceeds 128 KiB maximum",
            ));
        }
        let payload_bytes = match block_type {
            0 | 2 => block_size,
            1 => 1,
            _ => {
                return Err(Error::io(
                    "Invalid ZSTD reserved block type in Parquet page",
                ));
            }
        };
        let next_pos = pos
            .checked_add(payload_bytes)
            .ok_or_else(|| Error::io("ZSTD block payload offset overflow in Parquet page"))?;
        if next_pos > data.len() {
            return Err(Error::io("Truncated ZSTD block payload in Parquet page"));
        }
        *pos = next_pos;
        if last_block {
            break;
        }
    }
    if has_checksum {
        let next_pos = pos
            .checked_add(4)
            .ok_or_else(|| Error::io("ZSTD checksum offset overflow in Parquet page"))?;
        if next_pos > data.len() {
            return Err(Error::io(
                "Truncated ZSTD frame content checksum in Parquet page",
            ));
        }
        *pos = next_pos;
    }
    Ok(())
}

fn validate_zstd_frames(data: &[u8], expected_uncomp: u64, max_bytes: u64) -> Result<u64> {
    if data.is_empty() {
        if expected_uncomp == 0 {
            return Ok(0);
        }
        return Err(Error::io(
            "Invalid empty ZSTD compressed payload for non-empty Parquet page",
        ));
    }
    let mut pos = 0usize;
    let mut frame_count = 0usize;
    let mut total_needed = 0u64;
    let mut total_fcs = 0u64;
    while pos < data.len() {
        frame_count = frame_count.saturating_add(1);
        if frame_count > MAX_ZSTD_FRAMES_PER_PAGE {
            return Err(Error::io(format!(
                "Parquet ZSTD page frame count exceeds maximum allowed limit of {MAX_ZSTD_FRAMES_PER_PAGE}"
            )));
        }
        let magic_bytes: [u8; 4] = data
            .get(pos..pos.saturating_add(4))
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| Error::io("Truncated ZSTD frame magic in Parquet page"))?;
        pos = pos.saturating_add(4);
        let magic = le_u32(magic_bytes);
        if (magic & ZSTD_SKIPPABLE_MAGIC_MASK) == ZSTD_SKIPPABLE_MAGIC_START {
            let skip_bytes: [u8; 4] = data
                .get(pos..pos.saturating_add(4))
                .and_then(|s| s.try_into().ok())
                .ok_or_else(|| Error::io("Truncated ZSTD skippable frame size in Parquet page"))?;
            pos = pos.saturating_add(4);
            let skip_len = usize::try_from(le_u32(skip_bytes))
                .map_err(|_err| Error::io("ZSTD skippable frame size overflow in Parquet page"))?;
            let next_pos = pos
                .checked_add(skip_len)
                .ok_or_else(|| Error::io("ZSTD skippable frame offset overflow in Parquet page"))?;
            if next_pos > data.len() {
                return Err(Error::io(
                    "Truncated ZSTD skippable frame payload in Parquet page",
                ));
            }
            pos = next_pos;
        } else if magic == ZSTD_MAGIC_NUMBER {
            let hdr = parse_zstd_frame_header_slice(data, &mut pos, expected_uncomp, max_bytes)?;
            if let Some(content_size) = hdr.fcs {
                total_fcs = total_fcs.saturating_add(content_size);
                if total_fcs > expected_uncomp {
                    return Err(Error::io(format!(
                        "Parquet ZSTD cumulative frame content size ({total_fcs} bytes) exceeds declared uncompressed length ({expected_uncomp} bytes)"
                    )));
                }
            }
            skip_zstd_frame_blocks_slice(data, &mut pos, hdr.has_checksum)?;
            total_needed = total_needed.saturating_add(hdr.needed_bytes);
        } else {
            return Err(Error::io("Invalid ZSTD frame magic number in Parquet page"));
        }
    }
    Ok(total_needed)
}

struct BrotliBitCursor<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BrotliBitCursor<'a> {
    const fn from_bit_offset(data: &'a [u8], bit_pos: usize) -> Self {
        Self { data, bit_pos }
    }

    fn read_bits(&mut self, n_bits: u32) -> Result<u32> {
        let mut val = 0u32;
        for shift in 0..n_bits {
            let byte_idx = self.bit_pos / 8;
            let bit_off = self.bit_pos % 8;
            let byte = self
                .data
                .get(byte_idx)
                .copied()
                .ok_or_else(|| Error::io("Truncated Brotli stream header in Parquet page"))?;
            val |= (u32::from(byte >> bit_off) & 1) << shift;
            self.bit_pos = self.bit_pos.saturating_add(1);
        }
        Ok(val)
    }

    fn jump_to_byte_boundary(&mut self) -> Result<usize> {
        let rem = self.bit_pos % 8;
        if rem != 0 {
            let pad_bits = u32::try_from(8 - rem).unwrap_or(0);
            let pad = self.read_bits(pad_bits)?;
            if pad != 0 {
                return Err(Error::io(
                    "Invalid Brotli stream in Parquet page: non-zero byte-alignment padding bits",
                ));
            }
        }
        Ok(self.bit_pos / 8)
    }
}

/// Parses the RFC 7932 `WBITS` prefix (LSB-first bit order matching `DecodeWindowBits` in
/// `brotli-decompressor`) and returns `(wbits, header_bits)`. Rejects Large Window Brotli
/// (`(b0 & 0x7F) == 0x11`), which allows non-RFC-7932 window sizes up to `WBITS = 30` (1 GiB).
fn parse_brotli_window_bits(input: &[u8]) -> Result<(u32, usize)> {
    let &b0 = input
        .first()
        .ok_or_else(|| Error::io("Empty Brotli compressed payload in Parquet page"))?;
    if (b0 & 0x01) == 0 {
        return Ok((16, 1));
    }
    let mid = u32::from((b0 >> 1) & 0x07);
    if mid != 0 {
        return Ok((17 + mid, 4));
    }
    let hi = u32::from((b0 >> 4) & 0x07);
    match hi {
        0 => Ok((17, 7)),
        1 => Err(Error::io(
            "Unsupported Large Window Brotli stream in Parquet page: only RFC 7932 window sizes (WBITS <= 24) are allowed",
        )),
        _ => Ok((8 + hi, 7)),
    }
}

fn skip_brotli_metadata_metablock(cursor: &mut BrotliBitCursor<'_>) -> Result<()> {
    let reserved = cursor.read_bits(1)?;
    if reserved != 0 {
        return Err(Error::io(
            "Invalid Brotli metadata metablock in Parquet page: non-zero reserved bit",
        ));
    }
    let mskipbytes = cursor.read_bits(2)?;
    let meta_len = if mskipbytes == 0 {
        0usize
    } else {
        let mut mskiplen = 0usize;
        for i in 0..mskipbytes {
            let byte_val = cursor.read_bits(8)?;
            if i + 1 == mskipbytes && mskipbytes > 1 && byte_val == 0 {
                return Err(Error::io(
                    "Invalid Brotli metadata metablock in Parquet page: exuberant length byte",
                ));
            }
            let shift = usize::try_from(i).unwrap_or(0).saturating_mul(8);
            mskiplen |= usize::try_from(byte_val).unwrap_or(0) << shift;
        }
        mskiplen
            .checked_add(1)
            .ok_or_else(|| Error::io("Brotli metadata metablock length overflow"))?
    };
    let byte_pos = cursor.jump_to_byte_boundary()?;
    let next_byte_pos = byte_pos
        .checked_add(meta_len)
        .ok_or_else(|| Error::io("Brotli metadata metablock offset overflow"))?;
    if next_byte_pos > cursor.data.len() {
        return Err(Error::io(
            "Truncated Brotli metadata metablock in Parquet page",
        ));
    }
    cursor.bit_pos = next_byte_pos
        .checked_mul(8)
        .ok_or_else(|| Error::io("Brotli bit position overflow"))?;
    Ok(())
}

/// Computes the exact ringbuffer allocation performed by `BrotliAllocateRingBuffer` in
/// `brotli-decompressor` before running `parquet_decompress`, rejecting Large Window streams
/// and enforcing `max_bytes`.
fn validate_brotli_page_ringbuffer(
    input: &[u8],
    expected_uncomp: u64,
    max_bytes: u64,
) -> Result<u64> {
    if input.is_empty() {
        if expected_uncomp == 0 {
            return Ok(0);
        }
        return Err(Error::io(
            "Invalid empty Brotli compressed payload for non-empty Parquet page",
        ));
    }
    let (wbits, header_bits) = parse_brotli_window_bits(input)?;
    if wbits > BROTLI_MAX_WINDOW_BITS {
        return Err(Error::io(format!(
            "Unsupported Brotli window size (WBITS={wbits}) in Parquet page: exceeds maximum allowed {BROTLI_MAX_WINDOW_BITS}"
        )));
    }
    let mut cursor = BrotliBitCursor::from_bit_offset(input, header_bits);
    let ring_bytes = loop {
        let is_last = cursor.read_bits(1)? != 0;
        if is_last && cursor.read_bits(1)? != 0 {
            // ISLAST + ISEMPTY: decoder finishes before allocating any ringbuffer.
            break 0u64;
        }
        let mnibbles_bits = cursor.read_bits(2)?;
        if mnibbles_bits == 3 {
            skip_brotli_metadata_metablock(&mut cursor)?;
            if is_last {
                break 0u64;
            }
            continue;
        }
        let size_nibbles = mnibbles_bits + 4;
        let mut mlen_minus_1 = 0u64;
        for i in 0..size_nibbles {
            let nibble = cursor.read_bits(4)?;
            if i + 1 == size_nibbles && size_nibbles > 4 && nibble == 0 {
                return Err(Error::io(
                    "Invalid Brotli metablock header in Parquet page: exuberant length nibble",
                ));
            }
            mlen_minus_1 |= u64::from(nibble) << (i * 4);
        }
        let meta_block_len = mlen_minus_1.saturating_add(1);
        let is_uncompressed = !is_last && cursor.read_bits(1)? != 0;

        let mut effective_is_last = is_last;
        if is_uncompressed {
            let byte_pos = cursor.jump_to_byte_boundary()?;
            if let Ok(mlen_usize) = usize::try_from(meta_block_len)
                && let Some(peek_idx) = byte_pos.checked_add(mlen_usize)
                && peek_idx < BROTLI_DECODER_BUFFER_SIZE
                && let Some(&next_header) = input.get(peek_idx)
                && (next_header & 3) == 3
            {
                effective_is_last = true;
            }
        }

        let mut ringbuffer_size = 1u64 << wbits;
        if effective_is_last {
            let needed = meta_block_len.saturating_add(16).saturating_mul(2);
            while ringbuffer_size >= needed && ringbuffer_size > 32 {
                ringbuffer_size >>= 1;
            }
        }
        break ringbuffer_size.saturating_add(BROTLI_RINGBUFFER_SLACK);
    };

    if ring_bytes > max_bytes {
        return Err(Error::io(format!(
            "Parquet Brotli ringbuffer size ({ring_bytes} bytes, WBITS={wbits}) exceeds maximum allowed budget of {max_bytes} bytes"
        )));
    }
    Ok(ring_bytes)
}

fn decompress_page_slice(
    compression: Compression,
    in_slice: &[u8],
    out_slice: &mut [u8],
    decomp_ctx: &mut DecompressionContext,
    max_bytes: u64,
    total_decompress_work_bytes: &mut u64,
) -> Result<()> {
    let work_budget = max_bytes.saturating_mul(2);
    if compression == Compression::Zstd {
        let zstd_needed = validate_zstd_frames(
            in_slice,
            u64::try_from(out_slice.len()).unwrap_or(u64::MAX),
            max_bytes,
        )?;
        *total_decompress_work_bytes = total_decompress_work_bytes.saturating_add(zstd_needed);
        if *total_decompress_work_bytes > work_budget {
            return Err(Error::io(format!(
                "Parquet cumulative ZSTD decode buffer work ({total_decompress_work_bytes} bytes) exceeds maximum allowed budget of {work_budget} bytes"
            )));
        }
    } else if compression == Compression::Brotli {
        let brotli_ring_bytes = validate_brotli_page_ringbuffer(
            in_slice,
            u64::try_from(out_slice.len()).unwrap_or(u64::MAX),
            max_bytes,
        )?;
        *total_decompress_work_bytes =
            total_decompress_work_bytes.saturating_add(brotli_ring_bytes);
        if *total_decompress_work_bytes > work_budget {
            return Err(Error::io(format!(
                "Parquet cumulative Brotli decode buffer work ({total_decompress_work_bytes} bytes) exceeds maximum allowed budget of {work_budget} bytes"
            )));
        }
    }
    // `polars-parquet` discards the written byte count returned by `snap` and `lz4` and reuses
    // its internal page buffer across pages without clearing. Because Snappy, LZ4, and Hadoop LZ4
    // write a contiguous prefix `[0, written)`, any short decompression leaves the last byte of
    // `out_slice` untouched. Prefill with `0xAA` and, only when the final byte remains `0xAA`,
    // re-decompress into a `0x55`-filled slice to verify the byte was genuinely written.
    let needs_full_write_check = matches!(
        compression,
        Compression::Snappy | Compression::Lz4 | Compression::Lz4Raw
    );
    if needs_full_write_check && !out_slice.is_empty() {
        out_slice.fill(0xAA);
    }
    parquet_decompress(compression, in_slice, out_slice, decomp_ctx)
        .map_err(|error| Error::io(format!("Invalid compressed Parquet page payload: {error}")))?;
    if needs_full_write_check && out_slice.last() == Some(&0xAA) {
        out_slice.fill(0x55);
        parquet_decompress(compression, in_slice, out_slice, decomp_ctx).map_err(|error| {
            Error::io(format!("Invalid compressed Parquet page payload: {error}"))
        })?;
        if out_slice.last() != Some(&0xAA) {
            return Err(Error::io(
                "Invalid compressed Parquet page payload: decompressed output is shorter than uncompressed_page_size",
            ));
        }
    }
    Ok(())
}

fn read_and_decompress_page_payload<'a>(
    file: &mut File,
    record: &PageRecord,
    compression: Compression,
    max_bytes: u64,
    scratch: &'a mut PageDecompressScratch,
) -> Result<&'a [u8]> {
    if record.header.compressed_page_size > max_bytes
        || record.header.uncompressed_page_size > max_bytes
    {
        return Err(Error::io(format!(
            "Parquet page size (compressed={}, uncompressed={}) exceeds maximum allowed budget of {max_bytes} bytes",
            record.header.compressed_page_size, record.header.uncompressed_page_size
        )));
    }
    let comp_len = usize::try_from(record.header.compressed_page_size)
        .map_err(|_err| Error::io("Parquet compressed page size overflow"))?;
    let uncomp_len = usize::try_from(record.header.uncompressed_page_size)
        .map_err(|_err| Error::io("Parquet uncompressed page size overflow"))?;
    if compression == Compression::Uncompressed && comp_len != uncomp_len {
        return Err(Error::io(format!(
            "Invalid uncompressed Parquet page: compressed_page_size ({comp_len}) != uncompressed_page_size ({uncomp_len})"
        )));
    }
    scratch.raw_buf.clear();
    scratch.raw_buf.resize(comp_len, 0);
    file.seek(SeekFrom::Start(record.payload_offset))?;
    file.read_exact(&mut scratch.raw_buf)?;

    if compression == Compression::Uncompressed {
        return Ok(scratch.raw_buf.as_slice());
    }

    match record.header.kind {
        ParsedPageKind::DataV2(v2) => {
            let offset = usize::try_from(
                v2.def_len
                    .checked_add(v2.rep_len)
                    .ok_or_else(|| Error::io("Parquet V2 level length overflow"))?,
            )
            .map_err(|_err| Error::io("Parquet V2 level length overflow"))?;
            if !v2.is_compressed {
                if uncomp_len != comp_len {
                    return Err(Error::io(
                        "Invalid uncompressed Parquet DataPageV2: uncompressed_page_size != compressed_page_size",
                    ));
                }
                return Ok(scratch.raw_buf.as_slice());
            }
            if offset > uncomp_len || offset > comp_len {
                return Err(Error::io(
                    "Invalid Parquet DataPageV2: level lengths exceed page size",
                ));
            }
            if comp_len == offset && uncomp_len != offset {
                return Err(Error::io(
                    "Invalid compressed Parquet DataPageV2: empty compressed values payload with uncompressed_page_size exceeding level lengths",
                ));
            }
            scratch.decomp_buf.clear();
            scratch.decomp_buf.resize(uncomp_len, 0);
            if let (Some(dst), Some(src)) = (
                scratch.decomp_buf.get_mut(..offset),
                scratch.raw_buf.get(..offset),
            ) {
                dst.copy_from_slice(src);
            }
            if comp_len > offset
                && let (Some(in_slice), Some(out_slice)) = (
                    scratch.raw_buf.get(offset..),
                    scratch.decomp_buf.get_mut(offset..),
                )
            {
                decompress_page_slice(
                    compression,
                    in_slice,
                    out_slice,
                    &mut scratch.decomp_ctx,
                    max_bytes,
                    &mut scratch.total_decompress_work_bytes,
                )?;
            }
            Ok(scratch.decomp_buf.as_slice())
        }
        ParsedPageKind::DataV1(_) | ParsedPageKind::Dictionary(_) => {
            scratch.decomp_buf.clear();
            scratch.decomp_buf.resize(uncomp_len, 0);
            decompress_page_slice(
                compression,
                &scratch.raw_buf,
                &mut scratch.decomp_buf,
                &mut scratch.decomp_ctx,
                max_bytes,
                &mut scratch.total_decompress_work_bytes,
            )?;
            Ok(scratch.decomp_buf.as_slice())
        }
        ParsedPageKind::Index => Ok(scratch.raw_buf.as_slice()),
    }
}

fn validate_dict_page_payload(
    payload: &[u8],
    hdr: ParsedDictionaryPageHeader,
    physical_type: PhysicalType,
    dict_byte_array_lens: &mut Vec<u32>,
) -> Result<u64> {
    if !matches!(
        hdr.encoding,
        Some(ENCODING_PLAIN | ENCODING_PLAIN_DICTIONARY)
    ) {
        return Err(Error::io(format!(
            "Unsupported Parquet DICTIONARY_PAGE encoding ({:?})",
            hdr.encoding
        )));
    }
    let dict_n = usize::try_from(hdr.num_values)
        .map_err(|_err| Error::io("Parquet dictionary page num_values overflow"))?;
    dict_byte_array_lens.clear();
    match physical_type {
        PhysicalType::ByteArray => {
            dict_byte_array_lens.reserve(dict_n);
            let mut pos = 0usize;
            for _ in 0..dict_n {
                let len_bytes: [u8; 4] = payload
                    .get(pos..pos.saturating_add(4))
                    .and_then(|s| s.try_into().ok())
                    .ok_or_else(|| {
                        Error::io("Truncated Parquet BYTE_ARRAY DICTIONARY_PAGE length prefix")
                    })?;
                let len_u32 = le_u32(len_bytes);
                let len = usize::try_from(len_u32)
                    .map_err(|_err| Error::io("Parquet dictionary entry length overflow"))?;
                pos = pos.saturating_add(4);
                let next_pos = pos
                    .checked_add(len)
                    .ok_or_else(|| Error::io("Parquet dictionary entry offset overflow"))?;
                if next_pos > payload.len() {
                    return Err(Error::io(
                        "Truncated Parquet BYTE_ARRAY DICTIONARY_PAGE entry payload",
                    ));
                }
                dict_byte_array_lens.push(len_u32);
                pos = next_pos;
            }
        }
        PhysicalType::Int32 | PhysicalType::Float => {
            let req = dict_n
                .checked_mul(4)
                .ok_or_else(|| Error::io("Parquet dictionary size overflow"))?;
            if payload.len() < req || !payload.len().is_multiple_of(4) {
                return Err(Error::io(
                    "Invalid Parquet 4-byte primitive DICTIONARY_PAGE payload length",
                ));
            }
        }
        PhysicalType::Int64 | PhysicalType::Double => {
            let req = dict_n
                .checked_mul(8)
                .ok_or_else(|| Error::io("Parquet dictionary size overflow"))?;
            if payload.len() < req || !payload.len().is_multiple_of(8) {
                return Err(Error::io(
                    "Invalid Parquet 8-byte primitive DICTIONARY_PAGE payload length",
                ));
            }
        }
        PhysicalType::Int96 => {
            let req = dict_n
                .checked_mul(12)
                .ok_or_else(|| Error::io("Parquet dictionary size overflow"))?;
            if payload.len() < req || !payload.len().is_multiple_of(12) {
                return Err(Error::io(
                    "Invalid Parquet INT96 DICTIONARY_PAGE payload length",
                ));
            }
        }
        PhysicalType::FixedLenByteArray(elem_size) => {
            if elem_size == 0 {
                return Err(Error::io(
                    "Invalid Parquet FixedLenByteArray(0) DICTIONARY_PAGE",
                ));
            }
            let req = dict_n
                .checked_mul(elem_size)
                .ok_or_else(|| Error::io("Parquet FLBA dictionary size overflow"))?;
            if payload.len() < req || !payload.len().is_multiple_of(elem_size) {
                return Err(Error::io(
                    "Invalid Parquet FIXED_LEN_BYTE_ARRAY DICTIONARY_PAGE payload length",
                ));
            }
        }
        PhysicalType::Boolean => {
            if payload.len() < dict_n.div_ceil(8) {
                return Err(Error::io(
                    "Invalid Parquet BOOLEAN DICTIONARY_PAGE payload length",
                ));
            }
        }
    }
    Ok(hdr.num_values)
}

fn split_v1_page_payload(
    payload: &[u8],
    has_rep: bool,
    has_def: bool,
) -> Result<(&[u8], &[u8], &[u8])> {
    let mut rest = payload;
    let rep = if has_rep {
        let len_bytes: [u8; 4] =
            rest.get(..4)
                .and_then(|s| s.try_into().ok())
                .ok_or_else(|| {
                    Error::io("Invalid Parquet V1 page: missing 4-byte repetition levels length")
                })?;
        let rep_len = usize::try_from(le_u32(len_bytes))
            .map_err(|_err| Error::io("Parquet V1 repetition levels length overflow"))?;
        let after_len = rest
            .get(4..)
            .ok_or_else(|| Error::io("Truncated Parquet V1 repetition levels"))?;
        let (rep_slice, next_rest) = after_len.split_at_checked(rep_len).ok_or_else(|| {
            Error::io("Invalid Parquet V1 page: repetition levels exceed page size")
        })?;
        rest = next_rest;
        rep_slice
    } else {
        &[]
    };
    let def = if has_def {
        let len_bytes: [u8; 4] =
            rest.get(..4)
                .and_then(|s| s.try_into().ok())
                .ok_or_else(|| {
                    Error::io("Invalid Parquet V1 page: missing 4-byte definition levels length")
                })?;
        let def_len = usize::try_from(le_u32(len_bytes))
            .map_err(|_err| Error::io("Parquet V1 definition levels length overflow"))?;
        let after_len = rest
            .get(4..)
            .ok_or_else(|| Error::io("Truncated Parquet V1 definition levels"))?;
        let (def_slice, next_rest) = after_len.split_at_checked(def_len).ok_or_else(|| {
            Error::io("Invalid Parquet V1 page: definition levels exceed page size")
        })?;
        rest = next_rest;
        def_slice
    } else {
        &[]
    };
    Ok((rep, def, rest))
}

fn validate_plain_values_payload(
    values: &[u8],
    non_null_count: usize,
    physical_type: PhysicalType,
    is_decimal: bool,
) -> Result<()> {
    match physical_type {
        PhysicalType::Int32 | PhysicalType::Float => {
            let req = non_null_count
                .checked_mul(4)
                .ok_or_else(|| Error::io("Parquet PLAIN values byte count overflow"))?;
            if !values.len().is_multiple_of(4) || values.len() < req {
                return Err(Error::io(
                    "Invalid Parquet PLAIN 4-byte page: values buffer shorter than non-null count",
                ));
            }
        }
        PhysicalType::Int64 | PhysicalType::Double => {
            let req = non_null_count
                .checked_mul(8)
                .ok_or_else(|| Error::io("Parquet PLAIN values byte count overflow"))?;
            if !values.len().is_multiple_of(8) || values.len() < req {
                return Err(Error::io(
                    "Invalid Parquet PLAIN 8-byte page: values buffer shorter than non-null count",
                ));
            }
        }
        PhysicalType::Int96 => {
            let req = non_null_count
                .checked_mul(12)
                .ok_or_else(|| Error::io("Parquet PLAIN INT96 values byte count overflow"))?;
            if !values.len().is_multiple_of(12) || values.len() < req {
                return Err(Error::io(
                    "Invalid Parquet PLAIN INT96 page: values buffer shorter than non-null count",
                ));
            }
        }
        PhysicalType::FixedLenByteArray(elem_size) => {
            if elem_size == 0 {
                return Err(Error::io("Invalid Parquet FixedLenByteArray(0) PLAIN page"));
            }
            let req = non_null_count
                .checked_mul(elem_size)
                .ok_or_else(|| Error::io("Parquet PLAIN FLBA byte count overflow"))?;
            if !values.len().is_multiple_of(elem_size) || values.len() < req {
                return Err(Error::io(
                    "Invalid Parquet PLAIN FIXED_LEN_BYTE_ARRAY page: values buffer shorter than non-null count",
                ));
            }
        }
        PhysicalType::Boolean => {
            if values.len() < non_null_count.div_ceil(8) {
                return Err(Error::io(
                    "Invalid Parquet PLAIN BOOLEAN page: values buffer shorter than non-null count",
                ));
            }
        }
        PhysicalType::ByteArray => {
            let mut pos = 0usize;
            for _ in 0..non_null_count {
                let len_bytes: [u8; 4] = values
                    .get(pos..pos.saturating_add(4))
                    .and_then(|s| s.try_into().ok())
                    .ok_or_else(|| Error::io("Truncated Parquet PLAIN BYTE_ARRAY length prefix"))?;
                let len = usize::try_from(le_u32(len_bytes))
                    .map_err(|_err| Error::io("Parquet PLAIN BYTE_ARRAY length overflow"))?;
                if is_decimal && len == 0 {
                    return Err(Error::io(
                        "Invalid Parquet BYTE_ARRAY Decimal value: zero-byte length",
                    ));
                }
                pos = pos.saturating_add(4);
                let next_pos = pos
                    .checked_add(len)
                    .ok_or_else(|| Error::io("Parquet PLAIN BYTE_ARRAY offset overflow"))?;
                if next_pos > values.len() {
                    return Err(Error::io(
                        "Truncated Parquet PLAIN BYTE_ARRAY element payload",
                    ));
                }
                pos = next_pos;
            }
        }
    }
    Ok(())
}

fn validate_hybrid_rle_syntax_prefix(data: &[u8], bit_width: u32, max_values: usize) -> Result<()> {
    if bit_width > 32 {
        return Err(Error::io(format!(
            "Invalid Parquet Hybrid-RLE bit width ({bit_width}): must be <= 32"
        )));
    }
    if bit_width == 0 || max_values == 0 {
        return Ok(());
    }
    let bw = usize::try_from(bit_width)
        .map_err(|_err| Error::io("Parquet Hybrid-RLE bit width overflow"))?;
    let rle_bytes = usize::try_from(bit_width.div_ceil(8))
        .map_err(|_err| Error::io("Parquet Hybrid-RLE byte width overflow"))?;
    let mut pos = 0usize;
    let mut remaining = max_values;
    while remaining > 0 {
        let Some(rest) = data.get(pos..) else {
            break;
        };
        if rest.is_empty() {
            break;
        }
        let (indicator, consumed) = read_rle_uleb128(rest)?;
        pos = pos.saturating_add(consumed);
        if (indicator & 1) == 1 {
            let groups = usize::try_from(indicator >> 1)
                .map_err(|_err| Error::io("Overflowing Parquet bitpacked group count"))?;
            let req_bytes = groups
                .checked_mul(bw)
                .ok_or_else(|| Error::io("Overflowing Parquet bitpacked byte length"))?;
            let take = req_bytes.min(data.len().saturating_sub(pos));
            pos = pos.saturating_add(take);
            let avail_bits = take
                .checked_mul(8)
                .ok_or_else(|| Error::io("Overflowing Parquet bitpacked bit length"))?;
            let length = (avail_bits / bw).min(remaining);
            remaining -= length;
        } else {
            let run_len = usize::try_from(indicator >> 1)
                .map_err(|_err| Error::io("Overflowing Parquet RLE run length"))?;
            if data.len().saturating_sub(pos) < rle_bytes {
                return Err(Error::io("Truncated Parquet RLE repeated value"));
            }
            pos = pos.saturating_add(rle_bytes);
            remaining -= run_len.min(remaining);
        }
    }
    Ok(())
}

fn validate_dict_encoded_values_payload(
    spec: PageValuesSpec<'_>,
    dict_byte_array_lens: &[u32],
    max_bytes: u64,
    total_dict_logical_bytes: &mut u64,
) -> Result<()> {
    let Some(dict_n) = spec.dict_num_values else {
        return Err(Error::io(
            "Invalid Parquet dictionary-encoded data page without leading DICTIONARY_PAGE",
        ));
    };
    let Some((&bit_width_u8, rle_body)) = spec.values_bytes.split_first() else {
        return Err(Error::io(
            "Invalid Parquet RLE_DICTIONARY page: empty values buffer missing bit-width byte",
        ));
    };
    let bit_width = u32::from(bit_width_u8);
    if bit_width > 32 {
        return Err(Error::io(format!(
            "Invalid Parquet RLE_DICTIONARY bit width ({bit_width}): must be <= 32"
        )));
    }
    let dict_n_u32 = u32::try_from(dict_n).unwrap_or(u32::MAX);
    decode_hybrid_rle_stream(rle_body, bit_width, spec.non_null_count, |idx, run_len| {
        if u64::from(idx) >= dict_n || idx >= dict_n_u32 {
            return Err(Error::io(
                "Invalid Parquet dictionary index out of bounds of DICTIONARY_PAGE",
            ));
        }
        if spec.physical_type == PhysicalType::ByteArray {
            let entry_len = usize::try_from(idx)
                .ok()
                .and_then(|i| dict_byte_array_lens.get(i).copied())
                .map_or(0u64, u64::from);
            if spec.is_decimal && entry_len == 0 {
                return Err(Error::io(
                    "Invalid Parquet BYTE_ARRAY Decimal dictionary value: zero-byte length",
                ));
            }
            let run_u64 = u64::try_from(run_len).unwrap_or(u64::MAX);
            *total_dict_logical_bytes =
                total_dict_logical_bytes.saturating_add(entry_len.saturating_mul(run_u64));
            if *total_dict_logical_bytes > max_bytes {
                return Err(Error::io(format!(
                    "Parquet dictionary logical string bytes ({total_dict_logical_bytes}) exceed maximum allowed budget of {max_bytes} bytes"
                )));
            }
        }
        Ok(())
    })?;
    if matches!(spec.physical_type, PhysicalType::FixedLenByteArray(_)) {
        // `polars-parquet`'s `decode_fsb_dict` for non-power-of-two FLBA widths iterates
        // `HybridRleDecoder::into_chunk_iter()` up to `page.num_values()` even when all entries
        // in a nested page are null; verify the RLE stream syntax up to `page_num_values`.
        validate_hybrid_rle_syntax_prefix(rle_body, bit_width, spec.page_num_values)?;
        let flba_bytes = spec
            .col_bytes_per_row
            .saturating_mul(u64::try_from(spec.non_null_count).unwrap_or(u64::MAX));
        *total_dict_logical_bytes = total_dict_logical_bytes.saturating_add(flba_bytes);
        if *total_dict_logical_bytes > max_bytes {
            return Err(Error::io(format!(
                "Parquet dictionary logical bytes ({total_dict_logical_bytes}) exceed maximum allowed budget of {max_bytes} bytes"
            )));
        }
    }
    Ok(())
}

fn read_zigzag_uleb128_i64(data: &[u8]) -> Result<(i64, usize)> {
    let (raw, consumed) = read_rle_uleb128(data)?;
    Ok((
        ((raw >> 1).cast_signed()) ^ -((raw & 1).cast_signed()),
        consumed,
    ))
}

fn unpack_le_bits_u64(bytes: &[u8], bit_pos: usize, bw: usize) -> u64 {
    let byte_idx = bit_pos / 8;
    let bit_off = bit_pos % 8;
    let mut lo = 0u64;
    for k in 0..8 {
        if let Some(&b) = bytes.get(byte_idx.saturating_add(k)) {
            lo |= u64::from(b) << (k * 8);
        }
    }
    let mut val = lo >> bit_off;
    if bit_off > 0 && bw > 64 - bit_off {
        let hi = u64::from(bytes.get(byte_idx.saturating_add(8)).copied().unwrap_or(0));
        val |= hi << (64 - bit_off);
    }
    if bw < 64 {
        val &= (1u64 << bw) - 1;
    }
    val
}

fn validate_byte_stream_split_payload(
    values: &[u8],
    non_null_count: usize,
    physical_type: PhysicalType,
) -> Result<()> {
    let elem_size = match physical_type {
        PhysicalType::Int32 | PhysicalType::Float => 4usize,
        PhysicalType::Int64 | PhysicalType::Double => 8usize,
        PhysicalType::FixedLenByteArray(n) if n > 0 => n,
        _ => {
            return Err(Error::io(
                "Unsupported Parquet BYTE_STREAM_SPLIT encoding on incompatible physical type",
            ));
        }
    };
    let req = non_null_count
        .checked_mul(elem_size)
        .ok_or_else(|| Error::io("Parquet BYTE_STREAM_SPLIT byte count overflow"))?;
    if values.len() != req {
        return Err(Error::io(format!(
            "Invalid Parquet BYTE_STREAM_SPLIT page: values length ({}) does not match expected non-null byte length ({req})",
            values.len()
        )));
    }
    Ok(())
}

struct DeltaBinaryPackedHeader<'a> {
    block_size: usize,
    num_miniblocks: usize,
    values_per_miniblock: usize,
    total_count: usize,
    first_value: i64,
    rest: &'a [u8],
}

fn parse_delta_binary_packed_header(
    data: &[u8],
    min_count: usize,
    max_count: usize,
    max_bytes: u64,
) -> Result<DeltaBinaryPackedHeader<'_>> {
    let (block_size_u64, c1) = read_rle_uleb128(data)?;
    let rest = data
        .get(c1..)
        .ok_or_else(|| Error::io("Truncated Parquet DELTA_BINARY_PACKED header"))?;
    let (num_mb_u64, c2) = read_rle_uleb128(rest)?;
    let rest = rest
        .get(c2..)
        .ok_or_else(|| Error::io("Truncated Parquet DELTA_BINARY_PACKED header"))?;
    let (total_u64, c3) = read_rle_uleb128(rest)?;
    let rest = rest
        .get(c3..)
        .ok_or_else(|| Error::io("Truncated Parquet DELTA_BINARY_PACKED header"))?;
    let (first_value, c4) = read_zigzag_uleb128_i64(rest)?;
    let rest = rest
        .get(c4..)
        .ok_or_else(|| Error::io("Truncated Parquet DELTA_BINARY_PACKED header"))?;

    let block_size = usize::try_from(block_size_u64)
        .map_err(|_err| Error::io("Parquet DELTA_BINARY_PACKED block_size overflow"))?;
    let num_miniblocks = usize::try_from(num_mb_u64)
        .map_err(|_err| Error::io("Parquet DELTA_BINARY_PACKED miniblock count overflow"))?;
    let total_count = usize::try_from(total_u64)
        .map_err(|_err| Error::io("Parquet DELTA_BINARY_PACKED total_count overflow"))?;

    if block_size == 0 || !block_size.is_multiple_of(128) || block_size > MAX_DELTA_BLOCK_SIZE {
        return Err(Error::io(format!(
            "Invalid Parquet DELTA_BINARY_PACKED block_size ({block_size})"
        )));
    }
    if num_miniblocks == 0 || !block_size.is_multiple_of(num_miniblocks) {
        return Err(Error::io(format!(
            "Invalid Parquet DELTA_BINARY_PACKED miniblocks_per_block ({num_miniblocks})"
        )));
    }
    let values_per_miniblock = block_size / num_miniblocks;
    if !values_per_miniblock.is_multiple_of(32) {
        return Err(Error::io(format!(
            "Invalid Parquet DELTA_BINARY_PACKED values_per_miniblock ({values_per_miniblock}): must be a multiple of 32"
        )));
    }
    if total_count < min_count || total_count > max_count {
        return Err(Error::io(format!(
            "Invalid Parquet DELTA_BINARY_PACKED total_count ({total_count}): expected in {min_count}..={max_count}"
        )));
    }
    if u64::try_from(total_count)
        .unwrap_or(u64::MAX)
        .saturating_mul(8)
        > max_bytes
    {
        return Err(Error::io(
            "Parquet DELTA_BINARY_PACKED decoded buffer exceeds maximum allowed memory budget",
        ));
    }
    Ok(DeltaBinaryPackedHeader {
        block_size,
        num_miniblocks,
        values_per_miniblock,
        total_count,
        first_value,
        rest,
    })
}

enum DeltaRun {
    Single(i64),
    Linear {
        first: i64,
        delta: i64,
        count: usize,
    },
}

fn decode_delta_binary_packed<FRun>(
    data: &[u8],
    min_count: usize,
    max_count: usize,
    max_bytes: u64,
    mut on_run: FRun,
) -> Result<(usize, &[u8])>
where
    FRun: FnMut(DeltaRun) -> Result<()>,
{
    let DeltaBinaryPackedHeader {
        block_size,
        num_miniblocks,
        values_per_miniblock,
        total_count,
        first_value,
        mut rest,
    } = parse_delta_binary_packed_header(data, min_count, max_count, max_bytes)?;

    let mut last_value = first_value;
    if total_count > 0 {
        on_run(DeltaRun::Single(last_value))?;
    }

    let mut remaining = total_count.saturating_sub(1);
    while remaining > 0 {
        let block_values = remaining.min(block_size);
        let active_miniblocks = num_miniblocks.min(block_values.div_ceil(values_per_miniblock));
        let (min_delta, consumed) = read_zigzag_uleb128_i64(rest)?;
        rest = rest
            .get(consumed..)
            .ok_or_else(|| Error::io("Truncated Parquet DELTA_BINARY_PACKED block"))?;
        let (bitwidths, after_bw) = rest.split_at_checked(num_miniblocks).ok_or_else(|| {
            Error::io("Truncated Parquet DELTA_BINARY_PACKED miniblock bitwidths")
        })?;
        rest = after_bw;

        let mut block_rem = block_values;
        let active_bws = bitwidths.get(..active_miniblocks).ok_or_else(|| {
            Error::io("Truncated Parquet DELTA_BINARY_PACKED active miniblock bitwidths")
        })?;
        for &bw_u8 in active_bws {
            if bw_u8 > 64 {
                return Err(Error::io(format!(
                    "Invalid Parquet DELTA_BINARY_PACKED bitwidth ({bw_u8}): must be <= 64"
                )));
            }
            let bw = usize::from(bw_u8);
            let alloc_bytes = bw
                .checked_mul(values_per_miniblock)
                .ok_or_else(|| Error::io("Parquet DELTA_BINARY_PACKED miniblock size overflow"))?
                .div_ceil(8);
            let (mb_bytes, after_mb) = rest.split_at_checked(alloc_bytes).ok_or_else(|| {
                Error::io("Truncated Parquet DELTA_BINARY_PACKED miniblock payload")
            })?;
            rest = after_mb;
            let mb_vals = block_rem.min(values_per_miniblock);
            if bw == 0 {
                let mb_vals_i64 = i64::try_from(mb_vals)
                    .map_err(|_err| Error::io("Parquet DELTA_BINARY_PACKED run length overflow"))?;
                let total_step = min_delta.checked_mul(mb_vals_i64).ok_or_else(|| {
                    Error::io("Parquet DELTA_BINARY_PACKED constant delta overflow")
                })?;
                let first_v = last_value.wrapping_add(min_delta);
                let _ = (mb_vals_i64 - 1)
                    .checked_mul(min_delta)
                    .and_then(|d| first_v.checked_add(d))
                    .ok_or_else(|| {
                        Error::io("Parquet DELTA_BINARY_PACKED constant sequence overflow")
                    })?;
                on_run(DeltaRun::Linear {
                    first: first_v,
                    delta: min_delta,
                    count: mb_vals,
                })?;
                last_value = last_value.wrapping_add(total_step);
            } else {
                let mut bit_pos = 0usize;
                for _ in 0..mb_vals {
                    let delta = unpack_le_bits_u64(mb_bytes, bit_pos, bw);
                    bit_pos = bit_pos.saturating_add(bw);
                    last_value = last_value
                        .wrapping_add(delta.cast_signed())
                        .wrapping_add(min_delta);
                    on_run(DeltaRun::Single(last_value))?;
                }
            }
            block_rem -= mb_vals;
        }
        remaining -= block_values;
    }

    Ok((total_count, rest))
}

fn validate_delta_binary_packed_payload(
    values: &[u8],
    non_null_count: usize,
    page_num_values: usize,
    max_bytes: u64,
) -> Result<()> {
    let _ = decode_delta_binary_packed(values, non_null_count, page_num_values, max_bytes, |_| {
        Ok(())
    })?;
    Ok(())
}

fn validate_delta_length_byte_array_payload(
    values: &[u8],
    non_null_count: usize,
    page_num_values: usize,
    is_decimal: bool,
    max_bytes: u64,
) -> Result<()> {
    let mut total_len = 0usize;
    let (_, remaining_data) =
        decode_delta_binary_packed(values, non_null_count, page_num_values, max_bytes, |run| {
            match run {
                DeltaRun::Single(len_i64) => {
                    let len = usize::try_from(len_i64).map_err(|_err| {
                        Error::io("Invalid negative length in Parquet DELTA_LENGTH_BYTE_ARRAY")
                    })?;
                    if is_decimal && len == 0 {
                        return Err(Error::io(
                            "Invalid Parquet BYTE_ARRAY Decimal value: zero-byte length",
                        ));
                    }
                    total_len = total_len.checked_add(len).ok_or_else(|| {
                        Error::io("Parquet DELTA_LENGTH_BYTE_ARRAY total length overflow")
                    })?;
                }
                DeltaRun::Linear {
                    first,
                    delta,
                    count,
                } => {
                    let count_i64 = i64::try_from(count).map_err(|_err| {
                        Error::io("Parquet DELTA_LENGTH_BYTE_ARRAY run overflow")
                    })?;
                    let last_v = first + (count_i64 - 1) * delta;
                    if first < 0 || last_v < 0 {
                        return Err(Error::io(
                            "Invalid negative length in Parquet DELTA_LENGTH_BYTE_ARRAY",
                        ));
                    }
                    if is_decimal && (first == 0 || last_v == 0) {
                        return Err(Error::io(
                            "Invalid Parquet BYTE_ARRAY Decimal value: zero-byte length",
                        ));
                    }
                    let first_u128 = u128::try_from(first).unwrap_or(0);
                    let last_u128 = u128::try_from(last_v).unwrap_or(0);
                    let count_u128 = u128::try_from(count).unwrap_or(0);
                    let sum_u128 = count_u128
                        .checked_mul(first_u128.saturating_add(last_u128))
                        .ok_or_else(|| {
                            Error::io("Parquet DELTA_LENGTH_BYTE_ARRAY length sum overflow")
                        })?
                        / 2;
                    let sum_usize = usize::try_from(sum_u128).map_err(|_err| {
                        Error::io("Parquet DELTA_LENGTH_BYTE_ARRAY length sum overflow")
                    })?;
                    total_len = total_len.checked_add(sum_usize).ok_or_else(|| {
                        Error::io("Parquet DELTA_LENGTH_BYTE_ARRAY total length overflow")
                    })?;
                }
            }
            Ok(())
        })?;
    if total_len > remaining_data.len() {
        return Err(Error::io(format!(
            "Invalid Parquet DELTA_LENGTH_BYTE_ARRAY: sum of lengths ({total_len}) exceeds remaining data ({} bytes)",
            remaining_data.len()
        )));
    }
    Ok(())
}

fn decode_delta_prefix_lengths<'a>(
    values: &'a [u8],
    non_null_count: usize,
    page_num_values: usize,
    max_bytes: u64,
    delta_prefix_lens: &mut Vec<i64>,
) -> Result<(usize, &'a [u8])> {
    delta_prefix_lens.clear();
    decode_delta_binary_packed(values, non_null_count, page_num_values, max_bytes, |run| {
        match run {
            DeltaRun::Single(v) => {
                if v < 0 {
                    return Err(Error::io(
                        "Invalid negative prefix length in Parquet DELTA_BYTE_ARRAY",
                    ));
                }
                delta_prefix_lens.push(v);
            }
            DeltaRun::Linear {
                first,
                delta,
                count,
            } => {
                let count_i64 = i64::try_from(count)
                    .map_err(|_err| Error::io("Parquet DELTA_BYTE_ARRAY run overflow"))?;
                let last_v = first + (count_i64 - 1) * delta;
                if first < 0 || last_v < 0 {
                    return Err(Error::io(
                        "Invalid negative prefix length in Parquet DELTA_BYTE_ARRAY",
                    ));
                }
                delta_prefix_lens.reserve(count);
                for i in 0..count_i64 {
                    delta_prefix_lens.push(first + i * delta);
                }
            }
        }
        Ok(())
    })
}

fn validate_delta_byte_array_payload(
    spec: PageValuesSpec<'_>,
    max_bytes: u64,
    delta_prefix_lens: &mut Vec<i64>,
    total_logical_bytes: &mut u64,
) -> Result<()> {
    let (prefix_count, after_prefixes) = decode_delta_prefix_lengths(
        spec.values_bytes,
        spec.non_null_count,
        spec.page_num_values,
        max_bytes,
        delta_prefix_lens,
    )?;

    let mut idx = 0usize;
    let mut last_len = 0usize;
    let mut suffix_bytes_total = 0usize;
    let max_suffix_avail = after_prefixes.len();
    let mut check_pair = |suffix_i64: i64| -> Result<()> {
        let prefix_i64 = delta_prefix_lens.get(idx).copied().ok_or_else(|| {
            Error::io("Invalid Parquet DELTA_BYTE_ARRAY: suffix count exceeds prefix count")
        })?;
        let prefix_len = usize::try_from(prefix_i64).map_err(|_err| {
            Error::io("Invalid negative prefix length in Parquet DELTA_BYTE_ARRAY")
        })?;
        let suffix_len = usize::try_from(suffix_i64).map_err(|_err| {
            Error::io("Invalid negative suffix length in Parquet DELTA_BYTE_ARRAY")
        })?;
        if prefix_len > last_len {
            return Err(Error::io(format!(
                "Invalid Parquet DELTA_BYTE_ARRAY: prefix length ({prefix_len}) exceeds previous value length ({last_len})"
            )));
        }
        let new_len = prefix_len
            .checked_add(suffix_len)
            .ok_or_else(|| Error::io("Parquet DELTA_BYTE_ARRAY value length overflow"))?;
        if spec.physical_type == PhysicalType::ByteArray && spec.is_decimal && new_len == 0 {
            return Err(Error::io(
                "Invalid Parquet BYTE_ARRAY Decimal value: zero-byte length",
            ));
        }
        if let PhysicalType::FixedLenByteArray(expected_len) = spec.physical_type
            && new_len != expected_len
        {
            return Err(Error::io(format!(
                "Invalid Parquet DELTA_BYTE_ARRAY FLBA value length ({new_len}): expected {expected_len}"
            )));
        }
        suffix_bytes_total = suffix_bytes_total
            .checked_add(suffix_len)
            .ok_or_else(|| Error::io("Parquet DELTA_BYTE_ARRAY suffix bytes overflow"))?;
        if suffix_bytes_total > max_suffix_avail {
            return Err(Error::io(
                "Invalid Parquet DELTA_BYTE_ARRAY: suffix lengths exceed remaining payload",
            ));
        }
        *total_logical_bytes =
            total_logical_bytes.saturating_add(u64::try_from(new_len).unwrap_or(u64::MAX));
        if *total_logical_bytes > max_bytes {
            return Err(Error::io(format!(
                "Parquet DELTA_BYTE_ARRAY materialized bytes ({total_logical_bytes}) exceed maximum allowed budget of {max_bytes} bytes"
            )));
        }
        last_len = new_len;
        idx = idx.saturating_add(1);
        Ok(())
    };

    let (suffix_count, remaining_data) = decode_delta_binary_packed(
        after_prefixes,
        prefix_count,
        prefix_count,
        max_bytes,
        |run| match run {
            DeltaRun::Single(v) => check_pair(v),
            DeltaRun::Linear {
                first,
                delta,
                count,
            } => {
                let count_i64 = i64::try_from(count)
                    .map_err(|_err| Error::io("Parquet DELTA_BYTE_ARRAY run overflow"))?;
                for i in 0..count_i64 {
                    check_pair(first + i * delta)?;
                }
                Ok(())
            }
        },
    )?;
    if suffix_count != prefix_count || suffix_bytes_total > remaining_data.len() {
        return Err(Error::io(
            "Invalid Parquet DELTA_BYTE_ARRAY: suffix payload shorter than decoded suffix lengths",
        ));
    }
    Ok(())
}

fn validate_data_page_encoding(encoding: Option<i32>, physical_type: PhysicalType) -> Result<i32> {
    let enc =
        encoding.ok_or_else(|| Error::io("Invalid Parquet data page header: missing encoding"))?;
    match enc {
        ENCODING_PLAIN | ENCODING_PLAIN_DICTIONARY | ENCODING_RLE_DICTIONARY => Ok(enc),
        ENCODING_RLE => {
            if physical_type == PhysicalType::Boolean {
                Ok(enc)
            } else {
                Err(Error::io(
                    "Unsupported Parquet RLE value encoding on non-BOOLEAN column",
                ))
            }
        }
        ENCODING_DELTA_BINARY_PACKED => {
            if matches!(physical_type, PhysicalType::Int32 | PhysicalType::Int64) {
                Ok(enc)
            } else {
                Err(Error::io(
                    "Unsupported Parquet DELTA_BINARY_PACKED encoding on non-INT32/INT64 column",
                ))
            }
        }
        ENCODING_DELTA_LENGTH_BYTE_ARRAY => {
            if physical_type == PhysicalType::ByteArray {
                Ok(enc)
            } else {
                Err(Error::io(
                    "Unsupported Parquet DELTA_LENGTH_BYTE_ARRAY encoding on non-BYTE_ARRAY column",
                ))
            }
        }
        ENCODING_DELTA_BYTE_ARRAY => {
            if matches!(
                physical_type,
                PhysicalType::ByteArray | PhysicalType::FixedLenByteArray(_)
            ) {
                Ok(enc)
            } else {
                Err(Error::io(
                    "Unsupported Parquet DELTA_BYTE_ARRAY encoding on incompatible physical type",
                ))
            }
        }
        ENCODING_BYTE_STREAM_SPLIT => {
            if matches!(
                physical_type,
                PhysicalType::Int32
                    | PhysicalType::Int64
                    | PhysicalType::Float
                    | PhysicalType::Double
                    | PhysicalType::FixedLenByteArray(_)
            ) {
                Ok(enc)
            } else {
                Err(Error::io(
                    "Unsupported Parquet BYTE_STREAM_SPLIT encoding on incompatible physical type",
                ))
            }
        }
        other => Err(Error::io(format!(
            "Unsupported Parquet data page encoding ({other})"
        ))),
    }
}

struct ColumnPayloadCtx<'a> {
    file: &'a mut File,
    col: &'a ColumnChunkMetadata,
    col_bytes_per_row: u64,
    is_decimal: bool,
    rg_rows_u64: u64,
    max_bytes: u64,
    struct_group_obs: &'a mut [Option<StructGroupObs>],
    scratch: &'a mut PagePayloadScratch,
}

#[derive(Clone, Copy)]
struct NestedLevelDecodeSpec<'a> {
    rep_bytes: &'a [u8],
    def_bytes: &'a [u8],
    page_num_values: usize,
    col_bytes_per_row: u64,
    max_bytes: u64,
}

fn decode_nested_page_levels(
    tracker: &mut NestedLeafTracker<'_>,
    spec: NestedLevelDecodeSpec<'_>,
    col: &ColumnChunkMetadata,
    levels: &mut LevelScratch,
) -> Result<NestedPageLeafStats> {
    let descriptor = &col.descriptor().descriptor;
    if u64::try_from(spec.page_num_values)
        .unwrap_or(u64::MAX)
        .saturating_mul(4)
        > spec.max_bytes
    {
        return Err(Error::io(
            "Parquet nested level buffer exceeds maximum allowed budget",
        ));
    }
    decode_levels_into(
        spec.rep_bytes,
        descriptor.max_rep_level,
        spec.page_num_values,
        &mut levels.rep_buf,
    )?;
    decode_levels_into(
        spec.def_bytes,
        descriptor.max_def_level,
        spec.page_num_values,
        &mut levels.def_buf,
    )?;
    tracker.process_page(
        &levels.def_buf,
        &levels.rep_buf,
        spec.col_bytes_per_row,
        spec.max_bytes,
        &mut levels.total_expanded_decoded_bytes,
    )
}

fn validate_v1_data_page_payload(
    record: &PageRecord,
    v1: ParsedDataPageV1Header,
    dict_num_values: Option<u64>,
    nested_tracker: Option<&mut NestedLeafTracker<'_>>,
    ctx: &mut ColumnPayloadCtx<'_>,
) -> Result<()> {
    let physical_type = ctx.col.physical_type();
    let descriptor = &ctx.col.descriptor().descriptor;
    let enc = validate_data_page_encoding(v1.encoding, physical_type)?;
    if descriptor.max_def_level > 0 && v1.def_level_encoding != Some(ENCODING_RLE) {
        return Err(Error::io(format!(
            "Unsupported Parquet V1 definition level encoding ({:?})",
            v1.def_level_encoding
        )));
    }
    if descriptor.max_rep_level > 0 && v1.rep_level_encoding != Some(ENCODING_RLE) {
        return Err(Error::io(format!(
            "Unsupported Parquet V1 repetition level encoding ({:?})",
            v1.rep_level_encoding
        )));
    }
    let page_num_values = usize::try_from(v1.num_values)
        .map_err(|_err| Error::io("Parquet V1 page num_values overflow"))?;
    let payload = read_and_decompress_page_payload(
        ctx.file,
        record,
        ctx.col.compression(),
        ctx.max_bytes,
        &mut ctx.scratch.decomp,
    )?;
    let (rep_bytes, def_bytes, values_bytes) = split_v1_page_payload(
        payload,
        descriptor.max_rep_level > 0,
        descriptor.max_def_level > 0,
    )?;
    let non_null_count = if let Some(tracker) = nested_tracker {
        let stats = decode_nested_page_levels(
            tracker,
            NestedLevelDecodeSpec {
                rep_bytes,
                def_bytes,
                page_num_values,
                col_bytes_per_row: ctx.col_bytes_per_row,
                max_bytes: ctx.max_bytes,
            },
            ctx.col,
            &mut ctx.scratch.levels,
        )?;
        tracker.record_page_encoding(enc, stats)?;
        stats.valid_leaf_entries
    } else {
        count_flat_def_levels(def_bytes, descriptor.max_def_level, page_num_values)?
    };
    validate_page_values(
        PageValuesSpec {
            encoding: enc,
            values_bytes,
            non_null_count,
            page_num_values,
            physical_type,
            col_bytes_per_row: ctx.col_bytes_per_row,
            is_decimal: ctx.is_decimal,
            dict_num_values,
        },
        &ctx.scratch.dict_byte_array_lens,
        &mut ctx.scratch.delta_prefix_lens,
        ctx.max_bytes,
        &mut ctx.scratch.total_dict_logical_bytes,
    )
}

fn validate_v2_data_page_payload(
    record: &PageRecord,
    v2: ParsedDataPageV2Header,
    dict_num_values: Option<u64>,
    nested_tracker: Option<&mut NestedLeafTracker<'_>>,
    ctx: &mut ColumnPayloadCtx<'_>,
) -> Result<()> {
    let physical_type = ctx.col.physical_type();
    let descriptor = &ctx.col.descriptor().descriptor;
    let enc = validate_data_page_encoding(v2.encoding, physical_type)?;
    let page_num_values = usize::try_from(v2.num_values)
        .map_err(|_err| Error::io("Parquet V2 page num_values overflow"))?;
    let rep_len =
        usize::try_from(v2.rep_len).map_err(|_err| Error::io("Parquet V2 rep_len overflow"))?;
    let def_len =
        usize::try_from(v2.def_len).map_err(|_err| Error::io("Parquet V2 def_len overflow"))?;
    let payload = read_and_decompress_page_payload(
        ctx.file,
        record,
        ctx.col.compression(),
        ctx.max_bytes,
        &mut ctx.scratch.decomp,
    )?;
    let (rep_bytes, after_rep) = payload
        .split_at_checked(rep_len)
        .ok_or_else(|| Error::io("Invalid Parquet V2 page: rep_len out of bounds"))?;
    let (def_bytes, values_bytes) = after_rep
        .split_at_checked(def_len)
        .ok_or_else(|| Error::io("Invalid Parquet V2 page: def_len out of bounds"))?;
    let non_null_count = if let Some(tracker) = nested_tracker {
        let stats = decode_nested_page_levels(
            tracker,
            NestedLevelDecodeSpec {
                rep_bytes,
                def_bytes,
                page_num_values,
                col_bytes_per_row: ctx.col_bytes_per_row,
                max_bytes: ctx.max_bytes,
            },
            ctx.col,
            &mut ctx.scratch.levels,
        )?;
        tracker.record_page_encoding(enc, stats)?;
        stats.valid_leaf_entries
    } else if descriptor.max_def_level > 0 && v2.num_nulls == 0 && def_bytes.is_empty() {
        page_num_values
    } else {
        let count = count_flat_def_levels(def_bytes, descriptor.max_def_level, page_num_values)?;
        let actual_nulls = u64::try_from(page_num_values.saturating_sub(count)).unwrap_or(u64::MAX);
        if descriptor.max_def_level > 0 && actual_nulls != v2.num_nulls {
            return Err(Error::io(format!(
                "Invalid Parquet DataPageV2: header num_nulls ({}) does not match decoded definition levels ({actual_nulls})",
                v2.num_nulls
            )));
        }
        count
    };
    validate_page_values(
        PageValuesSpec {
            encoding: enc,
            values_bytes,
            non_null_count,
            page_num_values,
            physical_type,
            col_bytes_per_row: ctx.col_bytes_per_row,
            is_decimal: ctx.is_decimal,
            dict_num_values,
        },
        &ctx.scratch.dict_byte_array_lens,
        &mut ctx.scratch.delta_prefix_lens,
        ctx.max_bytes,
        &mut ctx.scratch.total_dict_logical_bytes,
    )
}

fn validate_column_chunk_payloads(
    page_records: &[PageRecord],
    nested_steps: &[NestedStep],
    ctx: &mut ColumnPayloadCtx<'_>,
) -> Result<()> {
    let descriptor = &ctx.col.descriptor().descriptor;
    let max_rep_level = descriptor.max_rep_level;
    let leaf_is_optional = descriptor.primitive_type.field_info.repetition == Repetition::Optional;
    let mut dict_num_values: Option<u64> = None;
    let mut nested_tracker = (!nested_steps.is_empty())
        .then(|| NestedLeafTracker::new(nested_steps, max_rep_level, leaf_is_optional));

    for (page_idx, record) in page_records.iter().enumerate() {
        match record.header.kind {
            ParsedPageKind::Index => {}
            ParsedPageKind::Dictionary(hdr) => {
                if page_idx != 0 {
                    return Err(Error::io(
                        "Invalid Parquet column chunk: DICTIONARY_PAGE appears after first page",
                    ));
                }
                let payload = read_and_decompress_page_payload(
                    ctx.file,
                    record,
                    ctx.col.compression(),
                    ctx.max_bytes,
                    &mut ctx.scratch.decomp,
                )?;
                let n = validate_dict_page_payload(
                    payload,
                    hdr,
                    ctx.col.physical_type(),
                    &mut ctx.scratch.dict_byte_array_lens,
                )?;
                dict_num_values = Some(n);
            }
            ParsedPageKind::DataV1(v1) => validate_v1_data_page_payload(
                record,
                v1,
                dict_num_values,
                nested_tracker.as_mut(),
                ctx,
            )?,
            ParsedPageKind::DataV2(v2) => validate_v2_data_page_payload(
                record,
                v2,
                dict_num_values,
                nested_tracker.as_mut(),
                ctx,
            )?,
        }
    }

    if let Some(tracker) = nested_tracker {
        tracker.finalize_row_group(ctx.rg_rows_u64, ctx.struct_group_obs)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct PageValuesSpec<'a> {
    encoding: i32,
    values_bytes: &'a [u8],
    non_null_count: usize,
    page_num_values: usize,
    physical_type: PhysicalType,
    col_bytes_per_row: u64,
    is_decimal: bool,
    dict_num_values: Option<u64>,
}

fn validate_boolean_rle_values(
    rle_body: &[u8],
    non_null_count: usize,
    page_num_values: usize,
) -> Result<()> {
    decode_hybrid_rle_stream(rle_body, 1, non_null_count, |_, _| Ok(()))?;
    // `polars-parquet`'s `decode_optional_rle` iterates `HybridRleDecoder::new(rle_body, 1, page_num_values)`
    // until EOF or `page_num_values`; validate any trailing bytes up to `page_num_values` are well-formed.
    validate_hybrid_rle_syntax_prefix(rle_body, 1, page_num_values)
}

fn validate_page_values(
    spec: PageValuesSpec<'_>,
    dict_byte_array_lens: &[u32],
    delta_prefix_lens: &mut Vec<i64>,
    max_bytes: u64,
    total_dict_logical_bytes: &mut u64,
) -> Result<()> {
    match spec.encoding {
        ENCODING_PLAIN => validate_plain_values_payload(
            spec.values_bytes,
            spec.non_null_count,
            spec.physical_type,
            spec.is_decimal,
        ),
        ENCODING_RLE => {
            let Some((_, rle_body)) = spec.values_bytes.split_at_checked(4) else {
                return Err(Error::io(
                    "Invalid Parquet BOOLEAN RLE page: values buffer shorter than 4-byte length prefix",
                ));
            };
            validate_boolean_rle_values(rle_body, spec.non_null_count, spec.page_num_values)
        }
        ENCODING_PLAIN_DICTIONARY | ENCODING_RLE_DICTIONARY => {
            validate_dict_encoded_values_payload(
                spec,
                dict_byte_array_lens,
                max_bytes,
                total_dict_logical_bytes,
            )
        }
        ENCODING_BYTE_STREAM_SPLIT => validate_byte_stream_split_payload(
            spec.values_bytes,
            spec.non_null_count,
            spec.physical_type,
        ),
        ENCODING_DELTA_BINARY_PACKED => validate_delta_binary_packed_payload(
            spec.values_bytes,
            spec.non_null_count,
            spec.page_num_values,
            max_bytes,
        ),
        ENCODING_DELTA_LENGTH_BYTE_ARRAY => validate_delta_length_byte_array_payload(
            spec.values_bytes,
            spec.non_null_count,
            spec.page_num_values,
            spec.is_decimal,
            max_bytes,
        ),
        ENCODING_DELTA_BYTE_ARRAY => validate_delta_byte_array_payload(
            spec,
            max_bytes,
            delta_prefix_lens,
            total_dict_logical_bytes,
        ),
        other => Err(Error::io(format!(
            "Unsupported Parquet data page encoding ({other})"
        ))),
    }
}

fn validate_parquet_schema_types(
    fields: &[ParquetType],
    depth: usize,
    has_arrow_schema: bool,
) -> Result<()> {
    if depth > MAX_PARQUET_SCHEMA_DEPTH + 1 {
        return Err(Error::io(format!(
            "Parquet schema nesting depth exceeds maximum allowed limit of {MAX_PARQUET_SCHEMA_DEPTH}"
        )));
    }
    let mut seen_names: HashSet<&str> = HashSet::with_capacity(fields.len());
    for field in fields {
        let name = field.name();
        if !seen_names.insert(name) {
            return Err(Error::io(format!(
                "Invalid Parquet schema: duplicate sibling field name '{name}'"
            )));
        }
        match field {
            ParquetType::PrimitiveType(primitive) => {
                if matches!(primitive.physical_type, PhysicalType::FixedLenByteArray(0)) {
                    return Err(Error::io(
                        "Invalid Parquet FixedLenByteArray(0) physical type: length must be positive",
                    ));
                }
                if primitive.converted_type == Some(PrimitiveConvertedType::Interval) {
                    return Err(Error::io(
                        "Parquet INTERVAL converted type is not supported",
                    ));
                }
            }
            ParquetType::GroupType {
                field_info,
                logical_type,
                converted_type,
                fields: children,
            } => {
                if !has_arrow_schema
                    && field_info.repetition != Repetition::Repeated
                    && logical_type.is_none()
                    && matches!(
                        converted_type,
                        Some(GroupConvertedType::Map | GroupConvertedType::MapKeyValue)
                    )
                {
                    return Err(Error::io(
                        "Unsupported legacy Parquet MAP/MAP_KEY_VALUE converted type without LogicalType::MAP",
                    ));
                }
                let uses_to_list = field_info.repetition != Repetition::Repeated
                    && matches!(
                        (logical_type, converted_type),
                        (Some(GroupLogicalType::List | GroupLogicalType::Map), _)
                            | (None, Some(GroupConvertedType::List))
                    );
                if uses_to_list
                    && let Some(ParquetType::GroupType {
                        field_info: item_info,
                        fields: item_fields,
                        ..
                    }) = children.first()
                {
                    let parent_name = field_info.name.as_str();
                    let item_name = item_info.name.as_str();
                    // `polars-parquet`'s `to_list` slices `&item.name()[..parent_name.len()]`
                    // without checking `is_char_boundary` when `item.name().len() == parent_name.len() + 6`.
                    if item_fields.len() == 1
                        && item_name != "array"
                        && item_name.len() == parent_name.len().saturating_add("_tuple".len())
                        && !item_name.is_char_boundary(parent_name.len())
                    {
                        return Err(Error::io(
                            "Invalid Parquet LIST/MAP schema: child group name splits a UTF-8 codepoint boundary",
                        ));
                    }
                }
                validate_parquet_schema_types(children, depth + 1, has_arrow_schema)?;
            }
        }
    }
    Ok(())
}

fn validate_inferred_arrow_dtype_no_map(dtype: &ArrowDataType, depth: usize) -> Result<()> {
    if depth > MAX_PARQUET_SCHEMA_DEPTH + 1 {
        return Err(Error::io(format!(
            "Parquet schema nesting depth exceeds maximum allowed limit of {MAX_PARQUET_SCHEMA_DEPTH}"
        )));
    }
    match dtype {
        ArrowDataType::Map(_, _) => Err(Error::io(
            "Unsupported legacy Parquet MAP/MAP_KEY_VALUE converted type without LogicalType::MAP",
        )),
        ArrowDataType::List(child)
        | ArrowDataType::LargeList(child)
        | ArrowDataType::FixedSizeList(child, _) => {
            validate_inferred_arrow_dtype_no_map(child.dtype(), depth + 1)
        }
        ArrowDataType::Struct(fields) => {
            for field in fields {
                validate_inferred_arrow_dtype_no_map(field.dtype(), depth + 1)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn prevalidate_parquet_column_chunks_metadata(
    metadata: &FileMetadata,
    leaf_constraints: &[ParquetLeafConstraint],
    rg_col_overhead: u64,
    footer_start: u64,
    max_bytes: u64,
) -> Result<()> {
    let mut total_footer_uncompressed = 0u64;
    let mut total_footer_compressed = 0u64;
    let mut total_estimated_decoded = rg_col_overhead;
    let mut chunk_ranges: Vec<(u64, u64)> = Vec::new();

    for rg in &metadata.row_groups {
        let rg_rows_u64 = u64::try_from(rg.num_rows()).unwrap_or(u64::MAX);
        for (col_idx, col) in rg.parquet_columns().iter().enumerate() {
            let uncomp = u64::try_from(col.uncompressed_size()).map_err(|_err| {
                Error::io("Invalid negative uncompressed_size in Parquet column chunk")
            })?;
            let comp = u64::try_from(col.compressed_size()).map_err(|_err| {
                Error::io("Invalid negative compressed_size in Parquet column chunk")
            })?;
            let col_num_values = u64::try_from(col.num_values())
                .map_err(|_err| Error::io("Invalid negative num_values in Parquet column chunk"))?;
            let constraint = leaf_constraints.get(col_idx).copied().unwrap_or_default();
            let col_primitive = &col.descriptor().descriptor.primitive_type;
            let col_bytes_per_row =
                parquet_primitive_bytes_per_row(col_primitive).max(constraint.min_bytes_per_row);
            let col_est_bytes = col_num_values
                .max(rg_rows_u64)
                .saturating_mul(col_bytes_per_row);
            total_estimated_decoded = total_estimated_decoded.saturating_add(col_est_bytes);
            if total_estimated_decoded > max_bytes {
                return Err(Error::io(format!(
                    "Parquet estimated decoded size ({total_estimated_decoded} bytes) exceeds maximum allowed budget of {max_bytes} bytes"
                )));
            }
            if comp > max_bytes {
                return Err(Error::io(format!(
                    "Parquet column chunk compressed size ({comp} bytes) exceeds maximum allowed budget of {max_bytes} bytes"
                )));
            }

            let range = col.byte_range();
            if range.start < 4 || range.end > footer_start || range.start > range.end {
                return Err(Error::io(
                    "Invalid Parquet file: column chunk byte range is out of bounds",
                ));
            }
            chunk_ranges.push((range.start, range.end));

            total_footer_uncompressed = total_footer_uncompressed.saturating_add(uncomp);
            total_footer_compressed = total_footer_compressed.saturating_add(comp);
            if total_footer_uncompressed > max_bytes {
                return Err(Error::io(format!(
                    "Parquet total uncompressed size ({total_footer_uncompressed} bytes) exceeds maximum allowed budget of {max_bytes} bytes"
                )));
            }
            if total_footer_compressed > max_bytes {
                return Err(Error::io(format!(
                    "Parquet total compressed size ({total_footer_compressed} bytes) exceeds maximum allowed budget of {max_bytes} bytes"
                )));
            }
        }
    }

    chunk_ranges.sort_unstable_by_key(|&(start, _)| start);
    for pair in chunk_ranges.windows(2) {
        if let [(_, prev_end), (next_start, _)] = pair
            && *prev_end > *next_start
        {
            return Err(Error::io(
                "Invalid Parquet file: overlapping column chunk byte ranges detected",
            ));
        }
    }

    if total_footer_uncompressed >= MIN_RATIO_CHECK_BYTES
        && (total_footer_compressed == 0
            || total_footer_uncompressed / total_footer_compressed > MAX_PARQUET_COMPRESSION_RATIO)
    {
        return Err(Error::io(format!(
            "Parquet compression ratio exceeds maximum allowed ratio of {MAX_PARQUET_COMPRESSION_RATIO}x"
        )));
    }
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "prevalidates Parquet footer metadata, column chunk bounds, decoded footprint, and individual Thrift PageHeaders in a single pass"
)]
fn prevalidate_parquet_file(file: &mut File, max_bytes: u64) -> Result<()> {
    let file_len = file.metadata()?.len();
    if file_len < 12 {
        return Err(Error::io("Invalid Parquet file: file is too small"));
    }
    let footer_cap = MAX_PARQUET_FOOTER_BYTES.min(max_bytes.max(64 * 1024));
    let kv_cap = MAX_PARQUET_KV_METADATA_BYTES
        .min(usize::try_from(max_bytes.max(64 * 1024)).unwrap_or(MAX_PARQUET_KV_METADATA_BYTES));
    let max_file_len = max_bytes
        .saturating_add(footer_cap)
        .saturating_add(max_bytes.min(64 * 1024 * 1024));
    if file_len > max_file_len {
        return Err(Error::io(format!(
            "Parquet file size ({file_len} bytes) exceeds maximum allowed limit of {max_file_len} bytes"
        )));
    }

    let mut head_magic = [0u8; 4];
    file.read_exact(&mut head_magic)?;
    if &head_magic != PARQUET_MAGIC {
        return Err(Error::io(
            "Invalid Parquet file: missing leading 'PAR1' magic",
        ));
    }

    file.seek(SeekFrom::End(-8))?;
    let mut trailer = [0u8; 8];
    file.read_exact(&mut trailer)?;
    if trailer.get(4..8) != Some(PARQUET_MAGIC.as_slice()) {
        return Err(Error::io(
            "Invalid Parquet file: missing trailing 'PAR1' magic",
        ));
    }
    let footer_len = u64::from(trailer[0])
        | (u64::from(trailer[1]) << 8)
        | (u64::from(trailer[2]) << 16)
        | (u64::from(trailer[3]) << 24);
    if footer_len == 0 || footer_len > footer_cap || footer_len.saturating_add(12) > file_len {
        return Err(Error::io(format!(
            "Invalid Parquet footer length ({footer_len} bytes)"
        )));
    }
    let footer_start = file_len.saturating_sub(footer_len.saturating_add(8));
    let footer_len_usize =
        usize::try_from(footer_len).map_err(|_err| Error::io("Parquet footer length overflow"))?;
    file.seek(SeekFrom::Start(footer_start))?;
    prevalidate_parquet_footer_thrift(file, footer_len_usize, footer_start, kv_cap)?;

    file.seek(SeekFrom::Start(0))?;
    let metadata = read_metadata(file)
        .map_err(|error| Error::io(format!("Invalid Parquet footer metadata: {error}")))?;
    if metadata.num_rows > MAX_PARQUET_ROWS {
        return Err(Error::io(format!(
            "Parquet file row count ({}) exceeds maximum allowed limit of {MAX_PARQUET_ROWS}",
            metadata.num_rows
        )));
    }
    if metadata.row_groups.len() > MAX_PARQUET_ROW_GROUPS {
        return Err(Error::io(format!(
            "Parquet file row group count ({}) exceeds maximum allowed limit of {MAX_PARQUET_ROW_GROUPS}",
            metadata.row_groups.len()
        )));
    }
    let leaf_columns = metadata.schema_descr.columns();
    if leaf_columns.len() > MAX_PARQUET_COLUMNS {
        return Err(Error::io(format!(
            "Parquet file column count ({}) exceeds maximum allowed limit of {MAX_PARQUET_COLUMNS}",
            leaf_columns.len()
        )));
    }
    let has_arrow_schema = metadata.key_value_metadata().as_ref().is_some_and(|kvs| {
        kvs.iter()
            .any(|kv| kv.key == ARROW_SCHEMA_META_KEY && kv.value.is_some())
    });
    validate_parquet_schema_types(metadata.schema().fields(), 0, has_arrow_schema)?;
    let bytes_per_row = leaf_columns.iter().fold(0u64, |acc, col| {
        acc.saturating_add(parquet_primitive_bytes_per_row(
            &col.descriptor.primitive_type,
        ))
    });

    let mut total_rg_rows = 0usize;
    for rg in &metadata.row_groups {
        total_rg_rows = total_rg_rows.saturating_add(rg.num_rows());
        if total_rg_rows > MAX_PARQUET_ROWS {
            return Err(Error::io(format!(
                "Parquet file row group rows exceed maximum allowed limit of {MAX_PARQUET_ROWS}"
            )));
        }
    }
    let total_rows_u64 = u64::try_from(total_rg_rows.max(metadata.num_rows)).unwrap_or(u64::MAX);
    let schema_est_bytes = bytes_per_row.saturating_mul(total_rows_u64);
    if schema_est_bytes > max_bytes {
        return Err(Error::io(format!(
            "Parquet estimated decoded size ({schema_est_bytes} bytes) exceeds maximum allowed budget of {max_bytes} bytes"
        )));
    }
    let leaf_constraints =
        validate_parquet_arrow_schema_metadata(&metadata, total_rows_u64, max_bytes, kv_cap)?;
    let inferred_arrow_schema = infer_schema(&metadata)
        .map_err(|error| Error::io(format!("Invalid Parquet inferred Arrow schema: {error}")))?;
    let rg_col_count = metadata
        .row_groups
        .len()
        .saturating_mul(inferred_arrow_schema.len().max(1));
    if rg_col_count > MAX_PARQUET_PAGES {
        return Err(Error::io(format!(
            "Parquet row_groups × columns ({rg_col_count}) exceeds maximum allowed limit of {MAX_PARQUET_PAGES}"
        )));
    }
    let rg_col_overhead = u64::try_from(rg_col_count)
        .unwrap_or(u64::MAX)
        .saturating_mul(PARQUET_RG_COL_OVERHEAD_BYTES);
    if schema_est_bytes.saturating_add(rg_col_overhead) > max_bytes {
        return Err(Error::io(format!(
            "Parquet estimated decoded size and row-group metadata overhead ({}) exceed maximum allowed budget of {max_bytes} bytes",
            schema_est_bytes.saturating_add(rg_col_overhead)
        )));
    }
    for field in inferred_arrow_schema.iter_values() {
        validate_inferred_arrow_dtype_no_map(field.dtype(), 0)?;
        validate_fixed_size_list_schema_budget(field.dtype(), max_bytes, 0)?;
    }
    let nested_plan = build_nested_schema_plan(&metadata, &inferred_arrow_schema)?;

    // Validate all column chunk bounds, overlaps, compressed/uncompressed totals, and decoded
    // estimates upfront before reading or decompressing any pages.
    prevalidate_parquet_column_chunks_metadata(
        &metadata,
        &leaf_constraints,
        rg_col_overhead,
        footer_start,
        max_bytes,
    )?;

    let mut total_page_uncompressed = 0u64;
    let mut total_page_compressed = 0u64;
    let mut total_dict_estimated_bytes = 0u64;
    let mut total_page_estimated_decoded = 0u64;
    let mut total_pages = 0usize;
    let max_rows_u64 = u64::try_from(MAX_PARQUET_ROWS).unwrap_or(u64::MAX);
    let mut payload_scratch = PagePayloadScratch::new();
    let mut page_records: Vec<PageRecord> = Vec::new();

    for rg in &metadata.row_groups {
        let rg_rows_u64 = u64::try_from(rg.num_rows()).unwrap_or(u64::MAX);
        let mut struct_group_obs: Vec<Option<StructGroupObs>> =
            vec![None; nested_plan.num_struct_groups];
        for (col_idx, col) in rg.parquet_columns().iter().enumerate() {
            let col_num_values = u64::try_from(col.num_values())
                .map_err(|_err| Error::io("Invalid negative num_values in Parquet column chunk"))?;
            let constraint = leaf_constraints.get(col_idx).copied().unwrap_or_default();
            let col_primitive = &col.descriptor().descriptor.primitive_type;
            let col_bytes_per_row =
                parquet_primitive_bytes_per_row(col_primitive).max(constraint.min_bytes_per_row);
            let col_is_decimal =
                is_parquet_decimal_primitive(col_primitive) || constraint.is_decimal;
            let range = col.byte_range();

            // Inspect every actual PageHeader in this column chunk so forged advisory footer
            // metadata (`ColumnMetaData.total_uncompressed_size`) cannot hide page OOM bombs.
            page_records.clear();
            let mut cursor = range.start;
            let mut page_idx_in_chunk = 0usize;
            let mut first_page_dict_num_values: Option<u64> = None;
            let mut col_data_page_num_values = 0u64;
            let mut all_data_pages_dict_encoded = true;
            while cursor < range.end {
                total_pages = total_pages.saturating_add(1);
                if total_pages > MAX_PARQUET_PAGES {
                    return Err(Error::io(format!(
                        "Parquet file exceeds maximum allowed page count of {MAX_PARQUET_PAGES}"
                    )));
                }
                file.seek(SeekFrom::Start(cursor))?;
                let remaining = usize::try_from(range.end - cursor)
                    .unwrap_or(MAX_PARQUET_PAGE_HEADER_BYTES)
                    .min(MAX_PARQUET_PAGE_HEADER_BYTES);
                let page = read_parquet_page_header(file, remaining)?;
                if page_idx_in_chunk == 0 {
                    first_page_dict_num_values = page.dict_num_values();
                }
                match page.kind {
                    ParsedPageKind::DataV1(v1) => {
                        if !matches!(
                            v1.encoding,
                            Some(ENCODING_PLAIN_DICTIONARY | ENCODING_RLE_DICTIONARY)
                        ) {
                            all_data_pages_dict_encoded = false;
                        }
                    }
                    ParsedPageKind::DataV2(v2) => {
                        if !matches!(
                            v2.encoding,
                            Some(ENCODING_PLAIN_DICTIONARY | ENCODING_RLE_DICTIONARY)
                        ) {
                            all_data_pages_dict_encoded = false;
                        }
                    }
                    ParsedPageKind::Index | ParsedPageKind::Dictionary(_) => {}
                }
                page_idx_in_chunk = page_idx_in_chunk.saturating_add(1);
                let payload_offset = cursor
                    .checked_add(page.header_bytes)
                    .ok_or_else(|| Error::io("Parquet page offset overflow"))?;
                let page_end = payload_offset
                    .checked_add(page.compressed_page_size)
                    .ok_or_else(|| Error::io("Parquet page offset overflow"))?;
                if page_end > range.end {
                    return Err(Error::io(
                        "Invalid Parquet file: page payload extends past column chunk boundary",
                    ));
                }
                if page.compressed_page_size > max_bytes {
                    return Err(Error::io(format!(
                        "Parquet page compressed size ({} bytes) exceeds maximum allowed budget of {max_bytes} bytes",
                        page.compressed_page_size
                    )));
                }
                if col.compression() == Compression::Uncompressed
                    && page.compressed_page_size != page.uncompressed_page_size
                {
                    return Err(Error::io(format!(
                        "Invalid uncompressed Parquet page: compressed_page_size ({}) != uncompressed_page_size ({})",
                        page.compressed_page_size, page.uncompressed_page_size
                    )));
                }
                if let ParsedPageKind::DataV2(v2) = page.kind
                    && !v2.is_compressed
                    && page.compressed_page_size != page.uncompressed_page_size
                {
                    return Err(Error::io(
                        "Invalid uncompressed Parquet DataPageV2: uncompressed_page_size != compressed_page_size",
                    ));
                }
                if page.uncompressed_page_size >= MIN_RATIO_CHECK_BYTES
                    && (page.compressed_page_size == 0
                        || page.uncompressed_page_size / page.compressed_page_size
                            > MAX_PARQUET_COMPRESSION_RATIO)
                {
                    return Err(Error::io(format!(
                        "Parquet page compression ratio exceeds maximum allowed ratio of {MAX_PARQUET_COMPRESSION_RATIO}x"
                    )));
                }
                total_page_uncompressed =
                    total_page_uncompressed.saturating_add(page.uncompressed_page_size);
                total_page_compressed =
                    total_page_compressed.saturating_add(page.compressed_page_size);
                if total_page_uncompressed > max_bytes {
                    return Err(Error::io(format!(
                        "Parquet page uncompressed total ({total_page_uncompressed} bytes) exceeds maximum allowed budget of {max_bytes} bytes"
                    )));
                }
                if total_page_compressed > max_bytes {
                    return Err(Error::io(format!(
                        "Parquet page compressed total ({total_page_compressed} bytes) exceeds maximum allowed budget of {max_bytes} bytes"
                    )));
                }
                if let Some(dict_vals) = page.dict_num_values() {
                    if dict_vals > max_rows_u64 {
                        return Err(Error::io(format!(
                            "Parquet dictionary page num_values ({dict_vals}) exceeds maximum allowed limit of {MAX_PARQUET_ROWS}"
                        )));
                    }
                    let dict_entry_bytes = col_bytes_per_row.max(1);
                    total_dict_estimated_bytes = total_dict_estimated_bytes
                        .saturating_add(dict_vals.saturating_mul(dict_entry_bytes));
                    if total_dict_estimated_bytes > max_bytes {
                        return Err(Error::io(format!(
                            "Parquet dictionary page allocation ({total_dict_estimated_bytes} bytes) exceeds maximum allowed budget of {max_bytes} bytes"
                        )));
                    }
                }
                if let Some(data_vals) = page.data_num_values() {
                    col_data_page_num_values = col_data_page_num_values.saturating_add(data_vals);
                    total_page_estimated_decoded = total_page_estimated_decoded
                        .saturating_add(data_vals.saturating_mul(col_bytes_per_row));
                    if total_page_estimated_decoded > max_bytes {
                        return Err(Error::io(format!(
                            "Parquet page decoded value estimate ({total_page_estimated_decoded} bytes) exceeds maximum allowed budget of {max_bytes} bytes"
                        )));
                    }
                }
                page_records.push(PageRecord {
                    payload_offset,
                    header: page,
                });
                cursor = page_end;
            }
            if let Some(&constraint) = leaf_constraints.get(col_idx) {
                validate_leaf_page_constraints(
                    constraint,
                    rg_rows_u64,
                    col_num_values,
                    col_data_page_num_values,
                    first_page_dict_num_values,
                    all_data_pages_dict_encoded,
                )?;
            }
            if col_data_page_num_values != col_num_values {
                return Err(Error::io(format!(
                    "Invalid Parquet column chunk: sum of data page num_values ({col_data_page_num_values}) does not match ColumnMetaData.num_values ({col_num_values})"
                )));
            }
            let nested_steps = nested_plan
                .leaf_steps
                .get(col_idx)
                .map_or(&[][..], Vec::as_slice);
            if nested_steps.is_empty()
                && col.descriptor().descriptor.max_rep_level == 0
                && (col_num_values != rg_rows_u64 || col_data_page_num_values != rg_rows_u64)
            {
                return Err(Error::io(format!(
                    "Invalid Parquet flat column: value count (metadata={col_num_values}, pages={col_data_page_num_values}) does not match row group row count ({rg_rows_u64})"
                )));
            }
            let mut payload_ctx = ColumnPayloadCtx {
                file,
                col,
                col_bytes_per_row,
                is_decimal: col_is_decimal,
                rg_rows_u64,
                max_bytes,
                struct_group_obs: &mut struct_group_obs,
                scratch: &mut payload_scratch,
            };
            validate_column_chunk_payloads(&page_records, nested_steps, &mut payload_ctx)?;
        }
    }

    if total_page_uncompressed >= MIN_RATIO_CHECK_BYTES
        && (total_page_compressed == 0
            || total_page_uncompressed / total_page_compressed > MAX_PARQUET_COMPRESSION_RATIO)
    {
        return Err(Error::io(format!(
            "Parquet page compression ratio exceeds maximum allowed ratio of {MAX_PARQUET_COMPRESSION_RATIO}x"
        )));
    }

    file.seek(SeekFrom::Start(0))?;
    Ok(())
}

fn open_and_scan_parquet(file_name: &str, max_bytes: u64) -> Result<LazyFrame> {
    let mut file = open_regular_file(Path::new(file_name))?;
    prevalidate_parquet_file(&mut file, max_bytes)?;
    // Read directly from the already-validated file handle to prevent open-by-path TOCTOU.
    let df = ParquetReader::new(file)
        .read_parallel(ParallelStrategy::None)
        .set_rechunk(false)
        .finish()
        .map_err(|error| Error::io(error.to_string()))?;
    if !df.columns().iter().all(|c| c.len() == df.height()) {
        return Err(Error::io(
            "Invalid Parquet file: decoded column length does not match DataFrame height",
        ));
    }
    if df.height() > MAX_PARQUET_ROWS {
        return Err(Error::io(format!(
            "Parquet file exceeds maximum allowed row count of {MAX_PARQUET_ROWS}"
        )));
    }
    let max_bytes_usize = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    if df.estimated_size() > max_bytes_usize {
        return Err(Error::io(format!(
            "Parquet in-memory size exceeds maximum allowed limit of {max_bytes} bytes"
        )));
    }
    Ok(df.lazy())
}

rsql_driver::impl_dyn_driver!(Driver);

#[cfg(test)]
mod tests {
    use super::*;
    use polars::prelude::{Column, DataFrame, NamedFrom, ParquetWriter, Series};
    use std::io::Cursor;

    fn write_varint(out: &mut Vec<u8>, mut val: u64) {
        loop {
            let mut b = (val & 0x7f) as u8;
            val >>= 7;
            if val != 0 {
                b |= 0x80;
            }
            out.push(b);
            if val == 0 {
                break;
            }
        }
    }

    fn write_zigzag_i32(out: &mut Vec<u8>, val: i32) {
        let zig = ((val << 1) ^ (val >> 31)).cast_unsigned();
        write_varint(out, u64::from(zig));
    }

    fn write_zigzag_i64(out: &mut Vec<u8>, val: i64) {
        let zig = ((val << 1) ^ (val >> 63)).cast_unsigned();
        write_varint(out, zig);
    }

    fn write_field_header(out: &mut Vec<u8>, last_id: &mut i16, id: i16, field_type: u8) {
        let delta = id - *last_id;
        assert!(delta > 0 && delta < 16);
        let delta_u8 = u8::try_from(delta).expect("delta fits in u8");
        out.push((delta_u8 << 4) | (field_type & 0x0f));
        *last_id = id;
    }

    fn write_thrift_string(out: &mut Vec<u8>, s: &str) {
        write_varint(out, u64::try_from(s.len()).expect("len"));
        out.extend_from_slice(s.as_bytes());
    }

    fn write_list_header(out: &mut Vec<u8>, elem_type: u8, count: usize) {
        if let Ok(count_u8) = u8::try_from(count)
            && count_u8 < 15
        {
            out.push((count_u8 << 4) | (elem_type & 0x0f));
        } else {
            out.push(0xf0 | (elem_type & 0x0f));
            write_varint(out, u64::try_from(count).expect("count"));
        }
    }

    fn build_parquet_with_footer(data_body: &[u8], footer: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(PARQUET_MAGIC);
        out.extend_from_slice(data_body);
        out.extend_from_slice(footer);
        let footer_len = u32::try_from(footer.len()).expect("footer len");
        out.extend_from_slice(&[
            (footer_len & 0xff) as u8,
            ((footer_len >> 8) & 0xff) as u8,
            ((footer_len >> 16) & 0xff) as u8,
            ((footer_len >> 24) & 0xff) as u8,
        ]);
        out.extend_from_slice(PARQUET_MAGIC);
        out
    }

    fn write_root_schema_element(f: &mut Vec<u8>, num_children: i32) {
        let mut sl = 0i16;
        write_field_header(f, &mut sl, 4, 8);
        write_thrift_string(f, "root");
        write_field_header(f, &mut sl, 5, 5);
        write_zigzag_i32(f, num_children);
        f.push(0);
    }

    fn write_leaf_schema_element(
        f: &mut Vec<u8>,
        name: &str,
        physical_type: i32,
        type_length: Option<i32>,
    ) {
        let mut sl = 0i16;
        write_field_header(f, &mut sl, 1, 5);
        write_zigzag_i32(f, physical_type);
        if let Some(len) = type_length {
            write_field_header(f, &mut sl, 2, 5);
            write_zigzag_i32(f, len);
        }
        write_field_header(f, &mut sl, 3, 5);
        write_zigzag_i32(f, 0); // REQUIRED
        write_field_header(f, &mut sl, 4, 8);
        write_thrift_string(f, name);
        f.push(0);
    }

    fn write_column_meta_data(
        f: &mut Vec<u8>,
        physical_type: i32,
        num_rows: i64,
        data_page_offset: i64,
        dictionary_page_offset: Option<i64>,
        total_compressed_size: i64,
        total_uncompressed_size: i64,
    ) {
        let mut cml = 0i16;
        write_field_header(f, &mut cml, 1, 5);
        write_zigzag_i32(f, physical_type);
        write_field_header(f, &mut cml, 2, 9);
        write_list_header(f, 5, 1);
        write_zigzag_i32(f, 0);
        write_field_header(f, &mut cml, 3, 9);
        write_list_header(f, 8, 1);
        write_thrift_string(f, "c0");
        write_field_header(f, &mut cml, 4, 5);
        write_zigzag_i32(f, 0);
        write_field_header(f, &mut cml, 5, 6);
        write_zigzag_i64(f, num_rows);
        write_field_header(f, &mut cml, 6, 6);
        write_zigzag_i64(f, total_uncompressed_size);
        write_field_header(f, &mut cml, 7, 6);
        write_zigzag_i64(f, total_compressed_size);
        write_field_header(f, &mut cml, 9, 6);
        write_zigzag_i64(f, data_page_offset);
        if let Some(dict_off) = dictionary_page_offset {
            write_field_header(f, &mut cml, 11, 6);
            write_zigzag_i64(f, dict_off);
        }
        f.push(0);
    }

    fn build_single_col_footer(
        physical_type: i32,
        type_length: Option<i32>,
        num_rows: i64,
        data_page_offset: i64,
        dictionary_page_offset: Option<i64>,
        total_compressed_size: i64,
        total_uncompressed_size: i64,
    ) -> Vec<u8> {
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, 2);
        write_root_schema_element(&mut f, 1);
        write_leaf_schema_element(&mut f, "c0", physical_type, type_length);
        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, num_rows);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 1);

        let mut rgl = 0i16;
        write_field_header(&mut f, &mut rgl, 1, 9);
        write_list_header(&mut f, 12, 1);

        let mut ccl = 0i16;
        write_field_header(&mut f, &mut ccl, 2, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut ccl, 3, 12);
        write_column_meta_data(
            &mut f,
            physical_type,
            num_rows,
            data_page_offset,
            dictionary_page_offset,
            total_compressed_size,
            total_uncompressed_size,
        );
        f.push(0);

        write_field_header(&mut f, &mut rgl, 2, 6);
        write_zigzag_i64(&mut f, total_uncompressed_size.max(0));
        write_field_header(&mut f, &mut rgl, 3, 6);
        write_zigzag_i64(&mut f, num_rows);
        f.push(0);

        f.push(0);
        f
    }

    #[test]
    fn test_thrift_compact_rejects_huge_bool_list_without_hanging() {
        // Crafted PageHeader with unknown field 1 (LIST of BOOL type 2) claiming count = u64::MAX
        let mut huge_bool_list = Vec::new();
        huge_bool_list.push(0x19); // delta=1, type=LIST(9)
        huge_bool_list.push(0xf2); // size_nibble=15, elem_type=BOOL(2)
        write_varint(&mut huge_bool_list, u64::MAX);
        huge_bool_list.push(0x00);
        let mut cursor = Cursor::new(&huge_bool_list);
        assert!(read_parquet_page_header(&mut cursor, 1024).is_err());

        // Crafted PageHeader with unknown field 1 (LIST of invalid elem_type 1) claiming count = u64::MAX
        let mut invalid_elem_type = Vec::new();
        invalid_elem_type.push(0x19);
        invalid_elem_type.push(0xf1); // size_nibble=15, elem_type=1 (invalid)
        write_varint(&mut invalid_elem_type, u64::MAX);
        let mut cursor = Cursor::new(&invalid_elem_type);
        assert!(read_parquet_page_header(&mut cursor, 1024).is_err());

        // Crafted PageHeader with unknown field 1 (MAP of BOOL->BOOL) claiming count = u64::MAX
        let mut huge_bool_map = Vec::new();
        huge_bool_map.push(0x1b); // delta=1, type=MAP(11)
        write_varint(&mut huge_bool_map, u64::MAX);
        huge_bool_map.push(0x22); // key=BOOL(2), val=BOOL(2)
        let mut cursor = Cursor::new(&huge_bool_map);
        assert!(read_parquet_page_header(&mut cursor, 1024).is_err());

        // Unknown field 15 of LIST<BOOL> (elem_type 2) is rejected to prevent a Thrift parser
        // differential against `polars-parquet`'s `skip_till_depth`.
        let mut with_bool_list = Vec::new();
        let mut last_id = 0i16;
        write_field_header(&mut with_bool_list, &mut last_id, 1, 5); // type = DATA_PAGE (0)
        write_zigzag_i32(&mut with_bool_list, 0);
        write_field_header(&mut with_bool_list, &mut last_id, 2, 5); // uncompressed_page_size
        write_zigzag_i32(&mut with_bool_list, 128);
        write_field_header(&mut with_bool_list, &mut last_id, 3, 5); // compressed_page_size
        write_zigzag_i32(&mut with_bool_list, 64);
        write_field_header(&mut with_bool_list, &mut last_id, 5, 12); // data_page_header
        let mut dp_last = 0i16;
        write_field_header(&mut with_bool_list, &mut dp_last, 1, 5); // num_values = 4
        write_zigzag_i32(&mut with_bool_list, 4);
        with_bool_list.push(0x00); // end data_page_header
        write_field_header(&mut with_bool_list, &mut last_id, 15, 9); // unknown field 15: LIST
        with_bool_list.push(0x32); // count=3, elem_type=BOOL(2)
        with_bool_list.extend_from_slice(&[1, 0, 1]); // 3 boolean bytes
        with_bool_list.push(0x00); // stop
        let mut cursor = Cursor::new(&with_bool_list);
        assert!(read_parquet_page_header(&mut cursor, 1024).is_err());

        // Unknown SET (10), MAP (11), and UUID (13) fields are also rejected to match
        // `polars-parquet`'s `skip_till_depth`.
        for (type_id, body) in [
            (10u8, &[0x15u8, 0x02][..]),
            (11u8, &[0x00u8][..]),
            (13u8, &[0u8; 16][..]),
        ] {
            let mut unsupported = Vec::new();
            let mut lid = 0i16;
            write_field_header(&mut unsupported, &mut lid, 1, 5);
            write_zigzag_i32(&mut unsupported, 0);
            write_field_header(&mut unsupported, &mut lid, 2, 5);
            write_zigzag_i32(&mut unsupported, 128);
            write_field_header(&mut unsupported, &mut lid, 3, 5);
            write_zigzag_i32(&mut unsupported, 64);
            write_field_header(&mut unsupported, &mut lid, 5, 12);
            let mut dl = 0i16;
            write_field_header(&mut unsupported, &mut dl, 1, 5);
            write_zigzag_i32(&mut unsupported, 4);
            unsupported.push(0x00);
            write_field_header(&mut unsupported, &mut lid, 15, type_id);
            unsupported.extend_from_slice(body);
            unsupported.push(0x00);
            let mut cursor = Cursor::new(&unsupported);
            assert!(read_parquet_page_header(&mut cursor, 1024).is_err());
        }

        // Valid PageHeader with unknown field 15 (LIST of 3 I32 elements) parses cleanly.
        let mut valid_with_i32_list = Vec::new();
        let mut last_id = 0i16;
        write_field_header(&mut valid_with_i32_list, &mut last_id, 1, 5);
        write_zigzag_i32(&mut valid_with_i32_list, 0);
        write_field_header(&mut valid_with_i32_list, &mut last_id, 2, 5);
        write_zigzag_i32(&mut valid_with_i32_list, 128);
        write_field_header(&mut valid_with_i32_list, &mut last_id, 3, 5);
        write_zigzag_i32(&mut valid_with_i32_list, 64);
        write_field_header(&mut valid_with_i32_list, &mut last_id, 5, 12);
        let mut dp_last = 0i16;
        write_field_header(&mut valid_with_i32_list, &mut dp_last, 1, 5);
        write_zigzag_i32(&mut valid_with_i32_list, 4);
        valid_with_i32_list.push(0x00);
        write_field_header(&mut valid_with_i32_list, &mut last_id, 15, 9); // unknown field 15: LIST
        valid_with_i32_list.push(0x35); // count=3, elem_type=I32(5)
        write_zigzag_i32(&mut valid_with_i32_list, 1);
        write_zigzag_i32(&mut valid_with_i32_list, 2);
        write_zigzag_i32(&mut valid_with_i32_list, 3);
        valid_with_i32_list.push(0x00);
        let mut cursor = Cursor::new(&valid_with_i32_list);
        let parsed = read_parquet_page_header(&mut cursor, 1024).expect("valid page header");
        assert_eq!(parsed.uncompressed_page_size, 128);
        assert_eq!(parsed.compressed_page_size, 64);
    }

    #[test]
    fn test_rejects_negative_parquet_footer_offsets_and_sizes() {
        let cases = [
            ("neg_data_offset", -1, None, 1, 1),
            ("neg_comp_size", 4, None, -1, 1),
            ("neg_dict_offset", 4, Some(-1), 1, 1),
            ("neg_uncomp_size", 4, None, 1, -1),
            ("overflow_offset_len", i64::MAX, None, 16, 16),
        ];

        for (name, data_off, dict_off, comp, uncomp) in cases {
            let footer = build_single_col_footer(2, None, 1, data_off, dict_off, comp, uncomp);
            let file_bytes = build_parquet_with_footer(&[0u8; 16], &footer);
            let path = std::env::temp_dir().join(format!(
                "rsql_parquet_test_{name}_{}.parquet",
                std::process::id()
            ));
            std::fs::write(&path, file_bytes).expect("write");
            let res = open_and_scan_parquet(&path.to_string_lossy(), 16 * 1024 * 1024);
            drop(std::fs::remove_file(&path));
            assert!(res.is_err(), "expected error for case {name}");
        }
    }

    #[test]
    fn test_rejects_excess_parquet_columns() {
        let cols = MAX_PARQUET_COLUMNS + 1;
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, cols + 1);
        write_root_schema_element(&mut f, i32::try_from(cols).expect("cols"));
        for i in 0..cols {
            write_leaf_schema_element(&mut f, &format!("c{i}"), 2, None);
        }
        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 0);
        f.push(0);

        let file_bytes = build_parquet_with_footer(&[], &f);
        let path = std::env::temp_dir().join(format!(
            "rsql_parquet_test_excess_cols_{}.parquet",
            std::process::id()
        ));
        std::fs::write(&path, file_bytes).expect("write");
        let res = open_and_scan_parquet(&path.to_string_lossy(), 16 * 1024 * 1024);
        drop(std::fs::remove_file(&path));
        assert!(res.is_err());
    }

    #[test]
    fn test_rejects_rle_and_fixed_len_decoded_footprint_oom() {
        // 1. Real RLE/dictionary-compressed Parquet file whose decoded Int64 columns (100k * 10 * 8 = 8 MB)
        // exceed a 1 MiB budget even though the compressed Parquet file is only a few KiB on disk.
        let rows = 100_000usize;
        let columns: Vec<Column> = (0..10)
            .map(|i| Series::new(format!("c{i}").into(), vec![42i64; rows]).into())
            .collect();
        let mut df = DataFrame::new_infer_height(columns).expect("df");
        let rle_path = std::env::temp_dir().join(format!(
            "rsql_parquet_test_rle_oom_{}.parquet",
            std::process::id()
        ));
        let file = File::create(&rle_path).expect("create");
        let _ = ParquetWriter::new(file).finish(&mut df).expect("write");
        let mut check_file = File::open(&rle_path).expect("open");
        let prevalidate_res = prevalidate_parquet_file(&mut check_file, 1024 * 1024);
        drop(check_file);
        drop(std::fs::remove_file(&rle_path));
        assert!(prevalidate_res.is_err());

        // 2. FixedLenByteArray(1024) × 2000 rows = 2 MiB decoded rejected against 1 MiB budget
        // even when advisory compressed/uncompressed sizes are tiny.
        let flba_footer = build_single_col_footer(7, Some(1024), 2_000, 4, None, 16, 16);
        let file_bytes = build_parquet_with_footer(&[0u8; 16], &flba_footer);
        let flba_path = std::env::temp_dir().join(format!(
            "rsql_parquet_test_flba_oom_{}.parquet",
            std::process::id()
        ));
        std::fs::write(&flba_path, file_bytes).expect("write");
        let mut check_file = File::open(&flba_path).expect("open");
        let flba_res = prevalidate_parquet_file(&mut check_file, 1024 * 1024);
        drop(check_file);
        drop(std::fs::remove_file(&flba_path));
        assert!(flba_res.is_err());
    }

    fn run_parquet_bytes(name: &str, bytes: &[u8]) -> Result<LazyFrame> {
        let path = std::env::temp_dir().join(format!(
            "rsql_parquet_test_{name}_{}.parquet",
            std::process::id()
        ));
        std::fs::write(&path, bytes)?;
        let res = open_and_scan_parquet(&path.to_string_lossy(), 16 * 1024 * 1024);
        drop(std::fs::remove_file(&path));
        res
    }

    #[test]
    fn test_rejects_thrift_wire_type_differential_on_file_metadata_field_5() {
        // Encode FileMetaData field 5 (key_value_metadata, normally LIST) as DOUBLE (wire type 7)
        // containing bytes that `polars-parquet`'s `read_list` would decode as a massive list.
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, 2);
        write_root_schema_element(&mut f, 1);
        write_leaf_schema_element(&mut f, "c0", 2, None);
        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 0);
        write_field_header(&mut f, &mut last, 5, 7); // DOUBLE instead of LIST
        f.extend_from_slice(&[0xfc, 0xff, 0xff, 0xff, 0xff, 0x07, 0x00, 0x00]);
        f.push(0);

        let file_bytes = build_parquet_with_footer(&[], &f);
        assert!(run_parquet_bytes("kv_double_wire_type", &file_bytes).is_err());
    }

    #[test]
    fn test_rejects_non_bool_logical_type_fields_in_schema_element() {
        // SchemaElement with LogicalType::TIMESTAMP (field 8) whose isAdjustedToUTC (field 1)
        // is encoded as I32 (wire type 5) instead of BOOL (1|2), which panics in polars-parquet.
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, 2);
        write_root_schema_element(&mut f, 1);

        let mut sl = 0i16;
        write_field_header(&mut f, &mut sl, 1, 5);
        write_zigzag_i32(&mut f, 2); // INT64
        write_field_header(&mut f, &mut sl, 3, 5);
        write_zigzag_i32(&mut f, 0); // REQUIRED
        write_field_header(&mut f, &mut sl, 4, 8);
        write_thrift_string(&mut f, "ts");
        write_field_header(&mut f, &mut sl, 10, 12); // LogicalType
        let mut lt = 0i16;
        write_field_header(&mut f, &mut lt, 8, 12); // TIMESTAMP
        let mut ts = 0i16;
        write_field_header(&mut f, &mut ts, 1, 5); // isAdjustedToUTC wrongly encoded as I32
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut ts, 2, 12); // TimeUnit::MICROS
        let mut tu = 0i16;
        write_field_header(&mut f, &mut tu, 2, 12);
        f.push(0); // end MicroSeconds
        f.push(0); // end TimeUnit
        f.push(0); // end TimestampType
        f.push(0); // end LogicalType
        f.push(0); // end SchemaElement

        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 0);
        f.push(0);

        let file_bytes = build_parquet_with_footer(&[], &f);
        assert!(run_parquet_bytes("bad_logical_bool", &file_bytes).is_err());
    }

    #[test]
    fn test_rejects_huge_dictionary_page_num_values_and_v2_level_len_overflow() {
        // 1. DictionaryPageHeader.num_values = i32::MAX with tiny compressed payload
        let mut dict_page = Vec::new();
        let mut pl = 0i16;
        write_field_header(&mut dict_page, &mut pl, 1, 5); // PageType::DICTIONARY_PAGE (2)
        write_zigzag_i32(&mut dict_page, 2);
        write_field_header(&mut dict_page, &mut pl, 2, 5); // uncompressed_page_size = 8
        write_zigzag_i32(&mut dict_page, 8);
        write_field_header(&mut dict_page, &mut pl, 3, 5); // compressed_page_size = 8
        write_zigzag_i32(&mut dict_page, 8);
        write_field_header(&mut dict_page, &mut pl, 7, 12); // dictionary_page_header
        let mut dl = 0i16;
        write_field_header(&mut dict_page, &mut dl, 1, 5); // num_values = i32::MAX
        write_zigzag_i32(&mut dict_page, i32::MAX);
        write_field_header(&mut dict_page, &mut dl, 2, 5); // encoding = PLAIN (0)
        write_zigzag_i32(&mut dict_page, 0);
        dict_page.push(0); // end DictionaryPageHeader
        dict_page.push(0); // end PageHeader
        dict_page.extend_from_slice(&[0u8; 8]);

        let total_len = i64::try_from(dict_page.len()).expect("len");
        let footer = build_single_col_footer(6, None, 1, 4, Some(4), total_len, total_len);
        let file_bytes = build_parquet_with_footer(&dict_page, &footer);
        assert!(run_parquet_bytes("huge_dict_num_values", &file_bytes).is_err());

        // 2. DataPageHeaderV2 with def_len + rep_len overflowing i32
        let mut v2_page = Vec::new();
        let mut pl = 0i16;
        write_field_header(&mut v2_page, &mut pl, 1, 5); // PageType::DATA_PAGE_V2 (3)
        write_zigzag_i32(&mut v2_page, 3);
        write_field_header(&mut v2_page, &mut pl, 2, 5); // uncompressed_page_size = 16
        write_zigzag_i32(&mut v2_page, 16);
        write_field_header(&mut v2_page, &mut pl, 3, 5); // compressed_page_size = 16
        write_zigzag_i32(&mut v2_page, 16);
        write_field_header(&mut v2_page, &mut pl, 8, 12); // data_page_header_v2
        let mut v2l = 0i16;
        write_field_header(&mut v2_page, &mut v2l, 1, 5); // num_values = 1
        write_zigzag_i32(&mut v2_page, 1);
        write_field_header(&mut v2_page, &mut v2l, 2, 5); // num_nulls = 0
        write_zigzag_i32(&mut v2_page, 0);
        write_field_header(&mut v2_page, &mut v2l, 3, 5); // num_rows = 1
        write_zigzag_i32(&mut v2_page, 1);
        write_field_header(&mut v2_page, &mut v2l, 4, 5); // encoding = PLAIN (0)
        write_zigzag_i32(&mut v2_page, 0);
        write_field_header(&mut v2_page, &mut v2l, 5, 5); // def_len = i32::MAX
        write_zigzag_i32(&mut v2_page, i32::MAX);
        write_field_header(&mut v2_page, &mut v2l, 6, 5); // rep_len = 1
        write_zigzag_i32(&mut v2_page, 1);
        v2_page.push(0); // end DataPageHeaderV2
        v2_page.push(0); // end PageHeader
        let mut cursor = Cursor::new(&v2_page);
        assert!(read_parquet_page_header(&mut cursor, 1024).is_err());
    }

    #[test]
    fn test_rejects_deeply_nested_parquet_schema_elements() {
        let depth = MAX_PARQUET_SCHEMA_DEPTH + 10;
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, depth + 1);
        write_root_schema_element(&mut f, 1);
        for level in 1..depth {
            let mut sl = 0i16;
            write_field_header(&mut f, &mut sl, 3, 5);
            write_zigzag_i32(&mut f, 1); // OPTIONAL
            write_field_header(&mut f, &mut sl, 4, 8);
            write_thrift_string(&mut f, &format!("g{level}"));
            write_field_header(&mut f, &mut sl, 5, 5);
            write_zigzag_i32(&mut f, 1);
            f.push(0);
        }
        write_leaf_schema_element(&mut f, "leaf", 2, None);
        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 0);
        f.push(0);

        let file_bytes = build_parquet_with_footer(&[], &f);
        assert!(run_parquet_bytes("deep_schema_depth", &file_bytes).is_err());
    }

    #[test]
    fn test_rejects_invalid_nested_byte_array_decimal_precision_and_scale() {
        let cases = [
            ("dec_p39_logical", 39, 0, true),
            ("dec_p0_logical", 0, 0, true),
            ("dec_s_gt_p_logical", 10, 20, true),
            ("dec_p39_converted", 39, 0, false),
            ("dec_s_gt_p_converted", 10, 20, false),
        ];

        for (name, precision, scale, use_logical) in cases {
            let mut f = Vec::new();
            let mut last = 0i16;
            write_field_header(&mut f, &mut last, 1, 5);
            write_zigzag_i32(&mut f, 1);
            write_field_header(&mut f, &mut last, 2, 9);
            write_list_header(&mut f, 12, 3);
            write_root_schema_element(&mut f, 1);
            // Group wrapping the ByteArray decimal
            let mut gl = 0i16;
            write_field_header(&mut f, &mut gl, 3, 5);
            write_zigzag_i32(&mut f, 1); // OPTIONAL
            write_field_header(&mut f, &mut gl, 4, 8);
            write_thrift_string(&mut f, "grp");
            write_field_header(&mut f, &mut gl, 5, 5);
            write_zigzag_i32(&mut f, 1);
            f.push(0);

            // Leaf BYTE_ARRAY (6) with invalid decimal params
            let mut sl = 0i16;
            write_field_header(&mut f, &mut sl, 1, 5);
            write_zigzag_i32(&mut f, 6); // BYTE_ARRAY
            write_field_header(&mut f, &mut sl, 3, 5);
            write_zigzag_i32(&mut f, 1); // OPTIONAL
            write_field_header(&mut f, &mut sl, 4, 8);
            write_thrift_string(&mut f, "d");
            if use_logical {
                write_field_header(&mut f, &mut sl, 10, 12); // LogicalType
                let mut lt = 0i16;
                write_field_header(&mut f, &mut lt, 5, 12); // DECIMAL
                let mut dl = 0i16;
                write_field_header(&mut f, &mut dl, 1, 5);
                write_zigzag_i32(&mut f, scale);
                write_field_header(&mut f, &mut dl, 2, 5);
                write_zigzag_i32(&mut f, precision);
                f.push(0); // end DecimalType
                f.push(0); // end LogicalType
            } else {
                write_field_header(&mut f, &mut sl, 6, 5); // ConvertedType::DECIMAL (5)
                write_zigzag_i32(&mut f, 5);
                write_field_header(&mut f, &mut sl, 7, 5);
                write_zigzag_i32(&mut f, scale);
                write_field_header(&mut f, &mut sl, 8, 5);
                write_zigzag_i32(&mut f, precision);
            }
            f.push(0); // end leaf SchemaElement

            write_field_header(&mut f, &mut last, 3, 6);
            write_zigzag_i64(&mut f, 0);
            write_field_header(&mut f, &mut last, 4, 9);
            write_list_header(&mut f, 12, 0);
            f.push(0);

            let file_bytes = build_parquet_with_footer(&[], &f);
            assert!(
                run_parquet_bytes(name, &file_bytes).is_err(),
                "expected error for {name}"
            );
        }
    }

    fn encode_base64_standard(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = u32::from(*chunk.first().unwrap_or(&0));
            let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
            let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
            let triple = (b0 << 16) | (b1 << 8) | b2;
            let idx0 = usize::try_from((triple >> 18) & 0x3f).unwrap_or(0);
            let idx1 = usize::try_from((triple >> 12) & 0x3f).unwrap_or(0);
            let idx2 = usize::try_from((triple >> 6) & 0x3f).unwrap_or(0);
            let idx3 = usize::try_from(triple & 0x3f).unwrap_or(0);
            out.push(char::from(*TABLE.get(idx0).unwrap_or(&b'A')));
            out.push(char::from(*TABLE.get(idx1).unwrap_or(&b'A')));
            if chunk.len() > 1 {
                out.push(char::from(*TABLE.get(idx2).unwrap_or(&b'A')));
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(char::from(*TABLE.get(idx3).unwrap_or(&b'A')));
            } else {
                out.push('=');
            }
        }
        out
    }

    fn build_footer_with_kv(kv_entries: &[(&str, &str)]) -> Vec<u8> {
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, 2);
        write_root_schema_element(&mut f, 1);
        write_leaf_schema_element(&mut f, "c0", 2, None);
        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 0);
        write_field_header(&mut f, &mut last, 5, 9);
        write_list_header(&mut f, 12, kv_entries.len());
        for &(k, v) in kv_entries {
            let mut kvl = 0i16;
            write_field_header(&mut f, &mut kvl, 1, 8);
            write_thrift_string(&mut f, k);
            write_field_header(&mut f, &mut kvl, 2, 8);
            write_thrift_string(&mut f, v);
            f.push(0);
        }
        f.push(0);
        f
    }

    const fn u16_to_le(v: u16) -> [u8; 2] {
        [(v & 0xff) as u8, ((v >> 8) & 0xff) as u8]
    }

    const fn u32_to_le(v: u32) -> [u8; 4] {
        [
            (v & 0xff) as u8,
            ((v >> 8) & 0xff) as u8,
            ((v >> 16) & 0xff) as u8,
            ((v >> 24) & 0xff) as u8,
        ]
    }

    const fn u64_to_le(v: u64) -> [u8; 8] {
        [
            (v & 0xff) as u8,
            ((v >> 8) & 0xff) as u8,
            ((v >> 16) & 0xff) as u8,
            ((v >> 24) & 0xff) as u8,
            ((v >> 32) & 0xff) as u8,
            ((v >> 40) & 0xff) as u8,
            ((v >> 48) & 0xff) as u8,
            ((v >> 56) & 0xff) as u8,
        ]
    }

    fn expect_parquet_err(name: &str, bytes: &[u8]) -> Error {
        run_parquet_bytes(name, bytes)
            .err()
            .expect("expected error")
    }

    struct MiniFbBuilder {
        buf: Vec<u8>,
    }

    impl MiniFbBuilder {
        const fn new() -> Self {
            Self { buf: Vec::new() }
        }

        fn align(&mut self, align: usize) {
            while !self.buf.len().is_multiple_of(align) {
                self.buf.push(0);
            }
        }

        fn push_u16(&mut self, v: u16) {
            self.buf.extend_from_slice(&u16_to_le(v));
        }

        fn push_u32(&mut self, v: u32) {
            self.buf.extend_from_slice(&u32_to_le(v));
        }

        fn push_i32(&mut self, v: i32) {
            self.buf.extend_from_slice(&u32_to_le(v.cast_unsigned()));
        }

        fn write_string(&mut self, s: &str) -> usize {
            self.align(4);
            let off = self.buf.len();
            self.push_u32(u32::try_from(s.len()).expect("len"));
            self.buf.extend_from_slice(s.as_bytes());
            self.buf.push(0);
            off
        }

        fn write_table(&mut self, slots: &[u16], body: &[u8]) -> usize {
            self.align(2);
            let vtable_off = self.buf.len();
            let vtable_len = u16::try_from(4 + slots.len() * 2).expect("vt len");
            let obj_size = u16::try_from(4 + body.len()).expect("obj size");
            self.push_u16(vtable_len);
            self.push_u16(obj_size);
            for &s in slots {
                self.push_u16(s);
            }
            self.align(4);
            let obj_off = self.buf.len();
            let soff = i32::try_from(obj_off - vtable_off).expect("soff");
            self.push_i32(soff);
            self.buf.extend_from_slice(body);
            obj_off
        }

        fn patch_u32_rel(&mut self, pos: usize, target: usize) {
            let rel = u32::try_from(target.checked_sub(pos).expect("forward")).expect("u32");
            if let Some(slot) = self.buf.get_mut(pos..pos + 4) {
                slot.copy_from_slice(&u32_to_le(rel));
            }
        }

        fn write_empty_table(&mut self) -> usize {
            self.write_table(&[], &[])
        }

        fn write_kv(&mut self, key: &str, val: &str) -> usize {
            let obj_off = self.write_table(&[4, 8], &[0u8; 8]);
            let k_off = self.write_string(key);
            let v_off = self.write_string(val);
            self.patch_u32_rel(obj_off + 4, k_off);
            self.patch_u32_rel(obj_off + 8, v_off);
            obj_off
        }

        fn write_timestamp_table(&mut self, tz: &str) -> usize {
            // Timestamp: slot 0 = unit (i16, Microsecond=2), slot 1 = timezone (string offset)
            let [u0, u1] = u16_to_le(2);
            let body = [u0, u1, 0, 0, 0, 0, 0, 0];
            let obj_off = self.write_table(&[4, 8], &body);
            let tz_off = self.write_string(tz);
            self.patch_u32_rel(obj_off + 8, tz_off);
            obj_off
        }

        fn write_dict_encoding(&mut self, id: i64, bit_width: i32, is_signed: bool) -> usize {
            // DictionaryEncoding: slot 0 = id (i64), slot 1 = indexType (table offset)
            let id_b = u64_to_le(id.cast_unsigned());
            let body = [
                id_b[0], id_b[1], id_b[2], id_b[3], id_b[4], id_b[5], id_b[6], id_b[7], 0, 0, 0, 0,
            ];
            let obj_off = self.write_table(&[4, 12], &body);
            // Int: slot 0 = bitWidth (i32), slot 1 = is_signed (bool)
            let bw_b = u32_to_le(bit_width.cast_unsigned());
            let int_body = [
                bw_b[0],
                bw_b[1],
                bw_b[2],
                bw_b[3],
                u8::from(is_signed),
                0,
                0,
                0,
            ];
            let int_off = self.write_table(&[4, 8], &int_body);
            self.patch_u32_rel(obj_off + 12, int_off);
            obj_off
        }
    }

    fn build_single_field_arrow_schema_b64(
        field_name: &str,
        type_tag: u8,
        tz: Option<&str>,
        with_dict: Option<(i64, i32, bool)>,
        metadata: &[(&str, &str)],
        use_continuation: bool,
    ) -> String {
        let mut fb = MiniFbBuilder::new();
        // Root u32 offset placeholder at byte 0.
        fb.push_u32(0);

        // Message: slot 0 = version (i16=4/V5), slot 1 = header_type (u8=1/Schema), slot 2 = header (u32)
        let [v0, v1] = u16_to_le(4);
        let msg_body = [v0, v1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let msg_off = fb.write_table(&[4, 6, 8], &msg_body);
        fb.patch_u32_rel(0, msg_off);

        // Schema: slot 0 = endianness (0=Little), slot 1 = fields (vec offset)
        let schema_off = fb.write_table(&[0, 4], &[0u8; 4]);
        fb.patch_u32_rel(msg_off + 8, schema_off);

        // Fields vector with 1 entry (patched after writing Field)
        fb.align(4);
        let fields_vec_off = fb.buf.len();
        fb.push_u32(1);
        let field_slot_pos = fb.buf.len();
        fb.push_u32(0);
        fb.patch_u32_rel(schema_off + 4, fields_vec_off);

        // Field slots: 0=name, 1=nullable, 2=type_type, 3=type, 4=dictionary, 5=children, 6=custom_metadata
        let field_body = [
            0, 0, 0, 0, 1, type_tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        let dict_slot = if with_dict.is_some() { 16 } else { 0 };
        let md_slot = if metadata.is_empty() { 0 } else { 20 };
        let field_off = fb.write_table(&[4, 8, 9, 12, dict_slot, 0, md_slot], &field_body);
        fb.patch_u32_rel(field_slot_pos, field_off);

        let name_off = fb.write_string(field_name);
        fb.patch_u32_rel(field_off + 4, name_off);

        let type_off = if let Some(tz_str) = tz {
            fb.write_timestamp_table(tz_str)
        } else {
            fb.write_empty_table()
        };
        fb.patch_u32_rel(field_off + 12, type_off);

        if let Some((id, bits, signed)) = with_dict {
            let dict_off = fb.write_dict_encoding(id, bits, signed);
            fb.patch_u32_rel(field_off + 16, dict_off);
        }

        if !metadata.is_empty() {
            let kv_vec_placeholder_off = {
                fb.align(4);
                let vec_off = fb.buf.len();
                fb.push_u32(u32::try_from(metadata.len()).expect("md len"));
                for _ in metadata {
                    fb.push_u32(0);
                }
                vec_off
            };
            fb.patch_u32_rel(field_off + 20, kv_vec_placeholder_off);
            for (idx, &(k, v)) in metadata.iter().enumerate() {
                let kv_off = fb.write_kv(k, v);
                fb.patch_u32_rel(kv_vec_placeholder_off + 4 + idx * 4, kv_off);
            }
        }

        let mut payload = Vec::new();
        if use_continuation {
            payload.extend_from_slice(&[0xFF; 4]);
            let len_u32 = u32::try_from(fb.buf.len()).expect("fb len");
            payload.extend_from_slice(&u32_to_le(len_u32));
        }
        payload.extend_from_slice(&fb.buf);
        encode_base64_standard(&payload)
    }

    #[test]
    fn test_rejects_short_and_todo_arrow_schema_metadata() {
        // 1. Short/empty base64 payloads that previously panicked on unchecked slice indexing
        for (name, encoded) in [
            ("arrow_schema_empty", ""),
            ("arrow_schema_3bytes", "////"),
            ("arrow_schema_short_cont", "//////8="),
        ] {
            let footer = build_footer_with_kv(&[(ARROW_SCHEMA_META_KEY, encoded)]);
            let bytes = build_parquet_with_footer(&[], &footer);
            assert!(
                run_parquet_bytes(name, &bytes).is_err(),
                "expected error for {name}"
            );
        }

        // 2. RunEndEncoded (22), ListView (25), LargeListView (26) hit `todo!()` in polars-arrow
        for (name, tag) in [
            ("arrow_schema_ree", 22u8),
            ("arrow_schema_listview", 25u8),
            ("arrow_schema_largelistview", 26u8),
        ] {
            let encoded = build_single_field_arrow_schema_b64("c0", tag, None, None, &[], true);
            let bytes = build_parquet_with_footer(
                &[],
                &build_footer_with_kv(&[(ARROW_SCHEMA_META_KEY, &encoded)]),
            );
            let err = expect_parquet_err(name, &bytes);
            assert!(
                err.to_string().contains("type tag"),
                "unexpected err for {name}: {err}"
            );
        }
    }

    #[test]
    fn test_rejects_bad_tz_polars_metadata_and_maintain_type_in_arrow_schema() {
        // 1. Invalid Timestamp timezone in ARROW:schema
        let bad_tz =
            build_single_field_arrow_schema_b64("c0", 10, Some("INVALID/Zone"), None, &[], true);
        let bytes = build_parquet_with_footer(
            &[],
            &build_footer_with_kv(&[(ARROW_SCHEMA_META_KEY, &bad_tz)]),
        );
        let err = expect_parquet_err("arrow_schema_bad_tz", &bytes);
        assert!(
            err.to_string().contains("timezone"),
            "unexpected err: {err}"
        );

        // 2. Malformed _PL_ENUM_VALUES, _PL_CATEGORICAL2, and POLARS_OBJECT_EXTENSION_NAME
        for (name, md_key, md_val, expected_substr) in [
            (
                "arrow_schema_bad_enum",
                DTYPE_ENUM_VALUES_LEGACY,
                "bad",
                "enum",
            ),
            (
                "arrow_schema_oob_enum",
                DTYPE_ENUM_VALUES_NEW,
                "999;a",
                "enum",
            ),
            (
                "arrow_schema_bad_cat2",
                DTYPE_CATEGORICAL_NEW,
                "bad",
                "categorical",
            ),
            (
                "arrow_schema_cat2_u8",
                DTYPE_CATEGORICAL_NEW,
                "0;0;u8;",
                "categorical",
            ),
            (
                "arrow_schema_cat2_u16",
                DTYPE_CATEGORICAL_NEW,
                "0;0;u16;",
                "categorical",
            ),
            (
                "arrow_schema_polars_obj",
                ARROW_EXTENSION_NAME_KEY,
                POLARS_OBJECT_EXTENSION_NAME,
                "object",
            ),
        ] {
            let encoded = build_single_field_arrow_schema_b64(
                "c0",
                24,
                None,
                Some((0, 8, false)),
                &[(md_key, md_val)],
                true,
            );
            let bytes = build_parquet_with_footer(
                &[],
                &build_footer_with_kv(&[(ARROW_SCHEMA_META_KEY, &encoded)]),
            );
            let err = expect_parquet_err(name, &bytes);
            assert!(
                err.to_string().to_lowercase().contains(expected_substr),
                "unexpected err for {name}: {err}"
            );
        }

        // 3. LargeBinary with pl=maintain_type is rejected
        let maintain_type = build_single_field_arrow_schema_b64(
            "c0",
            19,
            None,
            None,
            &[(PL_KEY, MAINTAIN_PL_TYPE)],
            true,
        );
        let bytes = build_parquet_with_footer(
            &[],
            &build_footer_with_kv(&[(ARROW_SCHEMA_META_KEY, &maintain_type)]),
        );
        let err = expect_parquet_err("arrow_schema_maintain_type", &bytes);
        assert!(
            err.to_string().contains("maintain_type"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn test_accepts_valid_polars_parquet_with_arrow_schema_tz_enum_and_cat() {
        use polars::prelude::{Categories, DataType, FrozenCategories, TimeUnit};

        // Positive control for crafted FlatBuffer ARROW:schema (continuation & legacy unprefixed)
        for (name, use_cont) in [
            ("arrow_schema_valid_tz_cont", true),
            ("arrow_schema_valid_tz_legacy", false),
        ] {
            let valid_tz =
                build_single_field_arrow_schema_b64("c0", 10, Some("UTC"), None, &[], use_cont);
            let bytes = build_parquet_with_footer(
                &[],
                &build_footer_with_kv(&[(ARROW_SCHEMA_META_KEY, &valid_tz)]),
            );
            let df = run_parquet_bytes(name, &bytes)
                .expect("valid crafted ARROW:schema should succeed")
                .collect()
                .expect("collect");
            assert_eq!(df.width(), 1);
            assert_eq!(df.height(), 0);
        }

        let fcats = FrozenCategories::new(["red", "green"]).expect("fcats");
        let enum_col = Series::new("e".into(), &["red", "green"])
            .cast(&DataType::from_frozen_categories(fcats))
            .expect("enum");
        let cat_col = Series::new("cat".into(), &["a", "b"])
            .cast(&DataType::from_categories(Categories::global()))
            .expect("cat");
        let ts_col = Series::new(
            "ts".into(),
            &[1_700_000_000_000_000i64, 1_700_000_001_000_000],
        )
        .cast(&DataType::Datetime(
            TimeUnit::Microseconds,
            Some(TimeZone::UTC),
        ))
        .expect("ts");
        let mut df =
            DataFrame::new_infer_height(vec![enum_col.into(), cat_col.into(), ts_col.into()])
                .expect("df");

        let mut pq_bytes = Vec::new();
        let _ = ParquetWriter::new(&mut pq_bytes)
            .finish(&mut df)
            .expect("write parquet");
        let collected = run_parquet_bytes("valid_polars_arrow_schema", &pq_bytes)
            .expect("valid polars parquet should succeed")
            .collect()
            .expect("collect");
        assert_eq!(collected.height(), 2);
        assert_eq!(collected.width(), 3);
    }

    #[test]
    fn test_rejects_parquet_converted_type_interval() {
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, 2);
        write_root_schema_element(&mut f, 1);

        let mut sl = 0i16;
        write_field_header(&mut f, &mut sl, 1, 5);
        write_zigzag_i32(&mut f, 7); // FIXED_LEN_BYTE_ARRAY
        write_field_header(&mut f, &mut sl, 2, 5);
        write_zigzag_i32(&mut f, 12); // type_length = 12
        write_field_header(&mut f, &mut sl, 3, 5);
        write_zigzag_i32(&mut f, 1); // OPTIONAL
        write_field_header(&mut f, &mut sl, 4, 8);
        write_thrift_string(&mut f, "iv");
        write_field_header(&mut f, &mut sl, 6, 5);
        write_zigzag_i32(&mut f, 21); // ConvertedType::INTERVAL
        f.push(0);

        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 0);
        f.push(0);

        let file_bytes = build_parquet_with_footer(&[], &f);
        assert!(run_parquet_bytes("converted_interval", &file_bytes).is_err());
    }

    #[test]
    fn test_rejects_parquet_list_child_utf8_char_boundary_slice_panic() {
        // Parent "abc" (3 bytes) + child "a€12345" (9 bytes = 3 + 6, byte 3 is mid-'€')
        // triggers `&item.name()[..3]` UTF-8 char-boundary panic in `polars-parquet`'s `to_list`.
        for (name, use_logical_map, use_logical_list) in [
            ("list_converted_utf8_slice", false, false),
            ("list_logical_utf8_slice", false, true),
            ("map_logical_utf8_slice", true, false),
        ] {
            let mut f = Vec::new();
            let mut last = 0i16;
            write_field_header(&mut f, &mut last, 1, 5);
            write_zigzag_i32(&mut f, 1);
            write_field_header(&mut f, &mut last, 2, 9);
            write_list_header(&mut f, 12, 4);
            write_root_schema_element(&mut f, 1);

            // Parent group "abc"
            let mut gl = 0i16;
            write_field_header(&mut f, &mut gl, 3, 5);
            write_zigzag_i32(&mut f, 1); // OPTIONAL
            write_field_header(&mut f, &mut gl, 4, 8);
            write_thrift_string(&mut f, "abc");
            write_field_header(&mut f, &mut gl, 5, 5);
            write_zigzag_i32(&mut f, 1);
            if !use_logical_list && !use_logical_map {
                write_field_header(&mut f, &mut gl, 6, 5);
                write_zigzag_i32(&mut f, 3); // ConvertedType::LIST
            } else {
                write_field_header(&mut f, &mut gl, 10, 12); // LogicalType
                let mut lt = 0i16;
                let logical_field_id = if use_logical_map { 2 } else { 3 }; // MAP=2, LIST=3
                write_field_header(&mut f, &mut lt, logical_field_id, 12);
                f.push(0); // end MapType/ListType
                f.push(0); // end LogicalType
            }
            f.push(0);

            // Child repeated group "a€12345" with 1 field
            let mut cl = 0i16;
            write_field_header(&mut f, &mut cl, 3, 5);
            write_zigzag_i32(&mut f, 2); // REPEATED
            write_field_header(&mut f, &mut cl, 4, 8);
            write_thrift_string(&mut f, "a€12345");
            write_field_header(&mut f, &mut cl, 5, 5);
            write_zigzag_i32(&mut f, 1);
            f.push(0);

            // Leaf primitive inside child group
            write_leaf_schema_element(&mut f, "elem", 1, None);

            write_field_header(&mut f, &mut last, 3, 6);
            write_zigzag_i64(&mut f, 0);
            write_field_header(&mut f, &mut last, 4, 9);
            write_list_header(&mut f, 12, 0);
            f.push(0);

            let file_bytes = build_parquet_with_footer(&[], &f);
            assert!(
                run_parquet_bytes(name, &file_bytes).is_err(),
                "expected error for {name}"
            );
        }
    }

    fn write_plain_data_page(payload: &[u8], num_values: i32) -> Vec<u8> {
        let mut page = Vec::new();
        let mut pl = 0i16;
        write_field_header(&mut page, &mut pl, 1, 5); // PageType::DATA_PAGE (0)
        write_zigzag_i32(&mut page, 0);
        write_field_header(&mut page, &mut pl, 2, 5); // uncompressed_page_size
        write_zigzag_i32(&mut page, i32::try_from(payload.len()).expect("len"));
        write_field_header(&mut page, &mut pl, 3, 5); // compressed_page_size
        write_zigzag_i32(&mut page, i32::try_from(payload.len()).expect("len"));
        write_field_header(&mut page, &mut pl, 5, 12); // data_page_header
        let mut dp = 0i16;
        write_field_header(&mut page, &mut dp, 1, 5); // num_values
        write_zigzag_i32(&mut page, num_values);
        write_field_header(&mut page, &mut dp, 2, 5); // encoding = PLAIN (0)
        write_zigzag_i32(&mut page, 0);
        write_field_header(&mut page, &mut dp, 3, 5); // definition_level_encoding = RLE (3)
        write_zigzag_i32(&mut page, 3);
        write_field_header(&mut page, &mut dp, 4, 5); // repetition_level_encoding = RLE (3)
        write_zigzag_i32(&mut page, 3);
        page.push(0); // end DataPageHeader
        page.push(0); // end PageHeader
        page.extend_from_slice(payload);
        page
    }

    fn write_dict_page(payload: &[u8], num_values: i32) -> Vec<u8> {
        let mut page = Vec::new();
        let mut pl = 0i16;
        write_field_header(&mut page, &mut pl, 1, 5); // PageType::DICTIONARY_PAGE (2)
        write_zigzag_i32(&mut page, 2);
        write_field_header(&mut page, &mut pl, 2, 5); // uncompressed_page_size
        write_zigzag_i32(&mut page, i32::try_from(payload.len()).expect("len"));
        write_field_header(&mut page, &mut pl, 3, 5); // compressed_page_size
        write_zigzag_i32(&mut page, i32::try_from(payload.len()).expect("len"));
        write_field_header(&mut page, &mut pl, 7, 12); // dictionary_page_header
        let mut dh = 0i16;
        write_field_header(&mut page, &mut dh, 1, 5); // num_values
        write_zigzag_i32(&mut page, num_values);
        write_field_header(&mut page, &mut dh, 2, 5); // encoding = PLAIN (0)
        write_zigzag_i32(&mut page, 0);
        page.push(0); // end DictionaryPageHeader
        page.push(0); // end PageHeader
        page.extend_from_slice(payload);
        page
    }

    fn build_single_col_footer_with_kv(
        physical_type: i32,
        type_length: Option<i32>,
        num_rows: i64,
        data_page_offset: i64,
        dictionary_page_offset: Option<i64>,
        total_size: i64,
        kv_entries: &[(&str, &str)],
    ) -> Vec<u8> {
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, 2);
        write_root_schema_element(&mut f, 1);
        write_leaf_schema_element(&mut f, "c0", physical_type, type_length);
        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, num_rows);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 1);

        let mut rgl = 0i16;
        write_field_header(&mut f, &mut rgl, 1, 9);
        write_list_header(&mut f, 12, 1);

        let mut ccl = 0i16;
        write_field_header(&mut f, &mut ccl, 2, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut ccl, 3, 12);
        write_column_meta_data(
            &mut f,
            physical_type,
            num_rows,
            data_page_offset,
            dictionary_page_offset,
            total_size,
            total_size,
        );
        f.push(0);

        write_field_header(&mut f, &mut rgl, 2, 6);
        write_zigzag_i64(&mut f, total_size.max(0));
        write_field_header(&mut f, &mut rgl, 3, 6);
        write_zigzag_i64(&mut f, num_rows);
        f.push(0);

        if !kv_entries.is_empty() {
            write_field_header(&mut f, &mut last, 5, 9);
            write_list_header(&mut f, 12, kv_entries.len());
            for &(k, v) in kv_entries {
                let mut kvl = 0i16;
                write_field_header(&mut f, &mut kvl, 1, 8);
                write_thrift_string(&mut f, k);
                write_field_header(&mut f, &mut kvl, 2, 8);
                write_thrift_string(&mut f, v);
                f.push(0);
            }
        }
        f.push(0);
        f
    }

    fn finish_fb_schema_b64(fb_buf: &[u8]) -> String {
        let mut payload = Vec::with_capacity(8 + fb_buf.len());
        payload.extend_from_slice(&[0xFF; 4]);
        payload.extend_from_slice(&u32_to_le(u32::try_from(fb_buf.len()).expect("fb len")));
        payload.extend_from_slice(fb_buf);
        encode_base64_standard(&payload)
    }

    fn build_fixed_size_binary_arrow_schema_b64(field_name: &str, byte_width: i32) -> String {
        let mut fb = MiniFbBuilder::new();
        fb.push_u32(0);
        let [v0, v1] = u16_to_le(4);
        let msg_body = [v0, v1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let msg_off = fb.write_table(&[4, 6, 8], &msg_body);
        fb.patch_u32_rel(0, msg_off);
        let schema_off = fb.write_table(&[0, 4], &[0u8; 4]);
        fb.patch_u32_rel(msg_off + 8, schema_off);
        fb.align(4);
        let fields_vec_off = fb.buf.len();
        fb.push_u32(1);
        let field_slot_pos = fb.buf.len();
        fb.push_u32(0);
        fb.patch_u32_rel(schema_off + 4, fields_vec_off);

        let field_body = [0, 0, 0, 0, 1, 15, 0, 0, 0, 0, 0, 0];
        let field_off = fb.write_table(&[4, 8, 9, 12], &field_body);
        fb.patch_u32_rel(field_slot_pos, field_off);
        let name_off = fb.write_string(field_name);
        fb.patch_u32_rel(field_off + 4, name_off);
        // FixedSizeBinary (tag 15): slot 0 = byteWidth (i32)
        let fsb_off = fb.write_table(&[4], &u32_to_le(byte_width.cast_unsigned()));
        fb.patch_u32_rel(field_off + 12, fsb_off);
        finish_fb_schema_b64(&fb.buf)
    }

    fn build_fixed_size_list_int64_arrow_schema_b64(
        field_name: &str,
        nullable: bool,
        list_size: i32,
    ) -> String {
        let mut fb = MiniFbBuilder::new();
        fb.push_u32(0);
        let [v0, v1] = u16_to_le(4);
        let msg_body = [v0, v1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let msg_off = fb.write_table(&[4, 6, 8], &msg_body);
        fb.patch_u32_rel(0, msg_off);
        let schema_off = fb.write_table(&[0, 4], &[0u8; 4]);
        fb.patch_u32_rel(msg_off + 8, schema_off);
        fb.align(4);
        let fields_vec_off = fb.buf.len();
        fb.push_u32(1);
        let field_slot_pos = fb.buf.len();
        fb.push_u32(0);
        fb.patch_u32_rel(schema_off + 4, fields_vec_off);

        // Outer Field: FixedSizeList (tag 16), slots 0..=5 (children at offset 16)
        let outer_body = [
            0,
            0,
            0,
            0,
            u8::from(nullable),
            16,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        let outer_off = fb.write_table(&[4, 8, 9, 12, 0, 16], &outer_body);
        fb.patch_u32_rel(field_slot_pos, outer_off);
        let name_off = fb.write_string(field_name);
        fb.patch_u32_rel(outer_off + 4, name_off);
        let fsl_off = fb.write_table(&[4], &u32_to_le(list_size.cast_unsigned()));
        fb.patch_u32_rel(outer_off + 12, fsl_off);

        fb.align(4);
        let children_vec_off = fb.buf.len();
        fb.push_u32(1);
        let child_slot_pos = fb.buf.len();
        fb.push_u32(0);
        fb.patch_u32_rel(outer_off + 16, children_vec_off);

        // Inner Field: Int64 (tag 2), non-nullable to match REQUIRED Parquet `element` leaf
        let inner_body = [0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0];
        let inner_off = fb.write_table(&[4, 8, 9, 12], &inner_body);
        fb.patch_u32_rel(child_slot_pos, inner_off);
        let inner_name_off = fb.write_string("element");
        fb.patch_u32_rel(inner_off + 4, inner_name_off);
        let bw = u32_to_le(64);
        let int_off = fb.write_table(&[4, 8], &[bw[0], bw[1], bw[2], bw[3], 1, 0, 0, 0]);
        fb.patch_u32_rel(inner_off + 12, int_off);
        finish_fb_schema_b64(&fb.buf)
    }

    fn build_struct_empty_meta_arrow_schema_b64(nested_empty_struct: bool) -> String {
        let mut fb = MiniFbBuilder::new();
        fb.push_u32(0);
        let [v0, v1] = u16_to_le(4);
        let msg_body = [v0, v1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let msg_off = fb.write_table(&[4, 6, 8], &msg_body);
        fb.patch_u32_rel(0, msg_off);
        let schema_off = fb.write_table(&[0, 4], &[0u8; 4]);
        fb.patch_u32_rel(msg_off + 8, schema_off);
        fb.align(4);
        let fields_vec_off = fb.buf.len();
        fb.push_u32(1);
        let field_slot_pos = fb.buf.len();
        fb.push_u32(0);
        fb.patch_u32_rel(schema_off + 4, fields_vec_off);

        // Outer Struct (tag 13)
        let outer_md_slot = if nested_empty_struct { 0 } else { 20 };
        let outer_body = [0, 0, 0, 0, 1, 13, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let outer_off = fb.write_table(&[4, 8, 9, 12, 0, 16, outer_md_slot], &outer_body);
        fb.patch_u32_rel(field_slot_pos, outer_off);
        let outer_name_off = fb.write_string("st");
        fb.patch_u32_rel(outer_off + 4, outer_name_off);
        let struct_type_off = fb.write_empty_table();
        fb.patch_u32_rel(outer_off + 12, struct_type_off);

        fb.align(4);
        let children_vec_off = fb.buf.len();
        fb.push_u32(1);
        let child_slot_pos = fb.buf.len();
        fb.push_u32(0);
        fb.patch_u32_rel(outer_off + 16, children_vec_off);

        if nested_empty_struct {
            // Child is empty Struct (tag 13) carrying _PL_EMPTY_STRUCT metadata
            let child_body = [0, 0, 0, 0, 1, 13, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            let child_off = fb.write_table(&[4, 8, 9, 12, 0, 16, 20], &child_body);
            fb.patch_u32_rel(child_slot_pos, child_off);
            let child_name_off = fb.write_string("inner");
            fb.patch_u32_rel(child_off + 4, child_name_off);
            let child_type_off = fb.write_empty_table();
            fb.patch_u32_rel(child_off + 12, child_type_off);
            fb.align(4);
            let empty_children_vec = fb.buf.len();
            fb.push_u32(0);
            fb.patch_u32_rel(child_off + 16, empty_children_vec);
            fb.align(4);
            let kv_vec_off = fb.buf.len();
            fb.push_u32(1);
            let kv_slot = fb.buf.len();
            fb.push_u32(0);
            fb.patch_u32_rel(child_off + 20, kv_vec_off);
            let kv_off = fb.write_kv(PARQUET_EMPTY_STRUCT, "");
            fb.patch_u32_rel(kv_slot, kv_off);
        } else {
            // Outer non-empty Struct has _PL_EMPTY_STRUCT metadata and 1 Int64 child
            fb.align(4);
            let kv_vec_off = fb.buf.len();
            fb.push_u32(1);
            let kv_slot = fb.buf.len();
            fb.push_u32(0);
            fb.patch_u32_rel(outer_off + 20, kv_vec_off);
            let kv_off = fb.write_kv(PARQUET_EMPTY_STRUCT, "");
            fb.patch_u32_rel(kv_slot, kv_off);

            let child_body = [0, 0, 0, 0, 1, 2, 0, 0, 0, 0, 0, 0];
            let child_off = fb.write_table(&[4, 8, 9, 12], &child_body);
            fb.patch_u32_rel(child_slot_pos, child_off);
            let child_name_off = fb.write_string("a");
            fb.patch_u32_rel(child_off + 4, child_name_off);
            let bw = u32_to_le(64);
            let int_off = fb.write_table(&[4, 8], &[bw[0], bw[1], bw[2], bw[3], 1, 0, 0, 0]);
            fb.patch_u32_rel(child_off + 12, int_off);
        }
        finish_fb_schema_b64(&fb.buf)
    }

    #[test]
    fn test_rejects_oversized_parquet_arrow_schema_timezone_without_hanging() {
        let huge_tz = "A".repeat(200 * 1024);
        let encoded =
            build_single_field_arrow_schema_b64("c0", 10, Some(&huge_tz), None, &[], true);
        let bytes = build_parquet_with_footer(
            &[],
            &build_footer_with_kv(&[(ARROW_SCHEMA_META_KEY, &encoded)]),
        );
        let start = std::time::Instant::now();
        let err = expect_parquet_err("arrow_schema_huge_tz", &bytes);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "oversized timezone rejection took too long: {:?}",
            start.elapsed()
        );
        assert!(
            err.to_string().contains("exceeds maximum allowed limit"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn test_rejects_zero_length_fixed_len_byte_array_and_fixed_size_binary() {
        // 1. Parquet SchemaElement FIXED_LEN_BYTE_ARRAY (7) with type_length = 0
        let flba0_footer = build_single_col_footer(7, Some(0), 0, 4, None, 0, 0);
        let bytes = build_parquet_with_footer(&[], &flba0_footer);
        let err = expect_parquet_err("flba_zero_len", &bytes);
        assert!(
            err.to_string().contains("type_length must be positive"),
            "unexpected err: {err}"
        );

        // 2. ARROW:schema FixedSizeBinary(0) over valid FixedLenByteArray(4) Parquet schema
        let fsb0 = build_fixed_size_binary_arrow_schema_b64("c0", 0);
        let footer = build_single_col_footer_with_kv(
            7,
            Some(4),
            0,
            4,
            None,
            0,
            &[(ARROW_SCHEMA_META_KEY, &fsb0)],
        );
        let bytes = build_parquet_with_footer(&[], &footer);
        let err = expect_parquet_err("arrow_schema_fsb0", &bytes);
        assert!(
            err.to_string().contains("FixedSizeBinary(0)"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn test_rejects_categorical_decoder_and_non_polars_dictionary_panics() {
        // 1. Plain-encoded BYTE_ARRAY column with _PL_CATEGORICAL2 (no DICTIONARY_PAGE)
        let mut plain_payload = Vec::new();
        plain_payload.extend_from_slice(&u32_to_le(1));
        plain_payload.push(b'a');
        let plain_page = write_plain_data_page(&plain_payload, 1);
        let cat2_schema = build_single_field_arrow_schema_b64(
            "c0",
            24,
            None,
            Some((0, 32, false)),
            &[(DTYPE_CATEGORICAL_NEW, "0;0;u32;")],
            true,
        );
        let len_i64 = i64::try_from(plain_page.len()).expect("len");
        let footer = build_single_col_footer_with_kv(
            6, // BYTE_ARRAY
            None,
            1,
            4,
            None,
            len_i64,
            &[(ARROW_SCHEMA_META_KEY, &cat2_schema)],
        );
        let bytes = build_parquet_with_footer(&plain_page, &footer);
        let err = expect_parquet_err("cat2_missing_dict_page", &bytes);
        assert!(
            err.to_string().contains("DICTIONARY_PAGE"),
            "unexpected err: {err}"
        );

        // 2. 256-entry DICTIONARY_PAGE with Dictionary(UInt8, Utf8View) + _PL_ENUM_VALUES
        let mut dict_payload = Vec::new();
        for i in 0u32..256 {
            let s = format!("v{i}");
            dict_payload.extend_from_slice(&u32_to_le(u32::try_from(s.len()).expect("len")));
            dict_payload.extend_from_slice(s.as_bytes());
        }
        let dict_page = write_dict_page(&dict_payload, 256);
        let data_page = write_plain_data_page(&[0u8; 4], 1);
        let mut chunk_bytes = dict_page.clone();
        chunk_bytes.extend_from_slice(&data_page);
        let enum_u8_schema = build_single_field_arrow_schema_b64(
            "c0",
            24,
            None,
            Some((0, 8, false)),
            &[(DTYPE_ENUM_VALUES_LEGACY, "2;v0")],
            true,
        );
        let data_off = 4 + i64::try_from(dict_page.len()).expect("dict len");
        let total_len = i64::try_from(chunk_bytes.len()).expect("total len");
        let footer = build_single_col_footer_with_kv(
            6, // BYTE_ARRAY
            None,
            1,
            data_off,
            Some(4),
            total_len,
            &[(ARROW_SCHEMA_META_KEY, &enum_u8_schema)],
        );
        let bytes = build_parquet_with_footer(&chunk_bytes, &footer);
        let err = expect_parquet_err("enum_u8_dict_256_overflow", &bytes);
        assert!(
            err.to_string().contains("exceeds key type limit"),
            "unexpected err: {err}"
        );

        // 3. 128-row plain column with non-Polars Dictionary(Int8, Utf8View)
        let mut plain_128 = Vec::new();
        for i in 0u32..128 {
            let s = format!("k{i:03}");
            plain_128.extend_from_slice(&u32_to_le(u32::try_from(s.len()).expect("len")));
            plain_128.extend_from_slice(s.as_bytes());
        }
        let page_128 = write_plain_data_page(&plain_128, 128);
        let non_pl_i8_dict =
            build_single_field_arrow_schema_b64("c0", 24, None, Some((0, 8, true)), &[], true);
        let page_len = i64::try_from(page_128.len()).expect("len");
        let footer = build_single_col_footer_with_kv(
            6, // BYTE_ARRAY
            None,
            128,
            4,
            None,
            page_len,
            &[(ARROW_SCHEMA_META_KEY, &non_pl_i8_dict)],
        );
        let bytes = build_parquet_with_footer(&page_128, &footer);
        let err = expect_parquet_err("non_polars_i8_dict_128", &bytes);
        assert!(
            err.to_string().contains("narrow dictionary key capacity"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn test_rejects_nested_empty_struct_and_legacy_map_converted_types() {
        // 1. Nested _PL_EMPTY_STRUCT inside Struct and _PL_EMPTY_STRUCT on non-empty Struct
        for (name, nested) in [
            ("nested_pl_empty_struct", true),
            ("non_empty_pl_empty_struct", false),
        ] {
            let encoded = build_struct_empty_meta_arrow_schema_b64(nested);
            let bytes = build_parquet_with_footer(
                &[],
                &build_footer_with_kv(&[(ARROW_SCHEMA_META_KEY, &encoded)]),
            );
            let err = expect_parquet_err(name, &bytes);
            assert!(
                err.to_string().contains(PARQUET_EMPTY_STRUCT),
                "unexpected err for {name}: {err}"
            );
        }

        // 2. GroupConvertedType::Map (1) and MapKeyValue (2) with logical_type == None
        for (name, converted_id) in [("legacy_map", 1i32), ("legacy_map_kv", 2i32)] {
            let mut f = Vec::new();
            let mut last = 0i16;
            write_field_header(&mut f, &mut last, 1, 5);
            write_zigzag_i32(&mut f, 1);
            write_field_header(&mut f, &mut last, 2, 9);
            write_list_header(&mut f, 12, 4);
            write_root_schema_element(&mut f, 1);

            let mut gl = 0i16;
            write_field_header(&mut f, &mut gl, 3, 5);
            write_zigzag_i32(&mut f, 1); // OPTIONAL
            write_field_header(&mut f, &mut gl, 4, 8);
            write_thrift_string(&mut f, "m");
            write_field_header(&mut f, &mut gl, 5, 5);
            write_zigzag_i32(&mut f, 1);
            write_field_header(&mut f, &mut gl, 6, 5);
            write_zigzag_i32(&mut f, converted_id);
            f.push(0);

            let mut kv = 0i16;
            write_field_header(&mut f, &mut kv, 3, 5);
            write_zigzag_i32(&mut f, 2); // REPEATED
            write_field_header(&mut f, &mut kv, 4, 8);
            write_thrift_string(&mut f, "key_value");
            write_field_header(&mut f, &mut kv, 5, 5);
            write_zigzag_i32(&mut f, 1);
            f.push(0);

            write_leaf_schema_element(&mut f, "key", 1, None);

            write_field_header(&mut f, &mut last, 3, 6);
            write_zigzag_i64(&mut f, 0);
            write_field_header(&mut f, &mut last, 4, 9);
            write_list_header(&mut f, 12, 0);
            f.push(0);

            let bytes = build_parquet_with_footer(&[], &f);
            let err = expect_parquet_err(name, &bytes);
            assert!(
                err.to_string().contains("MAP"),
                "unexpected err for {name}: {err}"
            );
        }

        // Positive control: standard Parquet LogicalType::MAP with repeated key_value (MAP_KEY_VALUE)
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, 5);
        write_root_schema_element(&mut f, 1);

        let mut gl = 0i16;
        write_field_header(&mut f, &mut gl, 3, 5);
        write_zigzag_i32(&mut f, 1); // OPTIONAL
        write_field_header(&mut f, &mut gl, 4, 8);
        write_thrift_string(&mut f, "m");
        write_field_header(&mut f, &mut gl, 5, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut gl, 6, 5);
        write_zigzag_i32(&mut f, 1); // ConvertedType::MAP
        write_field_header(&mut f, &mut gl, 10, 12); // LogicalType::MAP
        let mut lt = 0i16;
        write_field_header(&mut f, &mut lt, 2, 12);
        f.push(0);
        f.push(0);
        f.push(0);

        let mut kv = 0i16;
        write_field_header(&mut f, &mut kv, 3, 5);
        write_zigzag_i32(&mut f, 2); // REPEATED
        write_field_header(&mut f, &mut kv, 4, 8);
        write_thrift_string(&mut f, "key_value");
        write_field_header(&mut f, &mut kv, 5, 5);
        write_zigzag_i32(&mut f, 2);
        write_field_header(&mut f, &mut kv, 6, 5);
        write_zigzag_i32(&mut f, 2); // ConvertedType::MAP_KEY_VALUE on REPEATED child
        f.push(0);

        write_leaf_schema_element(&mut f, "key", 1, None);
        write_leaf_schema_element(&mut f, "value", 2, None);

        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 0);
        f.push(0);

        let valid_map_bytes = build_parquet_with_footer(&[], &f);
        let df = run_parquet_bytes("valid_logical_map", &valid_map_bytes)
            .expect("valid LogicalType::MAP should succeed")
            .collect()
            .expect("collect");
        assert_eq!(df.width(), 1);
        assert_eq!(df.height(), 0);
    }

    #[test]
    fn test_rejects_incompatible_fixed_size_list() {
        // 1. ARROW:schema FixedSizeList(Int64, 3) over non-repeated OPTIONAL INT64 leaf
        let fsl3 = build_fixed_size_list_int64_arrow_schema_b64("c0", true, 3);
        let bytes = build_parquet_with_footer(
            &[],
            &build_footer_with_kv(&[(ARROW_SCHEMA_META_KEY, &fsl3)]),
        );
        assert!(run_parquet_bytes("fsl3_over_int64", &bytes).is_err());

        // 2. ARROW:schema FixedSizeList(Int64, 0)
        let fsl0 = build_fixed_size_list_int64_arrow_schema_b64("c0", true, 0);
        let bytes = build_parquet_with_footer(
            &[],
            &build_footer_with_kv(&[(ARROW_SCHEMA_META_KEY, &fsl0)]),
        );
        let err = expect_parquet_err("fsl0", &bytes);
        assert!(
            err.to_string().contains("FixedSizeList"),
            "unexpected err: {err}"
        );

        // 3. ARROW:schema FixedSizeList(Int64, 3) over valid repeated LIST group, but row group
        // has 2 rows while data page only has 5 values (!= 2 * 3 = 6 and incompatible stride).
        let payload = vec![0u8; 40];
        let page = write_plain_data_page(&payload, 5);
        let page_len = i64::try_from(page.len()).expect("len");
        let fsl3_req = build_fixed_size_list_int64_arrow_schema_b64("xs", false, 3);
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, 4);
        write_root_schema_element(&mut f, 1);
        // xs (REQUIRED LIST) -> list (REPEATED) -> element (REQUIRED INT64)
        let mut gl = 0i16;
        write_field_header(&mut f, &mut gl, 3, 5);
        write_zigzag_i32(&mut f, 0); // REQUIRED
        write_field_header(&mut f, &mut gl, 4, 8);
        write_thrift_string(&mut f, "xs");
        write_field_header(&mut f, &mut gl, 5, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut gl, 6, 5);
        write_zigzag_i32(&mut f, 3); // ConvertedType::LIST
        f.push(0);
        let mut ll = 0i16;
        write_field_header(&mut f, &mut ll, 3, 5);
        write_zigzag_i32(&mut f, 2); // REPEATED
        write_field_header(&mut f, &mut ll, 4, 8);
        write_thrift_string(&mut f, "list");
        write_field_header(&mut f, &mut ll, 5, 5);
        write_zigzag_i32(&mut f, 1);
        f.push(0);
        write_leaf_schema_element(&mut f, "element", 2, None);

        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, 2); // num_rows = 2
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 1);
        let mut rgl = 0i16;
        write_field_header(&mut f, &mut rgl, 1, 9);
        write_list_header(&mut f, 12, 1);
        let mut ccl = 0i16;
        write_field_header(&mut f, &mut ccl, 2, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut ccl, 3, 12);
        let mut cml = 0i16;
        write_field_header(&mut f, &mut cml, 1, 5);
        write_zigzag_i32(&mut f, 2); // INT64
        write_field_header(&mut f, &mut cml, 2, 9);
        write_list_header(&mut f, 5, 1);
        write_zigzag_i32(&mut f, 0);
        write_field_header(&mut f, &mut cml, 3, 9);
        write_list_header(&mut f, 8, 3);
        write_thrift_string(&mut f, "xs");
        write_thrift_string(&mut f, "list");
        write_thrift_string(&mut f, "element");
        write_field_header(&mut f, &mut cml, 4, 5);
        write_zigzag_i32(&mut f, 0);
        write_field_header(&mut f, &mut cml, 5, 6);
        write_zigzag_i64(&mut f, 5);
        write_field_header(&mut f, &mut cml, 6, 6);
        write_zigzag_i64(&mut f, page_len);
        write_field_header(&mut f, &mut cml, 7, 6);
        write_zigzag_i64(&mut f, page_len);
        write_field_header(&mut f, &mut cml, 9, 6);
        write_zigzag_i64(&mut f, 4);
        f.push(0); // end ColumnMetaData
        f.push(0); // end ColumnChunk
        write_field_header(&mut f, &mut rgl, 2, 6);
        write_zigzag_i64(&mut f, page_len);
        write_field_header(&mut f, &mut rgl, 3, 6);
        write_zigzag_i64(&mut f, 2);
        f.push(0); // end RowGroup
        write_field_header(&mut f, &mut last, 5, 9);
        write_list_header(&mut f, 12, 1);
        let mut kvl = 0i16;
        write_field_header(&mut f, &mut kvl, 1, 8);
        write_thrift_string(&mut f, ARROW_SCHEMA_META_KEY);
        write_field_header(&mut f, &mut kvl, 2, 8);
        write_thrift_string(&mut f, &fsl3_req);
        f.push(0);
        f.push(0);
        let fsl_bad_len_bytes = build_parquet_with_footer(&page, &f);
        let err = expect_parquet_err("fsl3_bad_value_count", &fsl_bad_len_bytes);
        assert!(
            err.to_string().contains("FixedSizeList"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn test_rejects_struct_sibling_length_mismatch() {
        // Multi-field Struct with mismatched sibling leaf value counts:
        // leaf `a` has 1 value, leaf `b` has 2 values, rg.num_rows == 2.
        let first_page = write_plain_data_page(&[0u8; 8], 1);
        let second_page = write_plain_data_page(&[0u8; 16], 2);
        let mut struct_body = first_page.clone();
        struct_body.extend_from_slice(&second_page);
        let first_page_len = i64::try_from(first_page.len()).expect("len first");
        let second_page_len = i64::try_from(second_page.len()).expect("len second");
        let second_page_off = 4 + first_page_len;

        let mut sf = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut sf, &mut last, 1, 5);
        write_zigzag_i32(&mut sf, 1);
        write_field_header(&mut sf, &mut last, 2, 9);
        write_list_header(&mut sf, 12, 4);
        write_root_schema_element(&mut sf, 1);
        let mut gl = 0i16;
        write_field_header(&mut sf, &mut gl, 3, 5);
        write_zigzag_i32(&mut sf, 0); // REQUIRED group "st"
        write_field_header(&mut sf, &mut gl, 4, 8);
        write_thrift_string(&mut sf, "st");
        write_field_header(&mut sf, &mut gl, 5, 5);
        write_zigzag_i32(&mut sf, 2);
        sf.push(0);
        write_leaf_schema_element(&mut sf, "a", 2, None);
        write_leaf_schema_element(&mut sf, "b", 2, None);

        write_field_header(&mut sf, &mut last, 3, 6);
        write_zigzag_i64(&mut sf, 2); // num_rows = 2
        write_field_header(&mut sf, &mut last, 4, 9);
        write_list_header(&mut sf, 12, 1);
        let mut rgl = 0i16;
        write_field_header(&mut sf, &mut rgl, 1, 9);
        write_list_header(&mut sf, 12, 2);
        for (leaf_name, nvals, off, clen) in [
            ("a", 1i64, 4i64, first_page_len),
            ("b", 2i64, second_page_off, second_page_len),
        ] {
            let mut ccl = 0i16;
            write_field_header(&mut sf, &mut ccl, 2, 6);
            write_zigzag_i64(&mut sf, 0);
            write_field_header(&mut sf, &mut ccl, 3, 12);
            let mut cml = 0i16;
            write_field_header(&mut sf, &mut cml, 1, 5);
            write_zigzag_i32(&mut sf, 2); // INT64
            write_field_header(&mut sf, &mut cml, 2, 9);
            write_list_header(&mut sf, 5, 1);
            write_zigzag_i32(&mut sf, 0);
            write_field_header(&mut sf, &mut cml, 3, 9);
            write_list_header(&mut sf, 8, 2);
            write_thrift_string(&mut sf, "st");
            write_thrift_string(&mut sf, leaf_name);
            write_field_header(&mut sf, &mut cml, 4, 5);
            write_zigzag_i32(&mut sf, 0);
            write_field_header(&mut sf, &mut cml, 5, 6);
            write_zigzag_i64(&mut sf, nvals);
            write_field_header(&mut sf, &mut cml, 6, 6);
            write_zigzag_i64(&mut sf, clen);
            write_field_header(&mut sf, &mut cml, 7, 6);
            write_zigzag_i64(&mut sf, clen);
            write_field_header(&mut sf, &mut cml, 9, 6);
            write_zigzag_i64(&mut sf, off);
            sf.push(0); // end ColumnMetaData
            sf.push(0); // end ColumnChunk
        }
        write_field_header(&mut sf, &mut rgl, 2, 6);
        write_zigzag_i64(&mut sf, first_page_len + second_page_len);
        write_field_header(&mut sf, &mut rgl, 3, 6);
        write_zigzag_i64(&mut sf, 2);
        sf.push(0); // end RowGroup
        sf.push(0); // end FileMetaData
        let mismatched_struct_bytes = build_parquet_with_footer(&struct_body, &sf);
        let err = expect_parquet_err("struct_sibling_mismatch", &mismatched_struct_bytes);
        assert!(
            err.to_string().contains("Struct column"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn test_accepts_valid_u8_u16_struct_and_fixed_size_list_parquet() {
        use polars::prelude::{DataType, IntoSeries, StructChunked};

        let u8_s = Series::new("u8_c".into(), &[1u8, 255]);
        let u16_s = Series::new("u16_c".into(), &[10u16, 65_535]);
        let st_s = StructChunked::from_series(
            "st".into(),
            2,
            [
                Series::new("a".into(), &[1i64, 2]),
                Series::new("b".into(), &["x", "y"]),
            ]
            .iter(),
        )
        .expect("struct")
        .into_series();
        let arr_s = Series::new(
            "arr".into(),
            &[Some(Series::new("".into(), &[1i64, 2, 3])), None],
        )
        .cast(&DataType::Array(Box::new(DataType::Int64), 3))
        .expect("cast array");
        let mut df =
            DataFrame::new_infer_height(vec![u8_s.into(), u16_s.into(), st_s.into(), arr_s.into()])
                .expect("df");
        let mut pq_bytes = Vec::new();
        let _ = ParquetWriter::new(&mut pq_bytes)
            .finish(&mut df)
            .expect("write parquet");
        let collected = run_parquet_bytes("valid_u8_u16_struct_fsl", &pq_bytes)
            .expect("valid u8/u16/struct/FixedSizeList parquet should succeed")
            .collect()
            .expect("collect");
        assert_eq!(collected.height(), 2);
        assert_eq!(collected.width(), 4);
    }

    fn write_encoded_data_page(payload: &[u8], num_values: i32, encoding: i32) -> Vec<u8> {
        let mut page = Vec::new();
        let mut pl = 0i16;
        write_field_header(&mut page, &mut pl, 1, 5); // PageType::DATA_PAGE (0)
        write_zigzag_i32(&mut page, 0);
        write_field_header(&mut page, &mut pl, 2, 5); // uncompressed_page_size
        write_zigzag_i32(&mut page, i32::try_from(payload.len()).expect("len"));
        write_field_header(&mut page, &mut pl, 3, 5); // compressed_page_size
        write_zigzag_i32(&mut page, i32::try_from(payload.len()).expect("len"));
        write_field_header(&mut page, &mut pl, 5, 12); // data_page_header
        let mut dp = 0i16;
        write_field_header(&mut page, &mut dp, 1, 5); // num_values
        write_zigzag_i32(&mut page, num_values);
        write_field_header(&mut page, &mut dp, 2, 5); // encoding
        write_zigzag_i32(&mut page, encoding);
        write_field_header(&mut page, &mut dp, 3, 5); // definition_level_encoding = RLE (3)
        write_zigzag_i32(&mut page, 3);
        write_field_header(&mut page, &mut dp, 4, 5); // repetition_level_encoding = RLE (3)
        write_zigzag_i32(&mut page, 3);
        page.push(0); // end DataPageHeader
        page.push(0); // end PageHeader
        page.extend_from_slice(payload);
        page
    }

    fn write_optional_leaf_schema_element(f: &mut Vec<u8>, name: &str, physical_type: i32) {
        let mut sl = 0i16;
        write_field_header(f, &mut sl, 1, 5);
        write_zigzag_i32(f, physical_type);
        write_field_header(f, &mut sl, 3, 5);
        write_zigzag_i32(f, 1); // OPTIONAL
        write_field_header(f, &mut sl, 4, 8);
        write_thrift_string(f, name);
        f.push(0);
    }

    fn build_single_optional_col_footer(
        physical_type: i32,
        num_rows: i64,
        data_page_offset: i64,
        dictionary_page_offset: Option<i64>,
        total_size: i64,
    ) -> Vec<u8> {
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, 2);
        write_root_schema_element(&mut f, 1);
        write_optional_leaf_schema_element(&mut f, "c0", physical_type);
        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, num_rows);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 1);

        let mut rgl = 0i16;
        write_field_header(&mut f, &mut rgl, 1, 9);
        write_list_header(&mut f, 12, 1);

        let mut ccl = 0i16;
        write_field_header(&mut f, &mut ccl, 2, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut ccl, 3, 12);
        write_column_meta_data(
            &mut f,
            physical_type,
            num_rows,
            data_page_offset,
            dictionary_page_offset,
            total_size,
            total_size,
        );
        f.push(0);

        write_field_header(&mut f, &mut rgl, 2, 6);
        write_zigzag_i64(&mut f, total_size.max(0));
        write_field_header(&mut f, &mut rgl, 3, 6);
        write_zigzag_i64(&mut f, num_rows);
        f.push(0);
        f.push(0);
        f
    }

    #[test]
    fn test_rejects_malformed_page_payloads_and_unhardened_encodings() {
        // 1. Empty RLE_DICTIONARY values buffer (would panic on `indices_buffer[0]`).
        let dict_payload = u32_to_le(42).to_vec();
        let dict_page = write_dict_page(&dict_payload, 1);
        let empty_rle_dict_page = write_encoded_data_page(&[], 1, ENCODING_RLE_DICTIONARY);
        let mut body = dict_page.clone();
        body.extend_from_slice(&empty_rle_dict_page);
        let data_off = 4 + i64::try_from(dict_page.len()).expect("dlen");
        let total_len = i64::try_from(body.len()).expect("tlen");
        let footer = build_single_col_footer(1, None, 1, data_off, Some(4), total_len, total_len);
        let bytes = build_parquet_with_footer(&body, &footer);
        assert!(run_parquet_bytes("empty_rle_dict_values", &bytes).is_err());

        // 2. Optional PLAIN INT32 page with 2 non-null def_levels but only 1 INT32 value (4 bytes).
        // V1 def_levels: len=2, RLE run of 2 ones: header=(2<<1)=4, val=1.
        let mut short_opt_payload = Vec::new();
        short_opt_payload.extend_from_slice(&u32_to_le(2)); // def_len = 2
        short_opt_payload.extend_from_slice(&[4, 1]); // 2x def=1 (non-null)
        short_opt_payload.extend_from_slice(&u32_to_le(99)); // only 1 INT32 (4 bytes, need 8)
        let opt_page = write_plain_data_page(&short_opt_payload, 2);
        let opt_len = i64::try_from(opt_page.len()).expect("olen");
        let opt_footer = build_single_optional_col_footer(1, 2, 4, None, opt_len);
        let opt_bytes = build_parquet_with_footer(&opt_page, &opt_footer);
        assert!(run_parquet_bytes("short_optional_plain_i32", &opt_bytes).is_err());

        // 3. BOOLEAN RLE page with < 4 bytes of values (would panic on `values.split_at(4)`).
        let short_bool_page = write_encoded_data_page(&[0x01, 0x00], 1, ENCODING_RLE);
        let bool_len = i64::try_from(short_bool_page.len()).expect("blen");
        let bool_footer = build_single_col_footer(0, None, 1, 4, None, bool_len, bool_len);
        let bool_bytes = build_parquet_with_footer(&short_bool_page, &bool_footer);
        assert!(run_parquet_bytes("short_bool_rle", &bool_bytes).is_err());

        // 4. Unsupported encodings (e.g. deprecated BIT_PACKED = 4) and malformed payloads for
        // V2 encodings (DELTA_BINARY_PACKED, DELTA_LENGTH_BYTE_ARRAY, DELTA_BYTE_ARRAY, BYTE_STREAM_SPLIT).
        for (name, phys_type, enc, payload) in [
            ("unsupported_bit_packed", 1, 4, &[0u8; 16][..]),
            (
                "bad_delta_binary_packed",
                1,
                ENCODING_DELTA_BINARY_PACKED,
                &[0u8; 16][..],
            ),
            (
                "bad_delta_length_byte_array",
                6,
                ENCODING_DELTA_LENGTH_BYTE_ARRAY,
                &[0u8; 16][..],
            ),
            (
                "bad_delta_byte_array",
                6,
                ENCODING_DELTA_BYTE_ARRAY,
                &[0u8; 16][..],
            ),
            (
                "bad_byte_stream_split_trunc",
                4,
                ENCODING_BYTE_STREAM_SPLIT,
                &[0u8; 3][..],
            ),
        ] {
            let page = write_encoded_data_page(payload, 1, enc);
            let len = i64::try_from(page.len()).expect("len");
            let footer = build_single_col_footer(phys_type, None, 1, 4, None, len, len);
            let bytes = build_parquet_with_footer(&page, &footer);
            assert!(
                run_parquet_bytes(name, &bytes).is_err(),
                "expected error for {name}"
            );
        }
    }

    #[test]
    fn test_rejects_page_header_type_subheader_differential() {
        // 1. DATA_PAGE (type 0) carrying a spurious field 7 (dictionary_page_header)
        // previously bypassed Polars Categorical leading-dictionary prevalidation.
        let mut forged_page = Vec::new();
        let mut pl = 0i16;
        write_field_header(&mut forged_page, &mut pl, 1, 5); // PageType::DATA_PAGE (0)
        write_zigzag_i32(&mut forged_page, 0);
        write_field_header(&mut forged_page, &mut pl, 2, 5); // uncompressed_page_size
        write_zigzag_i32(&mut forged_page, 5);
        write_field_header(&mut forged_page, &mut pl, 3, 5); // compressed_page_size
        write_zigzag_i32(&mut forged_page, 5);
        write_field_header(&mut forged_page, &mut pl, 5, 12); // data_page_header
        let mut dp = 0i16;
        write_field_header(&mut forged_page, &mut dp, 1, 5);
        write_zigzag_i32(&mut forged_page, 1);
        write_field_header(&mut forged_page, &mut dp, 2, 5);
        write_zigzag_i32(&mut forged_page, ENCODING_PLAIN);
        write_field_header(&mut forged_page, &mut dp, 3, 5);
        write_zigzag_i32(&mut forged_page, ENCODING_RLE);
        write_field_header(&mut forged_page, &mut dp, 4, 5);
        write_zigzag_i32(&mut forged_page, ENCODING_RLE);
        forged_page.push(0); // end data_page_header
        write_field_header(&mut forged_page, &mut pl, 7, 12); // SPURIOUS dictionary_page_header!
        let mut dh = 0i16;
        write_field_header(&mut forged_page, &mut dh, 1, 5);
        write_zigzag_i32(&mut forged_page, 1);
        write_field_header(&mut forged_page, &mut dh, 2, 5);
        write_zigzag_i32(&mut forged_page, ENCODING_PLAIN);
        forged_page.push(0); // end dictionary_page_header
        forged_page.push(0); // end PageHeader
        forged_page.extend_from_slice(&u32_to_le(1));
        forged_page.push(b'a');

        let cat2_schema = build_single_field_arrow_schema_b64(
            "c0",
            24,
            None,
            Some((0, 32, false)),
            &[(DTYPE_CATEGORICAL_NEW, "0;0;u32;")],
            true,
        );
        let len_i64 = i64::try_from(forged_page.len()).expect("len");
        let footer = build_single_col_footer_with_kv(
            6,
            None,
            1,
            4,
            None,
            len_i64,
            &[(ARROW_SCHEMA_META_KEY, &cat2_schema)],
        );
        let bytes = build_parquet_with_footer(&forged_page, &footer);
        assert!(run_parquet_bytes("data_page_with_spurious_dict_hdr", &bytes).is_err());

        // 2. DICTIONARY_PAGE (type 2) carrying a spurious field 5 (data_page_header).
        let mut forged_dict = Vec::new();
        let mut pl = 0i16;
        write_field_header(&mut forged_dict, &mut pl, 1, 5); // DICTIONARY_PAGE (2)
        write_zigzag_i32(&mut forged_dict, 2);
        write_field_header(&mut forged_dict, &mut pl, 2, 5);
        write_zigzag_i32(&mut forged_dict, 4);
        write_field_header(&mut forged_dict, &mut pl, 3, 5);
        write_zigzag_i32(&mut forged_dict, 4);
        write_field_header(&mut forged_dict, &mut pl, 5, 12); // SPURIOUS data_page_header
        let mut dp = 0i16;
        write_field_header(&mut forged_dict, &mut dp, 1, 5);
        write_zigzag_i32(&mut forged_dict, 1);
        forged_dict.push(0);
        write_field_header(&mut forged_dict, &mut pl, 7, 12); // dictionary_page_header
        let mut dh = 0i16;
        write_field_header(&mut forged_dict, &mut dh, 1, 5);
        write_zigzag_i32(&mut forged_dict, 1);
        forged_dict.push(0);
        forged_dict.push(0);
        let mut cursor = Cursor::new(&forged_dict);
        assert!(read_parquet_page_header(&mut cursor, 1024).is_err());
    }

    fn build_two_leaf_struct_footer(
        optional_leaves: bool,
        a_nvals: i64,
        a_len_v: i64,
        b_off_v: i64,
        b_len_v: i64,
    ) -> Vec<u8> {
        let mut sf = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut sf, &mut last, 1, 5);
        write_zigzag_i32(&mut sf, 1);
        write_field_header(&mut sf, &mut last, 2, 9);
        write_list_header(&mut sf, 12, 4);
        write_root_schema_element(&mut sf, 1);
        let mut gl = 0i16;
        write_field_header(&mut sf, &mut gl, 3, 5);
        write_zigzag_i32(&mut sf, 0); // REQUIRED group "st"
        write_field_header(&mut sf, &mut gl, 4, 8);
        write_thrift_string(&mut sf, "st");
        write_field_header(&mut sf, &mut gl, 5, 5);
        write_zigzag_i32(&mut sf, 2);
        sf.push(0);
        if optional_leaves {
            write_optional_leaf_schema_element(&mut sf, "a", 2);
            write_optional_leaf_schema_element(&mut sf, "b", 2);
        } else {
            write_leaf_schema_element(&mut sf, "a", 2, None);
            write_leaf_schema_element(&mut sf, "b", 2, None);
        }

        write_field_header(&mut sf, &mut last, 3, 6);
        write_zigzag_i64(&mut sf, 2);
        write_field_header(&mut sf, &mut last, 4, 9);
        write_list_header(&mut sf, 12, 1);
        let mut rgl = 0i16;
        write_field_header(&mut sf, &mut rgl, 1, 9);
        write_list_header(&mut sf, 12, 2);
        for (leaf_name, nvals, off, clen) in
            [("a", a_nvals, 4i64, a_len_v), ("b", 2i64, b_off_v, b_len_v)]
        {
            let mut ccl = 0i16;
            write_field_header(&mut sf, &mut ccl, 2, 6);
            write_zigzag_i64(&mut sf, 0);
            write_field_header(&mut sf, &mut ccl, 3, 12);
            let mut cml = 0i16;
            write_field_header(&mut sf, &mut cml, 1, 5);
            write_zigzag_i32(&mut sf, 2); // INT64
            write_field_header(&mut sf, &mut cml, 2, 9);
            write_list_header(&mut sf, 5, 1);
            write_zigzag_i32(&mut sf, 0);
            write_field_header(&mut sf, &mut cml, 3, 9);
            write_list_header(&mut sf, 8, 2);
            write_thrift_string(&mut sf, "st");
            write_thrift_string(&mut sf, leaf_name);
            write_field_header(&mut sf, &mut cml, 4, 5);
            write_zigzag_i32(&mut sf, 0);
            write_field_header(&mut sf, &mut cml, 5, 6);
            write_zigzag_i64(&mut sf, nvals);
            write_field_header(&mut sf, &mut cml, 6, 6);
            write_zigzag_i64(&mut sf, clen);
            write_field_header(&mut sf, &mut cml, 7, 6);
            write_zigzag_i64(&mut sf, clen);
            write_field_header(&mut sf, &mut cml, 9, 6);
            write_zigzag_i64(&mut sf, off);
            sf.push(0);
            sf.push(0);
        }
        write_field_header(&mut sf, &mut rgl, 2, 6);
        write_zigzag_i64(&mut sf, a_len_v + b_len_v);
        write_field_header(&mut sf, &mut rgl, 3, 6);
        write_zigzag_i64(&mut sf, 2);
        sf.push(0);
        sf.push(0);
        sf
    }

    #[test]
    fn test_rejects_struct_col_num_values_and_truncated_def_levels() {
        // 1. Struct<a, b> where `a` has col_num_values = 1 < col_data_page_num_values = 2 == rg_rows.
        let a_p1 = write_plain_data_page(&[0u8; 8], 1);
        let a_p2 = write_plain_data_page(&[0u8; 8], 1);
        let b_p = write_plain_data_page(&[0u8; 16], 2);
        let mut body1 = a_p1;
        body1.extend_from_slice(&a_p2);
        let a_len = i64::try_from(body1.len()).expect("alen");
        let b_off = 4 + a_len;
        body1.extend_from_slice(&b_p);
        let b_len = i64::try_from(b_p.len()).expect("blen");
        let bytes1 = build_parquet_with_footer(
            &body1,
            &build_two_leaf_struct_footer(false, 1, a_len, b_off, b_len),
        );
        assert!(run_parquet_bytes("struct_col_num_values_trunc", &bytes1).is_err());

        // 2. Optional Struct<a, b> where `a` has truncated def_levels (only 1 level for 2 values).
        let mut trunc_def_payload = Vec::new();
        trunc_def_payload.extend_from_slice(&u32_to_le(2)); // def_len = 2
        trunc_def_payload.extend_from_slice(&[2, 1]); // RLE run of ONLY 1 one (need 2!)
        trunc_def_payload.extend_from_slice(&[0u8; 16]);
        let a_trunc = write_plain_data_page(&trunc_def_payload, 2);

        let mut valid_def_payload = Vec::new();
        valid_def_payload.extend_from_slice(&u32_to_le(2)); // def_len = 2
        valid_def_payload.extend_from_slice(&[4, 1]); // RLE run of 2 ones
        valid_def_payload.extend_from_slice(&[0u8; 16]);
        let b_valid = write_plain_data_page(&valid_def_payload, 2);

        let mut body2 = a_trunc;
        let opt_first_len = i64::try_from(body2.len()).expect("opt first len");
        let opt_second_off = 4 + opt_first_len;
        body2.extend_from_slice(&b_valid);
        let opt_second_len = i64::try_from(b_valid.len()).expect("opt second len");
        let bytes2 = build_parquet_with_footer(
            &body2,
            &build_two_leaf_struct_footer(true, 2, opt_first_len, opt_second_off, opt_second_len),
        );
        assert!(run_parquet_bytes("struct_truncated_def_levels", &bytes2).is_err());
    }

    #[test]
    fn test_rejects_list_struct_sibling_mismatch() {
        // Repeated 2-level LIST<Struct<a, b>> (`items (REQUIRED LIST) -> list (REPEATED) -> a, b`)
        // with sibling length mismatch:
        // leaf `a` has 2 elements in list (rep=[0, 1], def=[1, 1]), leaf `b` has 1 element (rep=[0], def=[1]).
        let mut first_rep_payload = Vec::new();
        first_rep_payload.extend_from_slice(&u32_to_le(4)); // rep_len = 4
        first_rep_payload.extend_from_slice(&[2, 0, 2, 1]); // rep = [0, 1]
        first_rep_payload.extend_from_slice(&u32_to_le(2)); // def_len = 2
        first_rep_payload.extend_from_slice(&[4, 1]); // def = [1, 1]
        first_rep_payload.extend_from_slice(&[0u8; 16]); // 2x i64
        let first_list_page = write_plain_data_page(&first_rep_payload, 2);

        let mut second_rep_payload = Vec::new();
        second_rep_payload.extend_from_slice(&u32_to_le(2)); // rep_len = 2
        second_rep_payload.extend_from_slice(&[2, 0]); // rep = [0]
        second_rep_payload.extend_from_slice(&u32_to_le(2)); // def_len = 2
        second_rep_payload.extend_from_slice(&[2, 1]); // def = [1]
        second_rep_payload.extend_from_slice(&[0u8; 8]); // 1x i64
        let second_list_page = write_plain_data_page(&second_rep_payload, 1);

        let mut body3 = first_list_page;
        let first_list_len = i64::try_from(body3.len()).expect("first list len");
        let second_list_off = 4 + first_list_len;
        body3.extend_from_slice(&second_list_page);
        let second_list_len = i64::try_from(second_list_page.len()).expect("second list len");

        let mut lf = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut lf, &mut last, 1, 5);
        write_zigzag_i32(&mut lf, 1);
        write_field_header(&mut lf, &mut last, 2, 9);
        write_list_header(&mut lf, 12, 5);
        write_root_schema_element(&mut lf, 1);
        // items (REQUIRED LIST) -> list (REPEATED group with 2 fields: a, b)
        let mut outer = 0i16;
        write_field_header(&mut lf, &mut outer, 3, 5);
        write_zigzag_i32(&mut lf, 0); // REQUIRED
        write_field_header(&mut lf, &mut outer, 4, 8);
        write_thrift_string(&mut lf, "items");
        write_field_header(&mut lf, &mut outer, 5, 5);
        write_zigzag_i32(&mut lf, 1);
        write_field_header(&mut lf, &mut outer, 6, 5);
        write_zigzag_i32(&mut lf, 3); // ConvertedType::LIST
        lf.push(0);
        let mut gl = 0i16;
        write_field_header(&mut lf, &mut gl, 3, 5);
        write_zigzag_i32(&mut lf, 2); // REPEATED
        write_field_header(&mut lf, &mut gl, 4, 8);
        write_thrift_string(&mut lf, "list");
        write_field_header(&mut lf, &mut gl, 5, 5);
        write_zigzag_i32(&mut lf, 2);
        lf.push(0);
        write_leaf_schema_element(&mut lf, "a", 2, None);
        write_leaf_schema_element(&mut lf, "b", 2, None);

        write_field_header(&mut lf, &mut last, 3, 6);
        write_zigzag_i64(&mut lf, 1); // 1 row
        write_field_header(&mut lf, &mut last, 4, 9);
        write_list_header(&mut lf, 12, 1);
        let mut rgl = 0i16;
        write_field_header(&mut lf, &mut rgl, 1, 9);
        write_list_header(&mut lf, 12, 2);
        for (leaf_name, nvals, off, clen) in [
            ("a", 2i64, 4i64, first_list_len),
            ("b", 1i64, second_list_off, second_list_len),
        ] {
            let mut ccl = 0i16;
            write_field_header(&mut lf, &mut ccl, 2, 6);
            write_zigzag_i64(&mut lf, 0);
            write_field_header(&mut lf, &mut ccl, 3, 12);
            let mut cml = 0i16;
            write_field_header(&mut lf, &mut cml, 1, 5);
            write_zigzag_i32(&mut lf, 2); // INT64
            write_field_header(&mut lf, &mut cml, 2, 9);
            write_list_header(&mut lf, 5, 1);
            write_zigzag_i32(&mut lf, 0);
            write_field_header(&mut lf, &mut cml, 3, 9);
            write_list_header(&mut lf, 8, 3);
            write_thrift_string(&mut lf, "items");
            write_thrift_string(&mut lf, "list");
            write_thrift_string(&mut lf, leaf_name);
            write_field_header(&mut lf, &mut cml, 4, 5);
            write_zigzag_i32(&mut lf, 0);
            write_field_header(&mut lf, &mut cml, 5, 6);
            write_zigzag_i64(&mut lf, nvals);
            write_field_header(&mut lf, &mut cml, 6, 6);
            write_zigzag_i64(&mut lf, clen);
            write_field_header(&mut lf, &mut cml, 7, 6);
            write_zigzag_i64(&mut lf, clen);
            write_field_header(&mut lf, &mut cml, 9, 6);
            write_zigzag_i64(&mut lf, off);
            lf.push(0);
            lf.push(0);
        }
        write_field_header(&mut lf, &mut rgl, 2, 6);
        write_zigzag_i64(&mut lf, first_list_len + second_list_len);
        write_field_header(&mut lf, &mut rgl, 3, 6);
        write_zigzag_i64(&mut lf, 1);
        lf.push(0);
        lf.push(0);
        let bytes3 = build_parquet_with_footer(&body3, &lf);
        let err = expect_parquet_err("list_struct_sibling_mismatch", &bytes3);
        assert!(
            err.to_string().contains("Struct column"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn test_accepts_valid_list_struct() {
        use polars::prelude::{IntoSeries, StructChunked};

        let s1 = StructChunked::from_series(
            "".into(),
            2,
            [
                Series::new("a".into(), &[1i64, 2]),
                Series::new("b".into(), &["x", "y"]),
            ]
            .iter(),
        )
        .expect("s1")
        .into_series();
        let s2 = StructChunked::from_series(
            "".into(),
            1,
            [
                Series::new("a".into(), &[3i64]),
                Series::new("b".into(), &["z"]),
            ]
            .iter(),
        )
        .expect("s2")
        .into_series();
        let list_struct = Series::new("items".into(), &[Some(s1), None, Some(s2)]);
        let mut df = DataFrame::new_infer_height(vec![list_struct.into()]).expect("df");
        let mut pq_bytes = Vec::new();
        let _ = ParquetWriter::new(&mut pq_bytes)
            .finish(&mut df)
            .expect("write");
        let collected = run_parquet_bytes("valid_list_struct", &pq_bytes)
            .expect("valid List<Struct> should succeed")
            .collect()
            .expect("collect");
        assert_eq!(collected.height(), 3);
    }

    fn build_large_list_fixed_size_list_int64_arrow_schema_b64(
        field_name: &str,
        list_size: i32,
    ) -> String {
        let mut fb = MiniFbBuilder::new();
        fb.push_u32(0);
        let [v0, v1] = u16_to_le(4);
        let msg_body = [v0, v1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let msg_off = fb.write_table(&[4, 6, 8], &msg_body);
        fb.patch_u32_rel(0, msg_off);
        let schema_off = fb.write_table(&[0, 4], &[0u8; 4]);
        fb.patch_u32_rel(msg_off + 8, schema_off);
        fb.align(4);
        let fields_vec_off = fb.buf.len();
        fb.push_u32(1);
        let field_slot_pos = fb.buf.len();
        fb.push_u32(0);
        fb.patch_u32_rel(schema_off + 4, fields_vec_off);

        // Outer Field: LargeList (tag 21)
        let outer_body = [0, 0, 0, 0, 1, 21, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let outer_off = fb.write_table(&[4, 8, 9, 12, 0, 16], &outer_body);
        fb.patch_u32_rel(field_slot_pos, outer_off);
        let name_off = fb.write_string(field_name);
        fb.patch_u32_rel(outer_off + 4, name_off);
        let ll_type_off = fb.write_empty_table();
        fb.patch_u32_rel(outer_off + 12, ll_type_off);

        fb.align(4);
        let outer_children_vec = fb.buf.len();
        fb.push_u32(1);
        let mid_slot_pos = fb.buf.len();
        fb.push_u32(0);
        fb.patch_u32_rel(outer_off + 16, outer_children_vec);

        // Middle Field: FixedSizeList (tag 16)
        let mid_body = [0, 0, 0, 0, 1, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let mid_off = fb.write_table(&[4, 8, 9, 12, 0, 16], &mid_body);
        fb.patch_u32_rel(mid_slot_pos, mid_off);
        let mid_name_off = fb.write_string("item");
        fb.patch_u32_rel(mid_off + 4, mid_name_off);
        let fsl_type_off = fb.write_table(&[4], &u32_to_le(list_size.cast_unsigned()));
        fb.patch_u32_rel(mid_off + 12, fsl_type_off);

        fb.align(4);
        let mid_children_vec = fb.buf.len();
        fb.push_u32(1);
        let leaf_slot_pos = fb.buf.len();
        fb.push_u32(0);
        fb.patch_u32_rel(mid_off + 16, mid_children_vec);

        // Leaf Field: Int64 (tag 2)
        let leaf_body = [0, 0, 0, 0, 1, 2, 0, 0, 0, 0, 0, 0];
        let leaf_off = fb.write_table(&[4, 8, 9, 12], &leaf_body);
        fb.patch_u32_rel(leaf_slot_pos, leaf_off);
        let leaf_name_off = fb.write_string("element");
        fb.patch_u32_rel(leaf_off + 4, leaf_name_off);
        let bw = u32_to_le(64);
        let int_off = fb.write_table(&[4, 8], &[bw[0], bw[1], bw[2], bw[3], 1, 0, 0, 0]);
        fb.patch_u32_rel(leaf_off + 12, int_off);

        finish_fb_schema_b64(&fb.buf)
    }

    #[test]
    fn test_rejects_nested_fsl_null_bomb_and_accepts_valid_large_list_fsl() {
        use polars::prelude::DataType;

        // 1. LargeList<FixedSizeList<Int64, 1_000_000_000>> null-expansion OOM bomb.
        let bomb_schema =
            build_large_list_fixed_size_list_int64_arrow_schema_b64("xs", 1_000_000_000);
        let bytes = build_parquet_with_footer(
            &[],
            &build_footer_with_kv(&[(ARROW_SCHEMA_META_KEY, &bomb_schema)]),
        );
        assert!(run_parquet_bytes("nested_fsl_null_bomb", &bytes).is_err());

        // Positive control: valid LargeList<FixedSizeList<Int64, 3>> written by Polars.
        let inner_arr1 = Series::new(
            "".into(),
            &[Some(Series::new("".into(), &[1i64, 2, 3])), None],
        )
        .cast(&DataType::Array(Box::new(DataType::Int64), 3))
        .expect("cast arr1");
        let inner_arr2 = Series::new("".into(), &[Some(Series::new("".into(), &[4i64, 5, 6]))])
            .cast(&DataType::Array(Box::new(DataType::Int64), 3))
            .expect("cast arr2");
        let outer_list = Series::new("xs".into(), &[Some(inner_arr1), None, Some(inner_arr2)]);
        let mut df = DataFrame::new_infer_height(vec![outer_list.into()]).expect("df");
        let mut pq_bytes = Vec::new();
        let _ = ParquetWriter::new(&mut pq_bytes)
            .finish(&mut df)
            .expect("write");
        let collected = run_parquet_bytes("valid_large_list_fsl", &pq_bytes)
            .expect("valid LargeList<FixedSizeList> should succeed")
            .collect()
            .expect("collect");
        assert_eq!(collected.height(), 3);
    }

    #[test]
    fn test_rejects_fsl_mismatched_rep_levels() {
        // FixedSizeList<Int64, 3> with 2 rows and 6 total values, but rep_levels group them as
        // 2 elements in row 0 and 4 elements in row 1 (`rep = [0, 1, 0, 1, 1, 1]`).
        let mut bad_rep_payload = Vec::new();
        // rep_levels (bit_width = 1): 1 bitpacked group of 8 bits: [0, 1, 0, 1, 1, 1, 0, 0] = 0b0011_1010 = 0x3a
        bad_rep_payload.extend_from_slice(&u32_to_le(2)); // rep_len = 2
        bad_rep_payload.extend_from_slice(&[0x03, 0x3a]); // bitpacked 1 group, bits = 0,1,0,1,1,1
        // def_levels (bit_width = 1): RLE run of 6 ones: header=(6<<1)=12, val=1
        bad_rep_payload.extend_from_slice(&u32_to_le(2)); // def_len = 2
        bad_rep_payload.extend_from_slice(&[12, 1]);
        // 6x Int64 values
        bad_rep_payload.extend_from_slice(&[0u8; 48]);
        let page = write_plain_data_page(&bad_rep_payload, 6);
        let page_len = i64::try_from(page.len()).expect("plen");

        let fsl3_req = build_fixed_size_list_int64_arrow_schema_b64("xs", false, 3);
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, 4);
        write_root_schema_element(&mut f, 1);
        let mut gl = 0i16;
        write_field_header(&mut f, &mut gl, 3, 5);
        write_zigzag_i32(&mut f, 0); // REQUIRED LIST
        write_field_header(&mut f, &mut gl, 4, 8);
        write_thrift_string(&mut f, "xs");
        write_field_header(&mut f, &mut gl, 5, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut gl, 6, 5);
        write_zigzag_i32(&mut f, 3);
        f.push(0);
        let mut ll = 0i16;
        write_field_header(&mut f, &mut ll, 3, 5);
        write_zigzag_i32(&mut f, 2); // REPEATED
        write_field_header(&mut f, &mut ll, 4, 8);
        write_thrift_string(&mut f, "list");
        write_field_header(&mut f, &mut ll, 5, 5);
        write_zigzag_i32(&mut f, 1);
        f.push(0);
        write_leaf_schema_element(&mut f, "element", 2, None);

        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, 2); // 2 rows
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 1);
        let mut rgl = 0i16;
        write_field_header(&mut f, &mut rgl, 1, 9);
        write_list_header(&mut f, 12, 1);
        let mut ccl = 0i16;
        write_field_header(&mut f, &mut ccl, 2, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut ccl, 3, 12);
        let mut cml = 0i16;
        write_field_header(&mut f, &mut cml, 1, 5);
        write_zigzag_i32(&mut f, 2);
        write_field_header(&mut f, &mut cml, 2, 9);
        write_list_header(&mut f, 5, 1);
        write_zigzag_i32(&mut f, 0);
        write_field_header(&mut f, &mut cml, 3, 9);
        write_list_header(&mut f, 8, 3);
        write_thrift_string(&mut f, "xs");
        write_thrift_string(&mut f, "list");
        write_thrift_string(&mut f, "element");
        write_field_header(&mut f, &mut cml, 4, 5);
        write_zigzag_i32(&mut f, 0);
        write_field_header(&mut f, &mut cml, 5, 6);
        write_zigzag_i64(&mut f, 6);
        write_field_header(&mut f, &mut cml, 6, 6);
        write_zigzag_i64(&mut f, page_len);
        write_field_header(&mut f, &mut cml, 7, 6);
        write_zigzag_i64(&mut f, page_len);
        write_field_header(&mut f, &mut cml, 9, 6);
        write_zigzag_i64(&mut f, 4);
        f.push(0);
        f.push(0);
        write_field_header(&mut f, &mut rgl, 2, 6);
        write_zigzag_i64(&mut f, page_len);
        write_field_header(&mut f, &mut rgl, 3, 6);
        write_zigzag_i64(&mut f, 2);
        f.push(0);
        write_field_header(&mut f, &mut last, 5, 9);
        write_list_header(&mut f, 12, 1);
        let mut kvl = 0i16;
        write_field_header(&mut f, &mut kvl, 1, 8);
        write_thrift_string(&mut f, ARROW_SCHEMA_META_KEY);
        write_field_header(&mut f, &mut kvl, 2, 8);
        write_thrift_string(&mut f, &fsl3_req);
        f.push(0);
        f.push(0);
        let bad_rep_bytes = build_parquet_with_footer(&page, &f);
        assert!(run_parquet_bytes("fsl3_mismatched_rep_levels", &bad_rep_bytes).is_err());
    }

    #[test]
    fn test_rejects_parquet_string_dict_dos_and_accepts_valid_narrow_key_pyarrow_dict() {
        // 1. C6 (Parquet): 100 KiB string in DICTIONARY_PAGE + 500,000 RLE_DICTIONARY rows
        // (bit_width = 0 => 1-byte data page payload!) expands to 50 GB logical string bytes.
        let entry_len = 100_000usize;
        let mut big_dict_payload = Vec::with_capacity(4 + entry_len);
        big_dict_payload.extend_from_slice(&u32_to_le(u32::try_from(entry_len).expect("elen")));
        big_dict_payload.resize(4 + entry_len, b'X');
        let big_dict_page = write_dict_page(&big_dict_payload, 1);
        let rle_data_page = write_encoded_data_page(&[0u8], 500_000, ENCODING_RLE_DICTIONARY);
        let mut bomb_body = big_dict_page.clone();
        bomb_body.extend_from_slice(&rle_data_page);
        let data_off = 4 + i64::try_from(big_dict_page.len()).expect("dlen");
        let total_len = i64::try_from(bomb_body.len()).expect("tlen");
        let bomb_footer =
            build_single_col_footer(6, None, 500_000, data_off, Some(4), total_len, total_len);
        let bomb_bytes = build_parquet_with_footer(&bomb_body, &bomb_footer);
        let start = std::time::Instant::now();
        let err = expect_parquet_err("parquet_string_dict_dos", &bomb_bytes);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "parquet string dict DoS check took too long: {:?}",
            start.elapsed()
        );
        assert!(
            err.to_string().contains("dictionary logical string bytes"),
            "unexpected err: {err}"
        );

        // 2. H1 (Parquet): Valid 200-row PyArrow-style non-Polars Dictionary(Int8, Utf8View)
        // with 2 unique strings in DICTIONARY_PAGE and RLE_DICTIONARY data page succeeds cleanly!
        let mut small_dict_payload = Vec::new();
        for s in ["alpha", "beta"] {
            small_dict_payload.extend_from_slice(&u32_to_le(u32::try_from(s.len()).expect("len")));
            small_dict_payload.extend_from_slice(s.as_bytes());
        }
        let small_dict_page = write_dict_page(&small_dict_payload, 2);
        // RLE_DICTIONARY values: bit_width=1, RLE run of 100 zeros + RLE run of 100 ones
        let mut idx_payload = vec![1u8]; // bit_width = 1
        write_varint(&mut idx_payload, 100 << 1);
        idx_payload.push(0);
        write_varint(&mut idx_payload, 100 << 1);
        idx_payload.push(1);
        let small_data_page = write_encoded_data_page(&idx_payload, 200, ENCODING_RLE_DICTIONARY);
        let mut valid_body = small_dict_page.clone();
        valid_body.extend_from_slice(&small_data_page);
        let valid_data_off = 4 + i64::try_from(small_dict_page.len()).expect("sdlen");
        let valid_total_len = i64::try_from(valid_body.len()).expect("vtlen");
        let pyarrow_i8_dict =
            build_single_field_arrow_schema_b64("c0", 24, None, Some((0, 8, true)), &[], true);
        let valid_footer = build_single_col_footer_with_kv(
            6,
            None,
            200,
            valid_data_off,
            Some(4),
            valid_total_len,
            &[(ARROW_SCHEMA_META_KEY, &pyarrow_i8_dict)],
        );
        let valid_bytes = build_parquet_with_footer(&valid_body, &valid_footer);
        let collected = run_parquet_bytes("valid_pyarrow_i8_dict_200_rows", &valid_bytes)
            .expect("valid 200-row Dictionary(Int8, Utf8View) with 2 entries should succeed")
            .collect()
            .expect("collect");
        assert_eq!(collected.height(), 200);
        assert_eq!(collected.width(), 1);
    }

    fn write_v2_data_page(
        rep_bytes: &[u8],
        def_bytes: &[u8],
        values_bytes: &[u8],
        num_values: i32,
        num_nulls: i32,
        num_rows: i32,
        encoding: i32,
    ) -> Vec<u8> {
        let payload_len = rep_bytes.len() + def_bytes.len() + values_bytes.len();
        let payload_len_i32 = i32::try_from(payload_len).expect("payload len");
        let mut page = Vec::new();
        let mut pl = 0i16;
        write_field_header(&mut page, &mut pl, 1, 5); // PageType::DATA_PAGE_V2 (3)
        write_zigzag_i32(&mut page, 3);
        write_field_header(&mut page, &mut pl, 2, 5); // uncompressed_page_size
        write_zigzag_i32(&mut page, payload_len_i32);
        write_field_header(&mut page, &mut pl, 3, 5); // compressed_page_size
        write_zigzag_i32(&mut page, payload_len_i32);
        write_field_header(&mut page, &mut pl, 8, 12); // data_page_header_v2
        let mut v2 = 0i16;
        write_field_header(&mut page, &mut v2, 1, 5); // num_values
        write_zigzag_i32(&mut page, num_values);
        write_field_header(&mut page, &mut v2, 2, 5); // num_nulls
        write_zigzag_i32(&mut page, num_nulls);
        write_field_header(&mut page, &mut v2, 3, 5); // num_rows
        write_zigzag_i32(&mut page, num_rows);
        write_field_header(&mut page, &mut v2, 4, 5); // encoding
        write_zigzag_i32(&mut page, encoding);
        write_field_header(&mut page, &mut v2, 5, 5); // def_len
        write_zigzag_i32(&mut page, i32::try_from(def_bytes.len()).expect("def len"));
        write_field_header(&mut page, &mut v2, 6, 5); // rep_len
        write_zigzag_i32(&mut page, i32::try_from(rep_bytes.len()).expect("rep len"));
        write_field_header(&mut page, &mut v2, 7, 2); // is_compressed = false
        page.push(0); // end DataPageHeaderV2
        page.push(0); // end PageHeader
        page.extend_from_slice(rep_bytes);
        page.extend_from_slice(def_bytes);
        page.extend_from_slice(values_bytes);
        page
    }

    fn build_single_optional_col_footer_with_kv(
        physical_type: i32,
        num_rows: i64,
        data_page_offset: i64,
        dictionary_page_offset: Option<i64>,
        total_size: i64,
        kv_entries: &[(&str, &str)],
    ) -> Vec<u8> {
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 2);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, 2);
        write_root_schema_element(&mut f, 1);
        write_optional_leaf_schema_element(&mut f, "c0", physical_type);
        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, num_rows);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 1);

        let mut rgl = 0i16;
        write_field_header(&mut f, &mut rgl, 1, 9);
        write_list_header(&mut f, 12, 1);

        let mut ccl = 0i16;
        write_field_header(&mut f, &mut ccl, 2, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut ccl, 3, 12);
        write_column_meta_data(
            &mut f,
            physical_type,
            num_rows,
            data_page_offset,
            dictionary_page_offset,
            total_size,
            total_size,
        );
        f.push(0);

        write_field_header(&mut f, &mut rgl, 2, 6);
        write_zigzag_i64(&mut f, total_size.max(0));
        write_field_header(&mut f, &mut rgl, 3, 6);
        write_zigzag_i64(&mut f, num_rows);
        f.push(0);

        if !kv_entries.is_empty() {
            write_field_header(&mut f, &mut last, 5, 9);
            write_list_header(&mut f, 12, kv_entries.len());
            for &(k, v) in kv_entries {
                let mut kvl = 0i16;
                write_field_header(&mut f, &mut kvl, 1, 8);
                write_thrift_string(&mut f, k);
                write_field_header(&mut f, &mut kvl, 2, 8);
                write_thrift_string(&mut f, v);
                f.push(0);
            }
        }
        f.push(0);
        f
    }

    #[test]
    fn test_top_level_dictionary_v2_panic_rejected_and_valid_v2_accepted() {
        let mut dict_payload = Vec::new();
        for s in ["foo", "bar"] {
            dict_payload.extend_from_slice(&u32_to_le(u32::try_from(s.len()).expect("len")));
            dict_payload.extend_from_slice(s.as_bytes());
        }
        let dict_page = write_dict_page(&dict_payload, 2);
        let data_off = 4 + i64::try_from(dict_page.len()).expect("dlen");

        let cat2_schema = build_single_field_arrow_schema_b64(
            "c0",
            24,
            None,
            Some((0, 32, false)),
            &[(DTYPE_CATEGORICAL_NEW, "0;0;u32;")],
            true,
        );
        let pyarrow_dict_schema =
            build_single_field_arrow_schema_b64("c0", 24, None, Some((0, 32, false)), &[], true);

        // 1. Crafted DataPageV2: header claims num_nulls = 0, but def_levels = [0x04, 0x00]
        // encodes 2 nulls and values has 0 indices -> must reject cleanly (no panic!).
        let bad_v2_page =
            write_v2_data_page(&[], &[0x04, 0x00], &[1u8], 2, 0, 2, ENCODING_RLE_DICTIONARY);
        let mut bad_body = dict_page.clone();
        bad_body.extend_from_slice(&bad_v2_page);
        let bad_total = i64::try_from(bad_body.len()).expect("len");
        for (name, schema_b64) in [
            ("v2_top_dict_bad_nulls_cat2", cat2_schema.as_str()),
            (
                "v2_top_dict_bad_nulls_pyarrow",
                pyarrow_dict_schema.as_str(),
            ),
        ] {
            let footer = build_single_optional_col_footer_with_kv(
                6,
                2,
                data_off,
                Some(4),
                bad_total,
                &[(ARROW_SCHEMA_META_KEY, schema_b64)],
            );
            let bytes = build_parquet_with_footer(&bad_body, &footer);
            assert!(
                run_parquet_bytes(name, &bytes).is_err(),
                "expected clean error for {name}"
            );
        }

        // 2. Valid DataPageV2 on top-level nullable Dictionary with num_nulls = 0 and def_len = 0
        // (standard V2 writer omission of all-1 def levels) must succeed!
        let valid_v2_page = write_v2_data_page(
            &[],
            &[],
            &[1u8, 0x02, 0x00, 0x02, 0x01],
            2,
            0,
            2,
            ENCODING_RLE_DICTIONARY,
        );
        let mut valid_body = dict_page;
        valid_body.extend_from_slice(&valid_v2_page);
        let valid_total = i64::try_from(valid_body.len()).expect("len");
        for (name, schema_b64) in [
            ("v2_top_dict_valid_def0_cat2", cat2_schema.as_str()),
            (
                "v2_top_dict_valid_def0_pyarrow",
                pyarrow_dict_schema.as_str(),
            ),
        ] {
            let footer = build_single_optional_col_footer_with_kv(
                6,
                2,
                data_off,
                Some(4),
                valid_total,
                &[(ARROW_SCHEMA_META_KEY, schema_b64)],
            );
            let bytes = build_parquet_with_footer(&valid_body, &footer);
            let df = run_parquet_bytes(name, &bytes)
                .expect("valid V2 top-level nullable Dictionary with num_nulls=0, def_len=0 should succeed")
                .collect()
                .expect("collect");
            assert_eq!(df.height(), 2);
            assert_eq!(df.width(), 1);
        }
    }

    fn build_list_struct_two_leaf_parquet(
        rg_rows: i64,
        a_page: &[u8],
        a_nvals: i64,
        b_page: &[u8],
        b_nvals: i64,
    ) -> Vec<u8> {
        let mut body = a_page.to_vec();
        let a_len = i64::try_from(a_page.len()).expect("alen");
        let b_off = 4 + a_len;
        let b_len = i64::try_from(b_page.len()).expect("blen");
        body.extend_from_slice(b_page);

        let mut lf = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut lf, &mut last, 1, 5);
        write_zigzag_i32(&mut lf, 1);
        write_field_header(&mut lf, &mut last, 2, 9);
        write_list_header(&mut lf, 12, 5);
        write_root_schema_element(&mut lf, 1);
        let mut outer = 0i16;
        write_field_header(&mut lf, &mut outer, 3, 5);
        write_zigzag_i32(&mut lf, 1); // OPTIONAL LIST
        write_field_header(&mut lf, &mut outer, 4, 8);
        write_thrift_string(&mut lf, "items");
        write_field_header(&mut lf, &mut outer, 5, 5);
        write_zigzag_i32(&mut lf, 1);
        write_field_header(&mut lf, &mut outer, 6, 5);
        write_zigzag_i32(&mut lf, 3); // ConvertedType::LIST
        lf.push(0);
        let mut gl = 0i16;
        write_field_header(&mut lf, &mut gl, 3, 5);
        write_zigzag_i32(&mut lf, 2); // REPEATED
        write_field_header(&mut lf, &mut gl, 4, 8);
        write_thrift_string(&mut lf, "list");
        write_field_header(&mut lf, &mut gl, 5, 5);
        write_zigzag_i32(&mut lf, 2);
        lf.push(0);
        write_leaf_schema_element(&mut lf, "a", 2, None);
        write_leaf_schema_element(&mut lf, "b", 2, None);

        write_field_header(&mut lf, &mut last, 3, 6);
        write_zigzag_i64(&mut lf, rg_rows);
        write_field_header(&mut lf, &mut last, 4, 9);
        write_list_header(&mut lf, 12, 1);
        let mut rgl = 0i16;
        write_field_header(&mut lf, &mut rgl, 1, 9);
        write_list_header(&mut lf, 12, 2);
        for (leaf_name, nvals, off, clen) in
            [("a", a_nvals, 4i64, a_len), ("b", b_nvals, b_off, b_len)]
        {
            let mut ccl = 0i16;
            write_field_header(&mut lf, &mut ccl, 2, 6);
            write_zigzag_i64(&mut lf, 0);
            write_field_header(&mut lf, &mut ccl, 3, 12);
            let mut cml = 0i16;
            write_field_header(&mut lf, &mut cml, 1, 5);
            write_zigzag_i32(&mut lf, 2);
            write_field_header(&mut lf, &mut cml, 2, 9);
            write_list_header(&mut lf, 5, 1);
            write_zigzag_i32(&mut lf, 0);
            write_field_header(&mut lf, &mut cml, 3, 9);
            write_list_header(&mut lf, 8, 3);
            write_thrift_string(&mut lf, "items");
            write_thrift_string(&mut lf, "list");
            write_thrift_string(&mut lf, leaf_name);
            write_field_header(&mut lf, &mut cml, 4, 5);
            write_zigzag_i32(&mut lf, 0);
            write_field_header(&mut lf, &mut cml, 5, 6);
            write_zigzag_i64(&mut lf, nvals);
            write_field_header(&mut lf, &mut cml, 6, 6);
            write_zigzag_i64(&mut lf, clen);
            write_field_header(&mut lf, &mut cml, 7, 6);
            write_zigzag_i64(&mut lf, clen);
            write_field_header(&mut lf, &mut cml, 9, 6);
            write_zigzag_i64(&mut lf, off);
            lf.push(0);
            lf.push(0);
        }
        write_field_header(&mut lf, &mut rgl, 2, 6);
        write_zigzag_i64(&mut lf, a_len + b_len);
        write_field_header(&mut lf, &mut rgl, 3, 6);
        write_zigzag_i64(&mut lf, rg_rows);
        lf.push(0);
        lf.push(0);
        build_parquet_with_footer(&body, &lf)
    }

    fn build_top_list_parquet_file(
        page: &[u8],
        kv: &[(&str, &str)],
        optional_outer: bool,
    ) -> Vec<u8> {
        let page_len = i64::try_from(page.len()).expect("len");
        let mut f = Vec::new();
        let mut l = 0i16;
        write_field_header(&mut f, &mut l, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut l, 2, 9);
        write_list_header(&mut f, 12, 4);
        write_root_schema_element(&mut f, 1);
        let mut gl = 0i16;
        write_field_header(&mut f, &mut gl, 3, 5);
        write_zigzag_i32(&mut f, i32::from(optional_outer));
        write_field_header(&mut f, &mut gl, 4, 8);
        write_thrift_string(&mut f, "xs");
        write_field_header(&mut f, &mut gl, 5, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut gl, 6, 5);
        write_zigzag_i32(&mut f, 3);
        f.push(0);
        let mut ll = 0i16;
        write_field_header(&mut f, &mut ll, 3, 5);
        write_zigzag_i32(&mut f, 2);
        write_field_header(&mut f, &mut ll, 4, 8);
        write_thrift_string(&mut f, "list");
        write_field_header(&mut f, &mut ll, 5, 5);
        write_zigzag_i32(&mut f, 1);
        f.push(0);
        write_leaf_schema_element(&mut f, "element", 2, None);
        write_field_header(&mut f, &mut l, 3, 6);
        write_zigzag_i64(&mut f, 2);
        write_field_header(&mut f, &mut l, 4, 9);
        write_list_header(&mut f, 12, 1);
        let mut rgl2 = 0i16;
        write_field_header(&mut f, &mut rgl2, 1, 9);
        write_list_header(&mut f, 12, 1);
        let mut ccl2 = 0i16;
        write_field_header(&mut f, &mut ccl2, 2, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut ccl2, 3, 12);
        let mut cml = 0i16;
        write_field_header(&mut f, &mut cml, 1, 5);
        write_zigzag_i32(&mut f, 2);
        write_field_header(&mut f, &mut cml, 2, 9);
        write_list_header(&mut f, 5, 1);
        write_zigzag_i32(&mut f, 0);
        write_field_header(&mut f, &mut cml, 3, 9);
        write_list_header(&mut f, 8, 3);
        write_thrift_string(&mut f, "xs");
        write_thrift_string(&mut f, "list");
        write_thrift_string(&mut f, "element");
        write_field_header(&mut f, &mut cml, 4, 5);
        write_zigzag_i32(&mut f, 0);
        write_field_header(&mut f, &mut cml, 5, 6);
        write_zigzag_i64(&mut f, 2);
        write_field_header(&mut f, &mut cml, 6, 6);
        write_zigzag_i64(&mut f, page_len);
        write_field_header(&mut f, &mut cml, 7, 6);
        write_zigzag_i64(&mut f, page_len);
        write_field_header(&mut f, &mut cml, 9, 6);
        write_zigzag_i64(&mut f, 4);
        f.push(0);
        f.push(0);
        write_field_header(&mut f, &mut rgl2, 2, 6);
        write_zigzag_i64(&mut f, page_len);
        write_field_header(&mut f, &mut rgl2, 3, 6);
        write_zigzag_i64(&mut f, 2);
        f.push(0);
        if !kv.is_empty() {
            write_field_header(&mut f, &mut l, 5, 9);
            write_list_header(&mut f, 12, kv.len());
            for &(k, v) in kv {
                let mut kvl = 0i16;
                write_field_header(&mut f, &mut kvl, 1, 8);
                write_thrift_string(&mut f, k);
                write_field_header(&mut f, &mut kvl, 2, 8);
                write_thrift_string(&mut f, v);
                f.push(0);
            }
        }
        f.push(0);
        build_parquet_with_footer(page, &f)
    }

    #[test]
    fn test_rejects_row_group_height_mismatches() {
        // 1. Flat INT64 column with col_num_values (1) != rg.num_rows() (3).
        let flat_page = write_plain_data_page(&[0u8; 8], 1);
        let flat_len = i64::try_from(flat_page.len()).expect("len");
        let mut ff = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut ff, &mut last, 1, 5);
        write_zigzag_i32(&mut ff, 1);
        write_field_header(&mut ff, &mut last, 2, 9);
        write_list_header(&mut ff, 12, 2);
        write_root_schema_element(&mut ff, 1);
        write_leaf_schema_element(&mut ff, "c0", 2, None);
        write_field_header(&mut ff, &mut last, 3, 6);
        write_zigzag_i64(&mut ff, 3);
        write_field_header(&mut ff, &mut last, 4, 9);
        write_list_header(&mut ff, 12, 1);
        let mut rgl = 0i16;
        write_field_header(&mut ff, &mut rgl, 1, 9);
        write_list_header(&mut ff, 12, 1);
        let mut ccl = 0i16;
        write_field_header(&mut ff, &mut ccl, 2, 6);
        write_zigzag_i64(&mut ff, 0);
        write_field_header(&mut ff, &mut ccl, 3, 12);
        write_column_meta_data(&mut ff, 2, 1, 4, None, flat_len, flat_len);
        ff.push(0);
        write_field_header(&mut ff, &mut rgl, 2, 6);
        write_zigzag_i64(&mut ff, flat_len);
        write_field_header(&mut ff, &mut rgl, 3, 6);
        write_zigzag_i64(&mut ff, 3);
        ff.push(0);
        ff.push(0);
        let flat_bytes = build_parquet_with_footer(&flat_page, &ff);
        assert!(run_parquet_bytes("flat_col_height_mismatch", &flat_bytes).is_err());

        // 2. Top-level List<Int64> height mismatch: rg_rows = 2, rep=[0, 1], def=[1, 1] => 1 row != 2.
        let mut list_payload = Vec::new();
        list_payload.extend_from_slice(&u32_to_le(4)); // rep_len = 4
        list_payload.extend_from_slice(&[2, 0, 2, 1]); // rep = [0, 1]
        list_payload.extend_from_slice(&u32_to_le(2)); // def_len = 2
        list_payload.extend_from_slice(&[4, 1]); // def = [1, 1]
        list_payload.extend_from_slice(&[0u8; 16]);
        let list_page = write_plain_data_page(&list_payload, 2);
        let top_list_bytes = build_top_list_parquet_file(&list_page, &[], false);
        assert!(run_parquet_bytes("top_list_height_mismatch", &top_list_bytes).is_err());

        // 3. Top-level nullable FixedSizeList<Int64, 2> height mismatch:
        // rg_rows = 2, num_values = 2 (in valid range 2..=4 for width 2), rep=[0, 1], def=[2, 2] -> 1 row != 2.
        let mut fsl_payload = Vec::new();
        fsl_payload.extend_from_slice(&u32_to_le(4)); // rep_len = 4
        fsl_payload.extend_from_slice(&[2, 0, 2, 1]); // rep = [0, 1]
        fsl_payload.extend_from_slice(&u32_to_le(2)); // def_len = 2
        fsl_payload.extend_from_slice(&[4, 2]); // def = [2, 2]
        fsl_payload.extend_from_slice(&[0u8; 16]);
        let fsl_page = write_plain_data_page(&fsl_payload, 2);
        let fsl2_opt = build_fixed_size_list_int64_arrow_schema_b64("xs", true, 2);
        let fsl_bytes =
            build_top_list_parquet_file(&fsl_page, &[(ARROW_SCHEMA_META_KEY, &fsl2_opt)], true);
        assert!(run_parquet_bytes("top_fsl_height_mismatch", &fsl_bytes).is_err());
    }

    #[test]
    fn test_rejects_list_struct_outer_boundary_mismatches() {
        // 1. List<Struct<a, b>> outer-list row-count mismatch:
        // a has [[s1], [s2]] (2 rows, 2 structs: rep=[0,0], def=[2,2]);
        // b has [[s1, s2]] (1 row, 2 structs: rep=[0,1], def=[2,2]) -> rejected!
        let mut a_p = Vec::new();
        a_p.extend_from_slice(&u32_to_le(2));
        a_p.extend_from_slice(&[4, 0]); // rep=[0, 0]
        a_p.extend_from_slice(&u32_to_le(2));
        a_p.extend_from_slice(&[4, 2]); // def=[2, 2]
        a_p.extend_from_slice(&[0u8; 16]);
        let a_page = write_plain_data_page(&a_p, 2);

        let mut b_p1 = Vec::new();
        b_p1.extend_from_slice(&u32_to_le(4));
        b_p1.extend_from_slice(&[2, 0, 2, 1]); // rep=[0, 1]
        b_p1.extend_from_slice(&u32_to_le(2));
        b_p1.extend_from_slice(&[4, 2]); // def=[2, 2]
        b_p1.extend_from_slice(&[0u8; 16]);
        let b_page1 = write_plain_data_page(&b_p1, 2);
        let bytes_ls1 = build_list_struct_two_leaf_parquet(2, &a_page, 2, &b_page1, 2);
        assert!(run_parquet_bytes("list_struct_outer_rows_mismatch", &bytes_ls1).is_err());

        // 2. List<Struct<a, b>> same row count (2) AND same total inner structs (2),
        // but different outer list boundaries: a=[[s1], [s2]] vs b=[[s1, s2], []] -> rejected!
        let mut b_p2 = Vec::new();
        b_p2.extend_from_slice(&u32_to_le(6));
        b_p2.extend_from_slice(&[2, 0, 2, 1, 2, 0]); // rep=[0, 1, 0]
        b_p2.extend_from_slice(&u32_to_le(4));
        b_p2.extend_from_slice(&[4, 2, 2, 1]); // def=[2, 2, 1] (empty second list)
        b_p2.extend_from_slice(&[0u8; 16]);
        let b_page2 = write_plain_data_page(&b_p2, 3);
        let bytes_ls2 = build_list_struct_two_leaf_parquet(2, &a_page, 2, &b_page2, 3);
        let err = expect_parquet_err("list_struct_outer_boundary_mismatch", &bytes_ls2);
        assert!(
            err.to_string().contains("ancestor list boundaries"),
            "unexpected err: {err}"
        );
    }

    fn build_n_null_fields_arrow_schema_b64(num_fields: usize) -> String {
        let mut fb = MiniFbBuilder::new();
        fb.push_u32(0);
        let [v0, v1] = u16_to_le(4);
        let msg_body = [v0, v1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let msg_off = fb.write_table(&[4, 6, 8], &msg_body);
        fb.patch_u32_rel(0, msg_off);
        let schema_off = fb.write_table(&[0, 4], &[0u8; 4]);
        fb.patch_u32_rel(msg_off + 8, schema_off);
        fb.align(4);
        let fields_vec_off = fb.buf.len();
        fb.push_u32(u32::try_from(num_fields).expect("nf"));
        let slots_start = fb.buf.len();
        for _ in 0..num_fields {
            fb.push_u32(0);
        }
        fb.patch_u32_rel(schema_off + 4, fields_vec_off);

        let null_type_off = fb.write_empty_table();
        for i in 0..num_fields {
            // Arrow Type tag 1 = Null
            let field_body = [0, 0, 0, 0, 1, 1, 0, 0, 0, 0, 0, 0];
            let field_off = fb.write_table(&[4, 8, 9, 12], &field_body);
            fb.patch_u32_rel(slots_start + i * 4, field_off);
            let name_off = fb.write_string(&format!("g{i}"));
            fb.patch_u32_rel(field_off + 4, name_off);
            // Write a fresh empty table per field so forward u32 relative offset stays valid.
            let ty_off = if i == 0 && null_type_off > field_off + 12 {
                null_type_off
            } else {
                fb.write_empty_table()
            };
            fb.patch_u32_rel(field_off + 12, ty_off);
        }
        finish_fb_schema_b64(&fb.buf)
    }

    #[test]
    fn test_rejects_many_row_groups_times_arrow_schema_ghost_null_columns() {
        let build_ghost_rg_file = |num_rgs: usize, num_ghost_cols: usize| {
            let arrow_schema_b64 = build_n_null_fields_arrow_schema_b64(num_ghost_cols);
            let mut f = Vec::new();
            let mut last = 0i16;
            write_field_header(&mut f, &mut last, 1, 5);
            write_zigzag_i32(&mut f, 1);
            write_field_header(&mut f, &mut last, 2, 9);
            write_list_header(&mut f, 12, 1);
            write_root_schema_element(&mut f, 0);
            write_field_header(&mut f, &mut last, 3, 6);
            write_zigzag_i64(&mut f, i64::try_from(num_rgs).expect("rgs"));
            write_field_header(&mut f, &mut last, 4, 9);
            write_list_header(&mut f, 12, num_rgs);
            for _ in 0..num_rgs {
                let mut rgl = 0i16;
                write_field_header(&mut f, &mut rgl, 1, 9);
                write_list_header(&mut f, 12, 0);
                write_field_header(&mut f, &mut rgl, 2, 6);
                write_zigzag_i64(&mut f, 0);
                write_field_header(&mut f, &mut rgl, 3, 6);
                write_zigzag_i64(&mut f, 1);
                f.push(0);
            }
            write_field_header(&mut f, &mut last, 5, 9);
            write_list_header(&mut f, 12, 1);
            let mut kvl = 0i16;
            write_field_header(&mut f, &mut kvl, 1, 8);
            write_thrift_string(&mut f, ARROW_SCHEMA_META_KEY);
            write_field_header(&mut f, &mut kvl, 2, 8);
            write_thrift_string(&mut f, &arrow_schema_b64);
            f.push(0);
            f.push(0);
            build_parquet_with_footer(&[], &f)
        };

        // 1. 2,000 row groups × 1,024 ghost Null columns = 2,048,000 > MAX_PARQUET_PAGES
        let bomb1 = build_ghost_rg_file(2_000, 1_024);
        assert!(run_parquet_bytes("ghost_null_rg_x_cols_cap", &bomb1).is_err());

        // 2. 1,000 row groups × 200 ghost Null columns = 200,000 * 128 B = 25.6 MB > 16 MiB budget
        let bomb2 = build_ghost_rg_file(1_000, 200);
        let err = expect_parquet_err("ghost_null_rg_overhead_budget", &bomb2);
        assert!(err.to_string().contains("budget"), "unexpected err: {err}");
    }

    fn build_single_encoded_col_parquet(
        physical_type: i32,
        num_rows: i64,
        encoding: i32,
        values_payload: &[u8],
    ) -> Vec<u8> {
        let page = write_encoded_data_page(
            values_payload,
            i32::try_from(num_rows).expect("rows"),
            encoding,
        );
        let page_len = i64::try_from(page.len()).expect("len");
        let footer =
            build_single_col_footer(physical_type, None, num_rows, 4, None, page_len, page_len);
        build_parquet_with_footer(&page, &footer)
    }

    #[test]
    fn test_accepts_valid_byte_stream_split_and_delta_binary_packed() {
        // 1. BYTE_STREAM_SPLIT on FLOAT ([1.5, -2.25, 3.75]) and INT32 ([100, -200, 300])
        let floats = [1.5f32, -2.25f32, 3.75f32];
        let mut float_split = Vec::new();
        for byte_idx in 0..4 {
            for &val in &floats {
                let le = u32_to_le(val.to_bits());
                float_split.push(*le.get(byte_idx).expect("byte"));
            }
        }
        let float_file =
            build_single_encoded_col_parquet(4, 3, ENCODING_BYTE_STREAM_SPLIT, &float_split);
        let float_df = run_parquet_bytes("valid_bss_f32", &float_file)
            .expect("valid BYTE_STREAM_SPLIT f32 should succeed")
            .collect()
            .expect("collect");
        let decoded_floats: Vec<f32> = float_df
            .column("c0")
            .expect("c0")
            .f32()
            .expect("f32")
            .into_no_null_iter()
            .collect();
        assert_eq!(decoded_floats, floats);

        let ints = [100i32, -200i32, 300i32];
        let mut int_split = Vec::new();
        for byte_idx in 0..4 {
            for &val in &ints {
                let le = u32_to_le(val.cast_unsigned());
                int_split.push(*le.get(byte_idx).expect("byte"));
            }
        }
        let int_file =
            build_single_encoded_col_parquet(1, 3, ENCODING_BYTE_STREAM_SPLIT, &int_split);
        let int_df = run_parquet_bytes("valid_bss_i32", &int_file)
            .expect("valid BYTE_STREAM_SPLIT i32 should succeed")
            .collect()
            .expect("collect");
        let decoded_ints: Vec<i32> = int_df
            .column("c0")
            .expect("c0")
            .i32()
            .expect("i32")
            .into_no_null_iter()
            .collect();
        assert_eq!(decoded_ints, ints);

        // 2. DELTA_BINARY_PACKED on INT32 ([1, 2, 3, 4, 5, 1]) and INT64 ([10, 20, 30, 40, 50] bw=0)
        let dbp_i32: &[u8] = &[
            128,
            1,
            4,
            6,
            2,
            7,
            3,
            255,
            0,
            0,
            0b0110_1101,
            0b0000_1011,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        let dbp_i32_bytes =
            build_single_encoded_col_parquet(1, 6, ENCODING_DELTA_BINARY_PACKED, dbp_i32);
        let df_dbp_i32 = run_parquet_bytes("valid_dbp_i32", &dbp_i32_bytes)
            .expect("valid DELTA_BINARY_PACKED i32 should succeed")
            .collect()
            .expect("collect");
        let got_dbp_i32: Vec<i32> = df_dbp_i32
            .column("c0")
            .expect("c0")
            .i32()
            .expect("i32")
            .into_no_null_iter()
            .collect();
        assert_eq!(got_dbp_i32, vec![1, 2, 3, 4, 5, 1]);

        let dbp_i64: &[u8] = &[128, 1, 4, 5, 20, 20, 0, 0, 0, 0];
        let dbp_i64_bytes =
            build_single_encoded_col_parquet(2, 5, ENCODING_DELTA_BINARY_PACKED, dbp_i64);
        let df_dbp_i64 = run_parquet_bytes("valid_dbp_i64", &dbp_i64_bytes)
            .expect("valid DELTA_BINARY_PACKED i64 should succeed")
            .collect()
            .expect("collect");
        let got_dbp_i64: Vec<i64> = df_dbp_i64
            .column("c0")
            .expect("c0")
            .i64()
            .expect("i64")
            .into_no_null_iter()
            .collect();
        assert_eq!(got_dbp_i64, vec![10, 20, 30, 40, 50]);
    }

    #[test]
    fn test_accepts_valid_delta_length_and_delta_byte_array() {
        // 1. DELTA_LENGTH_BYTE_ARRAY on BYTE_ARRAY (["Hello", "World"])
        let mut delta_len_payload = vec![128, 1, 4, 2, 10, 0, 0, 0, 0, 0];
        delta_len_payload.extend_from_slice(b"HelloWorld");
        let delta_len_file = build_single_encoded_col_parquet(
            6,
            2,
            ENCODING_DELTA_LENGTH_BYTE_ARRAY,
            &delta_len_payload,
        );
        let delta_len_df = run_parquet_bytes("valid_dlba", &delta_len_file)
            .expect("valid DELTA_LENGTH_BYTE_ARRAY should succeed")
            .collect()
            .expect("collect");
        let decoded_delta_len: Vec<Option<&[u8]>> = delta_len_df
            .column("c0")
            .expect("c0")
            .binary()
            .expect("binary")
            .iter()
            .collect();
        assert_eq!(
            decoded_delta_len,
            vec![Some(b"Hello".as_slice()), Some(b"World".as_slice())]
        );

        // 2. DELTA_BYTE_ARRAY on BYTE_ARRAY (["Hello", "Helicopter"] with 3-byte prefix sharing)
        let mut prefix_delta_payload = vec![
            128, 1, 4, 2, 0, 6, 0, 0, 0, 0, // prefixes: [0, 3]
            128, 1, 4, 2, 10, 4, 0, 0, 0, 0, // suffixes: [5, 7]
        ];
        prefix_delta_payload.extend_from_slice(b"Helloicopter");
        let prefix_delta_file = build_single_encoded_col_parquet(
            6,
            2,
            ENCODING_DELTA_BYTE_ARRAY,
            &prefix_delta_payload,
        );
        let prefix_delta_df = run_parquet_bytes("valid_dba", &prefix_delta_file)
            .expect("valid DELTA_BYTE_ARRAY should succeed")
            .collect()
            .expect("collect");
        let decoded_prefix_delta: Vec<Option<&[u8]>> = prefix_delta_df
            .column("c0")
            .expect("c0")
            .binary()
            .expect("binary")
            .iter()
            .collect();
        assert_eq!(
            decoded_prefix_delta,
            vec![Some(b"Hello".as_slice()), Some(b"Helicopter".as_slice())]
        );
    }

    #[test]
    fn test_rejects_malformed_bss_dbp_and_dlba_payloads() {
        // 1. BYTE_STREAM_SPLIT malformed cases: misaligned, short, excess, unsupported type
        let bss_cases: [(&str, i32, i64, &[u8]); 4] = [
            ("bss_misaligned", 4, 1, &[0u8; 5]),
            ("bss_short", 4, 2, &[0u8; 4]),
            ("bss_excess", 4, 1, &[0u8; 8]),
            ("bss_byte_array", 6, 1, &[0u8; 8]),
        ];
        for (name, phys, rows, payload) in bss_cases {
            let bytes =
                build_single_encoded_col_parquet(phys, rows, ENCODING_BYTE_STREAM_SPLIT, payload);
            assert!(
                run_parquet_bytes(name, &bytes).is_err(),
                "expected err: {name}"
            );
        }

        // 2. DELTA_BINARY_PACKED malformed cases
        let mut dbp_oom = Vec::new();
        write_varint(&mut dbp_oom, 128);
        write_varint(&mut dbp_oom, 1);
        write_varint(&mut dbp_oom, 1_000_000_000);
        write_zigzag_i64(&mut dbp_oom, 0);
        write_zigzag_i64(&mut dbp_oom, 0);
        dbp_oom.push(0);

        let mut dbp_const_overflow = Vec::new();
        write_varint(&mut dbp_const_overflow, 128);
        write_varint(&mut dbp_const_overflow, 4);
        write_varint(&mut dbp_const_overflow, 3);
        write_zigzag_i64(&mut dbp_const_overflow, 0);
        write_zigzag_i64(&mut dbp_const_overflow, i64::MAX);
        dbp_const_overflow.extend_from_slice(&[0, 0, 0, 0]);

        let dbp_cases: [(&str, i64, &[u8]); 8] = [
            ("dbp_empty", 1, &[]),
            ("dbp_bad_block_size", 1, &[100, 1, 1, 0]),
            ("dbp_zero_miniblocks", 1, &[128, 1, 0, 1, 0]),
            ("dbp_bw65", 2, &[128, 1, 4, 2, 0, 0, 65, 0, 0, 0]),
            ("dbp_trunc_mb", 2, &[128, 1, 4, 2, 0, 0, 8, 0, 0, 0, 1, 2]),
            ("dbp_too_few", 2, &[128, 1, 4, 1, 0]),
            ("dbp_oom_count", 1, &dbp_oom),
            ("dbp_const_overflow", 3, &dbp_const_overflow),
        ];
        for (name, rows, payload) in dbp_cases {
            let bytes =
                build_single_encoded_col_parquet(2, rows, ENCODING_DELTA_BINARY_PACKED, payload);
            assert!(
                run_parquet_bytes(name, &bytes).is_err(),
                "expected err: {name}"
            );
        }

        // 3. DELTA_LENGTH_BYTE_ARRAY malformed cases: negative length, length sum > remaining data
        let dlba_neg = &[128, 1, 4, 1, 1];
        let dlba_oob = &[128, 1, 4, 1, 20, b'a', b'b'];
        for (name, payload) in [
            ("dlba_neg_len", dlba_neg.as_slice()),
            ("dlba_oob", dlba_oob.as_slice()),
        ] {
            let bytes =
                build_single_encoded_col_parquet(6, 1, ENCODING_DELTA_LENGTH_BYTE_ARRAY, payload);
            assert!(
                run_parquet_bytes(name, &bytes).is_err(),
                "expected err: {name}"
            );
        }
    }

    #[test]
    fn test_rejects_malformed_delta_byte_array_payloads() {
        let dba_neg_prefix: &[u8] = &[128, 1, 4, 1, 1, 128, 1, 4, 1, 0];
        let dba_neg_suffix: &[u8] = &[128, 1, 4, 1, 0, 128, 1, 4, 1, 1];
        let dba_prefix_gt_0: &[u8] = &[128, 1, 4, 1, 2, 128, 1, 4, 1, 0];
        let dba_prefix_gt_prev: &[u8] = &[
            128, 1, 4, 2, 0, 20, 0, 0, 0, 0, // prefixes: [0, 10]
            128, 1, 4, 2, 10, 0, 0, 0, 0, 0, // suffixes: [5, 5] -> 10 > 5!
            b'a', b'b', b'c', b'd', b'e', b'f', b'g', b'h', b'i', b'j',
        ];
        let dba_count_mismatch: &[u8] = &[
            128, 1, 4, 2, 0, 0, 0, 0, 0, 0, // 2 prefixes
            128, 1, 4, 1, 0, // 1 suffix
        ];
        let dba_suffix_oob: &[u8] = &[
            128, 1, 4, 1, 0, // prefix: [0]
            128, 1, 4, 1, 20, // suffix: [10], 0 bytes follow!
        ];

        for (name, rows, payload) in [
            ("dba_neg_prefix", 1i64, dba_neg_prefix),
            ("dba_neg_suffix", 1, dba_neg_suffix),
            ("dba_prefix_gt_0", 1, dba_prefix_gt_0),
            ("dba_prefix_gt_prev", 2, dba_prefix_gt_prev),
            ("dba_count_mismatch", 1, dba_count_mismatch),
            ("dba_suffix_oob", 1, dba_suffix_oob),
        ] {
            let bytes =
                build_single_encoded_col_parquet(6, rows, ENCODING_DELTA_BYTE_ARRAY, payload);
            assert!(
                run_parquet_bytes(name, &bytes).is_err(),
                "expected err: {name}"
            );
        }

        // Prefix-sharing OOM bomb: row 0 has 100 KiB string, rows 1..200 share full 100 KiB prefix
        // (0 suffix bytes) -> 20 MiB materialized from ~100 KiB page > 16 MiB budget.
        let mut dba_bomb = Vec::new();
        write_varint(&mut dba_bomb, 128);
        write_varint(&mut dba_bomb, 4);
        write_varint(&mut dba_bomb, 200);
        write_zigzag_i64(&mut dba_bomb, 0);
        write_zigzag_i64(&mut dba_bomb, 0);
        dba_bomb.extend_from_slice(&[17, 0, 0, 0]);
        let mut mb0_pref = [0u8; 68];
        let v100k = u32_to_le(100_000);
        if let Some(dst) = mb0_pref.get_mut(..3)
            && let Some(src) = v100k.get(..3)
        {
            dst.copy_from_slice(src);
        }
        dba_bomb.extend_from_slice(&mb0_pref);
        write_zigzag_i64(&mut dba_bomb, 0);
        dba_bomb.extend_from_slice(&[0, 0, 0, 0]);

        write_varint(&mut dba_bomb, 128);
        write_varint(&mut dba_bomb, 4);
        write_varint(&mut dba_bomb, 200);
        write_zigzag_i64(&mut dba_bomb, 100_000);
        write_zigzag_i64(&mut dba_bomb, -100_000);
        dba_bomb.extend_from_slice(&[17, 17, 17, 17]);
        let pack_17bit = |vals: &[u64; 32]| -> [u8; 68] {
            let mut out = [0u8; 68];
            for (idx, &v) in vals.iter().enumerate() {
                let bit_pos = idx * 17;
                let byte_idx = bit_pos / 8;
                let bit_off = bit_pos % 8;
                let shifted = v << bit_off;
                for k in 0..4 {
                    if let Some(slot) = out.get_mut(byte_idx + k) {
                        *slot |= u8::try_from((shifted >> (k * 8)) & 0xff).expect("byte");
                    }
                }
            }
            out
        };
        let mut s_mb0 = [100_000u64; 32];
        if let Some(first) = s_mb0.first_mut() {
            *first = 0;
        }
        let s_mb_rest = [100_000u64; 32];
        dba_bomb.extend_from_slice(&pack_17bit(&s_mb0));
        dba_bomb.extend_from_slice(&pack_17bit(&s_mb_rest));
        dba_bomb.extend_from_slice(&pack_17bit(&s_mb_rest));
        dba_bomb.extend_from_slice(&pack_17bit(&s_mb_rest));
        write_zigzag_i64(&mut dba_bomb, 0);
        dba_bomb.extend_from_slice(&[0, 0, 0, 0]);
        dba_bomb.resize(dba_bomb.len() + 100_000, b'Z');

        let bomb_bytes =
            build_single_encoded_col_parquet(6, 200, ENCODING_DELTA_BYTE_ARRAY, &dba_bomb);
        let err = expect_parquet_err("dba_prefix_sharing_oom", &bomb_bytes);
        assert!(err.to_string().contains("budget"), "unexpected err: {err}");
    }

    fn run_parquet_bytes_with_limit(name: &str, bytes: &[u8], max_bytes: u64) -> Result<LazyFrame> {
        let path = std::env::temp_dir().join(format!(
            "rsql_parquet_test_{name}_{}.parquet",
            std::process::id()
        ));
        std::fs::write(&path, bytes)?;
        let res = open_and_scan_parquet(&path.to_string_lossy(), max_bytes);
        drop(std::fs::remove_file(&path));
        res
    }

    fn build_single_col_parquet_with_codec(
        physical_type: i32,
        codec_id: i32,
        num_rows: i64,
        data_body: &[u8],
        dict_offset: Option<i64>,
        data_offset: i64,
        uncomp_size: i64,
    ) -> Vec<u8> {
        let comp_size = i64::try_from(data_body.len()).expect("len");
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, 2);
        write_root_schema_element(&mut f, 1);
        write_leaf_schema_element(&mut f, "c0", physical_type, None);
        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, num_rows);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 1);
        let mut rgl = 0i16;
        write_field_header(&mut f, &mut rgl, 1, 9);
        write_list_header(&mut f, 12, 1);
        let mut ccl = 0i16;
        write_field_header(&mut f, &mut ccl, 2, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut ccl, 3, 12);
        let mut cml = 0i16;
        write_field_header(&mut f, &mut cml, 1, 5);
        write_zigzag_i32(&mut f, physical_type);
        write_field_header(&mut f, &mut cml, 2, 9);
        write_list_header(&mut f, 5, 1);
        write_zigzag_i32(&mut f, 0);
        write_field_header(&mut f, &mut cml, 3, 9);
        write_list_header(&mut f, 8, 1);
        write_thrift_string(&mut f, "c0");
        write_field_header(&mut f, &mut cml, 4, 5);
        write_zigzag_i32(&mut f, codec_id);
        write_field_header(&mut f, &mut cml, 5, 6);
        write_zigzag_i64(&mut f, num_rows);
        write_field_header(&mut f, &mut cml, 6, 6);
        write_zigzag_i64(&mut f, uncomp_size);
        write_field_header(&mut f, &mut cml, 7, 6);
        write_zigzag_i64(&mut f, comp_size);
        write_field_header(&mut f, &mut cml, 9, 6);
        write_zigzag_i64(&mut f, data_offset);
        if let Some(doff) = dict_offset {
            write_field_header(&mut f, &mut cml, 11, 6);
            write_zigzag_i64(&mut f, doff);
        }
        f.push(0); // end ColumnMetaData
        f.push(0); // end ColumnChunk
        write_field_header(&mut f, &mut rgl, 2, 6);
        write_zigzag_i64(&mut f, uncomp_size);
        write_field_header(&mut f, &mut rgl, 3, 6);
        write_zigzag_i64(&mut f, num_rows);
        f.push(0); // end RowGroup
        f.push(0); // end FileMetaData
        build_parquet_with_footer(data_body, &f)
    }

    fn write_compressed_v1_page(
        compressed_payload: &[u8],
        uncomp_size: i32,
        num_values: i32,
        encoding: i32,
    ) -> Vec<u8> {
        let mut page = Vec::new();
        let mut pl = 0i16;
        write_field_header(&mut page, &mut pl, 1, 5);
        write_zigzag_i32(&mut page, 0); // DATA_PAGE
        write_field_header(&mut page, &mut pl, 2, 5);
        write_zigzag_i32(&mut page, uncomp_size);
        write_field_header(&mut page, &mut pl, 3, 5);
        write_zigzag_i32(
            &mut page,
            i32::try_from(compressed_payload.len()).expect("len"),
        );
        write_field_header(&mut page, &mut pl, 5, 12);
        let mut dp = 0i16;
        write_field_header(&mut page, &mut dp, 1, 5);
        write_zigzag_i32(&mut page, num_values);
        write_field_header(&mut page, &mut dp, 2, 5);
        write_zigzag_i32(&mut page, encoding);
        write_field_header(&mut page, &mut dp, 3, 5);
        write_zigzag_i32(&mut page, ENCODING_RLE);
        write_field_header(&mut page, &mut dp, 4, 5);
        write_zigzag_i32(&mut page, ENCODING_RLE);
        page.push(0);
        page.push(0);
        page.extend_from_slice(compressed_payload);
        page
    }

    fn write_compressed_v2_page(
        def_bytes: &[u8],
        compressed_values: &[u8],
        uncomp_page_size: i32,
        num_values: i32,
        encoding: i32,
    ) -> Vec<u8> {
        let comp_page_size = i32::try_from(def_bytes.len() + compressed_values.len()).expect("len");
        let mut page = Vec::new();
        let mut pl = 0i16;
        write_field_header(&mut page, &mut pl, 1, 5);
        write_zigzag_i32(&mut page, 3); // DATA_PAGE_V2
        write_field_header(&mut page, &mut pl, 2, 5);
        write_zigzag_i32(&mut page, uncomp_page_size);
        write_field_header(&mut page, &mut pl, 3, 5);
        write_zigzag_i32(&mut page, comp_page_size);
        write_field_header(&mut page, &mut pl, 8, 12);
        let mut v2 = 0i16;
        write_field_header(&mut page, &mut v2, 1, 5);
        write_zigzag_i32(&mut page, num_values);
        write_field_header(&mut page, &mut v2, 2, 5);
        write_zigzag_i32(&mut page, 0);
        write_field_header(&mut page, &mut v2, 3, 5);
        write_zigzag_i32(&mut page, num_values);
        write_field_header(&mut page, &mut v2, 4, 5);
        write_zigzag_i32(&mut page, encoding);
        write_field_header(&mut page, &mut v2, 5, 5);
        write_zigzag_i32(&mut page, i32::try_from(def_bytes.len()).expect("def"));
        write_field_header(&mut page, &mut v2, 6, 5);
        write_zigzag_i32(&mut page, 0);
        write_field_header(&mut page, &mut v2, 7, 1); // is_compressed = true
        page.push(0);
        page.push(0);
        page.extend_from_slice(def_bytes);
        page.extend_from_slice(compressed_values);
        page
    }

    #[test]
    fn test_rejects_decompression_buffer_reuse_differentials() {
        use polars_parquet::parquet::compression::{
            CompressionOptions, compress as parquet_compress,
        };

        // 1. DataPageV2 with is_compressed=true, comp_len == offset, uncomp_len > offset (Zstd/Snappy/Lz4Raw)
        for (name, codec_id) in [
            ("v2_empty_comp_zstd", 6),
            ("v2_empty_comp_snappy", 1),
            ("v2_empty_comp_lz4raw", 7),
        ] {
            let v2_bad = write_compressed_v2_page(&[], &[], 8, 2, ENCODING_PLAIN);
            let bytes = build_single_col_parquet_with_codec(1, codec_id, 2, &v2_bad, None, 4, 8);
            assert!(
                run_parquet_bytes(name, &bytes).is_err(),
                "expected rejection for {name}"
            );
        }

        // 2. Short decompression on Snappy (1), Lz4Raw (7), and Lz4 (5): 4 bytes decompressed into 8-byte page
        let mut snappy_short = Vec::new();
        parquet_compress(CompressionOptions::Snappy, &[1, 2, 3, 4], &mut snappy_short)
            .expect("snappy compress");
        let mut lz4raw_short = Vec::new();
        parquet_compress(CompressionOptions::Lz4Raw, &[1, 2, 3, 4], &mut lz4raw_short)
            .expect("lz4raw compress");
        for (name, codec_id, payload) in [
            ("v1_short_snappy", 1, snappy_short.as_slice()),
            ("v1_short_lz4raw", 7, lz4raw_short.as_slice()),
            ("v1_short_lz4", 5, lz4raw_short.as_slice()),
        ] {
            let page = write_compressed_v1_page(payload, 8, 2, ENCODING_PLAIN);
            let bytes = build_single_col_parquet_with_codec(1, codec_id, 2, &page, None, 4, 8);
            let err = expect_parquet_err(name, &bytes);
            assert!(
                err.to_string()
                    .contains("shorter than uncompressed_page_size"),
                "unexpected err for {name}: {err}"
            );
        }

        // 2b. Short Snappy decompression on a DICTIONARY_PAGE
        let mut short_dict = Vec::new();
        let mut dpl = 0i16;
        write_field_header(&mut short_dict, &mut dpl, 1, 5);
        write_zigzag_i32(&mut short_dict, 2); // DICTIONARY_PAGE
        write_field_header(&mut short_dict, &mut dpl, 2, 5);
        write_zigzag_i32(&mut short_dict, 8); // uncompressed_page_size = 8
        write_field_header(&mut short_dict, &mut dpl, 3, 5);
        write_zigzag_i32(
            &mut short_dict,
            i32::try_from(snappy_short.len()).expect("len"),
        );
        write_field_header(&mut short_dict, &mut dpl, 7, 12);
        let mut dh = 0i16;
        write_field_header(&mut short_dict, &mut dh, 1, 5);
        write_zigzag_i32(&mut short_dict, 2);
        write_field_header(&mut short_dict, &mut dh, 2, 5);
        write_zigzag_i32(&mut short_dict, ENCODING_PLAIN);
        short_dict.push(0);
        short_dict.push(0);
        short_dict.extend_from_slice(&snappy_short);
        let dict_data_off = 4 + i64::try_from(short_dict.len()).expect("len");
        let mut dict_and_data = short_dict;
        let mut dict_data_comp = Vec::new();
        parquet_compress(CompressionOptions::Snappy, &[0u8], &mut dict_data_comp)
            .expect("snappy compress");
        let dict_data_page =
            write_compressed_v1_page(&dict_data_comp, 1, 1, ENCODING_RLE_DICTIONARY);
        dict_and_data.extend_from_slice(&dict_data_page);
        let short_dict_bytes =
            build_single_col_parquet_with_codec(1, 1, 1, &dict_and_data, Some(4), dict_data_off, 9);
        let err = expect_parquet_err("dict_short_snappy", &short_dict_bytes);
        assert!(
            err.to_string()
                .contains("shorter than uncompressed_page_size"),
            "unexpected err: {err}"
        );

        // 3. Valid compressed pages (Zstd, Snappy, Lz4Raw) INCLUDING a payload ending in 0xAA!
        let mut raw_i32 = Vec::new();
        raw_i32.extend_from_slice(&u32_to_le(0x1122_3344));
        raw_i32.extend_from_slice(&u32_to_le(0xAA55_6677)); // last byte in LE is 0xAA!
        for (name, codec_id, opt) in [
            ("valid_zstd_aa", 6, CompressionOptions::Zstd(None)),
            ("valid_snappy_aa", 1, CompressionOptions::Snappy),
            ("valid_lz4raw_aa", 7, CompressionOptions::Lz4Raw),
        ] {
            let mut comp = Vec::new();
            parquet_compress(opt, &raw_i32, &mut comp).expect("compress");
            let page = write_compressed_v1_page(&comp, 8, 2, ENCODING_PLAIN);
            let bytes = build_single_col_parquet_with_codec(1, codec_id, 2, &page, None, 4, 8);
            let df = run_parquet_bytes(name, &bytes)
                .expect("valid compressed page ending in 0xAA should succeed")
                .collect()
                .expect("collect");
            let vals: Vec<i32> = df
                .column("c0")
                .expect("c0")
                .i32()
                .expect("i32")
                .into_no_null_iter()
                .collect();
            assert_eq!(vals, vec![0x1122_3344i32, 0xAA55_6677u32.cast_signed()]);
        }
    }

    fn build_opt_struct_req_i32_parquet(
        pages_body: &[u8],
        num_rows: i64,
        kv_entries: &[(&str, &str)],
    ) -> Vec<u8> {
        let total_len = i64::try_from(pages_body.len()).expect("len");
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, 3);
        write_root_schema_element(&mut f, 1);
        let mut gl = 0i16;
        write_field_header(&mut f, &mut gl, 3, 5);
        write_zigzag_i32(&mut f, 1); // OPTIONAL GROUP s
        write_field_header(&mut f, &mut gl, 4, 8);
        write_thrift_string(&mut f, "s");
        write_field_header(&mut f, &mut gl, 5, 5);
        write_zigzag_i32(&mut f, 1);
        f.push(0);
        write_leaf_schema_element(&mut f, "a", 1, None); // REQUIRED INT32 a
        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, num_rows);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 1);
        let mut rgl = 0i16;
        write_field_header(&mut f, &mut rgl, 1, 9);
        write_list_header(&mut f, 12, 1);
        let mut ccl = 0i16;
        write_field_header(&mut f, &mut ccl, 2, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut ccl, 3, 12);
        let mut cml = 0i16;
        write_field_header(&mut f, &mut cml, 1, 5);
        write_zigzag_i32(&mut f, 1); // INT32
        write_field_header(&mut f, &mut cml, 2, 9);
        write_list_header(&mut f, 5, 1);
        write_zigzag_i32(&mut f, 0);
        write_field_header(&mut f, &mut cml, 3, 9);
        write_list_header(&mut f, 8, 2);
        write_thrift_string(&mut f, "s");
        write_thrift_string(&mut f, "a");
        write_field_header(&mut f, &mut cml, 4, 5);
        write_zigzag_i32(&mut f, 0);
        write_field_header(&mut f, &mut cml, 5, 6);
        write_zigzag_i64(&mut f, num_rows);
        write_field_header(&mut f, &mut cml, 6, 6);
        write_zigzag_i64(&mut f, total_len);
        write_field_header(&mut f, &mut cml, 7, 6);
        write_zigzag_i64(&mut f, total_len);
        write_field_header(&mut f, &mut cml, 9, 6);
        write_zigzag_i64(&mut f, 4);
        f.push(0);
        f.push(0);
        write_field_header(&mut f, &mut rgl, 2, 6);
        write_zigzag_i64(&mut f, total_len);
        write_field_header(&mut f, &mut rgl, 3, 6);
        write_zigzag_i64(&mut f, num_rows);
        f.push(0);
        if !kv_entries.is_empty() {
            write_field_header(&mut f, &mut last, 5, 9);
            write_list_header(&mut f, 12, kv_entries.len());
            for &(k, v) in kv_entries {
                let mut kvl = 0i16;
                write_field_header(&mut f, &mut kvl, 1, 8);
                write_thrift_string(&mut f, k);
                write_field_header(&mut f, &mut kvl, 2, 8);
                write_thrift_string(&mut f, v);
                f.push(0);
            }
        }
        f.push(0);
        build_parquet_with_footer(pages_body, &f)
    }

    fn build_struct_i32_arrow_schema_b64(
        struct_name: &str,
        struct_nullable: bool,
        child_specs: &[(&str, bool)],
    ) -> String {
        let mut fb = MiniFbBuilder::new();
        fb.push_u32(0);
        let [v0, v1] = u16_to_le(4);
        let msg_body = [v0, v1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let msg_off = fb.write_table(&[4, 6, 8], &msg_body);
        fb.patch_u32_rel(0, msg_off);
        let schema_off = fb.write_table(&[0, 4], &[0u8; 4]);
        fb.patch_u32_rel(msg_off + 8, schema_off);
        fb.align(4);
        let fields_vec_off = fb.buf.len();
        fb.push_u32(1);
        let field_slot_pos = fb.buf.len();
        fb.push_u32(0);
        fb.patch_u32_rel(schema_off + 4, fields_vec_off);

        // Outer Field: Struct (tag 13), children at offset 16
        let outer_body = [
            0,
            0,
            0,
            0,
            u8::from(struct_nullable),
            13,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        let outer_off = fb.write_table(&[4, 8, 9, 12, 0, 16], &outer_body);
        fb.patch_u32_rel(field_slot_pos, outer_off);
        let name_off = fb.write_string(struct_name);
        fb.patch_u32_rel(outer_off + 4, name_off);
        let struct_ty_off = fb.write_empty_table();
        fb.patch_u32_rel(outer_off + 12, struct_ty_off);

        fb.align(4);
        let children_vec_off = fb.buf.len();
        fb.push_u32(u32::try_from(child_specs.len()).expect("len"));
        let child_slots_start = fb.buf.len();
        for _ in child_specs {
            fb.push_u32(0);
        }
        fb.patch_u32_rel(outer_off + 16, children_vec_off);

        for (idx, &(cname, cnullable)) in child_specs.iter().enumerate() {
            let child_body = [0, 0, 0, 0, u8::from(cnullable), 2, 0, 0, 0, 0, 0, 0];
            let child_off = fb.write_table(&[4, 8, 9, 12], &child_body);
            fb.patch_u32_rel(child_slots_start + idx * 4, child_off);
            let cname_off = fb.write_string(cname);
            fb.patch_u32_rel(child_off + 4, cname_off);
            let bw = u32_to_le(32);
            let int_off = fb.write_table(&[4, 8], &[bw[0], bw[1], bw[2], bw[3], 1, 0, 0, 0]);
            fb.patch_u32_rel(child_off + 12, int_off);
        }
        finish_fb_schema_b64(&fb.buf)
    }

    #[test]
    fn test_rejects_multipage_nested_required_leaf_unspecialized_validity_mismatch() {
        // V1 page 1: 1 valid struct (def=[1]) with DELTA_BINARY_PACKED [42]
        let mut p1_dbp_payload = Vec::new();
        p1_dbp_payload.extend_from_slice(&u32_to_le(2));
        p1_dbp_payload.extend_from_slice(&[2, 1]); // def=[1]
        p1_dbp_payload.extend_from_slice(&[128, 1, 4, 1, 84]); // DELTA_BINARY_PACKED: [42]
        let p1_dbp = write_encoded_data_page(&p1_dbp_payload, 1, ENCODING_DELTA_BINARY_PACKED);

        // V1 page 2: 1 null struct (def=[0]) with DELTA_BINARY_PACKED [] (0 values)
        let mut p2_dbp_payload = Vec::new();
        p2_dbp_payload.extend_from_slice(&u32_to_le(2));
        p2_dbp_payload.extend_from_slice(&[2, 0]); // def=[0]
        p2_dbp_payload.extend_from_slice(&[128, 1, 4, 0, 0]); // DELTA_BINARY_PACKED: []
        let p2_dbp = write_encoded_data_page(&p2_dbp_payload, 1, ENCODING_DELTA_BINARY_PACKED);

        let mut two_dbp = p1_dbp;
        two_dbp.extend_from_slice(&p2_dbp);
        let bytes_dbp = build_opt_struct_req_i32_parquet(&two_dbp, 2, &[]);
        assert!(run_parquet_bytes("nested_req_multipage_dbp", &bytes_dbp).is_err());

        // Multi-page BYTE_STREAM_SPLIT (page 1 valid, page 2 null struct)
        let mut p1_bss_payload = Vec::new();
        p1_bss_payload.extend_from_slice(&u32_to_le(2));
        p1_bss_payload.extend_from_slice(&[2, 1]);
        p1_bss_payload.extend_from_slice(&u32_to_le(7));
        let p1_bss = write_encoded_data_page(&p1_bss_payload, 1, ENCODING_BYTE_STREAM_SPLIT);
        let mut p2_bss_payload = Vec::new();
        p2_bss_payload.extend_from_slice(&u32_to_le(2));
        p2_bss_payload.extend_from_slice(&[2, 0]);
        let p2_bss = write_encoded_data_page(&p2_bss_payload, 1, ENCODING_BYTE_STREAM_SPLIT);
        let mut two_bss = p1_bss;
        two_bss.extend_from_slice(&p2_bss);
        let bytes_bss = build_opt_struct_req_i32_parquet(&two_bss, 2, &[]);
        assert!(run_parquet_bytes("nested_req_multipage_bss", &bytes_bss).is_err());

        // Mixed PLAIN (page 1 valid) + DELTA_BINARY_PACKED (page 2 null struct)
        let mut p1_plain_payload = Vec::new();
        p1_plain_payload.extend_from_slice(&u32_to_le(2));
        p1_plain_payload.extend_from_slice(&[2, 1]);
        p1_plain_payload.extend_from_slice(&u32_to_le(42));
        let p1_plain = write_plain_data_page(&p1_plain_payload, 1);
        let mut mixed = p1_plain;
        mixed.extend_from_slice(&p2_dbp);
        let bytes_mixed = build_opt_struct_req_i32_parquet(&mixed, 2, &[]);
        assert!(run_parquet_bytes("nested_req_multipage_mixed", &bytes_mixed).is_err());

        // Positive control: single-page OPTIONAL Struct { REQUIRED Int32 } with DELTA_BINARY_PACKED
        let mut single_payload = Vec::new();
        single_payload.extend_from_slice(&u32_to_le(4));
        single_payload.extend_from_slice(&[2, 1, 2, 0]); // def=[1, 0]
        single_payload.extend_from_slice(&[128, 1, 4, 1, 84]); // [42]
        let single_page = write_encoded_data_page(&single_payload, 2, ENCODING_DELTA_BINARY_PACKED);
        let single_bytes = build_opt_struct_req_i32_parquet(&single_page, 2, &[]);
        let df = run_parquet_bytes("nested_req_single_dbp_ok", &single_bytes)
            .expect("single-page nested OPTIONAL Struct { REQUIRED Int32 } should succeed")
            .collect()
            .expect("collect");
        assert_eq!(df.height(), 2);

        // ARROW:schema nullability mismatch on nested Struct/leaf rejected cleanly
        let bad_outer_null = build_struct_i32_arrow_schema_b64("s", false, &[("a", false)]);
        let bytes_bad_outer = build_opt_struct_req_i32_parquet(
            &single_page,
            2,
            &[(ARROW_SCHEMA_META_KEY, &bad_outer_null)],
        );
        assert!(run_parquet_bytes("arrow_nullability_mismatch_outer", &bytes_bad_outer).is_err());

        let bad_leaf_null = build_struct_i32_arrow_schema_b64("s", true, &[("a", true)]);
        let bytes_bad_leaf = build_opt_struct_req_i32_parquet(
            &single_page,
            2,
            &[(ARROW_SCHEMA_META_KEY, &bad_leaf_null)],
        );
        assert!(run_parquet_bytes("arrow_nullability_mismatch_leaf", &bytes_bad_leaf).is_err());
    }

    #[test]
    fn test_rejects_duplicate_struct_field_names_in_parquet() {
        // 1. ARROW:schema ghost Struct column with duplicate child field names ("a", "a")
        let ghost_dup =
            build_struct_i32_arrow_schema_b64("ghost", true, &[("a", true), ("a", true)]);
        let ghost_bytes = build_parquet_with_footer(
            &[],
            &build_footer_with_kv(&[(ARROW_SCHEMA_META_KEY, &ghost_dup)]),
        );
        let err = expect_parquet_err("arrow_schema_ghost_dup_struct", &ghost_bytes);
        assert!(
            err.to_string().contains("duplicate field name"),
            "unexpected err: {err}"
        );

        // 2. Native Parquet Struct group with duplicate sibling child field names ("a", "a")
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, 4);
        write_root_schema_element(&mut f, 1);
        let mut gl = 0i16;
        write_field_header(&mut f, &mut gl, 3, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut gl, 4, 8);
        write_thrift_string(&mut f, "s");
        write_field_header(&mut f, &mut gl, 5, 5);
        write_zigzag_i32(&mut f, 2);
        f.push(0);
        write_leaf_schema_element(&mut f, "a", 1, None);
        write_leaf_schema_element(&mut f, "a", 1, None);
        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 0);
        f.push(0);
        let native_dup_bytes = build_parquet_with_footer(&[], &f);
        let err = expect_parquet_err("native_parquet_dup_struct", &native_dup_bytes);
        assert!(
            err.to_string().contains("duplicate sibling field name"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn test_rejects_flba1_and_decimal_oom_bypass() {
        let limit = 256 * 1024u64;
        let rows = 20_000usize;
        let rows_i32 = i32::try_from(rows).expect("rows");
        let rows_i64 = i64::try_from(rows).expect("rows");

        // 1. FixedLenByteArray(1) x 20,000 rows: 20 KiB wire expands to ~340 KiB > 256 KiB budget
        let flba_page = write_plain_data_page(&vec![0x55u8; rows], rows_i32);
        let flba_len = i64::try_from(flba_page.len()).expect("len");
        let flba_footer =
            build_single_col_footer(7, Some(1), rows_i64, 4, None, flba_len, flba_len);
        let flba_bytes = build_parquet_with_footer(&flba_page, &flba_footer);
        let err = run_parquet_bytes_with_limit("flba1_oom", &flba_bytes, limit)
            .err()
            .expect("FixedLenByteArray(1) 16x OOM bypass must fail");
        assert!(err.to_string().contains("budget"), "unexpected err: {err}");

        // 2. INT32 DECIMAL(9, 2) x 20,000 rows: 80 KiB wire expands to 320 KiB i128 > 256 KiB
        let dec_page = write_plain_data_page(&vec![0u8; rows * 4], rows_i32);
        let dec_len = i64::try_from(dec_page.len()).expect("len");
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, 2);
        write_root_schema_element(&mut f, 1);
        let mut sl = 0i16;
        write_field_header(&mut f, &mut sl, 1, 5);
        write_zigzag_i32(&mut f, 1); // INT32
        write_field_header(&mut f, &mut sl, 3, 5);
        write_zigzag_i32(&mut f, 0); // REQUIRED
        write_field_header(&mut f, &mut sl, 4, 8);
        write_thrift_string(&mut f, "c0");
        write_field_header(&mut f, &mut sl, 6, 5);
        write_zigzag_i32(&mut f, 5); // ConvertedType::DECIMAL
        write_field_header(&mut f, &mut sl, 7, 5);
        write_zigzag_i32(&mut f, 2);
        write_field_header(&mut f, &mut sl, 8, 5);
        write_zigzag_i32(&mut f, 9);
        f.push(0);
        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, rows_i64);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 1);
        let mut rgl = 0i16;
        write_field_header(&mut f, &mut rgl, 1, 9);
        write_list_header(&mut f, 12, 1);
        let mut chunk_last = 0i16;
        write_field_header(&mut f, &mut chunk_last, 2, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut chunk_last, 3, 12);
        write_column_meta_data(&mut f, 1, rows_i64, 4, None, dec_len, dec_len);
        f.push(0);
        write_field_header(&mut f, &mut rgl, 2, 6);
        write_zigzag_i64(&mut f, dec_len);
        write_field_header(&mut f, &mut rgl, 3, 6);
        write_zigzag_i64(&mut f, rows_i64);
        f.push(0);
        f.push(0);
        let dec_bytes = build_parquet_with_footer(&dec_page, &f);
        let err = run_parquet_bytes_with_limit("int32_decimal_oom", &dec_bytes, limit)
            .err()
            .expect("INT32 Decimal 4x OOM bypass must fail");
        assert!(err.to_string().contains("budget"), "unexpected err: {err}");
    }

    #[test]
    fn test_rejects_zero_byte_decimal_byte_array() {
        // Zero-byte BYTE_ARRAY value in a Decimal column rejected cleanly (avoids shift overflow)
        let zero_ba_page = write_plain_data_page(&[0, 0, 0, 0], 1);
        let zero_ba_len = i64::try_from(zero_ba_page.len()).expect("len");
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, 2);
        write_root_schema_element(&mut f, 1);
        let mut sl = 0i16;
        write_field_header(&mut f, &mut sl, 1, 5);
        write_zigzag_i32(&mut f, 6); // BYTE_ARRAY
        write_field_header(&mut f, &mut sl, 3, 5);
        write_zigzag_i32(&mut f, 0);
        write_field_header(&mut f, &mut sl, 4, 8);
        write_thrift_string(&mut f, "c0");
        write_field_header(&mut f, &mut sl, 6, 5);
        write_zigzag_i32(&mut f, 5); // ConvertedType::DECIMAL
        write_field_header(&mut f, &mut sl, 7, 5);
        write_zigzag_i32(&mut f, 2);
        write_field_header(&mut f, &mut sl, 8, 5);
        write_zigzag_i32(&mut f, 9);
        f.push(0);
        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, 1);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 1);
        let mut rgl = 0i16;
        write_field_header(&mut f, &mut rgl, 1, 9);
        write_list_header(&mut f, 12, 1);
        let mut chunk_last = 0i16;
        write_field_header(&mut f, &mut chunk_last, 2, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut chunk_last, 3, 12);
        write_column_meta_data(&mut f, 6, 1, 4, None, zero_ba_len, zero_ba_len);
        f.push(0);
        write_field_header(&mut f, &mut rgl, 2, 6);
        write_zigzag_i64(&mut f, zero_ba_len);
        write_field_header(&mut f, &mut rgl, 3, 6);
        write_zigzag_i64(&mut f, 1);
        f.push(0);
        f.push(0);
        let zero_dec_bytes = build_parquet_with_footer(&zero_ba_page, &f);
        assert!(run_parquet_bytes("zero_byte_decimal_ba", &zero_dec_bytes).is_err());
    }

    #[test]
    fn test_rejects_nested_all_null_flba_bad_rle() {
        // Nested all-null RLE_DICTIONARY FLBA(3) with malformed rle_body ([bit_width=1, 0x80])
        let dict_page = write_dict_page(b"abc", 1);
        let mut bad_rle_payload = Vec::new();
        bad_rle_payload.extend_from_slice(&u32_to_le(2));
        bad_rle_payload.extend_from_slice(&[2, 0]); // def=[0] (null struct)
        bad_rle_payload.extend_from_slice(&[1, 0x80]); // bit_width=1, truncated ULEB128
        let data_page = write_encoded_data_page(&bad_rle_payload, 1, ENCODING_RLE_DICTIONARY);
        let data_off = 4 + i64::try_from(dict_page.len()).expect("len");
        let mut body = dict_page;
        body.extend_from_slice(&data_page);
        let body_len = i64::try_from(body.len()).expect("len");
        let mut ff = Vec::new();
        let mut fl = 0i16;
        write_field_header(&mut ff, &mut fl, 1, 5);
        write_zigzag_i32(&mut ff, 1);
        write_field_header(&mut ff, &mut fl, 2, 9);
        write_list_header(&mut ff, 12, 3);
        write_root_schema_element(&mut ff, 1);
        let mut gl = 0i16;
        write_field_header(&mut ff, &mut gl, 3, 5);
        write_zigzag_i32(&mut ff, 1);
        write_field_header(&mut ff, &mut gl, 4, 8);
        write_thrift_string(&mut ff, "s");
        write_field_header(&mut ff, &mut gl, 5, 5);
        write_zigzag_i32(&mut ff, 1);
        ff.push(0);
        write_leaf_schema_element(&mut ff, "b", 7, Some(3));
        write_field_header(&mut ff, &mut fl, 3, 6);
        write_zigzag_i64(&mut ff, 1);
        write_field_header(&mut ff, &mut fl, 4, 9);
        write_list_header(&mut ff, 12, 1);
        let mut rg_last = 0i16;
        write_field_header(&mut ff, &mut rg_last, 1, 9);
        write_list_header(&mut ff, 12, 1);
        let mut col_chunk_last = 0i16;
        write_field_header(&mut ff, &mut col_chunk_last, 2, 6);
        write_zigzag_i64(&mut ff, 0);
        write_field_header(&mut ff, &mut col_chunk_last, 3, 12);
        let mut col_meta_last = 0i16;
        write_field_header(&mut ff, &mut col_meta_last, 1, 5);
        write_zigzag_i32(&mut ff, 7);
        write_field_header(&mut ff, &mut col_meta_last, 2, 9);
        write_list_header(&mut ff, 5, 1);
        write_zigzag_i32(&mut ff, ENCODING_RLE_DICTIONARY);
        write_field_header(&mut ff, &mut col_meta_last, 3, 9);
        write_list_header(&mut ff, 8, 2);
        write_thrift_string(&mut ff, "s");
        write_thrift_string(&mut ff, "b");
        write_field_header(&mut ff, &mut col_meta_last, 4, 5);
        write_zigzag_i32(&mut ff, 0);
        write_field_header(&mut ff, &mut col_meta_last, 5, 6);
        write_zigzag_i64(&mut ff, 1);
        write_field_header(&mut ff, &mut col_meta_last, 6, 6);
        write_zigzag_i64(&mut ff, body_len);
        write_field_header(&mut ff, &mut col_meta_last, 7, 6);
        write_zigzag_i64(&mut ff, body_len);
        write_field_header(&mut ff, &mut col_meta_last, 9, 6);
        write_zigzag_i64(&mut ff, data_off);
        write_field_header(&mut ff, &mut col_meta_last, 11, 6);
        write_zigzag_i64(&mut ff, 4);
        ff.push(0);
        ff.push(0);
        write_field_header(&mut ff, &mut rg_last, 2, 6);
        write_zigzag_i64(&mut ff, body_len);
        write_field_header(&mut ff, &mut rg_last, 3, 6);
        write_zigzag_i64(&mut ff, 1);
        ff.push(0);
        ff.push(0);
        let bad_flba_dict = build_parquet_with_footer(&body, &ff);
        assert!(run_parquet_bytes("nested_all_null_flba3_bad_rle", &bad_flba_dict).is_err());
    }

    #[test]
    fn test_rejects_parquet_footer_unknown_bool_list_differential() {
        // 1. Unknown List<Bool> field in FileMetaData hiding a SortingColumn-style panic payload
        //    (where `polars-parquet` consumes 0 bytes for List<Bool> and then parses the hidden
        //    bytes live, triggering `f.bool_val.expect("thrift bool field")`).
        let mut panic_footer = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut panic_footer, &mut last, 1, 5); // version = 1
        write_zigzag_i32(&mut panic_footer, 1);
        write_field_header(&mut panic_footer, &mut last, 2, 9); // schema
        write_list_header(&mut panic_footer, 12, 2);
        write_root_schema_element(&mut panic_footer, 1);
        write_leaf_schema_element(&mut panic_footer, "c0", 1, None);
        write_field_header(&mut panic_footer, &mut last, 3, 6); // num_rows = 0
        write_zigzag_i64(&mut panic_footer, 0);
        write_field_header(&mut panic_footer, &mut last, 4, 9); // row_groups = []
        write_list_header(&mut panic_footer, 12, 0);
        // Unknown field 15: LIST of BOOL (elem_type=2), hiding 6 bytes that would set field 4
        // (row_groups) with an invalid bool wire type on SortingColumn if parsed by polars-parquet.
        write_field_header(&mut panic_footer, &mut last, 15, 9);
        panic_footer.push(0x62); // count=6, elem_type=BOOL(2)
        // Hidden bytes: delta=0, field_id=4 (row_groups), type=LIST(9), 1 struct with sorting_columns
        panic_footer.extend_from_slice(&[0x09, 0x08, 0x1c, 0x49, 0x1c, 0x25]);
        panic_footer.push(0x00); // stop FileMetaData
        let panic_bytes = build_parquet_with_footer(&[], &panic_footer);
        assert!(run_parquet_bytes("thrift_bool_list_panic_diff", &panic_bytes).is_err());

        // 2. Unknown List<Bool> field in FileMetaData hiding an OOM payload (field 2 = schema
        //    with list count = i32::MAX -> Vec::with_capacity(i32::MAX) ~103 GiB OOM if parsed live).
        let mut oom_footer = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut oom_footer, &mut last, 1, 5);
        write_zigzag_i32(&mut oom_footer, 1);
        write_field_header(&mut oom_footer, &mut last, 2, 9);
        write_list_header(&mut oom_footer, 12, 2);
        write_root_schema_element(&mut oom_footer, 1);
        write_leaf_schema_element(&mut oom_footer, "c0", 1, None);
        write_field_header(&mut oom_footer, &mut last, 3, 6);
        write_zigzag_i64(&mut oom_footer, 0);
        write_field_header(&mut oom_footer, &mut last, 4, 9);
        write_list_header(&mut oom_footer, 12, 0);
        let mut hidden_oom = Vec::new();
        hidden_oom.push(0x09); // delta=0, type=LIST(9)
        write_zigzag_i32(&mut hidden_oom, 2); // field_id = 2 (schema)
        hidden_oom.push(0xfc); // size_nibble=15, elem_type=STRUCT(12)
        write_varint(&mut hidden_oom, u64::try_from(i32::MAX).expect("i32 max"));
        write_field_header(&mut oom_footer, &mut last, 15, 9);
        write_list_header(&mut oom_footer, 2, hidden_oom.len()); // LIST<BOOL(2)>
        oom_footer.extend_from_slice(&hidden_oom);
        oom_footer.push(0x00);
        let oom_bytes = build_parquet_with_footer(&[], &oom_footer);
        assert!(run_parquet_bytes("thrift_bool_list_oom_diff", &oom_bytes).is_err());
    }

    #[test]
    fn test_rejects_oversized_compressed_page_size_and_uncompressed_mismatch() {
        let limit = 64 * 1024u64;

        // 1. Compressed page with uncompressed_page_size = 4 and compressed_page_size = 80 KiB
        //    exceeds max_bytes (64 KiB) while file_len (~81 KiB) stays below max_file_len.
        let oversized_payload = vec![0u8; 80 * 1024];
        let page = write_compressed_v1_page(&oversized_payload, 4, 1, ENCODING_PLAIN);
        let bytes = build_single_col_parquet_with_codec(1, 6, 1, &page, None, 4, 4);
        let err = run_parquet_bytes_with_limit("oversized_comp_page", &bytes, limit)
            .err()
            .expect("oversized compressed_page_size must be rejected");
        assert!(err.to_string().contains("budget"), "unexpected err: {err}");

        // 2. Oversized file_len (> max_file_len) rejected upfront before reading footer.
        let mut padded_body = write_plain_data_page(&u32_to_le(42), 1);
        let real_page_len = i64::try_from(padded_body.len()).expect("len");
        padded_body.resize(256 * 1024, 0);
        let footer = build_single_col_footer(1, None, 1, 4, None, real_page_len, real_page_len);
        let huge_file = build_parquet_with_footer(&padded_body, &footer);
        let err = run_parquet_bytes_with_limit("oversized_parquet_file_len", &huge_file, limit)
            .err()
            .expect("oversized Parquet file_len must be rejected");
        assert!(
            err.to_string().contains("file size"),
            "unexpected err: {err}"
        );

        // 3. Compression::Uncompressed with compressed_page_size (16) != uncompressed_page_size (4)
        let mismatch_page = write_compressed_v1_page(&[0u8; 16], 4, 1, ENCODING_PLAIN);
        let mismatch_bytes =
            build_single_col_parquet_with_codec(1, 0, 1, &mismatch_page, None, 4, 4);
        let err = expect_parquet_err("uncompressed_comp_ne_uncomp", &mismatch_bytes);
        assert!(
            err.to_string().contains("compressed_page_size"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn test_rejects_zstd_window_log_27_amplification_and_accepts_valid_zstd() {
        use polars_parquet::parquet::compression::{
            CompressionOptions, compress as parquet_compress,
        };

        // 13-byte ZSTD streaming frame: FHD=0x00 (no FCS), Window_Descriptor=0x88 (windowLog=27,
        // 128 MiB window), Raw last block of 4 zero bytes.
        let zstd_win27_frame: [u8; 13] = [
            0x28, 0xB5, 0x2F, 0xFD, // ZSTD magic
            0x00, // FHD: single_segment=0, fcs_flag=0 (no FCS), checksum=0, dict_id=0
            0x88, // Window_Descriptor: exponent=17 -> windowLog=27 (128 MiB), mantissa=0
            0x21, 0x00, 0x00, // Raw last block, size=4 ((4 << 3) | 1 = 0x21)
            0x00, 0x00, 0x00, 0x00, // 4 raw bytes
        ];

        // 1. Standalone windowLog=27 frame in ZSTD V1 page rejected cleanly
        let v1_bad = write_compressed_v1_page(&zstd_win27_frame, 4, 1, ENCODING_PLAIN);
        let bytes1 = build_single_col_parquet_with_codec(1, 6, 1, &v1_bad, None, 4, 4);
        let err = expect_parquet_err("zstd_win27_parquet_v1", &bytes1);
        assert!(err.to_string().contains("ZSTD"), "unexpected err: {err}");

        // 2. Skippable frame followed by windowLog=27 frame rejected cleanly
        let mut with_skippable = Vec::new();
        with_skippable.extend_from_slice(&[0x50, 0x2A, 0x4D, 0x18]); // skippable magic
        with_skippable.extend_from_slice(&[0x04, 0x00, 0x00, 0x00]); // skip_len = 4
        with_skippable.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);
        with_skippable.extend_from_slice(&zstd_win27_frame);
        let v1_skip = write_compressed_v1_page(&with_skippable, 4, 1, ENCODING_PLAIN);
        let bytes2 = build_single_col_parquet_with_codec(1, 6, 1, &v1_skip, None, 4, 4);
        let err = expect_parquet_err("zstd_skippable_win27_parquet", &bytes2);
        assert!(err.to_string().contains("ZSTD"), "unexpected err: {err}");

        // 3. Same windowLog=27 frame in compressed DataPageV2 rejected cleanly
        let v2_bad = write_compressed_v2_page(&[], &zstd_win27_frame, 4, 1, ENCODING_PLAIN);
        let bytes3 = build_single_col_parquet_with_codec(1, 6, 1, &v2_bad, None, 4, 4);
        let err = expect_parquet_err("zstd_win27_parquet_v2", &bytes3);
        assert!(err.to_string().contains("ZSTD"), "unexpected err: {err}");

        // 4. Positive control: valid ZSTD-compressed Parquet page still passes
        let raw = u32_to_le(123_456);
        let mut valid_comp = Vec::new();
        parquet_compress(CompressionOptions::Zstd(None), &raw, &mut valid_comp).expect("compress");
        let valid_page = write_compressed_v1_page(&valid_comp, 4, 1, ENCODING_PLAIN);
        let valid_bytes = build_single_col_parquet_with_codec(1, 6, 1, &valid_page, None, 4, 4);
        let df = run_parquet_bytes("zstd_valid_parquet_positive", &valid_bytes)
            .expect("valid ZSTD Parquet file should succeed")
            .collect()
            .expect("collect");
        assert_eq!(df.height(), 1);
    }

    fn build_arrow_map_i32_i32_schema_b64(field_name: &str) -> String {
        let mut fb = MiniFbBuilder::new();
        fb.push_u32(0);
        let [v0, v1] = u16_to_le(4);
        let msg_body = [v0, v1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let msg_off = fb.write_table(&[4, 6, 8], &msg_body);
        fb.patch_u32_rel(0, msg_off);
        let schema_off = fb.write_table(&[0, 4], &[0u8; 4]);
        fb.patch_u32_rel(msg_off + 8, schema_off);
        fb.align(4);
        let fields_vec_off = fb.buf.len();
        fb.push_u32(1);
        let field_slot_pos = fb.buf.len();
        fb.push_u32(0);
        fb.patch_u32_rel(schema_off + 4, fields_vec_off);

        // Outer Field: nullable Map (type tag 17), children at offset 16
        let outer_body = [0, 0, 0, 0, 1, 17, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let outer_off = fb.write_table(&[4, 8, 9, 12, 0, 16], &outer_body);
        fb.patch_u32_rel(field_slot_pos, outer_off);
        let name_off = fb.write_string(field_name);
        fb.patch_u32_rel(outer_off + 4, name_off);
        let map_tbl_off = fb.write_table(&[], &[]);
        fb.patch_u32_rel(outer_off + 12, map_tbl_off);

        // Map's single child: non-nullable "entries" Struct (type tag 13)
        fb.align(4);
        let map_children_off = fb.buf.len();
        fb.push_u32(1);
        let entries_slot_pos = fb.buf.len();
        fb.push_u32(0);
        fb.patch_u32_rel(outer_off + 16, map_children_off);

        let entries_body = [0, 0, 0, 0, 0, 13, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let entries_off = fb.write_table(&[4, 8, 9, 12, 0, 16], &entries_body);
        fb.patch_u32_rel(entries_slot_pos, entries_off);
        let entries_name_off = fb.write_string("entries");
        fb.patch_u32_rel(entries_off + 4, entries_name_off);
        let struct_tbl_off = fb.write_table(&[], &[]);
        fb.patch_u32_rel(entries_off + 12, struct_tbl_off);

        // Struct children: [key: Int32 non-nullable, value: Int32 nullable]
        fb.align(4);
        let kv_vec_off = fb.buf.len();
        fb.push_u32(2);
        let key_slot_pos = fb.buf.len();
        fb.push_u32(0);
        let val_slot_pos = fb.buf.len();
        fb.push_u32(0);
        fb.patch_u32_rel(entries_off + 16, kv_vec_off);

        let bw = u32_to_le(32);
        for (slot_pos, col_name, nullable) in
            [(key_slot_pos, "key", false), (val_slot_pos, "value", true)]
        {
            let leaf_body = [0, 0, 0, 0, u8::from(nullable), 2, 0, 0, 0, 0, 0, 0];
            let leaf_off = fb.write_table(&[4, 8, 9, 12], &leaf_body);
            fb.patch_u32_rel(slot_pos, leaf_off);
            let leaf_name_off = fb.write_string(col_name);
            fb.patch_u32_rel(leaf_off + 4, leaf_name_off);
            let int_off = fb.write_table(&[4, 8], &[bw[0], bw[1], bw[2], bw[3], 1, 0, 0, 0]);
            fb.patch_u32_rel(leaf_off + 12, int_off);
        }

        finish_fb_schema_b64(&fb.buf)
    }

    fn write_map_v1_leaf_page(def_level: u8, v0: u32, v1: u32) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&u32_to_le(2));
        payload.extend_from_slice(&[4, 0]); // RLE 2x0 rep levels
        payload.extend_from_slice(&u32_to_le(2));
        payload.extend_from_slice(&[4, def_level]); // RLE 2xdef_level
        payload.extend_from_slice(&u32_to_le(v0));
        payload.extend_from_slice(&u32_to_le(v1));
        write_plain_data_page(&payload, 2)
    }

    fn write_map_v1_col_chunk(f: &mut Vec<u8>, leaf_name: &str, off: i64, len: i64) {
        let mut ccl = 0i16;
        write_field_header(f, &mut ccl, 2, 6);
        write_zigzag_i64(f, 0);
        write_field_header(f, &mut ccl, 3, 12);
        let mut cml = 0i16;
        write_field_header(f, &mut cml, 1, 5);
        write_zigzag_i32(f, 1); // INT32
        write_field_header(f, &mut cml, 2, 9);
        write_list_header(f, 5, 1);
        write_zigzag_i32(f, ENCODING_PLAIN);
        write_field_header(f, &mut cml, 3, 9);
        write_list_header(f, 8, 3);
        write_thrift_string(f, "m");
        write_thrift_string(f, "key_value");
        write_thrift_string(f, leaf_name);
        write_field_header(f, &mut cml, 4, 5);
        write_zigzag_i32(f, 0); // UNCOMPRESSED
        write_field_header(f, &mut cml, 5, 6);
        write_zigzag_i64(f, 2);
        write_field_header(f, &mut cml, 6, 6);
        write_zigzag_i64(f, len);
        write_field_header(f, &mut cml, 7, 6);
        write_zigzag_i64(f, len);
        write_field_header(f, &mut cml, 9, 6);
        write_zigzag_i64(f, off);
        f.push(0);
        f.push(0);
    }

    fn build_map_v1_parquet(include_arrow_schema: bool) -> Vec<u8> {
        // 2 rows: [{1: 10}], [{2: 20}]
        let key_page = write_map_v1_leaf_page(2, 1, 2);
        let val_page = write_map_v1_leaf_page(3, 10, 20);
        let key_len = i64::try_from(key_page.len()).expect("len");
        let val_len = i64::try_from(val_page.len()).expect("len");
        let mut body = key_page;
        body.extend_from_slice(&val_page);

        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, 5);
        write_root_schema_element(&mut f, 1);

        // Parquet 1.0 MAP group: ConvertedType::MAP (1), NO LogicalType!
        let mut gl = 0i16;
        write_field_header(&mut f, &mut gl, 3, 5);
        write_zigzag_i32(&mut f, 1); // OPTIONAL
        write_field_header(&mut f, &mut gl, 4, 8);
        write_thrift_string(&mut f, "m");
        write_field_header(&mut f, &mut gl, 5, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut gl, 6, 5);
        write_zigzag_i32(&mut f, 1); // ConvertedType::MAP
        f.push(0);

        let mut kv = 0i16;
        write_field_header(&mut f, &mut kv, 3, 5);
        write_zigzag_i32(&mut f, 2); // REPEATED
        write_field_header(&mut f, &mut kv, 4, 8);
        write_thrift_string(&mut f, "key_value");
        write_field_header(&mut f, &mut kv, 5, 5);
        write_zigzag_i32(&mut f, 2);
        f.push(0);

        write_leaf_schema_element(&mut f, "key", 1, None);
        let mut vl = 0i16;
        write_field_header(&mut f, &mut vl, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut vl, 3, 5);
        write_zigzag_i32(&mut f, 1); // OPTIONAL
        write_field_header(&mut f, &mut vl, 4, 8);
        write_thrift_string(&mut f, "value");
        f.push(0);

        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, 2);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 1);
        let mut rgl = 0i16;
        write_field_header(&mut f, &mut rgl, 1, 9);
        write_list_header(&mut f, 12, 2);
        write_map_v1_col_chunk(&mut f, "key", 4, key_len);
        write_map_v1_col_chunk(&mut f, "value", 4 + key_len, val_len);
        write_field_header(&mut f, &mut rgl, 2, 6);
        write_zigzag_i64(&mut f, key_len + val_len);
        write_field_header(&mut f, &mut rgl, 3, 6);
        write_zigzag_i64(&mut f, 2);
        f.push(0);

        if include_arrow_schema {
            let encoded = build_arrow_map_i32_i32_schema_b64("m");
            write_field_header(&mut f, &mut last, 5, 9);
            write_list_header(&mut f, 12, 1);
            let mut kvl = 0i16;
            write_field_header(&mut f, &mut kvl, 1, 8);
            write_thrift_string(&mut f, ARROW_SCHEMA_META_KEY);
            write_field_header(&mut f, &mut kvl, 2, 8);
            write_thrift_string(&mut f, &encoded);
            f.push(0);
        }
        f.push(0);
        build_parquet_with_footer(&body, &f)
    }

    #[test]
    fn test_accepts_parquet_1_0_map_with_arrow_schema_and_rejects_without() {
        // 1. Parquet 1.0 ConvertedType::MAP WITH ARROW:schema succeeds and decodes cleanly
        let with_arrow = build_map_v1_parquet(true);
        let df = run_parquet_bytes("parquet_1_0_map_with_arrow_schema", &with_arrow)
            .expect("Parquet 1.0 MAP with ARROW:schema should succeed")
            .collect()
            .expect("collect");
        assert_eq!(df.height(), 2);

        // 2. Same Parquet 1.0 ConvertedType::MAP WITHOUT ARROW:schema remains rejected
        let without_arrow = build_map_v1_parquet(false);
        let err = expect_parquet_err("parquet_1_0_map_without_arrow_schema", &without_arrow);
        assert!(err.to_string().contains("MAP"), "unexpected err: {err}");
    }

    fn build_single_segment_zstd_zeros_frame(uncomp_len: usize) -> Vec<u8> {
        let raw_block_len = 100_000usize.min(uncomp_len);
        let mut frame = Vec::with_capacity(9 + 3 + raw_block_len + 1024);
        frame.extend_from_slice(&[0x28, 0xB5, 0x2F, 0xFD]); // ZSTD magic
        // FHD: fcs_flag = 2 (4-byte FCS), single_segment = 1, checksum = 0, dict_id = 0
        frame.push(0xA0);
        frame.extend_from_slice(&u32_to_le(u32::try_from(uncomp_len).expect("u32")));

        let mut remaining = uncomp_len - raw_block_len;
        let raw_last = u32::from(remaining == 0);
        let raw_bh = (u32::try_from(raw_block_len).expect("u32") << 3) | raw_last;
        frame.extend_from_slice(&[
            (raw_bh & 0xff) as u8,
            ((raw_bh >> 8) & 0xff) as u8,
            ((raw_bh >> 16) & 0xff) as u8,
        ]);
        frame.resize(frame.len() + raw_block_len, 0);

        while remaining > 0 {
            let chunk = remaining.min(131_072);
            remaining -= chunk;
            let last = u32::from(remaining == 0);
            // block_type = 1 (RLE)
            let bh = (u32::try_from(chunk).expect("u32") << 3) | (1 << 1) | last;
            frame.extend_from_slice(&[
                (bh & 0xff) as u8,
                ((bh >> 8) & 0xff) as u8,
                ((bh >> 16) & 0xff) as u8,
            ]);
            frame.push(0);
        }
        frame
    }

    fn build_parquet_with_arrow_schema_meta(encoded_schema: &str) -> Vec<u8> {
        let page = write_plain_data_page(&u32_to_le(42), 1);
        let page_len = i64::try_from(page.len()).expect("len");
        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, 2);
        write_root_schema_element(&mut f, 1);
        write_leaf_schema_element(&mut f, "c0", 1, None);
        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, 1);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 1);
        let mut rgl = 0i16;
        write_field_header(&mut f, &mut rgl, 1, 9);
        write_list_header(&mut f, 12, 1);
        let mut ccl = 0i16;
        write_field_header(&mut f, &mut ccl, 2, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut ccl, 3, 12);
        write_column_meta_data(&mut f, 1, 1, 4, None, page_len, page_len);
        f.push(0);
        write_field_header(&mut f, &mut rgl, 2, 6);
        write_zigzag_i64(&mut f, page_len);
        write_field_header(&mut f, &mut rgl, 3, 6);
        write_zigzag_i64(&mut f, 1);
        f.push(0);
        write_field_header(&mut f, &mut last, 5, 9);
        write_list_header(&mut f, 12, 1);
        let mut kvl = 0i16;
        write_field_header(&mut f, &mut kvl, 1, 8);
        write_thrift_string(&mut f, ARROW_SCHEMA_META_KEY);
        write_field_header(&mut f, &mut kvl, 2, 8);
        write_thrift_string(&mut f, encoded_schema);
        f.push(0);
        f.push(0);
        build_parquet_with_footer(&page, &f)
    }

    #[test]
    fn test_rejects_arrow_schema_dag_shared_strings() {
        // 1. FlatBuffers DAG shared string in Schema.custom_metadata: one 100 KiB string
        //    referenced by 200 KeyValue entries -> 40 MiB expanded (> 16 MiB kv_cap).
        let big = "A".repeat(100 * 1024);
        let mut fb = MiniFbBuilder::new();
        fb.push_u32(0);
        let [v0, v1] = u16_to_le(4);
        let msg_body = [v0, v1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let msg_off = fb.write_table(&[4, 6, 8], &msg_body);
        fb.patch_u32_rel(0, msg_off);
        // Schema: slot 1 = fields (off 4), slot 2 = custom_metadata (off 8)
        let schema_off = fb.write_table(&[0, 4, 8], &[0u8; 8]);
        fb.patch_u32_rel(msg_off + 8, schema_off);
        fb.align(4);
        let fields_vec_off = fb.buf.len();
        fb.push_u32(0);
        fb.patch_u32_rel(schema_off + 4, fields_vec_off);

        let kv_count = 200usize;
        fb.align(4);
        let kvs_vec_off = fb.buf.len();
        fb.push_u32(u32::try_from(kv_count).expect("u32"));
        let mut kv_slots = Vec::with_capacity(kv_count);
        for _ in 0..kv_count {
            kv_slots.push(fb.buf.len());
            fb.push_u32(0);
        }
        fb.patch_u32_rel(schema_off + 8, kvs_vec_off);
        // One shared KeyValue table referencing one shared 100 KiB string for key and value.
        let kv_off = fb.write_table(&[4, 8], &[0u8; 8]);
        let shared_str_off = fb.write_string(&big);
        fb.patch_u32_rel(kv_off + 4, shared_str_off);
        fb.patch_u32_rel(kv_off + 8, shared_str_off);
        for slot in kv_slots {
            fb.patch_u32_rel(slot, kv_off);
        }
        let encoded_kv_dag = finish_fb_schema_b64(&fb.buf);
        let pq_bytes1 = build_parquet_with_arrow_schema_meta(&encoded_kv_dag);
        let err = expect_parquet_err("arrow_schema_dag_shared_kv", &pq_bytes1);
        assert!(
            err.to_string().contains("expanded string size"),
            "unexpected err: {err}"
        );

        // 2. FlatBuffers DAG shared string in Field.name: 200 Field references sharing 100 KiB name.
        let mut fb2 = MiniFbBuilder::new();
        fb2.push_u32(0);
        let msg_off2 = fb2.write_table(&[4, 6, 8], &msg_body);
        fb2.patch_u32_rel(0, msg_off2);
        let schema_off2 = fb2.write_table(&[0, 4], &[0u8; 4]);
        fb2.patch_u32_rel(msg_off2 + 8, schema_off2);
        fb2.align(4);
        let fields_vec_off2 = fb2.buf.len();
        fb2.push_u32(u32::try_from(kv_count).expect("u32"));
        let mut field_slots = Vec::with_capacity(kv_count);
        for _ in 0..kv_count {
            field_slots.push(fb2.buf.len());
            fb2.push_u32(0);
        }
        fb2.patch_u32_rel(schema_off2 + 4, fields_vec_off2);
        let bw = u32_to_le(32);
        let field_body = [0, 0, 0, 0, 1, 2, 0, 0, 0, 0, 0, 0];
        let shared_field_off = fb2.write_table(&[4, 8, 9, 12], &field_body);
        let shared_name_off = fb2.write_string(&big);
        fb2.patch_u32_rel(shared_field_off + 4, shared_name_off);
        let int_off = fb2.write_table(&[4, 8], &[bw[0], bw[1], bw[2], bw[3], 1, 0, 0, 0]);
        fb2.patch_u32_rel(shared_field_off + 12, int_off);
        for slot in field_slots {
            fb2.patch_u32_rel(slot, shared_field_off);
        }
        let encoded_name_dag = finish_fb_schema_b64(&fb2.buf);
        let pq_bytes2 = build_parquet_with_arrow_schema_meta(&encoded_name_dag);
        let err = expect_parquet_err("arrow_schema_dag_shared_field_name", &pq_bytes2);
        assert!(
            err.to_string().contains("expanded string size"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn test_rejects_arrow_schema_cumulative_enum_amplification() {
        use std::fmt::Write as _;

        // Cumulative _PL_ENUM_VALUES2 amplification across 300 columns in ARROW:schema:
        // each column has 1,000 categories -> 300,000 cumulative (~20 MiB > 16 MiB limit).
        let mut enum_str = String::new();
        for i in 0..1_000usize {
            write!(enum_str, "4;c{i:03}").expect("write");
        }
        let num_enum_cols = 300usize;
        let [v0, v1] = u16_to_le(4);
        let msg_body = [v0, v1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let mut fb3 = MiniFbBuilder::new();
        fb3.push_u32(0);
        let msg_off3 = fb3.write_table(&[4, 6, 8], &msg_body);
        fb3.patch_u32_rel(0, msg_off3);
        let schema_off3 = fb3.write_table(&[0, 4], &[0u8; 4]);
        fb3.patch_u32_rel(msg_off3 + 8, schema_off3);
        fb3.align(4);
        let fields_vec_off3 = fb3.buf.len();
        fb3.push_u32(u32::try_from(num_enum_cols).expect("u32"));
        let mut enum_field_slots = Vec::with_capacity(num_enum_cols);
        for _ in 0..num_enum_cols {
            enum_field_slots.push(fb3.buf.len());
            fb3.push_u32(0);
        }
        fb3.patch_u32_rel(schema_off3 + 4, fields_vec_off3);

        let mut de_idx_slots = Vec::with_capacity(num_enum_cols);
        let mut f_type_slots = Vec::with_capacity(num_enum_cols);
        let mut f_md_slots = Vec::with_capacity(num_enum_cols);
        for (col_idx, slot) in enum_field_slots.into_iter().enumerate() {
            // Field: slot 0=name(off 4), slot 1=nullable(off 8), slot 2=type_type(off 9),
            // slot 3=type(off 12), slot 4=dictionary(off 16), slot 6=custom_metadata(off 20)
            // Type tag 24 = Utf8View
            let f_body = [0, 0, 0, 0, 1, 24, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            let f_off = fb3.write_table(&[4, 8, 9, 12, 16, 0, 20], &f_body);
            fb3.patch_u32_rel(slot, f_off);
            let fname_off = fb3.write_string(&format!("e{col_idx}"));
            fb3.patch_u32_rel(f_off + 4, fname_off);
            // DictionaryEncoding: slot 0 = id (i64 at off 4), slot 1 = indexType (off 12)
            let id_lo = u32_to_le(u32::try_from(col_idx).expect("u32"));
            let mut de_body = [0u8; 12];
            de_body[..4].copy_from_slice(&id_lo);
            let de_off = fb3.write_table(&[4, 12], &de_body);
            fb3.patch_u32_rel(f_off + 16, de_off);
            de_idx_slots.push(de_off + 12);
            f_type_slots.push(f_off + 12);
            f_md_slots.push(f_off + 20);
        }

        // Write shared targets AFTER tables so all FlatBuffer offsets point forward.
        let u8_bw = u32_to_le(8);
        let idx_int_off = fb3.write_table(
            &[4, 8],
            &[u8_bw[0], u8_bw[1], u8_bw[2], u8_bw[3], 0, 0, 0, 0],
        );
        let utf8_view_off = fb3.write_table(&[], &[]);
        fb3.align(4);
        let enum_md_vec_off = fb3.buf.len();
        fb3.push_u32(1);
        let enum_md_slot = fb3.buf.len();
        fb3.push_u32(0);
        let enum_kv_off = fb3.write_table(&[4, 8], &[0u8; 8]);
        fb3.patch_u32_rel(enum_md_slot, enum_kv_off);
        let enum_key_off = fb3.write_string(DTYPE_ENUM_VALUES_NEW);
        let enum_val_off = fb3.write_string(&enum_str);
        fb3.patch_u32_rel(enum_kv_off + 4, enum_key_off);
        fb3.patch_u32_rel(enum_kv_off + 8, enum_val_off);

        for slot in de_idx_slots {
            fb3.patch_u32_rel(slot, idx_int_off);
        }
        for slot in f_type_slots {
            fb3.patch_u32_rel(slot, utf8_view_off);
        }
        for slot in f_md_slots {
            fb3.patch_u32_rel(slot, enum_md_vec_off);
        }
        let encoded_enum_bomb = finish_fb_schema_b64(&fb3.buf);
        let pq_bytes3 = build_parquet_with_arrow_schema_meta(&encoded_enum_bomb);
        let err = expect_parquet_err("arrow_schema_cumulative_enum_amplification", &pq_bytes3);
        assert!(
            err.to_string().contains("enum metadata"),
            "unexpected err: {err}"
        );
    }

    fn build_large_list_i32_arrow_schema_b64(
        field_name: &str,
        list_nullable: bool,
        item_nullable: bool,
    ) -> String {
        let mut fb = MiniFbBuilder::new();
        fb.push_u32(0);
        let [v0, v1] = u16_to_le(4);
        let msg_body = [v0, v1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let msg_off = fb.write_table(&[4, 6, 8], &msg_body);
        fb.patch_u32_rel(0, msg_off);
        let schema_off = fb.write_table(&[0, 4], &[0u8; 4]);
        fb.patch_u32_rel(msg_off + 8, schema_off);
        fb.align(4);
        let fields_vec_off = fb.buf.len();
        fb.push_u32(1);
        let field_slot_pos = fb.buf.len();
        fb.push_u32(0);
        fb.patch_u32_rel(schema_off + 4, fields_vec_off);

        // LargeList is Type tag 21
        let outer_body = [
            0,
            0,
            0,
            0,
            u8::from(list_nullable),
            21,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        let outer_off = fb.write_table(&[4, 8, 9, 12, 0, 16], &outer_body);
        fb.patch_u32_rel(field_slot_pos, outer_off);
        let name_off = fb.write_string(field_name);
        fb.patch_u32_rel(outer_off + 4, name_off);
        let ll_tbl_off = fb.write_table(&[], &[]);
        fb.patch_u32_rel(outer_off + 12, ll_tbl_off);

        fb.align(4);
        let children_vec_off = fb.buf.len();
        fb.push_u32(1);
        let child_slot_pos = fb.buf.len();
        fb.push_u32(0);
        fb.patch_u32_rel(outer_off + 16, children_vec_off);

        let bw = u32_to_le(32);
        let inner_body = [0, 0, 0, 0, u8::from(item_nullable), 2, 0, 0, 0, 0, 0, 0];
        let inner_off = fb.write_table(&[4, 8, 9, 12], &inner_body);
        fb.patch_u32_rel(child_slot_pos, inner_off);
        let item_name_off = fb.write_string("item");
        fb.patch_u32_rel(inner_off + 4, item_name_off);
        let int_off = fb.write_table(&[4, 8], &[bw[0], bw[1], bw[2], bw[3], 1, 0, 0, 0]);
        fb.patch_u32_rel(inner_off + 12, int_off);
        finish_fb_schema_b64(&fb.buf)
    }

    fn build_repeated_list_parquet(two_level: bool, arrow_schema_b64: Option<&str>) -> Vec<u8> {
        // 1 row containing [10]
        let def_val = if two_level { 2u8 } else { 1u8 };
        let mut payload = Vec::new();
        payload.extend_from_slice(&u32_to_le(2));
        payload.extend_from_slice(&[2, 0]); // rep = [0]
        payload.extend_from_slice(&u32_to_le(2));
        payload.extend_from_slice(&[2, def_val]); // def = [def_val]
        payload.extend_from_slice(&u32_to_le(10));
        let page = write_plain_data_page(&payload, 1);
        let page_len = i64::try_from(page.len()).expect("len");

        let mut f = Vec::new();
        let mut last = 0i16;
        write_field_header(&mut f, &mut last, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut last, 2, 9);
        write_list_header(&mut f, 12, if two_level { 3 } else { 2 });
        write_root_schema_element(&mut f, 1);
        if two_level {
            let mut gl = 0i16;
            write_field_header(&mut f, &mut gl, 3, 5);
            write_zigzag_i32(&mut f, 1); // OPTIONAL
            write_field_header(&mut f, &mut gl, 4, 8);
            write_thrift_string(&mut f, "x");
            write_field_header(&mut f, &mut gl, 5, 5);
            write_zigzag_i32(&mut f, 1);
            write_field_header(&mut f, &mut gl, 6, 5);
            write_zigzag_i32(&mut f, 3); // ConvertedType::LIST
            f.push(0);
            let mut el = 0i16;
            write_field_header(&mut f, &mut el, 1, 5);
            write_zigzag_i32(&mut f, 1); // INT32
            write_field_header(&mut f, &mut el, 3, 5);
            write_zigzag_i32(&mut f, 2); // REPEATED
            write_field_header(&mut f, &mut el, 4, 8);
            write_thrift_string(&mut f, "element");
        } else {
            let mut el = 0i16;
            write_field_header(&mut f, &mut el, 1, 5);
            write_zigzag_i32(&mut f, 1); // INT32
            write_field_header(&mut f, &mut el, 3, 5);
            write_zigzag_i32(&mut f, 2); // REPEATED
            write_field_header(&mut f, &mut el, 4, 8);
            write_thrift_string(&mut f, "x");
        }
        f.push(0);

        write_field_header(&mut f, &mut last, 3, 6);
        write_zigzag_i64(&mut f, 1);
        write_field_header(&mut f, &mut last, 4, 9);
        write_list_header(&mut f, 12, 1);
        let mut rgl = 0i16;
        write_field_header(&mut f, &mut rgl, 1, 9);
        write_list_header(&mut f, 12, 1);
        let mut ccl = 0i16;
        write_field_header(&mut f, &mut ccl, 2, 6);
        write_zigzag_i64(&mut f, 0);
        write_field_header(&mut f, &mut ccl, 3, 12);
        let mut cml = 0i16;
        write_field_header(&mut f, &mut cml, 1, 5);
        write_zigzag_i32(&mut f, 1);
        write_field_header(&mut f, &mut cml, 2, 9);
        write_list_header(&mut f, 5, 1);
        write_zigzag_i32(&mut f, ENCODING_PLAIN);
        write_field_header(&mut f, &mut cml, 3, 9);
        write_list_header(&mut f, 8, if two_level { 2 } else { 1 });
        write_thrift_string(&mut f, "x");
        if two_level {
            write_thrift_string(&mut f, "element");
        }
        write_field_header(&mut f, &mut cml, 4, 5);
        write_zigzag_i32(&mut f, 0);
        write_field_header(&mut f, &mut cml, 5, 6);
        write_zigzag_i64(&mut f, 1);
        write_field_header(&mut f, &mut cml, 6, 6);
        write_zigzag_i64(&mut f, page_len);
        write_field_header(&mut f, &mut cml, 7, 6);
        write_zigzag_i64(&mut f, page_len);
        write_field_header(&mut f, &mut cml, 9, 6);
        write_zigzag_i64(&mut f, 4);
        f.push(0);
        f.push(0);
        write_field_header(&mut f, &mut rgl, 2, 6);
        write_zigzag_i64(&mut f, page_len);
        write_field_header(&mut f, &mut rgl, 3, 6);
        write_zigzag_i64(&mut f, 1);
        f.push(0);

        if let Some(encoded) = arrow_schema_b64 {
            write_field_header(&mut f, &mut last, 5, 9);
            write_list_header(&mut f, 12, 1);
            let mut kvl = 0i16;
            write_field_header(&mut f, &mut kvl, 1, 8);
            write_thrift_string(&mut f, ARROW_SCHEMA_META_KEY);
            write_field_header(&mut f, &mut kvl, 2, 8);
            write_thrift_string(&mut f, encoded);
            f.push(0);
        }
        f.push(0);
        build_parquet_with_footer(&page, &f)
    }

    #[test]
    fn test_rejects_nullable_arrow_list_item_on_1_and_2_level_repeated_parquet() {
        // 1. 1-level REPEATED `repeated int32 x` with ARROW:schema item.is_nullable = true -> rejected
        let one_lvl_bad_schema = build_large_list_i32_arrow_schema_b64("x", false, true);
        let one_lvl_bad = build_repeated_list_parquet(false, Some(&one_lvl_bad_schema));
        let err = expect_parquet_err("1_level_repeated_nullable_item", &one_lvl_bad);
        assert!(
            err.to_string().contains("nullability"),
            "unexpected err: {err}"
        );

        // 2. 2-level `optional group x (LIST) { repeated int32 element; }` with item.is_nullable = true -> rejected
        let two_lvl_bad_schema = build_large_list_i32_arrow_schema_b64("x", true, true);
        let two_lvl_bad = build_repeated_list_parquet(true, Some(&two_lvl_bad_schema));
        let err = expect_parquet_err("2_level_repeated_nullable_item", &two_lvl_bad);
        assert!(
            err.to_string().contains("nullability"),
            "unexpected err: {err}"
        );

        // 3. 1-level REPEATED without ARROW:schema (inferred max_def mismatch in polars-parquet) -> rejected
        let one_lvl_inferred = build_repeated_list_parquet(false, None);
        let err = expect_parquet_err("1_level_repeated_inferred_mismatch", &one_lvl_inferred);
        assert!(
            err.to_string().contains("level mismatch"),
            "unexpected err: {err}"
        );

        // 4. Positive control: 2-level REPEATED with item.is_nullable = false -> accepted
        let two_lvl_ok_schema = build_large_list_i32_arrow_schema_b64("x", true, false);
        let two_lvl_ok = build_repeated_list_parquet(true, Some(&two_lvl_ok_schema));
        let df = run_parquet_bytes("2_level_repeated_non_nullable_item_ok", &two_lvl_ok)
            .expect("2-level REPEATED list with non-nullable item must succeed")
            .collect()
            .expect("collect");
        assert_eq!(df.height(), 1);
    }

    #[test]
    fn test_accepts_single_segment_zstd_page_over_16_mib_under_default_budget() {
        let uncomp_len = 17 * 1024 * 1024usize;
        let rows = i64::try_from(uncomp_len / 8).expect("rows");
        let zstd_frame = build_single_segment_zstd_zeros_frame(uncomp_len);
        let page = write_compressed_v1_page(
            &zstd_frame,
            i32::try_from(uncomp_len).expect("i32"),
            i32::try_from(rows).expect("i32"),
            ENCODING_PLAIN,
        );
        let uncomp_i64 = i64::try_from(uncomp_len).expect("i64");
        // Physical type 2 = INT64, codec 6 = ZSTD
        let bytes = build_single_col_parquet_with_codec(2, 6, rows, &page, None, 4, uncomp_i64);
        let df = run_parquet_bytes_with_limit(
            "single_segment_zstd_17mib_parquet",
            &bytes,
            DEFAULT_MAX_PARQUET_BYTES,
        )
        .expect("valid single-segment 17 MiB ZSTD Parquet page must succeed under 512 MiB budget")
        .collect()
        .expect("collect");
        assert_eq!(df.height(), uncomp_len / 8);

        // Unknown-size windowLog=27 frame on a 4-byte page remains rejected even under 512 MiB budget
        let zstd_win27_frame: [u8; 13] = [
            0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x88, 0x21, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let bad_page = write_compressed_v1_page(&zstd_win27_frame, 4, 1, ENCODING_PLAIN);
        let bad_bytes = build_single_col_parquet_with_codec(1, 6, 1, &bad_page, None, 4, 4);
        let err = run_parquet_bytes_with_limit(
            "zstd_win27_under_512mib",
            &bad_bytes,
            DEFAULT_MAX_PARQUET_BYTES,
        )
        .err()
        .expect("windowLog=27 unknown-size ZSTD frame must still be rejected");
        assert!(err.to_string().contains("ZSTD"), "unexpected err: {err}");
    }

    #[test]
    fn test_thrift_compact_allows_empty_unknown_bool_list() {
        // Unknown struct field 99 of type LIST (9) with count=0, elem_type=1 (BOOL) -> allowed
        let empty_bool_list: [u8; 2] = [0x01, 0x00]; // size nibble=0, elem_type=1
        let mut cursor = Cursor::new(empty_bool_list.as_slice());
        let mut reader = ThriftCompactReader::new(&mut cursor, 16, 16);
        assert!(reader.skip_non_bool_value(9, 0).is_ok());

        // Non-empty LIST<BOOL> (count=1, elem_type=1) -> still rejected
        let nonempty_bool_list: [u8; 2] = [0x11, 0x01];
        let mut cursor2 = Cursor::new(nonempty_bool_list.as_slice());
        let mut reader2 = ThriftCompactReader::new(&mut cursor2, 16, 16);
        assert!(reader2.skip_non_bool_value(9, 0).is_err());
    }

    #[test]
    fn test_parse_brotli_window_bits_exhaustive() {
        assert!(parse_brotli_window_bits(&[]).is_err());
        // Bit 0 == 0 -> WBITS = 16 (1 bit)
        assert_eq!(
            parse_brotli_window_bits(&[0x00]).expect("wbits 16"),
            (16, 1)
        );
        assert_eq!(
            parse_brotli_window_bits(&[0xFE]).expect("wbits 16"),
            (16, 1)
        );
        // Bit 0 == 1, bits 1..=3 == n (1..=7) -> WBITS = 17 + n (4 bits)
        for n in 1u8..=7 {
            let b0 = 0x01 | (n << 1);
            assert_eq!(
                parse_brotli_window_bits(&[b0]).expect("wbits 18..=24"),
                (17 + u32::from(n), 4)
            );
        }
        // (b0 & 0x0F) == 0x01, bits 4..=6 == 0 -> WBITS = 17 (7 bits)
        assert_eq!(
            parse_brotli_window_bits(&[0x01]).expect("wbits 17"),
            (17, 7)
        );
        assert_eq!(
            parse_brotli_window_bits(&[0x81]).expect("wbits 17"),
            (17, 7)
        );
        // (b0 & 0x7F) == 0x11 -> Large Window Brotli -> rejected
        assert!(parse_brotli_window_bits(&[0x11]).is_err());
        assert!(parse_brotli_window_bits(&[0x91]).is_err());
        // (b0 & 0x0F) == 0x01, bits 4..=6 == hi (2..=7) -> WBITS = 8 + hi (7 bits)
        for hi in 2u8..=7 {
            let b0 = 0x01 | (hi << 4);
            assert_eq!(
                parse_brotli_window_bits(&[b0]).expect("wbits 10..=15"),
                (8 + u32::from(hi), 7)
            );
        }
    }

    #[test]
    fn test_rejects_brotli_large_window_and_cumulative_wbits24_dos() {
        // 13-byte Brotli Large Window (WBITS = 30, 1 GiB ringbuffer) payload decoding to Int32(1)
        let brotli_large_window_wbits30: [u8; 13] = [
            0x11, 0x1E, 0x02, 0x00, 0x02, 0x01, 0x00, 0x08, 0x00, 0x08, 0x00, 0x00, 0x03,
        ];
        // Physical type 1 = INT32, codec 4 = BROTLI
        let v1_large_page =
            write_compressed_v1_page(&brotli_large_window_wbits30, 4, 1, ENCODING_PLAIN);
        let v1_large_bytes =
            build_single_col_parquet_with_codec(1, 4, 1, &v1_large_page, None, 4, 4);
        let err_v1 = run_parquet_bytes_with_limit(
            "brotli_large_window_wbits30_v1",
            &v1_large_bytes,
            DEFAULT_MAX_PARQUET_BYTES,
        )
        .err()
        .expect("Brotli Large Window WBITS=30 V1 page must be rejected");
        assert!(
            err_v1.to_string().contains("Large Window Brotli"),
            "unexpected err: {err_v1}"
        );

        let v2_large_page =
            write_compressed_v2_page(&[], &brotli_large_window_wbits30, 4, 1, ENCODING_PLAIN);
        let v2_large_bytes =
            build_single_col_parquet_with_codec(1, 4, 1, &v2_large_page, None, 4, 4);
        let err_v2 = run_parquet_bytes_with_limit(
            "brotli_large_window_wbits30_v2",
            &v2_large_bytes,
            DEFAULT_MAX_PARQUET_BYTES,
        )
        .err()
        .expect("Brotli Large Window WBITS=30 V2 page must be rejected");
        assert!(
            err_v2.to_string().contains("Large Window Brotli"),
            "unexpected err: {err_v2}"
        );

        // 11-byte RFC 7932 Brotli WBITS = 24 (16 MiB ringbuffer) payload decoding to Int32(1)
        let brotli_wbits24: [u8; 11] = [
            0x8F, 0x00, 0x80, 0x01, 0x00, 0x08, 0x00, 0x08, 0x00, 0x00, 0x03,
        ];
        let single_w24_page = write_compressed_v1_page(&brotli_wbits24, 4, 1, ENCODING_PLAIN);

        // Single WBITS=24 page (16 MiB + 66 bytes) exceeds 16 MiB limit immediately
        let single_w24_bytes =
            build_single_col_parquet_with_codec(1, 4, 1, &single_w24_page, None, 4, 4);
        let err_single = run_parquet_bytes_with_limit(
            "brotli_wbits24_single_over_budget",
            &single_w24_bytes,
            16 * 1024 * 1024,
        )
        .err()
        .expect("WBITS=24 page exceeding max_bytes must be rejected");
        assert!(
            err_single.to_string().contains("Brotli ringbuffer"),
            "unexpected err: {err_single}"
        );

        // 5 repeated WBITS=24 pages (5 * 16 MiB = 80 MiB) exceed cumulative 2 * 32 MiB = 64 MiB work budget
        let mut multi_pages = Vec::new();
        for _ in 0..5usize {
            multi_pages.extend_from_slice(&single_w24_page);
        }
        let multi_w24_bytes =
            build_single_col_parquet_with_codec(1, 4, 5, &multi_pages, None, 4, 20);
        let err_multi = run_parquet_bytes_with_limit(
            "brotli_wbits24_cumulative_work_dos",
            &multi_w24_bytes,
            32 * 1024 * 1024,
        )
        .err()
        .expect("repeated WBITS=24 pages exceeding cumulative work budget must be rejected");
        assert!(
            err_multi
                .to_string()
                .contains("cumulative Brotli decode buffer work"),
            "unexpected err: {err_multi}"
        );
    }

    #[test]
    fn test_accepts_valid_polars_brotli_parquet_file() {
        use polars::prelude::ParquetCompression;

        let ids: Vec<i32> = (0..5_000).collect();
        let labels: Vec<String> = (0..5_000).map(|i| format!("row_{i:05}")).collect();
        let mut df = DataFrame::new(
            5_000,
            vec![
                Series::new("id".into(), ids).into(),
                Series::new("label".into(), labels).into(),
            ],
        )
        .expect("df");

        let mut buf = Vec::new();
        ParquetWriter::new(&mut buf)
            .with_compression(ParquetCompression::Brotli(None))
            .finish(&mut df)
            .expect("write brotli parquet");

        let collected = run_parquet_bytes("valid_polars_brotli_parquet", &buf)
            .expect("valid Brotli-compressed Parquet file written by Polars must succeed")
            .collect()
            .expect("collect");
        assert_eq!(collected.height(), 5_000);
        assert_eq!(collected.width(), 2);
    }
}
