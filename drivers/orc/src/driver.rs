use arrow_array::{
    Array, BinaryArray, BooleanArray, Date32Array, Decimal128Array, Float32Array, Float64Array,
    GenericListArray, Int8Array, Int16Array, Int32Array, Int64Array, LargeBinaryArray,
    LargeListArray, LargeStringArray, ListArray, MapArray, NullArray, OffsetSizeTrait, RecordBatch,
    StringArray, StructArray, TimestampMicrosecondArray, TimestampMillisecondArray,
    TimestampNanosecondArray, TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array,
    UInt64Array, UnionArray,
};
use arrow_schema::{
    DataType as ArrowDataType, Field as ArrowField, Schema as ArrowSchema,
    TimeUnit as ArrowTimeUnit,
};
use file_type::FileType;
use orc_rust::ArrowReaderBuilder;
use polars::chunked_array::builder::ListNullChunkedBuilder;
use polars::datatypes::{
    DataType as PolarsDataType, Field as PolarsField, Float32Type, Float64Type, Int8Type,
    Int16Type, Int32Type, Int64Type, PlSmallStr, PolarsNumericType, TimeUnit, TimeZone, UInt32Type,
    UInt64Type,
};
use polars::frame::DataFrame;
use polars::prelude::{
    BinaryChunkedBuilder, BooleanChunkedBuilder, ChunkedBuilder, Column, IntoLazy, IntoSeries,
    ListBuilderTrait, NamedFrom, PrimitiveChunkedBuilder, StringChunkedBuilder, StructChunked,
};
use polars::series::Series;
use polars_sql::SQLContext;
use rsql_driver::{
    Error, Result, TypedDriver, UrlExtension, open_regular_file, parse_bounded_byte_limit,
    write_base64,
};
use rsql_driver_polars::Connection;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use url::Url;

const MAX_ORC_ROWS: usize = 5_000_000;
const MAX_ORC_COLUMNS: usize = 4_096;
const MAX_ORC_STRIPES: usize = 2_048;
const MAX_CONSECUTIVE_EMPTY_ORC_STRIPES: usize = 32;
const MAX_EMPTY_ORC_STRIPES: usize = 128;
const MAX_ORC_STRIPE_CLONE_WORK: u64 = 4_000_000;
const MAX_ORC_STREAMS_PER_STRIPE: usize = 65_536;
const MAX_ORC_BUCKET_STATISTICS_ENTRIES: usize = 1_024;
const MAX_ORC_TAIL_SECTION_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ORC_BLOCK_SIZE: u64 = (1 << 23) - 1;
const DEFAULT_ORC_BLOCK_SIZE: u64 = 256 * 1024;
const MAX_ZSTD_WINDOW_BYTES: u64 = 8 * 1024 * 1024;
const ZSTD_BLOCKSIZE_MAX: u64 = 128 * 1024;
const ZSTD_WINDOWLOG_MIN: u32 = 10;
const ZSTD_WINDOWLOG_MAX: u32 = 31;
const ZSTD_WINDOW_MIN: u64 = 1u64 << ZSTD_WINDOWLOG_MIN;
const DEFAULT_MAX_ORC_BYTES_U64: u64 = 512 * 1024 * 1024;
#[cfg(test)]
const DEFAULT_MAX_ORC_BYTES: usize = 512 * 1024 * 1024;
const MAX_ORC_NESTING_DEPTH: usize = 64;
const ORC_MAGIC: &[u8; 3] = b"ORC";

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "orc"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url)?;
        let file_name = parsed_url.to_file()?.to_string_lossy().to_string();
        let table_name = rsql_driver_polars::get_table_name(&file_name)?;
        let max_bytes_u64 = parse_bounded_byte_limit(
            &parsed_url,
            "max_decompressed_bytes",
            DEFAULT_MAX_ORC_BYTES_U64,
            DEFAULT_MAX_ORC_BYTES_U64,
        )?;
        let max_bytes = usize::try_from(max_bytes_u64).unwrap_or(usize::MAX);

        #[cfg(not(target_family = "wasm"))]
        let data_frame = tokio::task::spawn_blocking(move || read_orc(&file_name, max_bytes))
            .await
            .map_err(Error::io_from)??;
        #[cfg(target_family = "wasm")]
        let data_frame = read_orc(&file_name, max_bytes)?;

        let context = SQLContext::new();
        context.register(table_name.as_str(), data_frame.lazy());

        Connection::new(url, context).await
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        let extensions = file_type.extensions();
        extensions.contains(&"orc")
    }
}

rsql_driver::impl_dyn_driver!(Driver);

#[derive(Clone, Copy, Debug, Default)]
struct ParsedOrcPostScript {
    footer_length: Option<u64>,
    metadata_length: u64,
    compression_kind: u64,
    compression_block_size: Option<u64>,
}

fn read_proto_varint(buf: &[u8], pos: &mut usize) -> Result<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let &byte = buf
            .get(*pos)
            .ok_or_else(|| Error::io("Truncated varint in ORC PostScript"))?;
        *pos += 1;
        if shift >= 64 || (shift == 63 && byte > 1) {
            return Err(Error::io("Overflowing varint in ORC PostScript"));
        }
        value |= u64::from(byte & 0x7f) << shift;
        if (byte & 0x80) == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

fn parse_orc_postscript(buf: &[u8]) -> Result<ParsedOrcPostScript> {
    let mut pos = 0usize;
    let mut ps = ParsedOrcPostScript::default();
    while pos < buf.len() {
        let key = read_proto_varint(buf, &mut pos)?;
        let field_number = key >> 3;
        let wire_type = key & 0x7;
        match wire_type {
            0 => {
                let val = read_proto_varint(buf, &mut pos)?;
                match field_number {
                    1 => ps.footer_length = Some(val),
                    2 => {
                        if val > 5 {
                            return Err(Error::io(format!(
                                "Invalid ORC PostScript compression kind ({val})"
                            )));
                        }
                        ps.compression_kind = val;
                    }
                    3 => ps.compression_block_size = Some(val),
                    5 => ps.metadata_length = val,
                    _ => {}
                }
            }
            1 => {
                let next = pos
                    .checked_add(8)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 64-bit field in ORC PostScript"))?;
                pos = next;
            }
            2 => {
                let len_u64 = read_proto_varint(buf, &mut pos)?;
                let len = usize::try_from(len_u64).map_err(|_err| {
                    Error::io("Oversized length-delimited field in ORC PostScript")
                })?;
                let next = pos
                    .checked_add(len)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated bytes field in ORC PostScript"))?;
                if field_number == 8000 && buf.get(pos..next) != Some(ORC_MAGIC.as_slice()) {
                    return Err(Error::io("Invalid ORC PostScript magic"));
                }
                pos = next;
            }
            5 => {
                let next = pos
                    .checked_add(4)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 32-bit field in ORC PostScript"))?;
                pos = next;
            }
            _ => {
                return Err(Error::io(format!(
                    "Unsupported protobuf wire type {wire_type} in ORC PostScript"
                )));
            }
        }
    }
    Ok(ps)
}

fn read_u16_le(bytes: [u8; 2]) -> u16 {
    u16::from(bytes[0]) | (u16::from(bytes[1]) << 8)
}

fn read_u32_le(bytes: [u8; 4]) -> u32 {
    u32::from(bytes[0])
        | (u32::from(bytes[1]) << 8)
        | (u32::from(bytes[2]) << 16)
        | (u32::from(bytes[3]) << 24)
}

fn read_u64_le(bytes: [u8; 8]) -> u64 {
    u64::from(bytes[0])
        | (u64::from(bytes[1]) << 8)
        | (u64::from(bytes[2]) << 16)
        | (u64::from(bytes[3]) << 24)
        | (u64::from(bytes[4]) << 32)
        | (u64::from(bytes[5]) << 40)
        | (u64::from(bytes[6]) << 48)
        | (u64::from(bytes[7]) << 56)
}

fn validate_lz4_raw_block_size(
    block: &[u8],
    max_block_size: u64,
    section_name: &str,
) -> Result<u64> {
    if block.is_empty() {
        return Err(Error::io(format!("Empty LZ4 block in ORC {section_name}")));
    }
    let mut pos = 0usize;
    let mut total = 0u64;
    // Match `lz4_flex::block::decompress_internal`: the block may ONLY terminate right after the
    // literal sequence; ending immediately after a match causes `ExpectedAnotherByte`.
    loop {
        let token = *block.get(pos).ok_or_else(|| {
            Error::io(format!(
                "Truncated LZ4 block in ORC {section_name}: missing trailing literal sequence"
            ))
        })?;
        pos += 1;
        let mut lit_len = u64::from(token >> 4);
        if lit_len == 15 {
            loop {
                let extra = *block.get(pos).ok_or_else(|| {
                    Error::io(format!(
                        "Truncated LZ4 literal length in ORC {section_name}"
                    ))
                })?;
                pos += 1;
                lit_len = lit_len.saturating_add(u64::from(extra));
                if lit_len > max_block_size {
                    return Err(Error::io(format!(
                        "ORC {section_name} LZ4 block exceeds maximum allowed size of {max_block_size} bytes"
                    )));
                }
                if extra != 255 {
                    break;
                }
            }
        }
        let lit_usize = usize::try_from(lit_len)
            .map_err(|_err| Error::io(format!("Oversized LZ4 literal in ORC {section_name}")))?;
        pos = pos
            .checked_add(lit_usize)
            .filter(|&end| end <= block.len())
            .ok_or_else(|| {
                Error::io(format!("Truncated LZ4 literal data in ORC {section_name}"))
            })?;
        total = total.saturating_add(lit_len);
        if total > max_block_size {
            return Err(Error::io(format!(
                "ORC {section_name} LZ4 block exceeds maximum allowed size of {max_block_size} bytes"
            )));
        }
        if pos == block.len() {
            return Ok(total);
        }
        let offset_bytes: [u8; 2] = block
            .get(pos..pos + 2)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| {
                Error::io(format!("Truncated LZ4 match offset in ORC {section_name}"))
            })?;
        pos += 2;
        let offset = u64::from(read_u16_le(offset_bytes));
        if offset == 0 || offset > total {
            return Err(Error::io(format!(
                "Invalid LZ4 match offset ({offset}) in ORC {section_name}"
            )));
        }
        let mut match_len = u64::from(token & 0x0f).saturating_add(4);
        if (token & 0x0f) == 15 {
            loop {
                let extra = *block.get(pos).ok_or_else(|| {
                    Error::io(format!("Truncated LZ4 match length in ORC {section_name}"))
                })?;
                pos += 1;
                match_len = match_len.saturating_add(u64::from(extra));
                if match_len > max_block_size {
                    return Err(Error::io(format!(
                        "ORC {section_name} LZ4 block exceeds maximum allowed size of {max_block_size} bytes"
                    )));
                }
                if extra != 255 {
                    break;
                }
            }
        }
        total = total.saturating_add(match_len);
        if total > max_block_size {
            return Err(Error::io(format!(
                "ORC {section_name} LZ4 block exceeds maximum allowed size of {max_block_size} bytes"
            )));
        }
    }
}

fn decompress_lz4_raw_block(
    block: &[u8],
    max_block_size: usize,
    section_name: &str,
    out: &mut Vec<u8>,
) -> Result<u64> {
    if block.is_empty() {
        return Err(Error::io(format!("Empty LZ4 block in ORC {section_name}")));
    }
    let start_len = out.len();
    let max_u64 = u64::try_from(max_block_size).unwrap_or(u64::MAX);
    let expected = validate_lz4_raw_block_size(block, max_u64, section_name)?;
    let expected_usize = usize::try_from(expected).unwrap_or(usize::MAX);
    if expected_usize > max_block_size {
        return Err(Error::io(format!(
            "ORC {section_name} LZ4 block exceeds maximum allowed size of {max_block_size} bytes"
        )));
    }
    out.reserve(expected_usize);
    let mut pos = 0usize;
    loop {
        let token = *block.get(pos).ok_or_else(|| {
            Error::io(format!(
                "Truncated LZ4 block in ORC {section_name}: missing trailing literal sequence"
            ))
        })?;
        pos += 1;
        let mut lit_len = usize::from(token >> 4);
        if lit_len == 15 {
            loop {
                let extra = *block.get(pos).ok_or_else(|| {
                    Error::io(format!("Truncated LZ4 literal in ORC {section_name}"))
                })?;
                pos += 1;
                lit_len = lit_len.saturating_add(usize::from(extra));
                if extra != 255 {
                    break;
                }
            }
        }
        let lit_end = pos.saturating_add(lit_len);
        let lit_slice = block.get(pos..lit_end).ok_or_else(|| {
            Error::io(format!("Truncated LZ4 literal data in ORC {section_name}"))
        })?;
        out.extend_from_slice(lit_slice);
        pos = lit_end;
        if pos == block.len() {
            break;
        }
        let offset_bytes: [u8; 2] = block
            .get(pos..pos + 2)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| Error::io(format!("Truncated LZ4 offset in ORC {section_name}")))?;
        pos += 2;
        let offset = usize::from(read_u16_le(offset_bytes));
        let mut match_len = usize::from(token & 0x0f).saturating_add(4);
        if (token & 0x0f) == 15 {
            loop {
                let extra = *block.get(pos).ok_or_else(|| {
                    Error::io(format!("Truncated LZ4 match in ORC {section_name}"))
                })?;
                pos += 1;
                match_len = match_len.saturating_add(usize::from(extra));
                if extra != 255 {
                    break;
                }
            }
        }
        let produced = out.len().saturating_sub(start_len);
        if offset == 0 || offset > produced {
            return Err(Error::io(format!(
                "Invalid LZ4 offset ({offset}) in ORC {section_name}"
            )));
        }
        for _ in 0..match_len {
            let src_idx = out.len().saturating_sub(offset);
            let byte = out.get(src_idx).copied().unwrap_or(0);
            out.push(byte);
        }
    }
    Ok(u64::try_from(out.len().saturating_sub(start_len)).unwrap_or(u64::MAX))
}

fn decode_snappy_copy(
    tag: u8,
    block: &[u8],
    pos: &mut usize,
    section_name: &str,
) -> Result<(usize, usize)> {
    match tag & 0x03 {
        1 => {
            let b1 = *block.get(*pos).ok_or_else(|| {
                Error::io(format!("Truncated Snappy copy1 in ORC {section_name}"))
            })?;
            *pos += 1;
            let len = usize::from((tag >> 2) & 0x07) + 4;
            let off = (usize::from(tag & 0xe0) << 3) | usize::from(b1);
            Ok((len, off))
        }
        2 => {
            let bytes: [u8; 2] = block
                .get(*pos..*pos + 2)
                .and_then(|s| s.try_into().ok())
                .ok_or_else(|| {
                    Error::io(format!("Truncated Snappy copy2 in ORC {section_name}"))
                })?;
            *pos += 2;
            Ok((usize::from(tag >> 2) + 1, usize::from(read_u16_le(bytes))))
        }
        _ => {
            let bytes: [u8; 4] = block
                .get(*pos..*pos + 4)
                .and_then(|s| s.try_into().ok())
                .ok_or_else(|| {
                    Error::io(format!("Truncated Snappy copy4 in ORC {section_name}"))
                })?;
            *pos += 4;
            let off = usize::try_from(read_u32_le(bytes)).unwrap_or(usize::MAX);
            Ok((usize::from(tag >> 2) + 1, off))
        }
    }
}

/// Matches `snap::raw::decompress::Header::read`: requires a non-empty varint of at most 5 bytes
/// encoding an uncompressed length `<= u32::MAX`.
fn read_snappy_length_varint(block: &[u8], pos: &mut usize, section_name: &str) -> Result<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    let mut header_len = 0usize;
    loop {
        let &byte = block.get(*pos).ok_or_else(|| {
            Error::io(format!(
                "Truncated Snappy length varint in ORC {section_name}"
            ))
        })?;
        *pos += 1;
        header_len += 1;
        if header_len > 5 {
            return Err(Error::io(format!(
                "Overlong Snappy length varint in ORC {section_name}"
            )));
        }
        value |= u64::from(byte & 0x7f) << shift;
        if (byte & 0x80) == 0 {
            if value > u64::from(u32::MAX) {
                return Err(Error::io(format!(
                    "Oversized Snappy length ({value}) in ORC {section_name}"
                )));
            }
            return Ok(value);
        }
        shift += 7;
    }
}

fn decompress_snappy_raw_block(
    block: &[u8],
    max_block_size: usize,
    section_name: &str,
    out: &mut Vec<u8>,
) -> Result<u64> {
    if block.is_empty() {
        return Err(Error::io(format!(
            "Empty Snappy block in ORC {section_name}"
        )));
    }
    let mut pos = 0usize;
    let declared = read_snappy_length_varint(block, &mut pos, section_name)?;
    let declared_usize = usize::try_from(declared)
        .map_err(|_err| Error::io(format!("Oversized Snappy length in ORC {section_name}")))?;
    if declared_usize > max_block_size {
        return Err(Error::io(format!(
            "ORC {section_name} Snappy block ({declared_usize} bytes) exceeds maximum allowed size of {max_block_size} bytes"
        )));
    }
    let start_len = out.len();
    out.reserve(declared_usize);
    while pos < block.len() {
        let tag = *block
            .get(pos)
            .ok_or_else(|| Error::io(format!("Truncated Snappy tag in ORC {section_name}")))?;
        pos += 1;
        if tag.trailing_zeros() >= 2 {
            let len_code = usize::from(tag >> 2);
            let lit_len = if len_code < 60 {
                len_code + 1
            } else {
                let extra_bytes = len_code - 59;
                let mut val = 0u64;
                for shift in 0..extra_bytes {
                    let b = *block.get(pos).ok_or_else(|| {
                        Error::io(format!(
                            "Truncated Snappy literal length in ORC {section_name}"
                        ))
                    })?;
                    pos += 1;
                    val |= u64::from(b) << (shift * 8);
                }
                usize::try_from(val.saturating_add(1)).map_err(|_err| {
                    Error::io(format!("Oversized Snappy literal in ORC {section_name}"))
                })?
            };
            let lit_end = pos.checked_add(lit_len).ok_or_else(|| {
                Error::io(format!(
                    "Snappy literal length overflow in ORC {section_name}"
                ))
            })?;
            let slice = block.get(pos..lit_end).ok_or_else(|| {
                Error::io(format!(
                    "Truncated Snappy literal data in ORC {section_name}"
                ))
            })?;
            pos = lit_end;
            if out
                .len()
                .saturating_sub(start_len)
                .saturating_add(slice.len())
                > declared_usize
            {
                return Err(Error::io(format!(
                    "Snappy block overflows declared length in ORC {section_name}"
                )));
            }
            out.extend_from_slice(slice);
        } else {
            let (copy_len, offset) = decode_snappy_copy(tag, block, &mut pos, section_name)?;
            let produced = out.len().saturating_sub(start_len);
            if offset == 0 || offset > produced {
                return Err(Error::io(format!(
                    "Invalid Snappy copy offset ({offset}) in ORC {section_name}"
                )));
            }
            if produced.saturating_add(copy_len) > declared_usize {
                return Err(Error::io(format!(
                    "Snappy copy overflows declared length in ORC {section_name}"
                )));
            }
            for _ in 0..copy_len {
                let src_idx = out.len().saturating_sub(offset);
                let byte = out.get(src_idx).copied().unwrap_or(0);
                out.push(byte);
            }
        }
    }
    let produced = out.len().saturating_sub(start_len);
    if produced != declared_usize {
        return Err(Error::io(format!(
            "Snappy decompressed length ({produced}) does not match declared length ({declared_usize}) in ORC {section_name}"
        )));
    }
    Ok(declared)
}

#[derive(Clone, Copy, Debug)]
struct ZstdBlockLimits {
    max_window_bytes: u64,
    max_alloc_bytes: u64,
}

const fn zstd_window_log_max(max_window_bytes: u64) -> u32 {
    let clamped = if max_window_bytes < ZSTD_WINDOW_MIN {
        ZSTD_WINDOW_MIN
    } else if max_window_bytes > MAX_ZSTD_WINDOW_BYTES {
        MAX_ZSTD_WINDOW_BYTES
    } else {
        max_window_bytes
    };
    clamped.next_power_of_two().trailing_zeros()
}

fn read_zstd_frame_content_size(
    block: &[u8],
    pos: &mut usize,
    fcs_flag: u8,
    single_segment: bool,
    section_name: &str,
) -> Result<Option<u64>> {
    let err = || {
        Error::io(format!(
            "Truncated Zstd frame content size in ORC {section_name}"
        ))
    };
    match (fcs_flag, single_segment) {
        (0, false) => Ok(None),
        (0, true) => {
            let b = *block.get(*pos).ok_or_else(err)?;
            *pos += 1;
            Ok(Some(u64::from(b)))
        }
        (1, _) => {
            let bytes: [u8; 2] = block
                .get(*pos..pos.saturating_add(2))
                .and_then(|s| s.try_into().ok())
                .ok_or_else(err)?;
            *pos += 2;
            Ok(Some(u64::from(read_u16_le(bytes)) + 256))
        }
        (2, _) => {
            let bytes: [u8; 4] = block
                .get(*pos..pos.saturating_add(4))
                .and_then(|s| s.try_into().ok())
                .ok_or_else(err)?;
            *pos += 4;
            Ok(Some(u64::from(read_u32_le(bytes))))
        }
        _ => {
            let bytes: [u8; 8] = block
                .get(*pos..pos.saturating_add(8))
                .and_then(|s| s.try_into().ok())
                .ok_or_else(err)?;
            *pos += 8;
            Ok(Some(read_u64_le(bytes)))
        }
    }
}

fn parse_zstd_frame_header(
    block: &[u8],
    pos: &mut usize,
    section_name: &str,
) -> Result<(u64, Option<u64>, bool)> {
    let fhd = *block.get(*pos).ok_or_else(|| {
        Error::io(format!(
            "Truncated Zstd frame header descriptor in ORC {section_name}"
        ))
    })?;
    *pos += 1;
    if (fhd & 0x08) != 0 {
        return Err(Error::io(format!(
            "Invalid Zstd frame header reserved bit in ORC {section_name}"
        )));
    }
    let dict_id_flag = fhd & 0x03;
    let checksum_flag = (fhd & 0x04) != 0;
    let single_segment = (fhd & 0x20) != 0;
    let fcs_flag = fhd >> 6;

    let descriptor_window_size = if single_segment {
        0u64
    } else {
        let wd = *block.get(*pos).ok_or_else(|| {
            Error::io(format!(
                "Truncated Zstd window descriptor in ORC {section_name}"
            ))
        })?;
        *pos += 1;
        let window_log = ZSTD_WINDOWLOG_MIN + u32::from(wd >> 3);
        if window_log > ZSTD_WINDOWLOG_MAX {
            return Err(Error::io(format!(
                "Invalid Zstd windowLog ({window_log}) in ORC {section_name}"
            )));
        }
        let window_base = 1u64 << window_log;
        window_base + (window_base >> 3) * u64::from(wd & 0x07)
    };

    let dict_id_len: usize = match dict_id_flag {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 4,
    };
    *pos = pos
        .checked_add(dict_id_len)
        .filter(|&end| end <= block.len())
        .ok_or_else(|| {
            Error::io(format!(
                "Truncated Zstd dictionary ID in ORC {section_name}"
            ))
        })?;

    let frame_content_size =
        read_zstd_frame_content_size(block, pos, fcs_flag, single_segment, section_name)?;
    let window_size = if single_segment {
        frame_content_size.unwrap_or(0)
    } else {
        descriptor_window_size
    };
    Ok((window_size, frame_content_size, checksum_flag))
}

fn skip_zstd_frame_blocks(
    block: &[u8],
    pos: &mut usize,
    checksum_flag: bool,
    section_name: &str,
) -> Result<()> {
    loop {
        let [b0, b1, b2]: [u8; 3] = block
            .get(*pos..pos.saturating_add(3))
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| {
                Error::io(format!("Truncated Zstd block header in ORC {section_name}"))
            })?;
        *pos += 3;
        let hdr = u32::from(b0) | (u32::from(b1) << 8) | (u32::from(b2) << 16);
        let last_block = (hdr & 1) != 0;
        let block_type = (hdr >> 1) & 0x03;
        let block_val = u64::from(hdr >> 3);
        if block_type == 3 {
            return Err(Error::io(format!(
                "Invalid reserved Zstd block type in ORC {section_name}"
            )));
        }
        if block_val > ZSTD_BLOCKSIZE_MAX {
            return Err(Error::io(format!(
                "Oversized Zstd block size ({block_val} bytes) in ORC {section_name}"
            )));
        }
        let payload_len = if block_type == 1 {
            1usize
        } else {
            usize::try_from(block_val).map_err(|_err| {
                Error::io(format!("Oversized Zstd block length in ORC {section_name}"))
            })?
        };
        *pos = pos
            .checked_add(payload_len)
            .filter(|&end| end <= block.len())
            .ok_or_else(|| {
                Error::io(format!(
                    "Truncated Zstd block payload in ORC {section_name}"
                ))
            })?;
        if last_block {
            break;
        }
    }
    if checksum_flag {
        *pos = pos
            .checked_add(4)
            .filter(|&end| end <= block.len())
            .ok_or_else(|| {
                Error::io(format!(
                    "Truncated Zstd frame checksum in ORC {section_name}"
                ))
            })?;
    }
    Ok(())
}

/// Pre-scans Zstd frame headers (standard, skippable, and concatenated frames per RFC 8878 §3.1.1)
/// before invoking `zstd::stream::read::Decoder`, rejecting oversized `window_size` or streaming
/// buffer allocations matching `zstd-sys`'s `ZSTD_decodingBufferSize_internal`.
fn inspect_zstd_block_alloc(
    block: &[u8],
    limits: ZstdBlockLimits,
    max_output_bytes: u64,
    section_name: &str,
) -> Result<u64> {
    const ZSTD_MAGIC: u32 = 0xFD2F_B528;
    const ZSTD_SKIPPABLE_MASK: u32 = 0xFFFF_FFF0;
    const ZSTD_SKIPPABLE_START: u32 = 0x184D_2A50;

    if block.is_empty() {
        return Err(Error::io(format!("Empty Zstd block in ORC {section_name}")));
    }

    let mut pos = 0usize;
    let mut total_needed = 0u64;
    let mut total_known_output = 0u64;

    while pos < block.len() {
        let magic_bytes: [u8; 4] = block
            .get(pos..pos.saturating_add(4))
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| {
                Error::io(format!("Truncated Zstd frame magic in ORC {section_name}"))
            })?;
        let magic = read_u32_le(magic_bytes);
        pos += 4;

        if (magic & ZSTD_SKIPPABLE_MASK) == ZSTD_SKIPPABLE_START {
            let size_bytes: [u8; 4] = block
                .get(pos..pos.saturating_add(4))
                .and_then(|s| s.try_into().ok())
                .ok_or_else(|| {
                    Error::io(format!(
                        "Truncated Zstd skippable frame size in ORC {section_name}"
                    ))
                })?;
            pos += 4;
            let frame_size = read_u32_le(size_bytes);
            let frame_size_usize = usize::try_from(frame_size).map_err(|_err| {
                Error::io(format!(
                    "Oversized Zstd skippable frame in ORC {section_name}"
                ))
            })?;
            pos = pos
                .checked_add(frame_size_usize)
                .filter(|&end| end <= block.len())
                .ok_or_else(|| {
                    Error::io(format!(
                        "Truncated Zstd skippable frame payload in ORC {section_name}"
                    ))
                })?;
            let skip_needed = 4u64.saturating_add(u64::from(frame_size).min(ZSTD_WINDOW_MIN + 64));
            total_needed = total_needed.saturating_add(skip_needed);
            if total_needed > limits.max_alloc_bytes {
                return Err(Error::io(format!(
                    "ORC {section_name} Zstd decompression allocation ({total_needed} bytes) exceeds allowed size budget of {} bytes",
                    limits.max_alloc_bytes
                )));
            }
            continue;
        }

        if magic != ZSTD_MAGIC {
            return Err(Error::io(format!(
                "Invalid Zstd frame magic 0x{magic:08X} in ORC {section_name}"
            )));
        }

        let (window_size, frame_content_size, checksum_flag) =
            parse_zstd_frame_header(block, &mut pos, section_name)?;
        if window_size > limits.max_window_bytes {
            return Err(Error::io(format!(
                "ORC {section_name} Zstd frame window size ({window_size} bytes) exceeds maximum allowed limit of {} bytes",
                limits.max_window_bytes
            )));
        }
        if let Some(fcs) = frame_content_size {
            total_known_output = total_known_output.saturating_add(fcs);
            if total_known_output > max_output_bytes {
                return Err(Error::io(format!(
                    "ORC {section_name} Zstd declared frame content size ({total_known_output} bytes) exceeds maximum allowed block size of {max_output_bytes} bytes"
                )));
            }
        }

        let block_size_max = window_size.min(ZSTD_BLOCKSIZE_MAX);
        let effective_window = window_size.max(ZSTD_WINDOW_MIN);
        let in_buf = block_size_max.max(4);
        let ring_buf = effective_window
            .saturating_add(block_size_max.saturating_mul(2))
            .saturating_add(64);
        let out_buf = frame_content_size.map_or(ring_buf, |fcs| fcs.min(ring_buf));
        let frame_needed = in_buf.saturating_add(out_buf);
        total_needed = total_needed.saturating_add(frame_needed);
        if total_needed > limits.max_alloc_bytes {
            return Err(Error::io(format!(
                "ORC {section_name} Zstd decompression allocation ({total_needed} bytes) exceeds allowed size budget of {} bytes",
                limits.max_alloc_bytes
            )));
        }

        skip_zstd_frame_blocks(block, &mut pos, checksum_flag, section_name)?;
    }

    Ok(total_needed)
}

fn validate_compressed_block_size(
    block: &[u8],
    compression_kind: u64,
    max_block_size: u64,
    zstd_limits: ZstdBlockLimits,
    sink: &mut [u8; 8192],
    section_name: &str,
) -> Result<(u64, u64)> {
    match compression_kind {
        // ZLIB (raw deflate)
        1 => {
            let mut decoder = flate2::read::DeflateDecoder::new(block);
            let produced = count_reader_bounded(&mut decoder, max_block_size, sink, section_name)?;
            Ok((produced, 0))
        }
        // SNAPPY: validate full block structure and exact decompressed length
        2 => {
            let cap = usize::try_from(max_block_size).unwrap_or(usize::MAX);
            let mut scratch = Vec::new();
            let produced = decompress_snappy_raw_block(block, cap, section_name, &mut scratch)?;
            Ok((produced, 0))
        }
        // LZO: upstream `orc-rust` calls `lzokay_native::decompress_all(_, None)` with no size cap.
        3 => Err(Error::io(format!(
            "ORC LZO compression in {section_name} is not supported because upstream LZO decompression is unbounded"
        ))),
        // LZ4: validate raw LZ4 block sequences and exact decompressed length
        4 => {
            let produced = validate_lz4_raw_block_size(block, max_block_size, section_name)?;
            Ok((produced, 0))
        }
        // ZSTD
        5 => {
            let needed =
                inspect_zstd_block_alloc(block, zstd_limits, max_block_size, section_name)?;
            let mut decoder = zstd::stream::read::Decoder::with_buffer(block).map_err(|error| {
                Error::io(format!("Invalid Zstd block in ORC {section_name}: {error}"))
            })?;
            decoder
                .window_log_max(zstd_window_log_max(zstd_limits.max_window_bytes))
                .map_err(|error| {
                    Error::io(format!(
                        "Failed configuring Zstd decoder window limit in ORC {section_name}: {error}"
                    ))
                })?;
            let produced = count_reader_bounded(&mut decoder, max_block_size, sink, section_name)?;
            Ok((produced, needed))
        }
        other => Err(Error::io(format!(
            "Unsupported ORC compression kind ({other}) in {section_name}"
        ))),
    }
}

fn read_reader_bounded_into<R: Read>(
    reader: &mut R,
    max_bytes: usize,
    out: &mut Vec<u8>,
    section_name: &str,
) -> Result<u64> {
    let start_len = out.len();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).map_err(|error| {
            Error::io(format!("Failed decompressing ORC {section_name}: {error}"))
        })?;
        if n == 0 {
            return Ok(u64::try_from(out.len().saturating_sub(start_len)).unwrap_or(u64::MAX));
        }
        if out.len().saturating_sub(start_len).saturating_add(n) > max_bytes {
            return Err(Error::io(format!(
                "ORC {section_name} decompressed block exceeds maximum allowed size of {max_bytes} bytes"
            )));
        }
        if let Some(bytes) = chunk.get(..n) {
            out.extend_from_slice(bytes);
        }
    }
}

fn decompress_orc_block(
    block: &[u8],
    compression_kind: u64,
    block_cap: usize,
    zstd_limits: ZstdBlockLimits,
    out: &mut Vec<u8>,
    section_name: &str,
) -> Result<(u64, u64)> {
    match compression_kind {
        1 => {
            let mut decoder = flate2::read::DeflateDecoder::new(block);
            let produced = read_reader_bounded_into(&mut decoder, block_cap, out, section_name)?;
            Ok((produced, 0))
        }
        2 => {
            let produced = decompress_snappy_raw_block(block, block_cap, section_name, out)?;
            Ok((produced, 0))
        }
        3 => Err(Error::io(format!(
            "ORC LZO compression in {section_name} is not supported because upstream LZO decompression is unbounded"
        ))),
        4 => {
            let produced = decompress_lz4_raw_block(block, block_cap, section_name, out)?;
            Ok((produced, 0))
        }
        5 => {
            let block_cap_u64 = u64::try_from(block_cap).unwrap_or(u64::MAX);
            let needed = inspect_zstd_block_alloc(block, zstd_limits, block_cap_u64, section_name)?;
            let mut decoder = zstd::stream::read::Decoder::with_buffer(block).map_err(|error| {
                Error::io(format!("Invalid Zstd block in ORC {section_name}: {error}"))
            })?;
            decoder
                .window_log_max(zstd_window_log_max(zstd_limits.max_window_bytes))
                .map_err(|error| {
                    Error::io(format!(
                        "Failed configuring Zstd decoder window limit in ORC {section_name}: {error}"
                    ))
                })?;
            let produced = read_reader_bounded_into(&mut decoder, block_cap, out, section_name)?;
            Ok((produced, needed))
        }
        other => Err(Error::io(format!(
            "Unsupported ORC compression kind ({other}) in {section_name}"
        ))),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "decompresses ORC compression chunks with raw wire size and per-codec memory budgets"
)]
fn decompress_orc_compressed_slice(
    slice: &[u8],
    compression_kind: u64,
    max_block_size: u64,
    max_total_bytes: u64,
    section_name: &str,
) -> Result<(Vec<u8>, u64)> {
    let slice_len_u64 = u64::try_from(slice.len()).unwrap_or(u64::MAX);
    if slice_len_u64 > max_total_bytes {
        return Err(Error::io(format!(
            "ORC {section_name} size ({slice_len_u64} bytes) exceeds maximum allowed budget of {max_total_bytes} bytes"
        )));
    }
    if compression_kind == 0 {
        return Ok((slice.to_vec(), slice_len_u64));
    }
    let mut pos = 0usize;
    let mut out = Vec::new();
    let mut remaining_work = max_total_bytes;
    let mut charged_work = 0u64;
    let block_limit = usize::try_from(max_block_size).unwrap_or(usize::MAX);
    let max_zstd_window_bytes = max_block_size
        .max(MAX_ZSTD_WINDOW_BYTES)
        .min(max_total_bytes);
    while pos < slice.len() {
        let [b0, b1, b2]: [u8; 3] = slice
            .get(pos..pos + 3)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| {
                Error::io(format!(
                    "Truncated ORC compression header in {section_name}"
                ))
            })?;
        pos += 3;
        let packed = u32::from(b0) | (u32::from(b1) << 8) | (u32::from(b2) << 16);
        let is_original = (packed & 1) == 1;
        let block_len = usize::try_from(packed >> 1)
            .map_err(|_err| Error::io(format!("Invalid ORC block length in {section_name}")))?;
        let raw_chunk_len = u64::try_from(block_len)
            .unwrap_or(u64::MAX)
            .saturating_add(3);
        if raw_chunk_len > remaining_work {
            return Err(Error::io(format!(
                "ORC {section_name} compressed block ({raw_chunk_len} bytes) exceeds allowed size budget of {max_total_bytes} bytes"
            )));
        }
        let block = slice
            .get(pos..pos.saturating_add(block_len))
            .ok_or_else(|| {
                Error::io(format!("Truncated ORC compression block in {section_name}"))
            })?;
        pos = pos.saturating_add(block_len);

        // `orc-rust` passes `max_decompressed_block_size` to `lz4_flex::block::decompress`, which
        // zero-fills a `Vec` of length `max_block_size` for every compressed LZ4 chunk regardless
        // of actual decompressed output. Charge `max_block_size` per compressed LZ4 chunk.
        if !is_original && compression_kind == 4 && max_block_size > remaining_work {
            return Err(Error::io(format!(
                "ORC {section_name} LZ4 decompression allocation exceeds allowed size budget of {max_total_bytes} bytes"
            )));
        }

        let remaining = usize::try_from(remaining_work).unwrap_or(usize::MAX);
        let block_cap = remaining.min(block_limit);
        let (produced, zstd_alloc) = if is_original {
            if block.is_empty() {
                return Err(Error::io(format!(
                    "Invalid zero-length uncompressed ORC compression block in {section_name}"
                )));
            }
            if block.len() > block_cap {
                return Err(Error::io(format!(
                    "ORC {section_name} uncompressed block exceeds allowed size budget"
                )));
            }
            out.extend_from_slice(block);
            (u64::try_from(block.len()).unwrap_or(u64::MAX), 0)
        } else {
            let zstd_limits = ZstdBlockLimits {
                max_window_bytes: max_zstd_window_bytes,
                max_alloc_bytes: remaining_work,
            };
            decompress_orc_block(
                block,
                compression_kind,
                block_cap,
                zstd_limits,
                &mut out,
                section_name,
            )?
        };
        if produced == 0 {
            return Err(Error::io(format!(
                "Invalid zero-length decompressed ORC compression block in {section_name}"
            )));
        }
        if produced > max_block_size {
            return Err(Error::io(format!(
                "ORC {section_name} decompressed block ({produced} bytes) exceeds declared block size ({max_block_size} bytes)"
            )));
        }
        let decomp_charge = if is_original {
            produced
        } else {
            match compression_kind {
                4 => max_block_size,
                5 => zstd_alloc.max(produced),
                _ => produced,
            }
        };
        let work_charge = raw_chunk_len.max(decomp_charge);
        if work_charge > remaining_work {
            return Err(Error::io(format!(
                "ORC {section_name} decompression work exceeds allowed size budget of {max_total_bytes} bytes"
            )));
        }
        remaining_work = remaining_work.saturating_sub(work_charge);
        charged_work = charged_work.saturating_add(work_charge);
    }
    Ok((out, charged_work))
}

#[derive(Clone, Debug, Default)]
struct ParsedOrcType {
    kind: u64,
    subtypes: Vec<usize>,
    field_names_count: usize,
    field_names_total_bytes: u64,
    precision: Option<u32>,
    scale: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default)]
struct ParsedOrcStream {
    kind: u64,
    column: u32,
    length: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct ParsedOrcColumnEncoding {
    kind: u64,
    dictionary_size: u32,
}

#[derive(Debug, Default)]
struct ParsedOrcStripeFooter {
    streams: Vec<ParsedOrcStream>,
    columns: Vec<ParsedOrcColumnEncoding>,
    writer_timezone: Option<String>,
}

fn handle_orc_type_length_delimited(
    field_number: u64,
    slice: &[u8],
    node: &mut ParsedOrcType,
    attributes_count: &mut usize,
    cumulative_attr_bytes: &mut u64,
    max_budget_u64: u64,
) -> Result<()> {
    match field_number {
        2 => {
            // Packed repeated uint32 subtypes
            let mut sp = 0usize;
            while sp < slice.len() {
                if node.subtypes.len() >= MAX_ORC_COLUMNS {
                    return Err(Error::io("ORC Type subtype count exceeds limit"));
                }
                let val = read_proto_varint(slice, &mut sp)?;
                let idx_u32 = u32::try_from(val)
                    .map_err(|_err| Error::io("Invalid ORC Type subtype index"))?;
                let idx = usize::try_from(idx_u32)
                    .map_err(|_err| Error::io("Invalid ORC Type subtype index"))?;
                node.subtypes.push(idx);
            }
        }
        3 => {
            if node.field_names_count >= MAX_ORC_COLUMNS {
                return Err(Error::io(format!(
                    "ORC Type field_names count exceeds maximum allowed limit of {MAX_ORC_COLUMNS}"
                )));
            }
            node.field_names_count = node.field_names_count.saturating_add(1);
            // Account for JSON object field serialization (`"field":` + separator `,`).
            let field_json_bytes = u64::try_from(slice.len())
                .unwrap_or(u64::MAX)
                .saturating_add(4);
            node.field_names_total_bytes = node
                .field_names_total_bytes
                .saturating_add(field_json_bytes);
        }
        7 => {
            // Type.attributes (repeated StringPair): 48 B struct overhead + key/value bytes.
            *attributes_count = attributes_count.saturating_add(1);
            if *attributes_count > MAX_ORC_COLUMNS {
                return Err(Error::io(format!(
                    "ORC Type attributes count exceeds maximum allowed limit of {MAX_ORC_COLUMNS}"
                )));
            }
            let attr_bytes = u64::try_from(slice.len())
                .unwrap_or(u64::MAX)
                .saturating_add(64);
            *cumulative_attr_bytes = cumulative_attr_bytes.saturating_add(attr_bytes);
            if *cumulative_attr_bytes > max_budget_u64 {
                return Err(Error::io(format!(
                    "ORC Type cumulative attributes allocation exceeds maximum allowed budget of {max_budget_u64} bytes"
                )));
            }
        }
        _ => {}
    }
    Ok(())
}

fn parse_orc_type_node(
    buf: &[u8],
    cumulative_attr_bytes: &mut u64,
    max_budget_u64: u64,
) -> Result<ParsedOrcType> {
    let mut pos = 0usize;
    let mut node = ParsedOrcType::default();
    let mut attributes_count = 0usize;
    while pos < buf.len() {
        let key = read_proto_varint(buf, &mut pos)?;
        let field_number = key >> 3;
        let wire_type = key & 0x7;
        match wire_type {
            0 => {
                let val = read_proto_varint(buf, &mut pos)?;
                match field_number {
                    1 => {
                        if val > 18 {
                            return Err(Error::io(format!("Invalid ORC Type kind ({val})")));
                        }
                        node.kind = val;
                    }
                    2 => {
                        if node.subtypes.len() >= MAX_ORC_COLUMNS {
                            return Err(Error::io("ORC Type subtype count exceeds limit"));
                        }
                        let idx_u32 = u32::try_from(val)
                            .map_err(|_err| Error::io("Invalid ORC Type subtype index"))?;
                        let idx = usize::try_from(idx_u32)
                            .map_err(|_err| Error::io("Invalid ORC Type subtype index"))?;
                        node.subtypes.push(idx);
                    }
                    5 => {
                        node.precision = Some(
                            u32::try_from(val)
                                .map_err(|_err| Error::io("Invalid ORC Decimal precision"))?,
                        );
                    }
                    6 => {
                        node.scale = Some(
                            u32::try_from(val)
                                .map_err(|_err| Error::io("Invalid ORC Decimal scale"))?,
                        );
                    }
                    _ => {}
                }
            }
            1 => {
                pos = pos
                    .checked_add(8)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 64-bit field in ORC Type"))?;
            }
            2 => {
                let len_u64 = read_proto_varint(buf, &mut pos)?;
                let len = usize::try_from(len_u64)
                    .map_err(|_err| Error::io("Oversized field in ORC Type"))?;
                let next = pos
                    .checked_add(len)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated bytes field in ORC Type"))?;
                let slice = buf
                    .get(pos..next)
                    .ok_or_else(|| Error::io("Invalid slice in ORC Type"))?;
                handle_orc_type_length_delimited(
                    field_number,
                    slice,
                    &mut node,
                    &mut attributes_count,
                    cumulative_attr_bytes,
                    max_budget_u64,
                )?;
                pos = next;
            }
            5 => {
                pos = pos
                    .checked_add(4)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 32-bit field in ORC Type"))?;
            }
            _ => {
                return Err(Error::io(format!(
                    "Unsupported protobuf wire type {wire_type} in ORC Type"
                )));
            }
        }
    }
    Ok(node)
}

fn validate_orc_type_tree(
    types: &[ParsedOrcType],
    idx: usize,
    depth: usize,
    visited: &mut [bool],
) -> Result<()> {
    if depth > MAX_ORC_NESTING_DEPTH {
        return Err(Error::io(format!(
            "ORC schema nesting depth exceeds maximum allowed limit of {MAX_ORC_NESTING_DEPTH}"
        )));
    }
    let node = types
        .get(idx)
        .ok_or_else(|| Error::io(format!("Invalid ORC schema subtype index {idx}")))?;
    if visited.get(idx).copied().unwrap_or(false) {
        return Err(Error::io(
            "Duplicate or cyclic reference detected in ORC schema type graph",
        ));
    }
    if let Some(slot) = visited.get_mut(idx) {
        *slot = true;
    }
    // Validate compound child counts and Decimal precision/scale before `orc-rust` processes them.
    match node.kind {
        // LIST
        10 => {
            if node.subtypes.len() != 1 {
                return Err(Error::io(format!(
                    "Invalid ORC LIST type at column {idx}: expected 1 child, found {}",
                    node.subtypes.len()
                )));
            }
        }
        // MAP
        11 => {
            if node.subtypes.len() != 2 {
                return Err(Error::io(format!(
                    "Invalid ORC MAP type at column {idx}: expected 2 children, found {}",
                    node.subtypes.len()
                )));
            }
        }
        // STRUCT
        12 => {
            if node.subtypes.len() != node.field_names_count {
                return Err(Error::io(format!(
                    "Invalid ORC STRUCT type at column {idx}: subtype/field name count mismatch"
                )));
            }
        }
        // UNION
        13 if node.subtypes.is_empty() || node.subtypes.len() > 127 => {
            return Err(Error::io(format!(
                "Invalid ORC UNION type at column {idx}: invalid variant count {}",
                node.subtypes.len()
            )));
        }
        // DECIMAL
        14 => {
            let precision = node.precision.unwrap_or(0);
            let scale = node.scale.unwrap_or(0);
            if precision > 38 || scale > precision {
                return Err(Error::io(format!(
                    "Invalid ORC DECIMAL type at column {idx}: precision={precision}, scale={scale}"
                )));
            }
        }
        _ => {}
    }
    for &child in &node.subtypes {
        if child <= idx {
            return Err(Error::io(format!(
                "Invalid ORC schema subtype index {child} for parent column {idx}: expected pre-order tree layout"
            )));
        }
        validate_orc_type_tree(types, child, depth + 1, visited)?;
    }
    Ok(())
}

fn count_orc_bucket_statistics_entries(buf: &[u8]) -> Result<usize> {
    let mut pos = 0usize;
    let mut count = 0usize;
    while pos < buf.len() {
        let key = read_proto_varint(buf, &mut pos)?;
        let field_number = key >> 3;
        let wire_type = key & 0x7;
        match wire_type {
            0 => {
                let _ = read_proto_varint(buf, &mut pos)?;
                if field_number == 1 {
                    count = count.saturating_add(1);
                    if count > MAX_ORC_BUCKET_STATISTICS_ENTRIES {
                        return Err(Error::io(format!(
                            "ORC BucketStatistics count entry count exceeds maximum allowed limit of {MAX_ORC_BUCKET_STATISTICS_ENTRIES}"
                        )));
                    }
                }
            }
            1 => {
                pos = pos
                    .checked_add(8)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 64-bit field in ORC BucketStatistics"))?;
            }
            2 => {
                let len_u64 = read_proto_varint(buf, &mut pos)?;
                let len = usize::try_from(len_u64)
                    .map_err(|_err| Error::io("Oversized field in ORC BucketStatistics"))?;
                let next = pos
                    .checked_add(len)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated bytes field in ORC BucketStatistics"))?;
                if field_number == 1 {
                    let packed = buf
                        .get(pos..next)
                        .ok_or_else(|| Error::io("Invalid slice in ORC BucketStatistics"))?;
                    let mut sp = 0usize;
                    while sp < packed.len() {
                        let _ = read_proto_varint(packed, &mut sp)?;
                        count = count.saturating_add(1);
                        if count > MAX_ORC_BUCKET_STATISTICS_ENTRIES {
                            return Err(Error::io(format!(
                                "ORC BucketStatistics count entry count exceeds maximum allowed limit of {MAX_ORC_BUCKET_STATISTICS_ENTRIES}"
                            )));
                        }
                    }
                }
                pos = next;
            }
            5 => {
                pos = pos
                    .checked_add(4)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 32-bit field in ORC BucketStatistics"))?;
            }
            _ => {
                return Err(Error::io(format!(
                    "Unsupported protobuf wire type {wire_type} in ORC BucketStatistics"
                )));
            }
        }
    }
    Ok(count)
}

/// Validates an ORC `ColumnStatistics` protobuf message against `orc-rust`'s unchecked
/// `bucket_statistics.count[0]` indexing panic in `ColumnStatistics::try_from` and against
/// packed varint `BucketStatistics.count` OOM amplification, returning the total number of
/// `BucketStatistics.count` entries across merged field 5 submessages.
///
/// Mirrors `orc-rust`: `number_of_values == 0` short-circuits before accessing
/// `bucket_statistics`, so standard Apache ORC writers' empty `bucket_statistics {}` on
/// all-null / 0-row `BOOLEAN` columns is accepted while `number_of_values > 0` with empty
/// `bucket_statistics` is rejected.
fn validate_orc_column_statistics(buf: &[u8]) -> Result<usize> {
    let mut pos = 0usize;
    let mut number_of_values = 0u64;
    let mut has_bucket_statistics = false;
    let mut bucket_count_entries = 0usize;
    while pos < buf.len() {
        let key = read_proto_varint(buf, &mut pos)?;
        let field_number = key >> 3;
        let wire_type = key & 0x7;
        match wire_type {
            0 => {
                let val = read_proto_varint(buf, &mut pos)?;
                if field_number == 1 {
                    number_of_values = val;
                }
            }
            1 => {
                pos = pos
                    .checked_add(8)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 64-bit field in ORC ColumnStatistics"))?;
            }
            2 => {
                let len_u64 = read_proto_varint(buf, &mut pos)?;
                let len = usize::try_from(len_u64)
                    .map_err(|_err| Error::io("Oversized field in ORC ColumnStatistics"))?;
                let next = pos
                    .checked_add(len)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated bytes field in ORC ColumnStatistics"))?;
                if field_number == 5 {
                    has_bucket_statistics = true;
                    let slice = buf
                        .get(pos..next)
                        .ok_or_else(|| Error::io("Invalid BucketStatistics slice"))?;
                    bucket_count_entries = bucket_count_entries
                        .saturating_add(count_orc_bucket_statistics_entries(slice)?);
                    if bucket_count_entries > MAX_ORC_BUCKET_STATISTICS_ENTRIES {
                        return Err(Error::io(format!(
                            "ORC BucketStatistics count entry count exceeds maximum allowed limit of {MAX_ORC_BUCKET_STATISTICS_ENTRIES}"
                        )));
                    }
                }
                pos = next;
            }
            5 => {
                pos = pos
                    .checked_add(4)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 32-bit field in ORC ColumnStatistics"))?;
            }
            _ => {
                return Err(Error::io(format!(
                    "Unsupported protobuf wire type {wire_type} in ORC ColumnStatistics"
                )));
            }
        }
    }
    if number_of_values > 0 && has_bucket_statistics && bucket_count_entries == 0 {
        return Err(Error::io(
            "Invalid ORC ColumnStatistics: bucket_statistics must contain at least one count entry",
        ));
    }
    Ok(bucket_count_entries)
}

fn validate_orc_stripe_statistics(
    buf: &[u8],
    max_columns: usize,
    total_col_stats: &mut u64,
    total_bucket_bytes: &mut u64,
    max_budget_u64: u64,
) -> Result<()> {
    let mut pos = 0usize;
    let mut col_stats_count = 0usize;
    let col_cap = max_columns.min(MAX_ORC_COLUMNS);
    while pos < buf.len() {
        let key = read_proto_varint(buf, &mut pos)?;
        let field_number = key >> 3;
        let wire_type = key & 0x7;
        match wire_type {
            0 => {
                let _ = read_proto_varint(buf, &mut pos)?;
            }
            1 => {
                pos = pos
                    .checked_add(8)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 64-bit field in ORC StripeStatistics"))?;
            }
            2 => {
                let len_u64 = read_proto_varint(buf, &mut pos)?;
                let len = usize::try_from(len_u64)
                    .map_err(|_err| Error::io("Oversized field in ORC StripeStatistics"))?;
                let next = pos
                    .checked_add(len)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated bytes field in ORC StripeStatistics"))?;
                if field_number == 1 {
                    col_stats_count = col_stats_count.saturating_add(1);
                    if col_stats_count > col_cap {
                        return Err(Error::io(format!(
                            "ORC StripeStatistics column count exceeds maximum allowed limit of {col_cap}"
                        )));
                    }
                    *total_col_stats = total_col_stats.saturating_add(1);
                    let slice = buf
                        .get(pos..next)
                        .ok_or_else(|| Error::io("Invalid ColumnStatistics slice"))?;
                    let bucket_entries = validate_orc_column_statistics(slice)?;
                    *total_bucket_bytes = total_bucket_bytes.saturating_add(
                        u64::try_from(bucket_entries)
                            .unwrap_or(u64::MAX)
                            .saturating_mul(16),
                    );
                    if total_col_stats
                        .saturating_mul(512)
                        .saturating_add(*total_bucket_bytes)
                        > max_budget_u64
                    {
                        return Err(Error::io(format!(
                            "ORC Metadata cumulative ColumnStatistics allocation exceeds maximum allowed budget of {max_budget_u64} bytes"
                        )));
                    }
                }
                pos = next;
            }
            5 => {
                pos = pos
                    .checked_add(4)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 32-bit field in ORC StripeStatistics"))?;
            }
            _ => {
                return Err(Error::io(format!(
                    "Unsupported protobuf wire type {wire_type} in ORC StripeStatistics"
                )));
            }
        }
    }
    Ok(())
}

fn check_orc_stripe_clone_work(stripes_count: usize, total_col_stats: u64) -> Result<()> {
    let stripes_u64 = u64::try_from(stripes_count).unwrap_or(u64::MAX);
    let clone_work = stripes_u64.saturating_mul(stripes_u64.saturating_add(total_col_stats));
    if clone_work > MAX_ORC_STRIPE_CLONE_WORK {
        return Err(Error::io(format!(
            "ORC stripe metadata clone work ({clone_work}) exceeds maximum allowed limit of {MAX_ORC_STRIPE_CLONE_WORK}"
        )));
    }
    Ok(())
}

fn validate_orc_metadata(buf: &[u8], schema_col_count: usize, max_budget_u64: u64) -> Result<u64> {
    let mut pos = 0usize;
    let mut stripe_stats_count = 0usize;
    let mut total_col_stats = 0u64;
    let mut total_bucket_bytes = 0u64;
    while pos < buf.len() {
        let key = read_proto_varint(buf, &mut pos)?;
        let field_number = key >> 3;
        let wire_type = key & 0x7;
        match wire_type {
            0 => {
                let _ = read_proto_varint(buf, &mut pos)?;
            }
            1 => {
                pos = pos
                    .checked_add(8)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 64-bit field in ORC Metadata"))?;
            }
            2 => {
                let len_u64 = read_proto_varint(buf, &mut pos)?;
                let len = usize::try_from(len_u64)
                    .map_err(|_err| Error::io("Oversized field in ORC Metadata"))?;
                let next = pos
                    .checked_add(len)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated bytes field in ORC Metadata"))?;
                if field_number == 1 {
                    stripe_stats_count = stripe_stats_count.saturating_add(1);
                    if stripe_stats_count > MAX_ORC_STRIPES {
                        return Err(Error::io(format!(
                            "ORC Metadata stripe statistics count exceeds maximum allowed limit of {MAX_ORC_STRIPES}"
                        )));
                    }
                    let slice = buf
                        .get(pos..next)
                        .ok_or_else(|| Error::io("Invalid StripeStatistics slice"))?;
                    validate_orc_stripe_statistics(
                        slice,
                        schema_col_count,
                        &mut total_col_stats,
                        &mut total_bucket_bytes,
                        max_budget_u64,
                    )?;
                }
                pos = next;
            }
            5 => {
                pos = pos
                    .checked_add(4)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 32-bit field in ORC Metadata"))?;
            }
            _ => {
                return Err(Error::io(format!(
                    "Unsupported protobuf wire type {wire_type} in ORC Metadata"
                )));
            }
        }
    }
    Ok(total_col_stats)
}

fn validate_orc_stripe_information(buf: &[u8]) -> Result<()> {
    let mut pos = 0usize;
    while pos < buf.len() {
        let key = read_proto_varint(buf, &mut pos)?;
        let field_number = key >> 3;
        let wire_type = key & 0x7;
        match wire_type {
            0 => {
                let _ = read_proto_varint(buf, &mut pos)?;
            }
            1 => {
                pos = pos
                    .checked_add(8)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 64-bit field in ORC StripeInformation"))?;
            }
            2 => {
                let len_u64 = read_proto_varint(buf, &mut pos)?;
                let len = usize::try_from(len_u64)
                    .map_err(|_err| Error::io("Oversized field in ORC StripeInformation"))?;
                let next = pos
                    .checked_add(len)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated bytes field in ORC StripeInformation"))?;
                if field_number == 7 {
                    return Err(Error::io(
                        "Encrypted ORC stripe local keys (StripeInformation.encrypted_local_keys) are not supported",
                    ));
                }
                pos = next;
            }
            5 => {
                pos = pos
                    .checked_add(4)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 32-bit field in ORC StripeInformation"))?;
            }
            _ => {
                return Err(Error::io(format!(
                    "Unsupported protobuf wire type {wire_type} in ORC StripeInformation"
                )));
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct OrcFooterParseState {
    types: Vec<ParsedOrcType>,
    stripes_count: usize,
    user_metadata_count: usize,
    user_metadata_bytes: u64,
    type_attribute_bytes: u64,
    stats_count: usize,
    bucket_stats_bytes: u64,
}

impl OrcFooterParseState {
    fn handle_length_delimited(
        &mut self,
        field_number: u64,
        slice: &[u8],
        max_budget_u64: u64,
    ) -> Result<()> {
        match field_number {
            3 => {
                // Footer.stripes (proto tag 3): cap before `prost` decodes millions of
                // `StripeInformation` structs inside `ArrowReaderBuilder::try_new`.
                self.stripes_count = self.stripes_count.saturating_add(1);
                if self.stripes_count > MAX_ORC_STRIPES {
                    return Err(Error::io(format!(
                        "ORC Footer stripe count exceeds maximum allowed limit of {MAX_ORC_STRIPES}"
                    )));
                }
                let stripe_meta_bytes = u64::try_from(self.stripes_count)
                    .unwrap_or(u64::MAX)
                    .saturating_mul(128);
                if stripe_meta_bytes > max_budget_u64 {
                    return Err(Error::io(format!(
                        "ORC Footer stripe metadata allocation exceeds maximum allowed budget of {max_budget_u64} bytes"
                    )));
                }
                validate_orc_stripe_information(slice)?;
            }
            4 => {
                if self.types.len() >= MAX_ORC_COLUMNS {
                    return Err(Error::io(format!(
                        "ORC schema column count exceeds maximum allowed limit of {MAX_ORC_COLUMNS}"
                    )));
                }
                self.types.push(parse_orc_type_node(
                    slice,
                    &mut self.type_attribute_bytes,
                    max_budget_u64,
                )?);
            }
            5 => {
                // Footer.metadata (proto tag 5, UserMetadataItem): cap count and total bytes.
                self.user_metadata_count = self.user_metadata_count.saturating_add(1);
                if self.user_metadata_count > MAX_ORC_COLUMNS {
                    return Err(Error::io(format!(
                        "ORC Footer user metadata count exceeds maximum allowed limit of {MAX_ORC_COLUMNS}"
                    )));
                }
                let item_bytes = u64::try_from(slice.len())
                    .unwrap_or(u64::MAX)
                    .saturating_add(64);
                self.user_metadata_bytes = self.user_metadata_bytes.saturating_add(item_bytes);
                if self.user_metadata_bytes > max_budget_u64 {
                    return Err(Error::io(format!(
                        "ORC Footer user metadata exceeds maximum allowed budget of {max_budget_u64} bytes"
                    )));
                }
            }
            7 => {
                // Footer.statistics (proto tag 7): validate each ColumnStatistics entry.
                self.stats_count = self.stats_count.saturating_add(1);
                if self.stats_count > MAX_ORC_COLUMNS {
                    return Err(Error::io(format!(
                        "ORC Footer statistics count exceeds maximum allowed limit of {MAX_ORC_COLUMNS}"
                    )));
                }
                let bucket_entries = validate_orc_column_statistics(slice)?;
                self.bucket_stats_bytes = self.bucket_stats_bytes.saturating_add(
                    u64::try_from(bucket_entries)
                        .unwrap_or(u64::MAX)
                        .saturating_mul(16),
                );
                if self.bucket_stats_bytes > max_budget_u64 {
                    return Err(Error::io(format!(
                        "ORC Footer BucketStatistics allocation exceeds maximum allowed budget of {max_budget_u64} bytes"
                    )));
                }
            }
            10 => {
                // Footer.encryption (proto tag 10): `orc-rust` does not support ORC column
                // encryption; reject outright to prevent repeated-field OOM amplification.
                return Err(Error::io(
                    "Encrypted ORC files (Footer.encryption) are not supported",
                ));
            }
            _ => {}
        }
        Ok(())
    }
}

fn parse_and_validate_orc_footer_types(
    buf: &[u8],
    max_budget_u64: u64,
) -> Result<(Vec<ParsedOrcType>, usize)> {
    let mut pos = 0usize;
    let mut state = OrcFooterParseState::default();
    while pos < buf.len() {
        let key = read_proto_varint(buf, &mut pos)?;
        let field_number = key >> 3;
        let wire_type = key & 0x7;
        match wire_type {
            0 => {
                let _ = read_proto_varint(buf, &mut pos)?;
            }
            1 => {
                pos = pos
                    .checked_add(8)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 64-bit field in ORC Footer"))?;
            }
            2 => {
                let len_u64 = read_proto_varint(buf, &mut pos)?;
                let len = usize::try_from(len_u64)
                    .map_err(|_err| Error::io("Oversized field in ORC Footer"))?;
                let next = pos
                    .checked_add(len)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated bytes field in ORC Footer"))?;
                let slice = buf
                    .get(pos..next)
                    .ok_or_else(|| Error::io("Invalid field slice in ORC Footer"))?;
                state.handle_length_delimited(field_number, slice, max_budget_u64)?;
                pos = next;
            }
            5 => {
                pos = pos
                    .checked_add(4)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 32-bit field in ORC Footer"))?;
            }
            _ => {
                return Err(Error::io(format!(
                    "Unsupported protobuf wire type {wire_type} in ORC Footer"
                )));
            }
        }
    }
    let root = state
        .types
        .first()
        .ok_or_else(|| Error::io("Invalid ORC Footer: missing root schema type"))?;
    if root.kind != 12 {
        return Err(Error::io(
            "Invalid ORC Footer: root schema type must be STRUCT",
        ));
    }
    let mut visited = vec![false; state.types.len()];
    validate_orc_type_tree(&state.types, 0, 0, &mut visited)?;
    Ok((state.types, state.stripes_count))
}

fn parse_orc_stream(buf: &[u8]) -> Result<ParsedOrcStream> {
    let mut pos = 0usize;
    let mut stream = ParsedOrcStream::default();
    while pos < buf.len() {
        let key = read_proto_varint(buf, &mut pos)?;
        let field_number = key >> 3;
        let wire_type = key & 0x7;
        match wire_type {
            0 => {
                let val = read_proto_varint(buf, &mut pos)?;
                match field_number {
                    1 => {
                        if !matches!(val, 0..=10 | 100..=101) {
                            return Err(Error::io(format!("Invalid ORC Stream kind ({val})")));
                        }
                        stream.kind = val;
                    }
                    2 => {
                        stream.column = u32::try_from(val)
                            .map_err(|_err| Error::io("Invalid ORC Stream column id"))?;
                    }
                    3 => stream.length = val,
                    _ => {}
                }
            }
            1 => {
                pos = pos
                    .checked_add(8)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 64-bit field in ORC Stream"))?;
            }
            2 => {
                let len_u64 = read_proto_varint(buf, &mut pos)?;
                let len = usize::try_from(len_u64)
                    .map_err(|_err| Error::io("Oversized field in ORC Stream"))?;
                pos = pos
                    .checked_add(len)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated bytes field in ORC Stream"))?;
            }
            5 => {
                pos = pos
                    .checked_add(4)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 32-bit field in ORC Stream"))?;
            }
            _ => {
                return Err(Error::io(format!(
                    "Unsupported protobuf wire type {wire_type} in ORC Stream"
                )));
            }
        }
    }
    Ok(stream)
}

fn parse_orc_column_encoding(buf: &[u8]) -> Result<ParsedOrcColumnEncoding> {
    let mut pos = 0usize;
    let mut enc = ParsedOrcColumnEncoding::default();
    while pos < buf.len() {
        let key = read_proto_varint(buf, &mut pos)?;
        let field_number = key >> 3;
        let wire_type = key & 0x7;
        match wire_type {
            0 => {
                let val = read_proto_varint(buf, &mut pos)?;
                if field_number == 1 {
                    if val > 3 {
                        return Err(Error::io(format!(
                            "Invalid ORC ColumnEncoding kind ({val})"
                        )));
                    }
                    enc.kind = val;
                } else if field_number == 2 {
                    enc.dictionary_size = u32::try_from(val).map_err(|_err| {
                        Error::io("Oversized ORC ColumnEncoding dictionary_size")
                    })?;
                }
            }
            1 => {
                pos = pos
                    .checked_add(8)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 64-bit field in ORC ColumnEncoding"))?;
            }
            2 => {
                let len_u64 = read_proto_varint(buf, &mut pos)?;
                let len = usize::try_from(len_u64)
                    .map_err(|_err| Error::io("Oversized field in ORC ColumnEncoding"))?;
                pos = pos
                    .checked_add(len)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated bytes field in ORC ColumnEncoding"))?;
            }
            5 => {
                pos = pos
                    .checked_add(4)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 32-bit field in ORC ColumnEncoding"))?;
            }
            _ => {
                return Err(Error::io(format!(
                    "Unsupported protobuf wire type {wire_type} in ORC ColumnEncoding"
                )));
            }
        }
    }
    Ok(enc)
}

fn parse_orc_stripe_footer(buf: &[u8]) -> Result<ParsedOrcStripeFooter> {
    let mut pos = 0usize;
    let mut footer = ParsedOrcStripeFooter::default();
    while pos < buf.len() {
        let key = read_proto_varint(buf, &mut pos)?;
        let field_number = key >> 3;
        let wire_type = key & 0x7;
        match wire_type {
            0 => {
                let _ = read_proto_varint(buf, &mut pos)?;
            }
            1 => {
                pos = pos
                    .checked_add(8)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 64-bit field in ORC StripeFooter"))?;
            }
            2 => {
                let len_u64 = read_proto_varint(buf, &mut pos)?;
                let len = usize::try_from(len_u64)
                    .map_err(|_err| Error::io("Oversized field in ORC StripeFooter"))?;
                let next = pos
                    .checked_add(len)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated bytes field in ORC StripeFooter"))?;
                let slice = buf
                    .get(pos..next)
                    .ok_or_else(|| Error::io("Invalid slice in ORC StripeFooter"))?;
                if field_number == 1 {
                    if footer.streams.len() >= MAX_ORC_STREAMS_PER_STRIPE {
                        return Err(Error::io(format!(
                            "ORC stripe exceeds maximum allowed stream count of {MAX_ORC_STREAMS_PER_STRIPE}"
                        )));
                    }
                    footer.streams.push(parse_orc_stream(slice)?);
                } else if field_number == 2 {
                    if footer.columns.len() >= MAX_ORC_COLUMNS {
                        return Err(Error::io(format!(
                            "ORC stripe column encoding count exceeds maximum allowed limit of {MAX_ORC_COLUMNS}"
                        )));
                    }
                    footer.columns.push(parse_orc_column_encoding(slice)?);
                } else if field_number == 3 {
                    let tz = std::str::from_utf8(slice).map_err(|_err| {
                        Error::io("Invalid UTF-8 in ORC StripeFooter writerTimezone")
                    })?;
                    footer.writer_timezone = Some(tz.to_string());
                } else if field_number == 4 {
                    return Err(Error::io(
                        "Encrypted ORC stripes (StripeFooter.encryption) are not supported",
                    ));
                }
                pos = next;
            }
            5 => {
                pos = pos
                    .checked_add(4)
                    .filter(|&end| end <= buf.len())
                    .ok_or_else(|| Error::io("Truncated 32-bit field in ORC StripeFooter"))?;
            }
            _ => {
                return Err(Error::io(format!(
                    "Unsupported protobuf wire type {wire_type} in ORC StripeFooter"
                )));
            }
        }
    }
    Ok(footer)
}

const fn rle_v2_decode_bit_width(encoded: u8) -> usize {
    match encoded {
        0..=23 => encoded as usize + 1,
        24 => 26,
        25 => 28,
        26 => 30,
        27 => 32,
        28 => 40,
        29 => 48,
        30 => 56,
        _ => 64,
    }
}

const fn rle_v2_closest_fixed_bits(n: usize) -> usize {
    match n {
        0 => 1,
        1..=24 => n,
        25..=26 => 26,
        27..=28 => 28,
        29..=30 => 30,
        31..=32 => 32,
        33..=40 => 40,
        41..=48 => 48,
        49..=56 => 56,
        _ => 64,
    }
}

const fn zigzag_decode_u64(raw: u64) -> i64 {
    (raw >> 1).cast_signed() ^ -(raw & 1).cast_signed()
}

const fn decode_signed_msb_i64(raw: u64, byte_width: usize) -> i64 {
    let shift = byte_width.saturating_mul(8).saturating_sub(1);
    let msb_mask = 1u64 << shift;
    let is_positive = (raw & msb_mask) == 0;
    let magnitude = (raw & !msb_mask).cast_signed();
    if is_positive {
        magnitude
    } else {
        magnitude.wrapping_neg()
    }
}

fn read_orc_rle_varint(buf: &[u8], pos: &mut usize, target_bit_width: usize) -> Result<u64> {
    let bit_limit = u32::try_from(target_bit_width).unwrap_or(64);
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let &byte = buf
            .get(*pos)
            .ok_or_else(|| Error::io("Truncated varint in ORC RLE stream"))?;
        *pos += 1;
        if shift >= bit_limit {
            return Err(Error::io("Overflowing varint in ORC RLE stream"));
        }
        value |= u64::from(byte & 0x7f).wrapping_shl(shift);
        if (byte & 0x80) == 0 {
            let masked = match target_bit_width {
                16 => value & 0xFFFF,
                32 => value & 0xFFFF_FFFF,
                _ => value,
            };
            return Ok(masked);
        }
        shift += 7;
    }
}

fn decode_rle_value(raw: u64, is_signed: bool, target_bit_width: usize) -> i64 {
    let masked = match target_bit_width {
        16 => raw & 0xFFFF,
        32 => raw & 0xFFFF_FFFF,
        _ => raw,
    };
    if is_signed {
        zigzag_decode_u64(masked)
    } else {
        match target_bit_width {
            16 => i64::from(u16::try_from(masked).unwrap_or(0).cast_signed()),
            32 => i64::from(u32::try_from(masked).unwrap_or(0).cast_signed()),
            _ => masked.cast_signed(),
        }
    }
}

fn fit_signed_n(val: i64, target_bit_width: usize) -> Option<i64> {
    match target_bit_width {
        16 => i16::try_from(val).ok().map(i64::from),
        32 => i32::try_from(val).ok().map(i64::from),
        _ => Some(val),
    }
}

fn truncate_signed_n(val: i64, target_bit_width: usize) -> i64 {
    let raw = val.cast_unsigned();
    match target_bit_width {
        16 => i64::from(u16::try_from(raw & 0xFFFF).unwrap_or(0).cast_signed()),
        32 => i64::from(u32::try_from(raw & 0xFFFF_FFFF).unwrap_or(0).cast_signed()),
        _ => val,
    }
}

fn read_bitpacked_ints(
    buf: &[u8],
    pos: &mut usize,
    count: usize,
    bit_width: usize,
    out: &mut Vec<u64>,
) -> Result<()> {
    out.clear();
    if count == 0 {
        return Ok(());
    }
    let total_bits = count
        .checked_mul(bit_width)
        .ok_or_else(|| Error::io("ORC RLE v2 bit-packed size overflow"))?;
    let total_bytes = total_bits.div_ceil(8);
    let data = buf
        .get(*pos..pos.saturating_add(total_bytes))
        .ok_or_else(|| Error::io("Truncated ORC RLE v2 bit-packed stream"))?;
    *pos = pos.saturating_add(total_bytes);

    let mut bit_idx = 0usize;
    for _ in 0..count {
        let mut val = 0u64;
        for _ in 0..bit_width {
            let byte = *data
                .get(bit_idx / 8)
                .ok_or_else(|| Error::io("Truncated ORC RLE v2 bit-packed byte"))?;
            let shift = 7 - (bit_idx % 8);
            val = (val << 1) | u64::from((byte >> shift) & 1);
            bit_idx += 1;
        }
        out.push(val);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
struct OrcRleConfig {
    is_v2: bool,
    is_signed: bool,
    target_bit_width: usize,
    max_value_count: u64,
}

#[derive(Default)]
struct OrcRleDecodeState {
    pos: usize,
    count: u64,
    packed_buf: Vec<u64>,
    patch_buf: Vec<u64>,
}

impl OrcRleDecodeState {
    fn emit(
        &mut self,
        max_value_count: u64,
        val: i64,
        on_value: &mut impl FnMut(i64) -> Result<()>,
    ) -> Result<()> {
        self.count = self.count.saturating_add(1);
        if self.count > max_value_count {
            return Err(Error::io(format!(
                "ORC RLE value count exceeds maximum allowed limit of {max_value_count}"
            )));
        }
        on_value(val)
    }
}

fn decode_orc_rle_v1_stream(
    bytes: &[u8],
    cfg: OrcRleConfig,
    state: &mut OrcRleDecodeState,
    on_value: &mut impl FnMut(i64) -> Result<()>,
) -> Result<()> {
    while let Some(&raw_hdr) = bytes.get(state.pos) {
        let header = raw_hdr.cast_signed();
        state.pos += 1;
        if header < 0 {
            let literals = usize::from(header.unsigned_abs());
            for _ in 0..literals {
                let raw = read_orc_rle_varint(bytes, &mut state.pos, cfg.target_bit_width)?;
                let val = decode_rle_value(raw, cfg.is_signed, cfg.target_bit_width);
                state.emit(cfg.max_value_count, val, on_value)?;
            }
        } else {
            let run_len = usize::from(header.cast_unsigned()) + 3;
            let delta = (*bytes
                .get(state.pos)
                .ok_or_else(|| Error::io("Truncated ORC RLE v1 delta byte"))?)
            .cast_signed();
            state.pos += 1;
            let raw_base = read_orc_rle_varint(bytes, &mut state.pos, cfg.target_bit_width)?;
            let mut current = decode_rle_value(raw_base, cfg.is_signed, cfg.target_bit_width);
            state.emit(cfg.max_value_count, current, on_value)?;
            for _ in 1..run_len {
                current = current
                    .checked_add(i64::from(delta))
                    .and_then(|v| fit_signed_n(v, cfg.target_bit_width))
                    .ok_or_else(|| Error::io("ORC RLE v1 run overflow"))?;
                state.emit(cfg.max_value_count, current, on_value)?;
            }
        }
    }
    Ok(())
}

fn advance_orc_patch_cursor(
    patches: &[u64],
    patch_index: &mut usize,
    patch_bit_width: usize,
    patch_mask: u64,
) -> Result<(u64, u64)> {
    let first = *patches
        .get(*patch_index)
        .ok_or_else(|| Error::io("Invalid ORC RLE v2 patched base: empty patch list"))?;
    let mut current_gap = first >> patch_bit_width;
    let mut current_patch = first & patch_mask;
    let mut actual_gap = 0u64;
    while current_gap == 255 && current_patch == 0 {
        actual_gap = actual_gap.saturating_add(255);
        *patch_index += 1;
        let next = *patches.get(*patch_index).ok_or_else(|| {
            Error::io("Invalid ORC RLE v2 patched base: trailing jump patch (255, 0)")
        })?;
        current_gap = next >> patch_bit_width;
        current_patch = next & patch_mask;
    }
    actual_gap = actual_gap.saturating_add(current_gap);
    Ok((actual_gap, current_patch))
}

#[expect(
    clippy::too_many_lines,
    reason = "mirrors orc-rust patched base decoding with full validation of closest-fixed-bits, jump patches, and wrapping/checked base arithmetic"
)]
fn decode_orc_rle_v2_patched_base(
    bytes: &[u8],
    header: u8,
    cfg: OrcRleConfig,
    state: &mut OrcRleDecodeState,
    on_value: &mut impl FnMut(i64) -> Result<()>,
) -> Result<()> {
    let value_bit_width = rle_v2_decode_bit_width((header >> 1) & 0x1f);
    if value_bit_width > cfg.target_bit_width {
        return Err(Error::io(
            "Invalid ORC RLE v2 patched base: value bit width exceeds integer type size",
        ));
    }
    let [h0, h1, h2]: [u8; 3] = bytes
        .get(state.pos..state.pos.saturating_add(3))
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| Error::io("Truncated ORC RLE v2 patched base header"))?;
    state.pos += 3;
    let run_len = ((usize::from(header & 0x01) << 8) | usize::from(h0)) + 1;
    let base_byte_width = usize::from((h1 >> 5) & 0x07) + 1;
    let patch_bit_width = rle_v2_decode_bit_width(h1 & 0x1f);
    let patch_gap_bit_width = usize::from((h2 >> 5) & 0x07) + 1;
    let patch_total_bit_width = patch_bit_width + patch_gap_bit_width;
    if patch_total_bit_width > 64 {
        return Err(Error::io(
            "Invalid ORC RLE v2 patched base patch+gap width > 64",
        ));
    }
    let patch_list_len = usize::from(h2 & 0x1f);
    if patch_list_len == 0 {
        return Err(Error::io(
            "Invalid ORC RLE v2 patched base: patch_list_len must be > 0",
        ));
    }
    let base_bytes = bytes
        .get(state.pos..state.pos.saturating_add(base_byte_width))
        .ok_or_else(|| Error::io("Truncated ORC RLE v2 patched base value"))?;
    state.pos += base_byte_width;
    let mut base_raw = 0u64;
    for &b in base_bytes {
        base_raw = (base_raw << 8) | u64::from(b);
    }
    let base_i64 = if cfg.is_signed {
        decode_signed_msb_i64(base_raw, base_byte_width)
    } else {
        base_raw.cast_signed()
    };
    let base = truncate_signed_n(base_i64, cfg.target_bit_width);
    read_bitpacked_ints(
        bytes,
        &mut state.pos,
        run_len,
        value_bit_width,
        &mut state.packed_buf,
    )?;
    let wire_patch_bits = rle_v2_closest_fixed_bits(patch_total_bit_width);
    read_bitpacked_ints(
        bytes,
        &mut state.pos,
        patch_list_len,
        wire_patch_bits,
        &mut state.patch_buf,
    )?;

    let patch_mask = (1u64 << patch_bit_width) - 1;
    if let Some(&last_entry) = state.patch_buf.last() {
        let last_gap = last_entry >> patch_bit_width;
        let last_patch = last_entry & patch_mask;
        if last_gap == 255 && last_patch == 0 {
            return Err(Error::io(
                "Invalid ORC RLE v2 patched base: trailing jump patch (255, 0)",
            ));
        }
    }

    let mut patch_index = 0usize;
    let (mut actual_gap, mut current_patch) = advance_orc_patch_cursor(
        &state.patch_buf,
        &mut patch_index,
        patch_bit_width,
        patch_mask,
    )?;
    let value_bit_width_u32 = u32::try_from(value_bit_width).unwrap_or(64);
    let packed_len = state.packed_buf.len();
    for idx in 0..packed_len {
        let raw_val = state.packed_buf.get(idx).copied().unwrap_or(0);
        let val_n = truncate_signed_n(raw_val.cast_signed(), cfg.target_bit_width);
        let final_val = if u64::try_from(idx).unwrap_or(u64::MAX) == actual_gap {
            let shifted = current_patch
                .cast_signed()
                .checked_shl(value_bit_width_u32)
                .ok_or_else(|| Error::io("ORC RLE v2 patched base patch shift overflow"))?;
            let patch_bits = truncate_signed_n(shifted, cfg.target_bit_width);
            let patched = val_n | patch_bits;
            let sum = match cfg.target_bit_width {
                16 => i64::from(
                    i16::try_from(patched)
                        .unwrap_or(0)
                        .wrapping_add(i16::try_from(base).unwrap_or(0)),
                ),
                32 => i64::from(
                    i32::try_from(patched)
                        .unwrap_or(0)
                        .wrapping_add(i32::try_from(base).unwrap_or(0)),
                ),
                _ => patched.wrapping_add(base),
            };
            patch_index += 1;
            if patch_index < state.patch_buf.len() {
                let (next_gap, next_patch) = advance_orc_patch_cursor(
                    &state.patch_buf,
                    &mut patch_index,
                    patch_bit_width,
                    patch_mask,
                )?;
                actual_gap = next_gap.saturating_add(u64::try_from(idx).unwrap_or(u64::MAX));
                current_patch = next_patch;
            } else {
                actual_gap = u64::MAX;
            }
            sum
        } else {
            val_n
                .checked_add(base)
                .and_then(|v| fit_signed_n(v, cfg.target_bit_width))
                .ok_or_else(|| Error::io("ORC RLE v2 patched base overflow"))?
        };
        state.emit(cfg.max_value_count, final_val, on_value)?;
    }
    Ok(())
}

fn decode_orc_rle_v2_delta(
    bytes: &[u8],
    header: u8,
    cfg: OrcRleConfig,
    state: &mut OrcRleDecodeState,
    on_value: &mut impl FnMut(i64) -> Result<()>,
) -> Result<()> {
    let enc_width = (header >> 1) & 0x1f;
    let delta_bit_width = if enc_width == 0 {
        0
    } else {
        rle_v2_decode_bit_width(enc_width)
    };
    let second = *bytes
        .get(state.pos)
        .ok_or_else(|| Error::io("Truncated ORC RLE v2 delta header"))?;
    state.pos += 1;
    let run_len = ((usize::from(header & 0x01) << 8) | usize::from(second)) + 1;
    if delta_bit_width != 0 && run_len < 2 {
        return Err(Error::io(
            "Invalid ORC RLE v2 delta: varying delta run length must be >= 2",
        ));
    }
    let raw_base = read_orc_rle_varint(bytes, &mut state.pos, cfg.target_bit_width)?;
    let base = decode_rle_value(raw_base, cfg.is_signed, cfg.target_bit_width);
    let raw_delta = read_orc_rle_varint(bytes, &mut state.pos, 64)?;
    let delta_base = zigzag_decode_u64(raw_delta);
    if delta_base == i64::MIN {
        return Err(Error::io(
            "Invalid ORC RLE v2 delta: delta_base is i64::MIN",
        ));
    }
    // Match `orc-rust`'s `delta_base.is_positive()` sign selection (0 uses subtraction).
    let is_positive = delta_base > 0;
    let delta_abs = delta_base.abs();
    let apply_delta = |acc: i64, step: i64| -> Result<i64> {
        let next = if is_positive {
            acc.checked_add(step)
        } else {
            acc.checked_sub(step)
        };
        next.and_then(|v| fit_signed_n(v, cfg.target_bit_width))
            .ok_or_else(|| Error::io("ORC RLE v2 delta overflow"))
    };

    state.emit(cfg.max_value_count, base, on_value)?;
    if delta_bit_width == 0 {
        let mut current = base;
        for _ in 1..run_len {
            current = apply_delta(current, delta_abs)?;
            state.emit(cfg.max_value_count, current, on_value)?;
        }
    } else {
        let mut current = apply_delta(base, delta_abs)?;
        state.emit(cfg.max_value_count, current, on_value)?;
        read_bitpacked_ints(
            bytes,
            &mut state.pos,
            run_len - 2,
            delta_bit_width,
            &mut state.packed_buf,
        )?;
        let delta_len = state.packed_buf.len();
        for idx in 0..delta_len {
            let step = state
                .packed_buf
                .get(idx)
                .copied()
                .unwrap_or(0)
                .cast_signed();
            current = apply_delta(current, step)?;
            state.emit(cfg.max_value_count, current, on_value)?;
        }
    }
    Ok(())
}

fn decode_orc_rle_stream(
    bytes: &[u8],
    cfg: OrcRleConfig,
    mut on_value: impl FnMut(i64) -> Result<()>,
) -> Result<u64> {
    let mut state = OrcRleDecodeState::default();
    if !cfg.is_v2 {
        decode_orc_rle_v1_stream(bytes, cfg, &mut state, &mut on_value)?;
        return Ok(state.count);
    }

    while let Some(&header) = bytes.get(state.pos) {
        state.pos += 1;
        match header & 0b_1100_0000 {
            // Short Repeat (00)
            0b_0000_0000 => {
                let byte_width = usize::from((header >> 3) & 0x07) + 1;
                if byte_width.saturating_mul(8) > cfg.target_bit_width {
                    return Err(Error::io(
                        "Invalid ORC RLE v2 short repeat: byte width exceeds integer type size",
                    ));
                }
                let repeat_count = usize::from(header & 0x07) + 3;
                let slice = bytes
                    .get(state.pos..state.pos.saturating_add(byte_width))
                    .ok_or_else(|| Error::io("Truncated ORC RLE v2 short repeat value"))?;
                state.pos += byte_width;
                let mut raw = 0u64;
                for &b in slice {
                    raw = (raw << 8) | u64::from(b);
                }
                let val = decode_rle_value(raw, cfg.is_signed, cfg.target_bit_width);
                for _ in 0..repeat_count {
                    state.emit(cfg.max_value_count, val, &mut on_value)?;
                }
            }
            // Direct (01)
            0b_0100_0000 => {
                let bit_width = rle_v2_decode_bit_width((header >> 1) & 0x1f);
                if bit_width > cfg.target_bit_width {
                    return Err(Error::io(
                        "Invalid ORC RLE v2 direct: bit width exceeds integer type size",
                    ));
                }
                let second = *bytes
                    .get(state.pos)
                    .ok_or_else(|| Error::io("Truncated ORC RLE v2 direct header"))?;
                state.pos += 1;
                let run_len = ((usize::from(header & 0x01) << 8) | usize::from(second)) + 1;
                read_bitpacked_ints(
                    bytes,
                    &mut state.pos,
                    run_len,
                    bit_width,
                    &mut state.packed_buf,
                )?;
                let len = state.packed_buf.len();
                for idx in 0..len {
                    let raw = state.packed_buf.get(idx).copied().unwrap_or(0);
                    let val = decode_rle_value(raw, cfg.is_signed, cfg.target_bit_width);
                    state.emit(cfg.max_value_count, val, &mut on_value)?;
                }
            }
            // Patched Base (10)
            0b_1000_0000 => {
                decode_orc_rle_v2_patched_base(bytes, header, cfg, &mut state, &mut on_value)?;
            }
            // Delta (11)
            _ => {
                decode_orc_rle_v2_delta(bytes, header, cfg, &mut state, &mut on_value)?;
            }
        }
    }
    Ok(state.count)
}

fn validate_orc_rle_lengths(
    bytes: &[u8],
    is_v2: bool,
    max_total_length: u64,
    max_value_count: u64,
    collect_limit: usize,
) -> Result<(u64, Vec<u64>)> {
    let mut total_len = 0u64;
    let mut collected = Vec::with_capacity(collect_limit.min(65_536));
    let cfg = OrcRleConfig {
        is_v2,
        is_signed: false,
        target_bit_width: 64,
        max_value_count,
    };
    let _ = decode_orc_rle_stream(bytes, cfg, |val_i64| {
        if val_i64 < 0 {
            return Err(Error::io(format!(
                "Invalid negative ORC RLE length ({val_i64})"
            )));
        }
        let val_u64 = val_i64.cast_unsigned();
        total_len = total_len.saturating_add(val_u64);
        if total_len > max_total_length {
            return Err(Error::io(format!(
                "ORC RLE decoded total length ({total_len}) exceeds maximum allowed limit of {max_total_length}"
            )));
        }
        if collected.len() < collect_limit {
            collected.push(val_u64);
        }
        Ok(())
    })?;
    Ok((total_len, collected))
}

struct OrcStreamValidator<'a> {
    compression_kind: u64,
    block_size: u64,
    max_bytes: u64,
    remaining_budget: &'a mut u64,
    remaining_materialized_budget: &'a mut u64,
    block_buf: &'a mut Vec<u8>,
    sink: &'a mut [u8; 8192],
}

impl OrcStreamValidator<'_> {
    fn zstd_limits(&self, max_alloc_bytes: u64) -> ZstdBlockLimits {
        ZstdBlockLimits {
            max_window_bytes: self
                .block_size
                .max(MAX_ZSTD_WINDOW_BYTES)
                .min(self.max_bytes),
            max_alloc_bytes,
        }
    }
}

fn validate_orc_compressed_stream_block(
    file: &mut File,
    block_len: u64,
    validator: &mut OrcStreamValidator<'_>,
) -> Result<u64> {
    // `orc-rust`'s `Stripe::new` buffers all raw compressed stream bytes of every projected
    // column in `StreamMap` in RAM simultaneously, so every chunk must charge at least its raw
    // compressed wire size (`block_len + 3`) before allocating `validator.block_buf`.
    let raw_chunk_len = block_len.saturating_add(3);
    if raw_chunk_len > *validator.remaining_budget {
        return Err(Error::io(
            "ORC stripe compressed block exceeds maximum allowed memory budget",
        ));
    }
    // `orc-rust` allocates and zero-fills `vec![0u8; block_size]` on every compressed LZ4
    // chunk via `lz4_flex::block::decompress`, so charge `block_size` against the budget.
    if validator.compression_kind == 4 && validator.block_size > *validator.remaining_budget {
        return Err(Error::io(
            "ORC stripe LZ4 decompression allocation exceeds maximum allowed memory budget",
        ));
    }
    let block_len_usize = usize::try_from(block_len)
        .map_err(|_err| Error::io("Oversized ORC compressed block length"))?;
    if block_len > MAX_ORC_BLOCK_SIZE.saturating_mul(2) {
        return Err(Error::io(
            "ORC stripe compressed block exceeds allowed raw size limit",
        ));
    }
    validator.block_buf.resize(block_len_usize, 0);
    file.read_exact(validator.block_buf)?;
    let block_cap = validator.block_size.min(*validator.remaining_budget);
    let zstd_limits = validator.zstd_limits(*validator.remaining_budget);
    let (uncompressed, zstd_alloc) = validate_compressed_block_size(
        validator.block_buf,
        validator.compression_kind,
        block_cap,
        zstd_limits,
        validator.sink,
        "stripe stream",
    )?;
    if uncompressed == 0 {
        return Err(Error::io(
            "Invalid zero-length decompressed ORC compression block in stripe stream",
        ));
    }
    let decomp_charge = match validator.compression_kind {
        4 => validator.block_size,
        5 => zstd_alloc.max(uncompressed),
        _ => uncompressed,
    };
    let work_charge = raw_chunk_len.max(decomp_charge);
    if uncompressed > validator.block_size || work_charge > *validator.remaining_budget {
        return Err(Error::io(
            "ORC stripe decompressed stream exceeds maximum allowed memory budget",
        ));
    }
    *validator.remaining_budget = validator.remaining_budget.saturating_sub(work_charge);
    Ok(uncompressed)
}

fn validate_orc_stream_from_file(
    file: &mut File,
    stream_offset: u64,
    stream_length: u64,
    validator: &mut OrcStreamValidator<'_>,
) -> Result<u64> {
    if stream_length == 0 {
        return Ok(0);
    }
    if validator.compression_kind == 0 {
        if stream_length > *validator.remaining_budget {
            return Err(Error::io(
                "ORC stripe uncompressed stream exceeds maximum allowed memory budget",
            ));
        }
        *validator.remaining_budget = validator.remaining_budget.saturating_sub(stream_length);
        return Ok(stream_length);
    }
    if stream_length > *validator.remaining_budget {
        return Err(Error::io(
            "ORC stripe compressed stream exceeds maximum allowed memory budget",
        ));
    }

    file.seek(SeekFrom::Start(stream_offset))?;
    let mut consumed = 0u64;
    let mut total_uncompressed = 0u64;
    while consumed < stream_length {
        if stream_length - consumed < 3 {
            return Err(Error::io(
                "Truncated ORC 3-byte compression header in stripe stream",
            ));
        }
        let mut hdr = [0u8; 3];
        file.read_exact(&mut hdr)?;
        consumed += 3;
        let packed = u32::from(hdr[0]) | (u32::from(hdr[1]) << 8) | (u32::from(hdr[2]) << 16);
        let is_original = (packed & 1) == 1;
        let block_len = u64::from(packed >> 1);
        if block_len > stream_length - consumed {
            return Err(Error::io(
                "Truncated ORC compressed block extending past stripe stream boundary",
            ));
        }
        if is_original {
            if block_len == 0 {
                return Err(Error::io(
                    "Invalid zero-length uncompressed ORC compression block in stripe stream",
                ));
            }
            let raw_chunk_len = block_len.saturating_add(3);
            if block_len > validator.block_size || raw_chunk_len > *validator.remaining_budget {
                return Err(Error::io(
                    "ORC stripe uncompressed block exceeds allowed size budget",
                ));
            }
            file.seek(SeekFrom::Current(
                i64::try_from(block_len)
                    .map_err(|_err| Error::io("ORC block seek offset overflow"))?,
            ))?;
            consumed += block_len;
            total_uncompressed = total_uncompressed.saturating_add(block_len);
            *validator.remaining_budget = validator.remaining_budget.saturating_sub(raw_chunk_len);
        } else {
            let uncompressed = validate_orc_compressed_stream_block(file, block_len, validator)?;
            consumed += block_len;
            total_uncompressed = total_uncompressed.saturating_add(uncompressed);
        }
    }
    Ok(total_uncompressed)
}

#[derive(Clone, Copy, Debug)]
struct StripeStreamSpan {
    offset: u64,
    raw_len: u64,
    uncomp_len: u64,
}

fn read_orc_stream_decompressed(
    file: &mut File,
    span: StripeStreamSpan,
    validator: &mut OrcStreamValidator<'_>,
    section_name: &str,
) -> Result<Vec<u8>> {
    if span.raw_len == 0 {
        return Ok(Vec::new());
    }
    let max_out = usize::try_from(span.uncomp_len)
        .map_err(|_err| Error::io(format!("ORC {section_name} uncompressed size overflow")))?;
    if validator.compression_kind == 0 {
        let raw_len = usize::try_from(span.raw_len)
            .map_err(|_err| Error::io(format!("ORC {section_name} length overflow")))?;
        if raw_len > max_out {
            return Err(Error::io(format!(
                "ORC {section_name} exceeds validated uncompressed budget"
            )));
        }
        file.seek(SeekFrom::Start(span.offset))?;
        let mut out = vec![0u8; raw_len];
        file.read_exact(&mut out)?;
        return Ok(out);
    }

    file.seek(SeekFrom::Start(span.offset))?;
    let mut consumed = 0u64;
    let mut out = Vec::with_capacity(max_out.min(65_536));
    let block_limit = usize::try_from(validator.block_size).unwrap_or(usize::MAX);
    while consumed < span.raw_len {
        if span.raw_len - consumed < 3 {
            return Err(Error::io(format!(
                "Truncated ORC compression header in {section_name}"
            )));
        }
        let mut hdr = [0u8; 3];
        file.read_exact(&mut hdr)?;
        consumed += 3;
        let packed = u32::from(hdr[0]) | (u32::from(hdr[1]) << 8) | (u32::from(hdr[2]) << 16);
        let is_original = (packed & 1) == 1;
        let block_len = u64::from(packed >> 1);
        if block_len > span.raw_len - consumed {
            return Err(Error::io(format!(
                "Truncated ORC compression block in {section_name}"
            )));
        }
        if block_len > MAX_ORC_BLOCK_SIZE.saturating_mul(2) {
            return Err(Error::io(format!(
                "ORC {section_name} compressed block exceeds allowed raw size limit"
            )));
        }
        let block_len_usize = usize::try_from(block_len)
            .map_err(|_err| Error::io(format!("Invalid ORC block length in {section_name}")))?;
        validator.block_buf.resize(block_len_usize, 0);
        file.read_exact(validator.block_buf)?;
        consumed += block_len;

        let remaining = max_out.saturating_sub(out.len());
        let block_cap = remaining.min(block_limit);
        let produced = if is_original {
            if validator.block_buf.is_empty() {
                return Err(Error::io(format!(
                    "Invalid zero-length uncompressed ORC compression block in {section_name}"
                )));
            }
            if validator.block_buf.len() > block_cap {
                return Err(Error::io(format!(
                    "ORC {section_name} uncompressed block exceeds validated size budget"
                )));
            }
            out.extend_from_slice(validator.block_buf);
            u64::try_from(validator.block_buf.len()).unwrap_or(u64::MAX)
        } else {
            let zstd_limits = validator.zstd_limits(validator.max_bytes);
            let (produced, _) = decompress_orc_block(
                validator.block_buf,
                validator.compression_kind,
                block_cap,
                zstd_limits,
                &mut out,
                section_name,
            )?;
            produced
        };
        if produced == 0 {
            return Err(Error::io(format!(
                "Invalid zero-length decompressed ORC compression block in {section_name}"
            )));
        }
        if produced > validator.block_size {
            return Err(Error::io(format!(
                "ORC {section_name} decompressed block ({produced} bytes) exceeds declared block size ({} bytes)",
                validator.block_size
            )));
        }
    }
    Ok(out)
}

fn count_reader_bounded<R: Read>(
    reader: &mut R,
    max_bytes: u64,
    sink: &mut [u8; 8192],
    section_name: &str,
) -> Result<u64> {
    let mut total = 0u64;
    loop {
        let n = reader.read(sink).map_err(|error| {
            Error::io(format!("Failed decompressing ORC {section_name}: {error}"))
        })?;
        if n == 0 {
            return Ok(total);
        }
        total = total.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
        if total > max_bytes {
            return Err(Error::io(format!(
                "ORC {section_name} decompressed block exceeds maximum allowed size of {max_bytes} bytes"
            )));
        }
    }
}

fn read_decompressed_orc_tail_section(
    file: &mut File,
    offset: u64,
    length: u64,
    ps: ParsedOrcPostScript,
    block_size: u64,
    remaining_tail_budget: &mut u64,
    section_name: &str,
) -> Result<Vec<u8>> {
    if length > *remaining_tail_budget {
        return Err(Error::io(format!(
            "ORC {section_name} size ({length} bytes) exceeds maximum allowed budget of {} bytes",
            *remaining_tail_budget
        )));
    }
    let len_usize = usize::try_from(length)
        .map_err(|_err| Error::io(format!("ORC {section_name} size overflow")))?;
    file.seek(SeekFrom::Start(offset))?;
    let mut raw = vec![0u8; len_usize];
    file.read_exact(&mut raw)?;
    let (decompressed, charged_work) = decompress_orc_compressed_slice(
        &raw,
        ps.compression_kind,
        block_size,
        *remaining_tail_budget,
        section_name,
    )?;
    *remaining_tail_budget = remaining_tail_budget.saturating_sub(charged_work);
    Ok(decompressed)
}

/// Validates ORC file header, PostScript, tail offsets, and compressed tail blocks before passing
/// the file to `orc-rust` so malformed files fail with `Error::io` instead of exhausting memory or
/// panicking.
fn prevalidate_orc_file(
    file: &mut File,
    max_bytes: usize,
) -> Result<(u64, u64, ParsedOrcPostScript, Vec<ParsedOrcType>)> {
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Error::io("Refusing to read non-regular ORC file"));
    }
    let file_len = meta.len();
    if file_len < 4 {
        return Err(Error::io("Invalid ORC file: file is too small"));
    }
    let mut magic = [0u8; 3];
    file.read_exact(&mut magic)?;
    if &magic != ORC_MAGIC {
        return Err(Error::io("Invalid ORC file: missing leading 'ORC' magic"));
    }
    file.seek(SeekFrom::End(-1))?;
    let mut ps_len_byte = [0u8; 1];
    file.read_exact(&mut ps_len_byte)?;
    let ps_len = u64::from(ps_len_byte[0]);
    if ps_len == 0 || ps_len.saturating_add(1) > file_len {
        return Err(Error::io("Invalid ORC file: invalid PostScript length"));
    }

    let ps_offset = file_len - 1 - ps_len;
    file.seek(SeekFrom::Start(ps_offset))?;
    let mut ps_buf = vec![0u8; usize::from(ps_len_byte[0])];
    file.read_exact(&mut ps_buf)?;
    let ps = parse_orc_postscript(&ps_buf)?;

    let footer_length = ps
        .footer_length
        .ok_or_else(|| Error::io("Invalid ORC PostScript: missing footer_length"))?;
    if footer_length > MAX_ORC_TAIL_SECTION_BYTES || ps.metadata_length > MAX_ORC_TAIL_SECTION_BYTES
    {
        return Err(Error::io(format!(
            "ORC tail section exceeds maximum allowed size of {MAX_ORC_TAIL_SECTION_BYTES} bytes"
        )));
    }
    let total_tail = 1u64
        .checked_add(ps_len)
        .and_then(|s| s.checked_add(footer_length))
        .and_then(|s| s.checked_add(ps.metadata_length))
        .ok_or_else(|| Error::io("ORC tail length overflow"))?;
    if total_tail > file_len {
        return Err(Error::io(
            "Invalid ORC file: footer and metadata lengths exceed file size",
        ));
    }

    let block_size = ps.compression_block_size.unwrap_or(DEFAULT_ORC_BLOCK_SIZE);
    if ps.compression_kind != 0 && (block_size == 0 || block_size > MAX_ORC_BLOCK_SIZE) {
        return Err(Error::io(format!(
            "ORC compression block size ({block_size} bytes) is out of allowed bounds"
        )));
    }

    let max_budget_u64 = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX)
        .min(MAX_ORC_TAIL_SECTION_BYTES);
    let mut remaining_tail_budget = max_budget_u64;
    let footer_offset = ps_offset - footer_length;
    let decompressed_footer = read_decompressed_orc_tail_section(
        file,
        footer_offset,
        footer_length,
        ps,
        block_size,
        &mut remaining_tail_budget,
        "footer",
    )?;
    let (orc_types, stripes_count) =
        parse_and_validate_orc_footer_types(&decompressed_footer, max_budget_u64)?;

    let (total_col_stats, decompressed_meta_len) = if ps.metadata_length > 0 {
        let meta_offset = footer_offset - ps.metadata_length;
        let decompressed_meta = read_decompressed_orc_tail_section(
            file,
            meta_offset,
            ps.metadata_length,
            ps,
            block_size,
            &mut remaining_tail_budget,
            "metadata",
        )?;
        let col_stats = validate_orc_metadata(&decompressed_meta, orc_types.len(), max_budget_u64)?;
        (
            col_stats,
            u64::try_from(decompressed_meta.len()).unwrap_or(u64::MAX),
        )
    } else {
        (0u64, 0u64)
    };

    check_orc_stripe_clone_work(stripes_count, total_col_stats)?;
    let max_bytes_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let stripes_u64 = u64::try_from(stripes_count).unwrap_or(u64::MAX);
    if stripes_u64.saturating_mul(decompressed_meta_len) > max_bytes_u64 {
        return Err(Error::io(format!(
            "ORC stripe metadata clone bytes exceed maximum allowed memory budget of {max_bytes_u64} bytes"
        )));
    }

    file.seek(SeekFrom::Start(0))?;
    let tail_start = file_len.saturating_sub(total_tail);
    Ok((file_len, tail_start, ps, orc_types))
}

const fn orc_node_own_min_bytes(node: &ParsedOrcType, is_root: bool) -> u64 {
    match node.kind {
        // BOOLEAN (0), BYTE (1), UNION (13): 1 byte/elem (sparse union allocates 1-byte type_ids).
        0 | 1 | 13 => 1,
        // SHORT (2)
        2 => 2,
        // INT (3), FLOAT (5), DATE (15)
        3 | 5 | 15 => 4,
        // TIMESTAMP (9), DECIMAL (14), TIMESTAMP_INSTANT (18)
        9 | 14 | 18 => 16,
        // STRUCT (12): root struct is decoded directly into top-level DataFrame columns, whereas
        // nested structs allocate a 1-byte/elem present buffer plus repeated JSON field-name bytes
        // per element when serialized via `nested_array_to_json_series`.
        12 => {
            if is_root {
                0
            } else {
                1u64.saturating_add(node.field_names_total_bytes)
            }
        }
        // LONG (4), DOUBLE (6), STRING (7), BINARY (8), LIST (10), MAP (11), VARCHAR (16), CHAR (17)
        _ => 8,
    }
}

/// Computes each ORC schema node's minimum materialized bytes per element (bottom-up over the
/// validated pre-order schema tree). `STRUCT` and `UNION` sum all children because `orc-rust`
/// allocates every child/variant array at the parent's full batch length (even when all-null).
/// `LIST` and `MAP` report only their own per-container overhead because their children's element
/// counts are determined by their `LENGTH` streams during stripe validation.
fn compute_orc_subtree_min_bytes(orc_types: &[ParsedOrcType]) -> Vec<u64> {
    let mut subtree_bytes = vec![0u64; orc_types.len()];
    for idx in (0..orc_types.len()).rev() {
        let Some(node) = orc_types.get(idx) else {
            continue;
        };
        let own = orc_node_own_min_bytes(node, idx == 0);
        let total = match node.kind {
            12 | 13 => node.subtypes.iter().fold(own, |acc, &child| {
                acc.saturating_add(subtree_bytes.get(child).copied().unwrap_or(0))
            }),
            _ => own,
        };
        if let Some(slot) = subtree_bytes.get_mut(idx) {
            *slot = total;
        }
    }
    subtree_bytes
}

struct OrcStripeSchemaCtx<'a> {
    orc_types: &'a [ParsedOrcType],
    subtree_bytes: &'a [u64],
    parsed_footer: &'a ParsedOrcStripeFooter,
    streams_by_key: &'a HashMap<(u32, u64), StripeStreamSpan>,
    stripe_rows: u64,
    max_bytes_u64: u64,
}

#[derive(Clone, Copy)]
struct OrcColumnStreamMeta {
    col_idx: usize,
    col_kind: u64,
    is_v2: bool,
    is_dict: bool,
    max_rows_u64: u64,
    max_bytes_u64: u64,
}

fn validate_orc_column_secondary_stream(
    file: &mut File,
    meta: OrcColumnStreamMeta,
    sec_span: StripeStreamSpan,
    validator: &mut OrcStreamValidator<'_>,
) -> Result<()> {
    if meta.col_kind == 14 {
        let decoded_bytes =
            read_orc_stream_decompressed(file, sec_span, validator, "DECIMAL SECONDARY stream")?;
        let cfg = OrcRleConfig {
            is_v2: meta.is_v2,
            is_signed: true,
            target_bit_width: 32,
            max_value_count: meta.max_rows_u64,
        };
        let _ = decode_orc_rle_stream(&decoded_bytes, cfg, |scale| {
            if !(0..=38).contains(&scale) {
                return Err(Error::io(format!(
                    "Invalid ORC DECIMAL scale ({scale}) in column {} SECONDARY stream",
                    meta.col_idx
                )));
            }
            Ok(())
        })?;
    } else if meta.is_v2 && matches!(meta.col_kind, 9 | 18) {
        let decoded_bytes =
            read_orc_stream_decompressed(file, sec_span, validator, "TIMESTAMP SECONDARY stream")?;
        let cfg = OrcRleConfig {
            is_v2: true,
            is_signed: false,
            target_bit_width: 64,
            max_value_count: meta.max_rows_u64,
        };
        let _ = decode_orc_rle_stream(&decoded_bytes, cfg, |_| Ok(()))?;
    }
    Ok(())
}

fn validate_orc_column_data_stream(
    file: &mut File,
    meta: OrcColumnStreamMeta,
    data_span: StripeStreamSpan,
    dict_entry_lens: &[u64],
    validator: &mut OrcStreamValidator<'_>,
) -> Result<()> {
    let is_string_kind = matches!(meta.col_kind, 7 | 16 | 17);
    if is_string_kind && meta.is_dict {
        let decoded_bytes =
            read_orc_stream_decompressed(file, data_span, validator, "dictionary DATA stream")?;
        let cfg = OrcRleConfig {
            is_v2: meta.is_v2,
            is_signed: false,
            target_bit_width: 64,
            max_value_count: meta.max_rows_u64,
        };
        let _ = decode_orc_rle_stream(&decoded_bytes, cfg, |idx_i64| {
            let idx_usize = usize::try_from(idx_i64).map_err(|_err| {
                Error::io(format!(
                    "Invalid negative ORC dictionary index ({idx_i64}) in column {}",
                    meta.col_idx
                ))
            })?;
            let &entry_len = dict_entry_lens.get(idx_usize).ok_or_else(|| {
                Error::io(format!(
                    "ORC column {} dictionary index ({idx_usize}) exceeds dictionary length ({})",
                    meta.col_idx,
                    dict_entry_lens.len()
                ))
            })?;
            if entry_len > *validator.remaining_materialized_budget {
                return Err(Error::io(format!(
                    "ORC column {} materialized dictionary strings exceed maximum allowed memory budget of {} bytes",
                    meta.col_idx, meta.max_bytes_u64
                )));
            }
            *validator.remaining_materialized_budget -= entry_len;
            Ok(())
        })?;
    } else if meta.is_v2 {
        // Validate RLE v2 signed integer DATA streams against upstream RLE v2 decoder panics.
        let target_bit_width = match meta.col_kind {
            2 => Some(16),
            3 | 15 => Some(32),
            4 | 9 | 18 => Some(64),
            _ => None,
        };
        if let Some(bit_width) = target_bit_width {
            let decoded_bytes =
                read_orc_stream_decompressed(file, data_span, validator, "DATA stream")?;
            let cfg = OrcRleConfig {
                is_v2: true,
                is_signed: true,
                target_bit_width: bit_width,
                max_value_count: meta.max_rows_u64,
            };
            let _ = decode_orc_rle_stream(&decoded_bytes, cfg, |_| Ok(()))?;
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "propagates schema element counts and validates LENGTH, DATA, and SECONDARY streams per column"
)]
fn validate_orc_stripe_column_streams(
    file: &mut File,
    ctx: &OrcStripeSchemaCtx<'_>,
    validator: &mut OrcStreamValidator<'_>,
) -> Result<()> {
    let max_rows_u64 = u64::try_from(MAX_ORC_ROWS).unwrap_or(u64::MAX);
    let i32_max_u64 = u64::try_from(i32::MAX).unwrap_or(u64::MAX);
    let orc_types = ctx.orc_types;
    let max_bytes_u64 = ctx.max_bytes_u64;

    // Fast-fail if top-level fixed-width columns in this stripe already exceed the materialized
    // memory budget (even when all values are null via PRESENT streams).
    let root_subtree_bytes = ctx.subtree_bytes.first().copied().unwrap_or(0);
    let root_min_materialized = ctx.stripe_rows.saturating_mul(root_subtree_bytes);
    if root_min_materialized > *validator.remaining_materialized_budget {
        return Err(Error::io(format!(
            "ORC stripe materialized array allocation ({root_min_materialized} bytes) exceeds maximum allowed memory budget of {max_bytes_u64} bytes"
        )));
    }

    let mut node_elements = vec![0u64; orc_types.len()];
    if let Some(root_slot) = node_elements.first_mut() {
        *root_slot = ctx.stripe_rows;
    }

    for (col_idx, col_type) in orc_types.iter().enumerate() {
        let elem_count = node_elements.get(col_idx).copied().unwrap_or(0);
        let own_materialized =
            elem_count.saturating_mul(orc_node_own_min_bytes(col_type, col_idx == 0));
        if own_materialized > *validator.remaining_materialized_budget {
            return Err(Error::io(format!(
                "ORC column {col_idx} materialized array allocation ({own_materialized} bytes) exceeds maximum allowed memory budget of {max_bytes_u64} bytes"
            )));
        }
        *validator.remaining_materialized_budget -= own_materialized;

        if matches!(col_type.kind, 12 | 13) {
            for &child in &col_type.subtypes {
                if let Some(slot) = node_elements.get_mut(child) {
                    *slot = elem_count;
                }
            }
        }

        let Ok(col_id) = u32::try_from(col_idx) else {
            continue;
        };
        let enc = ctx
            .parsed_footer
            .columns
            .get(col_idx)
            .copied()
            .unwrap_or_default();
        let is_v2 = matches!(enc.kind, 2 | 3);
        let is_dict = matches!(enc.kind, 1 | 3);
        let is_string_kind = matches!(col_type.kind, 7 | 16 | 17);

        let dict_entry_lens = if let Some(&len_span) = ctx.streams_by_key.get(&(col_id, 2)) {
            let decoded_bytes =
                read_orc_stream_decompressed(file, len_span, validator, "LENGTH stream")?;
            let child_subtree_bytes = if matches!(col_type.kind, 10 | 11) {
                col_type.subtypes.iter().fold(0u64, |acc, &child| {
                    acc.saturating_add(ctx.subtree_bytes.get(child).copied().unwrap_or(0))
                })
            } else {
                0
            };
            let cap = match col_type.kind {
                // LIST (10) / MAP (11): total length is number of child elements fetched at once,
                // each allocating at least `child_subtree_bytes` even when PRESENT is all-null.
                10 | 11 => {
                    let per_elem = child_subtree_bytes.max(1);
                    max_rows_u64.min(*validator.remaining_materialized_budget / per_elem)
                }
                // STRING (7), BINARY (8), VARCHAR (16), CHAR (17): total length is byte count.
                // `orc-rust` reads `Kind::Data` (1) for `BINARY` even if encoding is dictionary.
                7 | 8 | 16 | 17 => {
                    let backing_kind = if is_string_kind && is_dict { 3 } else { 1 };
                    let backing_bytes = ctx
                        .streams_by_key
                        .get(&(col_id, backing_kind))
                        .map_or(0, |s| s.uncomp_len);
                    max_bytes_u64.min(i32_max_u64).min(backing_bytes)
                }
                _ => max_bytes_u64.min(i32_max_u64),
            };
            let collect_limit = if is_string_kind && is_dict {
                usize::try_from(enc.dictionary_size).unwrap_or(0)
            } else {
                0
            };
            let (total_len, collected) =
                validate_orc_rle_lengths(&decoded_bytes, is_v2, cap, max_rows_u64, collect_limit)?;
            if matches!(col_type.kind, 10 | 11) {
                let child_elems = if elem_count == 0 { 0 } else { total_len };
                let child_materialized = child_elems.saturating_mul(child_subtree_bytes);
                if child_materialized > *validator.remaining_materialized_budget {
                    return Err(Error::io(format!(
                        "ORC column {col_idx} nested collection materialization ({child_materialized} bytes) exceeds maximum allowed memory budget of {max_bytes_u64} bytes"
                    )));
                }
                for &child in &col_type.subtypes {
                    if let Some(slot) = node_elements.get_mut(child) {
                        *slot = child_elems;
                    }
                }
            }
            collected
        } else {
            Vec::new()
        };

        let col_meta = OrcColumnStreamMeta {
            col_idx,
            col_kind: col_type.kind,
            is_v2,
            is_dict,
            max_rows_u64,
            max_bytes_u64,
        };

        if let Some(&data_span) = ctx.streams_by_key.get(&(col_id, 1)) {
            validate_orc_column_data_stream(
                file,
                col_meta,
                data_span,
                &dict_entry_lens,
                validator,
            )?;
        }

        if let Some(&sec_span) = ctx.streams_by_key.get(&(col_id, 5)) {
            validate_orc_column_secondary_stream(file, col_meta, sec_span, validator)?;
        }
    }

    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "validates stripe footer budget, dictionary allocations, timezone, and all column streams"
)]
fn validate_single_orc_stripe(
    file: &mut File,
    stripe: &orc_rust::stripe::StripeMetadata,
    orc_types: &[ParsedOrcType],
    subtree_bytes: &[u64],
    max_bytes_u64: u64,
    validator: &mut OrcStreamValidator<'_>,
) -> Result<()> {
    let body_len = stripe
        .index_length()
        .checked_add(stripe.data_length())
        .ok_or_else(|| Error::io("ORC stripe body length overflow"))?;
    let footer_offset = stripe
        .offset()
        .checked_add(body_len)
        .ok_or_else(|| Error::io("ORC stripe footer offset overflow"))?;
    let footer_budget = (*validator.remaining_budget).min(MAX_ORC_TAIL_SECTION_BYTES);
    if stripe.footer_length() > footer_budget {
        return Err(Error::io(format!(
            "ORC stripe footer size ({} bytes) exceeds maximum allowed budget of {footer_budget} bytes",
            stripe.footer_length()
        )));
    }
    let footer_len_usize = usize::try_from(stripe.footer_length())
        .map_err(|_err| Error::io("ORC stripe footer length overflow"))?;
    file.seek(SeekFrom::Start(footer_offset))?;
    let mut raw_footer = vec![0u8; footer_len_usize];
    file.read_exact(&mut raw_footer)?;

    let (footer_bytes, footer_work) = decompress_orc_compressed_slice(
        &raw_footer,
        validator.compression_kind,
        validator.block_size,
        footer_budget,
        "stripe footer",
    )?;
    *validator.remaining_budget = validator.remaining_budget.saturating_sub(footer_work);

    let parsed_footer = parse_orc_stripe_footer(&footer_bytes)?;
    if parsed_footer.columns.len() < orc_types.len() {
        return Err(Error::io(
            "Invalid ORC stripe footer: fewer ColumnEncoding entries than schema columns",
        ));
    }
    let max_rows_u64 = u64::try_from(MAX_ORC_ROWS).unwrap_or(u64::MAX);
    let mut stripe_dict_bytes = 0u64;
    for (col_idx, enc) in parsed_footer.columns.iter().enumerate() {
        // DICTIONARY (1) or DICTIONARY_V2 (3): `orc-rust` allocates `vec![0i64; dictionary_size]`
        // and dictionary buffers (~16 bytes/entry) simultaneously across all dictionary columns
        // in `NaiveStripeDecoder`.
        if matches!(enc.kind, 1 | 3) {
            let dict_size = u64::from(enc.dictionary_size);
            let dict_bytes = dict_size.saturating_mul(16);
            stripe_dict_bytes = stripe_dict_bytes.saturating_add(dict_bytes);
            if dict_size > max_rows_u64
                || dict_bytes > *validator.remaining_budget
                || stripe_dict_bytes > max_bytes_u64
                || dict_bytes > *validator.remaining_materialized_budget
            {
                return Err(Error::io(format!(
                    "ORC column {col_idx} dictionary_size ({dict_size}) exceeds allowed memory budget"
                )));
            }
            *validator.remaining_materialized_budget -= dict_bytes;
        }
    }

    if let Some(tz_name) = parsed_footer.writer_timezone.as_deref()
        && tz_name.parse::<chrono_tz::Tz>().is_err()
    {
        return Err(Error::io(format!(
            "Invalid ORC stripe writer_timezone '{tz_name}'"
        )));
    }

    let mut stream_cursor = stripe.offset();
    let mut total_stream_len = 0u64;
    let mut streams_by_key: HashMap<(u32, u64), StripeStreamSpan> = HashMap::new();

    for stream in &parsed_footer.streams {
        total_stream_len = total_stream_len
            .checked_add(stream.length)
            .ok_or_else(|| Error::io("ORC stripe stream length overflow"))?;
        if total_stream_len > body_len {
            return Err(Error::io(
                "Invalid ORC stripe: streams extend past stripe index+data boundary",
            ));
        }
        let uncomp_len =
            validate_orc_stream_from_file(file, stream_cursor, stream.length, validator)?;
        if streams_by_key
            .insert(
                (stream.column, stream.kind),
                StripeStreamSpan {
                    offset: stream_cursor,
                    raw_len: stream.length,
                    uncomp_len,
                },
            )
            .is_some()
        {
            return Err(Error::io(format!(
                "Invalid ORC stripe: duplicate stream entry for column {} kind {}",
                stream.column, stream.kind
            )));
        }
        stream_cursor = stream_cursor.saturating_add(stream.length);
    }

    let ctx = OrcStripeSchemaCtx {
        orc_types,
        subtree_bytes,
        parsed_footer: &parsed_footer,
        streams_by_key: &streams_by_key,
        stripe_rows: stripe.number_of_rows(),
        max_bytes_u64,
    };
    validate_orc_stripe_column_streams(file, &ctx, validator)
}

fn validate_orc_stripe_layout(
    stripes: &[orc_rust::stripe::StripeMetadata],
    tail_start: u64,
    max_rows_u64: u64,
    max_bytes_u64: u64,
) -> Result<()> {
    let mut total_stripe_rows = 0u64;
    let mut total_stripe_raw_bytes = 0u64;
    let mut consecutive_empty_stripes = 0usize;
    let mut total_empty_stripes = 0usize;
    let mut intervals: Vec<(u64, u64)> = Vec::with_capacity(stripes.len());

    for stripe in stripes {
        if stripe.number_of_rows() == 0 {
            consecutive_empty_stripes = consecutive_empty_stripes.saturating_add(1);
            if consecutive_empty_stripes > MAX_CONSECUTIVE_EMPTY_ORC_STRIPES {
                return Err(Error::io(format!(
                    "ORC file consecutive empty stripe count exceeds maximum allowed limit of {MAX_CONSECUTIVE_EMPTY_ORC_STRIPES}"
                )));
            }
            total_empty_stripes = total_empty_stripes.saturating_add(1);
            if total_empty_stripes > MAX_EMPTY_ORC_STRIPES {
                return Err(Error::io(format!(
                    "ORC file empty stripe count exceeds maximum allowed limit of {MAX_EMPTY_ORC_STRIPES}"
                )));
            }
        } else {
            consecutive_empty_stripes = 0;
        }
        let offset = stripe.offset();
        if offset < 3 {
            return Err(Error::io(
                "Invalid ORC file: stripe overlaps leading 'ORC' magic",
            ));
        }
        if stripe.footer_length() > MAX_ORC_TAIL_SECTION_BYTES {
            return Err(Error::io(format!(
                "ORC stripe footer length ({}) exceeds maximum allowed limit of {MAX_ORC_TAIL_SECTION_BYTES} bytes",
                stripe.footer_length()
            )));
        }
        let stripe_bytes = stripe
            .index_length()
            .checked_add(stripe.data_length())
            .and_then(|v| v.checked_add(stripe.footer_length()))
            .ok_or_else(|| Error::io("ORC stripe offset/length overflow"))?;
        total_stripe_raw_bytes = total_stripe_raw_bytes.saturating_add(stripe_bytes);
        if total_stripe_raw_bytes > max_bytes_u64 {
            return Err(Error::io(format!(
                "ORC file cumulative stripe size ({total_stripe_raw_bytes} bytes) exceeds maximum allowed budget of {max_bytes_u64} bytes"
            )));
        }
        let stripe_end = offset
            .checked_add(stripe_bytes)
            .ok_or_else(|| Error::io("ORC stripe offset/length overflow"))?;
        if stripe_end > tail_start {
            return Err(Error::io(
                "Invalid ORC file: stripe extends into file tail or past end of file",
            ));
        }
        intervals.push((offset, stripe_end));
        total_stripe_rows = total_stripe_rows.saturating_add(stripe.number_of_rows());
        if total_stripe_rows > max_rows_u64 {
            return Err(Error::io(format!(
                "ORC file stripe rows exceed maximum allowed limit of {MAX_ORC_ROWS}"
            )));
        }
    }

    intervals.sort_unstable_by_key(|&(start, _)| start);
    for pair in intervals.windows(2) {
        if let [(_, prev_end), (next_start, _)] = pair
            && *prev_end > *next_start
        {
            return Err(Error::io(
                "Invalid ORC file: overlapping stripe byte ranges detected",
            ));
        }
    }
    Ok(())
}

fn validate_orc_stripes(
    file: &mut File,
    meta: &orc_rust::reader::metadata::FileMetadata,
    tail_start: u64,
    ps: ParsedOrcPostScript,
    orc_types: &[ParsedOrcType],
    max_bytes: usize,
) -> Result<()> {
    let max_rows_u64 = u64::try_from(MAX_ORC_ROWS).unwrap_or(u64::MAX);
    if meta.number_of_rows() > max_rows_u64 {
        return Err(Error::io(format!(
            "ORC file row count ({}) exceeds maximum allowed limit of {MAX_ORC_ROWS}",
            meta.number_of_rows()
        )));
    }
    let stripes = meta.stripe_metadatas();
    if stripes.len() > MAX_ORC_STRIPES {
        return Err(Error::io(format!(
            "ORC file stripe count ({}) exceeds maximum allowed limit of {MAX_ORC_STRIPES}",
            stripes.len()
        )));
    }
    let total_col_stats = stripes.iter().fold(0u64, |acc, stripe| {
        acc.saturating_add(u64::try_from(stripe.column_statistics().len()).unwrap_or(u64::MAX))
    });
    check_orc_stripe_clone_work(stripes.len(), total_col_stats)?;
    let max_bytes_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    validate_orc_stripe_layout(stripes, tail_start, max_rows_u64, max_bytes_u64)?;

    let block_size = ps.compression_block_size.unwrap_or(DEFAULT_ORC_BLOCK_SIZE);
    let mut remaining_budget = max_bytes_u64;
    let mut remaining_materialized_budget = max_bytes_u64;

    let subtree_bytes = compute_orc_subtree_min_bytes(orc_types);
    let mut block_buf = Vec::new();
    let mut sink = [0u8; 8192];
    let mut validator = OrcStreamValidator {
        compression_kind: ps.compression_kind,
        block_size,
        max_bytes: max_bytes_u64,
        remaining_budget: &mut remaining_budget,
        remaining_materialized_budget: &mut remaining_materialized_budget,
        block_buf: &mut block_buf,
        sink: &mut sink,
    };
    for stripe in stripes {
        validate_single_orc_stripe(
            file,
            stripe,
            orc_types,
            &subtree_bytes,
            max_bytes_u64,
            &mut validator,
        )?;
    }
    Ok(())
}

fn read_orc(file_name: &str, max_bytes: usize) -> Result<DataFrame> {
    let mut file = open_regular_file(Path::new(file_name))?;
    let (_file_len, tail_start, ps, orc_types) = prevalidate_orc_file(&mut file, max_bytes)?;
    let mut stripe_file = file.try_clone()?;
    let builder =
        ArrowReaderBuilder::try_new(file).map_err(|error| Error::io(format!("{error:?}")))?;
    validate_orc_stripes(
        &mut stripe_file,
        builder.file_metadata(),
        tail_start,
        ps,
        &orc_types,
        max_bytes,
    )?;
    drop(stripe_file);
    let schema = builder.schema();
    let reader = builder.build();

    combine_batches(
        reader.map(|batch| batch.map_err(|error| Error::io(format!("{error:?}")))),
        schema,
        max_bytes,
    )
}

fn combine_batches(
    batches: impl IntoIterator<Item = Result<RecordBatch>>,
    schema: std::sync::Arc<ArrowSchema>,
    max_bytes: usize,
) -> Result<DataFrame> {
    let mut combined: Option<DataFrame> = None;
    let mut total_rows: usize = 0;
    let mut total_bytes: usize = 0;
    let mut remaining_json_bytes: usize = max_bytes;
    for batch_result in batches {
        let batch = batch_result?;
        total_rows = total_rows.saturating_add(batch.num_rows());
        if total_rows > MAX_ORC_ROWS {
            return Err(Error::io(format!(
                "ORC file exceeds maximum allowed row count of {MAX_ORC_ROWS}"
            )));
        }
        total_bytes = total_bytes.saturating_add(batch.get_array_memory_size());
        if total_bytes > max_bytes {
            return Err(Error::io(format!(
                "ORC file exceeds maximum allowed decompressed memory budget of {max_bytes} bytes"
            )));
        }
        let batch_df =
            record_batch_to_dataframe(&batch, schema.as_ref(), &mut remaining_json_bytes)?;
        match &mut combined {
            Some(df) => {
                df.vstack_mut_owned(batch_df).map_err(Error::io_from)?;
            }
            None => {
                combined = Some(batch_df);
            }
        }
    }

    if let Some(df) = combined {
        Ok(df)
    } else {
        let empty_batch = RecordBatch::new_empty(schema);
        record_batch_to_dataframe(
            &empty_batch,
            empty_batch.schema().as_ref(),
            &mut remaining_json_bytes,
        )
    }
}

fn primitive_to_series<T>(
    name: PlSmallStr,
    len: usize,
    iter: impl Iterator<Item = Option<T::Native>>,
) -> Series
where
    T: PolarsNumericType,
    T::Native: Copy,
{
    let mut builder = PrimitiveChunkedBuilder::<T>::new(name, len);
    for value in iter {
        builder.append_option(value);
    }
    builder.finish().into_series()
}

fn convert_signed_column(name: PlSmallStr, any_column: &dyn std::any::Any) -> Option<Series> {
    if let Some(array) = any_column.downcast_ref::<Int8Array>() {
        return Some(if array.null_count() == 0 {
            Series::new(name, array.values().as_ref())
        } else {
            primitive_to_series::<Int8Type>(name, array.len(), array.iter())
        });
    }
    if let Some(array) = any_column.downcast_ref::<Int16Array>() {
        return Some(if array.null_count() == 0 {
            Series::new(name, array.values().as_ref())
        } else {
            primitive_to_series::<Int16Type>(name, array.len(), array.iter())
        });
    }
    if let Some(array) = any_column.downcast_ref::<Int32Array>() {
        return Some(if array.null_count() == 0 {
            Series::new(name, array.values().as_ref())
        } else {
            primitive_to_series::<Int32Type>(name, array.len(), array.iter())
        });
    }
    any_column.downcast_ref::<Int64Array>().map(|array| {
        if array.null_count() == 0 {
            Series::new(name, array.values().as_ref())
        } else {
            primitive_to_series::<Int64Type>(name, array.len(), array.iter())
        }
    })
}

fn convert_unsigned_and_float_column(
    name: PlSmallStr,
    any_column: &dyn std::any::Any,
) -> Option<Series> {
    if let Some(array) = any_column.downcast_ref::<UInt8Array>() {
        let mut builder = PrimitiveChunkedBuilder::<UInt32Type>::new(name, array.len());
        for value in array {
            builder.append_option(value.map(u32::from));
        }
        return Some(builder.finish().into_series());
    }
    if let Some(array) = any_column.downcast_ref::<UInt16Array>() {
        let mut builder = PrimitiveChunkedBuilder::<UInt32Type>::new(name, array.len());
        for value in array {
            builder.append_option(value.map(u32::from));
        }
        return Some(builder.finish().into_series());
    }
    if let Some(array) = any_column.downcast_ref::<UInt32Array>() {
        return Some(if array.null_count() == 0 {
            Series::new(name, array.values().as_ref())
        } else {
            primitive_to_series::<UInt32Type>(name, array.len(), array.iter())
        });
    }
    if let Some(array) = any_column.downcast_ref::<UInt64Array>() {
        return Some(if array.null_count() == 0 {
            Series::new(name, array.values().as_ref())
        } else {
            primitive_to_series::<UInt64Type>(name, array.len(), array.iter())
        });
    }
    if let Some(array) = any_column.downcast_ref::<Float32Array>() {
        return Some(if array.null_count() == 0 {
            Series::new(name, array.values().as_ref())
        } else {
            primitive_to_series::<Float32Type>(name, array.len(), array.iter())
        });
    }
    any_column.downcast_ref::<Float64Array>().map(|array| {
        if array.null_count() == 0 {
            Series::new(name, array.values().as_ref())
        } else {
            primitive_to_series::<Float64Type>(name, array.len(), array.iter())
        }
    })
}

fn parse_polars_timezone(tz: Option<&str>) -> Result<Option<TimeZone>> {
    let Some(tz_str) = tz.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    TimeZone::opt_try_new(Some(PlSmallStr::from(tz_str)))
        .map_err(|error| Error::io(error.to_string()))
}

fn convert_temporal_and_decimal_column(
    name: &PlSmallStr,
    any_column: &dyn std::any::Any,
) -> Option<Result<Series>> {
    if let Some(array) = any_column.downcast_ref::<Date32Array>() {
        let base = primitive_to_series::<Int32Type>(name.clone(), array.len(), array.iter());
        return Some(
            base.cast(&PolarsDataType::Date)
                .map_err(|error| Error::io(error.to_string())),
        );
    }
    if let Some(array) = any_column.downcast_ref::<TimestampSecondArray>() {
        let tz = match parse_polars_timezone(array.timezone()) {
            Ok(tz) => tz,
            Err(err) => return Some(Err(err)),
        };
        let mut builder = PrimitiveChunkedBuilder::<Int64Type>::new(name.clone(), array.len());
        for value in array {
            match value {
                Some(s) => {
                    let ms = s.checked_mul(1_000).ok_or_else(|| {
                        Error::decode(format!("ORC timestamp seconds overflow: {s}"))
                    });
                    match ms {
                        Ok(v) => builder.append_value(v),
                        Err(err) => return Some(Err(err)),
                    }
                }
                None => builder.append_null(),
            }
        }
        return Some(
            builder
                .finish()
                .into_series()
                .cast(&PolarsDataType::Datetime(TimeUnit::Milliseconds, tz))
                .map_err(|error| Error::io(error.to_string())),
        );
    }
    if let Some(array) = any_column.downcast_ref::<TimestampMillisecondArray>() {
        let tz = match parse_polars_timezone(array.timezone()) {
            Ok(tz) => tz,
            Err(err) => return Some(Err(err)),
        };
        let base = primitive_to_series::<Int64Type>(name.clone(), array.len(), array.iter());
        return Some(
            base.cast(&PolarsDataType::Datetime(TimeUnit::Milliseconds, tz))
                .map_err(|error| Error::io(error.to_string())),
        );
    }
    if let Some(array) = any_column.downcast_ref::<TimestampMicrosecondArray>() {
        let tz = match parse_polars_timezone(array.timezone()) {
            Ok(tz) => tz,
            Err(err) => return Some(Err(err)),
        };
        let base = primitive_to_series::<Int64Type>(name.clone(), array.len(), array.iter());
        return Some(
            base.cast(&PolarsDataType::Datetime(TimeUnit::Microseconds, tz))
                .map_err(|error| Error::io(error.to_string())),
        );
    }
    if let Some(array) = any_column.downcast_ref::<TimestampNanosecondArray>() {
        let tz = match parse_polars_timezone(array.timezone()) {
            Ok(tz) => tz,
            Err(err) => return Some(Err(err)),
        };
        let base = primitive_to_series::<Int64Type>(name.clone(), array.len(), array.iter());
        return Some(
            base.cast(&PolarsDataType::Datetime(TimeUnit::Nanoseconds, tz))
                .map_err(|error| Error::io(error.to_string())),
        );
    }
    if let Some(array) = any_column.downcast_ref::<Decimal128Array>() {
        let mut builder = StringChunkedBuilder::new(name.clone(), array.len());
        for idx in 0..array.len() {
            if array.is_null(idx) {
                builder.append_null();
            } else {
                builder.append_value(array.value_as_string(idx));
            }
        }
        return Some(Ok(builder.finish().into_series()));
    }
    None
}

fn charge_json_bytes(remaining_json_bytes: &mut usize, bytes: usize) -> Result<()> {
    if bytes > *remaining_json_bytes {
        return Err(Error::io(
            "ORC nested JSON serialization exceeds maximum allowed memory budget",
        ));
    }
    *remaining_json_bytes -= bytes;
    Ok(())
}

fn push_json_str(out: &mut String, s: &str, remaining_json_bytes: &mut usize) -> Result<()> {
    charge_json_bytes(remaining_json_bytes, s.len())?;
    out.push_str(s);
    Ok(())
}

fn push_json_char(out: &mut String, ch: char, remaining_json_bytes: &mut usize) -> Result<()> {
    charge_json_bytes(remaining_json_bytes, ch.len_utf8())?;
    out.push(ch);
    Ok(())
}

fn push_json_display<T: std::fmt::Display>(
    out: &mut String,
    value: T,
    remaining_json_bytes: &mut usize,
) -> Result<()> {
    let before = out.len();
    write!(out, "{value}").map_err(|error| Error::io(error.to_string()))?;
    let written = out.len().saturating_sub(before);
    if written > *remaining_json_bytes {
        out.truncate(before);
        return Err(Error::io(
            "ORC nested JSON serialization exceeds maximum allowed memory budget",
        ));
    }
    *remaining_json_bytes -= written;
    Ok(())
}

fn push_json_escaped(s: &str, out: &mut String, remaining_json_bytes: &mut usize) -> Result<()> {
    if s.len().saturating_add(2) > *remaining_json_bytes {
        return Err(Error::io(
            "ORC nested JSON serialization exceeds maximum allowed memory budget",
        ));
    }
    push_json_char(out, '"', remaining_json_bytes)?;
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (idx, &byte) in bytes.iter().enumerate() {
        let escaped: Option<&str> = match byte {
            b'"' => Some("\\\""),
            b'\\' => Some("\\\\"),
            0x08 => Some("\\b"),
            0x0C => Some("\\f"),
            b'\n' => Some("\\n"),
            b'\r' => Some("\\r"),
            b'\t' => Some("\\t"),
            0x00..=0x1F => None,
            _ => continue,
        };
        if start < idx
            && let Some(chunk) = s.get(start..idx)
        {
            push_json_str(out, chunk, remaining_json_bytes)?;
        }
        if let Some(esc) = escaped {
            push_json_str(out, esc, remaining_json_bytes)?;
        } else {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            let hi = HEX.get(usize::from(byte >> 4)).copied().unwrap_or(b'0');
            let lo = HEX.get(usize::from(byte & 0x0F)).copied().unwrap_or(b'0');
            let esc_bytes = [b'\\', b'u', b'0', b'0', hi, lo];
            let esc_str =
                std::str::from_utf8(&esc_bytes).map_err(|error| Error::io(error.to_string()))?;
            push_json_str(out, esc_str, remaining_json_bytes)?;
        }
        start = idx + 1;
    }
    if start < bytes.len()
        && let Some(tail) = s.get(start..)
    {
        push_json_str(out, tail, remaining_json_bytes)?;
    }
    push_json_char(out, '"', remaining_json_bytes)
}

fn format_arrow_key_as_json_string(
    array: &dyn Array,
    idx: usize,
    out: &mut String,
    depth: usize,
    remaining_json_bytes: &mut usize,
) -> Result<()> {
    if depth > MAX_ORC_NESTING_DEPTH {
        return Err(Error::io(format!(
            "ORC nested value depth exceeds maximum allowed limit of {MAX_ORC_NESTING_DEPTH}"
        )));
    }
    if array.is_null(idx) {
        return push_json_str(out, "\"null\"", remaining_json_bytes);
    }
    let any_col = array.as_any();
    if let Some(a) = any_col.downcast_ref::<StringArray>() {
        return push_json_escaped(a.value(idx), out, remaining_json_bytes);
    }
    if let Some(a) = any_col.downcast_ref::<LargeStringArray>() {
        return push_json_escaped(a.value(idx), out, remaining_json_bytes);
    }
    let mut tmp = String::new();
    let mut tmp_budget = *remaining_json_bytes;
    format_arrow_elem_depth(array, idx, &mut tmp, depth, &mut tmp_budget)?;
    // If `tmp` was already serialized as a JSON string (e.g. Binary/Date/Timestamp), emit it
    // directly; otherwise JSON-quote the scalar/composite representation as a string key.
    if tmp.starts_with('"') && tmp.ends_with('"') {
        push_json_str(out, &tmp, remaining_json_bytes)
    } else {
        push_json_escaped(&tmp, out, remaining_json_bytes)
    }
}

fn format_arrow_primitive_elem(
    any_col: &dyn std::any::Any,
    idx: usize,
    out: &mut String,
    remaining_json_bytes: &mut usize,
) -> Result<bool> {
    if any_col.downcast_ref::<NullArray>().is_some() {
        push_json_str(out, "null", remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<BooleanArray>() {
        push_json_str(
            out,
            if a.value(idx) { "true" } else { "false" },
            remaining_json_bytes,
        )?;
    } else if let Some(a) = any_col.downcast_ref::<Int8Array>() {
        push_json_display(out, a.value(idx), remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<Int16Array>() {
        push_json_display(out, a.value(idx), remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<Int32Array>() {
        push_json_display(out, a.value(idx), remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<Int64Array>() {
        push_json_display(out, a.value(idx), remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<UInt8Array>() {
        push_json_display(out, a.value(idx), remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<UInt16Array>() {
        push_json_display(out, a.value(idx), remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<UInt32Array>() {
        push_json_display(out, a.value(idx), remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<UInt64Array>() {
        push_json_display(out, a.value(idx), remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<Float32Array>() {
        let v = a.value(idx);
        if v.is_finite() {
            push_json_display(out, v, remaining_json_bytes)?;
        } else {
            push_json_str(out, "null", remaining_json_bytes)?;
        }
    } else if let Some(a) = any_col.downcast_ref::<Float64Array>() {
        let v = a.value(idx);
        if v.is_finite() {
            push_json_display(out, v, remaining_json_bytes)?;
        } else {
            push_json_str(out, "null", remaining_json_bytes)?;
        }
    } else {
        return Ok(false);
    }
    Ok(true)
}

fn format_arrow_text_and_temporal_elem(
    any_col: &dyn std::any::Any,
    idx: usize,
    out: &mut String,
    remaining_json_bytes: &mut usize,
) -> Result<bool> {
    if let Some(a) = any_col.downcast_ref::<StringArray>() {
        push_json_escaped(a.value(idx), out, remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<LargeStringArray>() {
        push_json_escaped(a.value(idx), out, remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<BinaryArray>() {
        let raw = a.value(idx);
        let encoded_len = raw.len().div_ceil(3).saturating_mul(4).saturating_add(2);
        charge_json_bytes(remaining_json_bytes, encoded_len)?;
        out.push('"');
        write_base64(raw, out).map_err(|error| Error::io(error.to_string()))?;
        out.push('"');
    } else if let Some(a) = any_col.downcast_ref::<LargeBinaryArray>() {
        let raw = a.value(idx);
        let encoded_len = raw.len().div_ceil(3).saturating_mul(4).saturating_add(2);
        charge_json_bytes(remaining_json_bytes, encoded_len)?;
        out.push('"');
        write_base64(raw, out).map_err(|error| Error::io(error.to_string()))?;
        out.push('"');
    } else if let Some(a) = any_col.downcast_ref::<Date32Array>() {
        let days = a.value(idx);
        let formatted = a
            .value_as_date(idx)
            .map_or_else(|| days.to_string(), |d| d.to_string());
        push_json_escaped(&formatted, out, remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<TimestampSecondArray>() {
        let formatted = a
            .value_as_datetime(idx)
            .map_or_else(|| a.value(idx).to_string(), |dt| dt.to_string());
        push_json_escaped(&formatted, out, remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<TimestampMillisecondArray>() {
        let formatted = a
            .value_as_datetime(idx)
            .map_or_else(|| a.value(idx).to_string(), |dt| dt.to_string());
        push_json_escaped(&formatted, out, remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<TimestampMicrosecondArray>() {
        let formatted = a
            .value_as_datetime(idx)
            .map_or_else(|| a.value(idx).to_string(), |dt| dt.to_string());
        push_json_escaped(&formatted, out, remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<TimestampNanosecondArray>() {
        let formatted = a
            .value_as_datetime(idx)
            .map_or_else(|| a.value(idx).to_string(), |dt| dt.to_string());
        push_json_escaped(&formatted, out, remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<Decimal128Array>() {
        let formatted = a.value_as_string(idx);
        push_json_str(out, &formatted, remaining_json_bytes)?;
    } else {
        return Ok(false);
    }
    Ok(true)
}

#[cfg(test)]
fn format_arrow_elem(array: &dyn Array, idx: usize, out: &mut String) -> Result<()> {
    let mut budget = DEFAULT_MAX_ORC_BYTES;
    format_arrow_elem_depth(array, idx, out, 0, &mut budget)
}

fn format_arrow_elem_depth(
    array: &dyn Array,
    idx: usize,
    out: &mut String,
    depth: usize,
    remaining_json_bytes: &mut usize,
) -> Result<()> {
    if depth > MAX_ORC_NESTING_DEPTH {
        return Err(Error::io(format!(
            "ORC nested value depth exceeds maximum allowed limit of {MAX_ORC_NESTING_DEPTH}"
        )));
    }
    if array.is_null(idx) {
        return push_json_str(out, "null", remaining_json_bytes);
    }
    let any_col = array.as_any();
    if format_arrow_primitive_elem(any_col, idx, out, remaining_json_bytes)?
        || format_arrow_text_and_temporal_elem(any_col, idx, out, remaining_json_bytes)?
    {
        return Ok(());
    }
    if let Some(a) = any_col.downcast_ref::<ListArray>() {
        let slice = a.value(idx);
        push_json_char(out, '[', remaining_json_bytes)?;
        for i in 0..slice.len() {
            if i > 0 {
                push_json_char(out, ',', remaining_json_bytes)?;
            }
            format_arrow_elem_depth(slice.as_ref(), i, out, depth + 1, remaining_json_bytes)?;
        }
        push_json_char(out, ']', remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<LargeListArray>() {
        let slice = a.value(idx);
        push_json_char(out, '[', remaining_json_bytes)?;
        for i in 0..slice.len() {
            if i > 0 {
                push_json_char(out, ',', remaining_json_bytes)?;
            }
            format_arrow_elem_depth(slice.as_ref(), i, out, depth + 1, remaining_json_bytes)?;
        }
        push_json_char(out, ']', remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<StructArray>() {
        push_json_char(out, '{', remaining_json_bytes)?;
        for (f_idx, field) in a.fields().iter().enumerate() {
            if f_idx > 0 {
                push_json_char(out, ',', remaining_json_bytes)?;
            }
            push_json_escaped(field.name(), out, remaining_json_bytes)?;
            push_json_char(out, ':', remaining_json_bytes)?;
            format_arrow_elem_depth(
                a.column(f_idx).as_ref(),
                idx,
                out,
                depth + 1,
                remaining_json_bytes,
            )?;
        }
        push_json_char(out, '}', remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<MapArray>() {
        let entries = a.value(idx);
        let keys = entries.column(0);
        let vals = entries.column(1);
        push_json_char(out, '{', remaining_json_bytes)?;
        for e_idx in 0..entries.len() {
            if e_idx > 0 {
                push_json_char(out, ',', remaining_json_bytes)?;
            }
            format_arrow_key_as_json_string(
                keys.as_ref(),
                e_idx,
                out,
                depth + 1,
                remaining_json_bytes,
            )?;
            push_json_char(out, ':', remaining_json_bytes)?;
            format_arrow_elem_depth(vals.as_ref(), e_idx, out, depth + 1, remaining_json_bytes)?;
        }
        push_json_char(out, '}', remaining_json_bytes)?;
    } else if let Some(a) = any_col.downcast_ref::<UnionArray>() {
        let val = a.value(idx);
        format_arrow_elem_depth(val.as_ref(), 0, out, depth + 1, remaining_json_bytes)?;
    } else {
        return Err(Error::io(format!(
            "Unsupported nested data type {}",
            array.data_type()
        )));
    }
    Ok(())
}

/// Computes the deterministic Polars [`PolarsDataType`] for an Arrow field so every batch (even
/// empty, all-null, or mixed-nullness batches) produces an identical Polars schema.
fn arrow_field_to_polars_dtype(field: &ArrowField, depth: usize) -> Result<PolarsDataType> {
    arrow_type_to_polars_dtype(field.data_type(), field.is_nullable(), depth)
}

fn arrow_type_to_polars_dtype(
    dtype: &ArrowDataType,
    nullable: bool,
    depth: usize,
) -> Result<PolarsDataType> {
    if depth > MAX_ORC_NESTING_DEPTH {
        return Err(Error::io(format!(
            "ORC schema nesting depth exceeds maximum allowed limit of {MAX_ORC_NESTING_DEPTH}"
        )));
    }
    match dtype {
        ArrowDataType::Null => Ok(PolarsDataType::Null),
        ArrowDataType::Boolean => Ok(PolarsDataType::Boolean),
        ArrowDataType::Int8 => Ok(PolarsDataType::Int8),
        ArrowDataType::Int16 => Ok(PolarsDataType::Int16),
        ArrowDataType::Int32 => Ok(PolarsDataType::Int32),
        ArrowDataType::Int64 => Ok(PolarsDataType::Int64),
        ArrowDataType::UInt8 | ArrowDataType::UInt16 | ArrowDataType::UInt32 => {
            Ok(PolarsDataType::UInt32)
        }
        ArrowDataType::UInt64 => Ok(PolarsDataType::UInt64),
        ArrowDataType::Float32 => Ok(PolarsDataType::Float32),
        ArrowDataType::Float64 => Ok(PolarsDataType::Float64),
        ArrowDataType::Utf8 | ArrowDataType::LargeUtf8 | ArrowDataType::Decimal128(_, _) => {
            Ok(PolarsDataType::String)
        }
        ArrowDataType::Map(entries_field, _) => {
            let _ = arrow_field_to_polars_dtype(entries_field.as_ref(), depth + 1)?;
            Ok(PolarsDataType::String)
        }
        ArrowDataType::Union(union_fields, _) => {
            for (_, field) in union_fields.iter() {
                let _ = arrow_field_to_polars_dtype(field.as_ref(), depth + 1)?;
            }
            Ok(PolarsDataType::String)
        }
        ArrowDataType::Binary | ArrowDataType::LargeBinary => Ok(PolarsDataType::Binary),
        ArrowDataType::Date32 => Ok(PolarsDataType::Date),
        ArrowDataType::Timestamp(unit, tz) => {
            let polars_unit = match unit {
                ArrowTimeUnit::Second | ArrowTimeUnit::Millisecond => TimeUnit::Milliseconds,
                ArrowTimeUnit::Microsecond => TimeUnit::Microseconds,
                ArrowTimeUnit::Nanosecond => TimeUnit::Nanoseconds,
            };
            let polars_tz = parse_polars_timezone(tz.as_deref())?;
            Ok(PolarsDataType::Datetime(polars_unit, polars_tz))
        }
        ArrowDataType::List(inner) | ArrowDataType::LargeList(inner) => {
            let inner_dtype = arrow_field_to_polars_dtype(inner.as_ref(), depth + 1)?;
            Ok(PolarsDataType::List(Box::new(inner_dtype)))
        }
        ArrowDataType::Struct(fields) => {
            if !nullable && !fields.is_empty() {
                let mut polars_fields = Vec::with_capacity(fields.len());
                for f in fields {
                    polars_fields.push(PolarsField::new(
                        PlSmallStr::from(f.name().as_str()),
                        arrow_field_to_polars_dtype(f.as_ref(), depth + 1)?,
                    ));
                }
                Ok(PolarsDataType::Struct(polars_fields))
            } else {
                for f in fields {
                    let _ = arrow_field_to_polars_dtype(f.as_ref(), depth + 1)?;
                }
                Ok(PolarsDataType::String)
            }
        }
        other => Err(Error::io(format!("Unsupported data type {other}"))),
    }
}

fn convert_list_like<O: OffsetSizeTrait>(
    name: &PlSmallStr,
    array: &GenericListArray<O>,
    inner_field: &ArrowField,
    depth: usize,
    remaining_json_bytes: &mut usize,
) -> Result<Series> {
    if depth > MAX_ORC_NESTING_DEPTH {
        return Err(Error::io(format!(
            "ORC nested column depth exceeds maximum allowed limit of {MAX_ORC_NESTING_DEPTH}"
        )));
    }
    let inner_dtype = arrow_field_to_polars_dtype(inner_field, depth + 1)?;
    let list_dtype = PolarsDataType::List(Box::new(inner_dtype.clone()));
    let len = array.len();
    if len == 0 {
        return Ok(Series::new_empty(name.clone(), &list_dtype));
    }
    if array.null_count() == len {
        return Ok(Series::full_null(name.clone(), len, &list_dtype));
    }

    let Some(offsets) = array.value_offsets().get(..=len) else {
        return Err(Error::io(
            "Invalid ORC list offsets: truncated offset buffer",
        ));
    };
    let first_offset = offsets
        .first()
        .map(|o| o.as_usize())
        .ok_or_else(|| Error::io("Invalid ORC list offsets: empty offset buffer"))?;
    let last_offset = offsets
        .last()
        .map(|o| o.as_usize())
        .ok_or_else(|| Error::io("Invalid ORC list offsets: empty offset buffer"))?;
    if first_offset > last_offset || last_offset > array.values().len() {
        return Err(Error::io(
            "Invalid ORC list offsets: offset range out of child array bounds",
        ));
    }

    let mut has_nonempty_null = false;
    for (idx, pair) in offsets.windows(2).enumerate() {
        if let [start, end] = *pair {
            let start = start.as_usize();
            let end = end.as_usize();
            if end < start {
                return Err(Error::io(
                    "Invalid ORC list offsets: non-monotonic offset buffer",
                ));
            }
            if array.is_null(idx) && end > start {
                has_nonempty_null = true;
            }
        }
    }

    // Convert the flattened child slice ONCE per nesting level instead of constructing a separate
    // Polars `Series` per element (which is O(len * depth) heap allocations on deeply nested lists).
    let total_span = last_offset - first_offset;
    let child_slice = array.values().slice(first_offset, total_span);
    let mut child_series = arrow_column_to_series_with_nullable(
        PlSmallStr::EMPTY,
        child_slice.as_ref(),
        inner_field.is_nullable(),
        depth + 1,
        remaining_json_bytes,
    )?;
    if child_series.dtype() != &inner_dtype {
        child_series = child_series
            .cast(&inner_dtype)
            .map_err(|error| Error::io(error.to_string()))?;
    }

    if has_nonempty_null {
        let mut mask_builder = BooleanChunkedBuilder::new(PlSmallStr::EMPTY, total_span);
        for (idx, pair) in offsets.windows(2).enumerate() {
            if let [start, end] = *pair {
                let keep = !array.is_null(idx);
                for _ in start.as_usize()..end.as_usize() {
                    mask_builder.append_value(keep);
                }
            }
        }
        let keep_mask = mask_builder.finish();
        child_series = child_series
            .filter(&keep_mask)
            .map_err(|error| Error::io(error.to_string()))?;
    }

    let child_series = child_series.rechunk();
    let mut builder = ListNullChunkedBuilder::new(name.clone(), len);
    let empty_null = Series::new_null(PlSmallStr::EMPTY, 0);
    let one_null = Series::new_null(PlSmallStr::EMPTY, 1);
    for (idx, pair) in offsets.windows(2).enumerate() {
        if let [start, end] = *pair {
            if array.is_null(idx) {
                builder.append_null();
            } else {
                let elem_len = end.as_usize() - start.as_usize();
                let res = match elem_len {
                    0 => builder.append_series(&empty_null),
                    1 => builder.append_series(&one_null),
                    n => {
                        let placeholder = Series::new_null(PlSmallStr::EMPTY, n);
                        builder.append_series(&placeholder)
                    }
                };
                res.map_err(|error| Error::io(error.to_string()))?;
            }
        }
    }
    let skeleton = builder.finish();
    Ok(skeleton.with_inner_values(&child_series).into_series())
}

fn nested_array_to_json_series(
    name: &PlSmallStr,
    array: &dyn Array,
    depth: usize,
    remaining_json_bytes: &mut usize,
) -> Result<Series> {
    let mut builder = StringChunkedBuilder::new(name.clone(), array.len());
    let mut buf = String::new();
    for idx in 0..array.len() {
        if array.is_null(idx) {
            builder.append_null();
        } else {
            buf.clear();
            format_arrow_elem_depth(array, idx, &mut buf, depth, remaining_json_bytes)?;
            builder.append_value(&buf);
        }
    }
    Ok(builder.finish().into_series())
}

fn convert_nested_column(
    name: &PlSmallStr,
    column: &dyn Array,
    nullable: bool,
    depth: usize,
    remaining_json_bytes: &mut usize,
) -> Option<Result<Series>> {
    if depth > MAX_ORC_NESTING_DEPTH {
        return Some(Err(Error::io(format!(
            "ORC nested column depth exceeds maximum allowed limit of {MAX_ORC_NESTING_DEPTH}"
        ))));
    }
    let any_column = column.as_any();
    if let Some(array) = any_column.downcast_ref::<ListArray>()
        && let ArrowDataType::List(inner_field) = array.data_type()
    {
        return Some(convert_list_like(
            name,
            array,
            inner_field.as_ref(),
            depth,
            remaining_json_bytes,
        ));
    }
    if let Some(array) = any_column.downcast_ref::<LargeListArray>()
        && let ArrowDataType::LargeList(inner_field) = array.data_type()
    {
        return Some(convert_list_like(
            name,
            array,
            inner_field.as_ref(),
            depth,
            remaining_json_bytes,
        ));
    }
    if let Some(array) = any_column.downcast_ref::<StructArray>() {
        // Choose Polars Struct vs JSON String strictly from schema nullability so every batch
        // matches `arrow_type_to_polars_dtype` without dtype mismatch during `cast`/`vstack`.
        if !nullable && array.num_columns() > 0 {
            if array.null_count() > 0 {
                return Some(Err(Error::io(
                    "Non-nullable ORC struct column unexpectedly contains null entries",
                )));
            }
            let mut fields = Vec::with_capacity(array.num_columns());
            for (field, col) in array.fields().iter().zip(array.columns()) {
                match arrow_column_to_series_with_nullable(
                    PlSmallStr::from(field.name().as_str()),
                    col.as_ref(),
                    field.is_nullable(),
                    depth + 1,
                    remaining_json_bytes,
                ) {
                    Ok(s) => fields.push(s),
                    Err(err) => return Some(Err(err)),
                }
            }
            return Some(
                StructChunked::from_series(name.clone(), array.len(), fields.iter())
                    .map(IntoSeries::into_series)
                    .map_err(|error| Error::io(error.to_string())),
            );
        }
        return Some(nested_array_to_json_series(
            name,
            array,
            depth,
            remaining_json_bytes,
        ));
    }
    if let Some(array) = any_column.downcast_ref::<MapArray>() {
        return Some(nested_array_to_json_series(
            name,
            array,
            depth,
            remaining_json_bytes,
        ));
    }
    if let Some(array) = any_column.downcast_ref::<UnionArray>() {
        return Some(nested_array_to_json_series(
            name,
            array,
            depth,
            remaining_json_bytes,
        ));
    }
    None
}

#[cfg(test)]
fn arrow_column_to_series(name: PlSmallStr, column: &dyn Array) -> Result<Series> {
    let mut budget = DEFAULT_MAX_ORC_BYTES;
    arrow_column_to_series_with_nullable(name, column, true, 0, &mut budget)
}

fn arrow_column_to_series_with_nullable(
    name: PlSmallStr,
    column: &dyn Array,
    nullable: bool,
    depth: usize,
    remaining_json_bytes: &mut usize,
) -> Result<Series> {
    if depth > MAX_ORC_NESTING_DEPTH {
        return Err(Error::io(format!(
            "ORC nested column depth exceeds maximum allowed limit of {MAX_ORC_NESTING_DEPTH}"
        )));
    }
    let any_column = column.as_any();
    if let Some(array) = any_column.downcast_ref::<NullArray>() {
        return Ok(Series::new_null(name, array.len()));
    }
    if let Some(array) = any_column.downcast_ref::<BooleanArray>() {
        let mut builder = BooleanChunkedBuilder::new(name, array.len());
        for value in array {
            builder.append_option(value);
        }
        return Ok(builder.finish().into_series());
    }
    if let Some(series) = convert_signed_column(name.clone(), any_column) {
        return Ok(series);
    }
    if let Some(series) = convert_unsigned_and_float_column(name.clone(), any_column) {
        return Ok(series);
    }
    if let Some(array) = any_column.downcast_ref::<StringArray>() {
        let mut builder = StringChunkedBuilder::new(name, array.len());
        for value in array {
            builder.append_option(value);
        }
        return Ok(builder.finish().into_series());
    }
    if let Some(array) = any_column.downcast_ref::<LargeStringArray>() {
        let mut builder = StringChunkedBuilder::new(name, array.len());
        for value in array {
            builder.append_option(value);
        }
        return Ok(builder.finish().into_series());
    }
    if let Some(array) = any_column.downcast_ref::<BinaryArray>() {
        let mut builder = BinaryChunkedBuilder::new(name, array.len());
        for value in array {
            builder.append_option(value);
        }
        return Ok(builder.finish().into_series());
    }
    if let Some(array) = any_column.downcast_ref::<LargeBinaryArray>() {
        let mut builder = BinaryChunkedBuilder::new(name, array.len());
        for value in array {
            builder.append_option(value);
        }
        return Ok(builder.finish().into_series());
    }
    if let Some(series_res) = convert_temporal_and_decimal_column(&name, any_column) {
        return series_res;
    }
    if let Some(series_res) =
        convert_nested_column(&name, column, nullable, depth, remaining_json_bytes)
    {
        return series_res;
    }
    Err(Error::io(format!(
        "Unsupported data type {}",
        column.data_type()
    )))
}

fn record_batch_to_dataframe(
    batch: &RecordBatch,
    schema: &ArrowSchema,
    remaining_json_bytes: &mut usize,
) -> Result<DataFrame> {
    let fields = schema.fields();
    if fields.len() != batch.num_columns() {
        return Err(Error::io(format!(
            "ORC batch column count ({}) does not match file schema ({})",
            batch.num_columns(),
            fields.len()
        )));
    }
    let mut columns = Vec::with_capacity(fields.len());

    for (field, column) in fields.iter().zip(batch.columns()) {
        let name = PlSmallStr::from(field.name().as_str());
        let series = arrow_column_to_series_with_nullable(
            name,
            column.as_ref(),
            field.is_nullable(),
            0,
            remaining_json_bytes,
        )?;
        columns.push(Column::from(series));
    }

    DataFrame::new_infer_height(columns).map_err(Error::io_from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::{ArrayRef, Date32Array, LargeBinaryArray, NullArray};
    use polars::datatypes::DataType;
    use rsql_driver::{ConnectionExt, QueryResultExt, Row, Value};
    use rsql_driver_test_utils::dataset_url;
    use std::sync::Arc;

    #[test]
    fn test_driver_metadata_and_file_type() {
        let driver = Driver;
        let plain_text = FileType::from_bytes(b"hello world");
        assert_eq!(TypedDriver::identifier(&driver), "orc");
        assert_eq!(rsql_driver::Driver::identifier(&driver), "orc");

        let orc_types = FileType::from_extension("orc");
        assert_ne!(orc_types.len(), 0);
        assert!(
            orc_types
                .iter()
                .any(|ft| TypedDriver::supports_file_type(&driver, ft))
        );
        assert!(!TypedDriver::supports_file_type(&driver, plain_text));
        assert!(!rsql_driver::Driver::supports_file_type(
            &driver, plain_text
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_driver_connect_and_query() {
        let url = dataset_url("orc", "users.orc");
        let driver = Driver;
        let mut connection = TypedDriver::connect(&driver, &url).await.expect("connect");
        assert_eq!(rsql_driver::TypedConnection::url(&connection), url);

        let mut result = rsql_driver::TypedConnectionExt::query(
            &mut connection,
            "SELECT id, name FROM users ORDER BY id",
            (),
        )
        .await
        .expect("query");

        let row1 = result
            .next()
            .await
            .expect("row1")
            .expect("some row1")
            .to_owned_values()
            .expect("owned1");
        assert_eq!(
            row1,
            vec![Value::I64(1), Value::String("John Doe".to_string())]
        );
        let row2 = result
            .next()
            .await
            .expect("row2")
            .expect("some row2")
            .to_owned_values()
            .expect("owned2");
        assert_eq!(
            row2,
            vec![Value::I64(2), Value::String("Jane Smith".to_string())]
        );
        assert!(result.next().await.expect("eof").is_none());
        drop(result);
        rsql_driver::TypedConnection::close(&mut connection)
            .await
            .expect("close");

        let mut dyn_conn = rsql_driver::Driver::connect(&driver, &url)
            .await
            .expect("dyn connect");
        assert_eq!(dyn_conn.url(), url);
        let mut res = dyn_conn
            .query("SELECT COUNT(*) FROM users", ())
            .await
            .expect("dyn query");
        let count_row = res.next().await.expect("count").expect("some count");
        assert_eq!(count_row.to_owned_values().expect("vals").len(), 1);
        drop(res);
        dyn_conn.close().await.expect("dyn close");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_driver_connect_errors() {
        let driver = Driver;
        assert!(
            TypedDriver::connect(&driver, "not a valid url")
                .await
                .is_err()
        );
        assert!(TypedDriver::connect(&driver, "orc://").await.is_err());
        assert!(
            TypedDriver::connect(&driver, "orc:///nonexistent/path/missing.orc")
                .await
                .is_err()
        );

        let tmp = std::env::temp_dir().join(format!("rsql_orc_invalid_{}.orc", std::process::id()));
        std::fs::write(&tmp, b"not an orc file").expect("write temp");
        let tmp_url = Url::from_file_path(&tmp)
            .unwrap()
            .as_str()
            .replacen("file://", "orc://", 1);
        let err = TypedDriver::connect(&driver, &tmp_url).await;
        drop(std::fs::remove_file(&tmp));
        assert!(err.is_err());
    }

    #[test]
    fn test_arrow_column_to_series_signed_and_unsigned() {
        let i8_no_null = Int8Array::from(vec![1i8, -2, 127]);
        let s = arrow_column_to_series("i8".into(), &i8_no_null).expect("i8");
        assert_eq!(s.dtype(), &DataType::Int8);
        assert_eq!(s.null_count(), 0);

        let i8_null = Int8Array::from(vec![Some(1i8), None, Some(-3)]);
        let s = arrow_column_to_series("i8n".into(), &i8_null).expect("i8n");
        assert_eq!(s.null_count(), 1);

        let i16_no_null = Int16Array::from(vec![10i16, -20]);
        let s = arrow_column_to_series("i16".into(), &i16_no_null).expect("i16");
        assert_eq!(s.dtype(), &DataType::Int16);

        let i16_null = Int16Array::from(vec![Some(10i16), None]);
        let s = arrow_column_to_series("i16n".into(), &i16_null).expect("i16n");
        assert_eq!(s.null_count(), 1);

        let i32_no_null = Int32Array::from(vec![100i32, -200]);
        let s = arrow_column_to_series("i32".into(), &i32_no_null).expect("i32");
        assert_eq!(s.dtype(), &DataType::Int32);

        let i32_null = Int32Array::from(vec![Some(100i32), None]);
        let s = arrow_column_to_series("i32n".into(), &i32_null).expect("i32n");
        assert_eq!(s.null_count(), 1);

        let i64_no_null = Int64Array::from(vec![1_000i64, -2_000]);
        let s = arrow_column_to_series("i64".into(), &i64_no_null).expect("i64");
        assert_eq!(s.dtype(), &DataType::Int64);

        let i64_null = Int64Array::from(vec![Some(1_000i64), None]);
        let s = arrow_column_to_series("i64n".into(), &i64_null).expect("i64n");
        assert_eq!(s.null_count(), 1);

        let u8_arr = UInt8Array::from(vec![Some(1u8), None, Some(255)]);
        let s = arrow_column_to_series("u8".into(), &u8_arr).expect("u8");
        assert_eq!(s.dtype(), &DataType::UInt32);
        assert_eq!(s.null_count(), 1);

        let u16_arr = UInt16Array::from(vec![Some(1u16), None, Some(65_535)]);
        let s = arrow_column_to_series("u16".into(), &u16_arr).expect("u16");
        assert_eq!(s.dtype(), &DataType::UInt32);
        assert_eq!(s.null_count(), 1);

        let u32_no_null = UInt32Array::from(vec![1u32, 2]);
        let s = arrow_column_to_series("u32".into(), &u32_no_null).expect("u32");
        assert_eq!(s.dtype(), &DataType::UInt32);

        let u32_null = UInt32Array::from(vec![Some(1u32), None]);
        let s = arrow_column_to_series("u32n".into(), &u32_null).expect("u32n");
        assert_eq!(s.null_count(), 1);

        let u64_no_null = UInt64Array::from(vec![1u64, 2]);
        let s = arrow_column_to_series("u64".into(), &u64_no_null).expect("u64");
        assert_eq!(s.dtype(), &DataType::UInt64);

        let u64_null = UInt64Array::from(vec![Some(1u64), None]);
        let s = arrow_column_to_series("u64n".into(), &u64_null).expect("u64n");
        assert_eq!(s.null_count(), 1);
    }

    #[test]
    fn test_arrow_column_to_series_floats_strings_bool_binary_and_unsupported() {
        let f32_no_null = Float32Array::from(vec![1.25f32, -2.5]);
        let s = arrow_column_to_series("f32".into(), &f32_no_null).expect("f32");
        assert_eq!(s.dtype(), &DataType::Float32);

        let f32_null = Float32Array::from(vec![Some(1.25f32), None]);
        let s = arrow_column_to_series("f32n".into(), &f32_null).expect("f32n");
        assert_eq!(s.null_count(), 1);

        let f64_no_null = Float64Array::from(vec![1.25f64, -2.5]);
        let s = arrow_column_to_series("f64".into(), &f64_no_null).expect("f64");
        assert_eq!(s.dtype(), &DataType::Float64);

        let f64_null = Float64Array::from(vec![Some(1.25f64), None]);
        let s = arrow_column_to_series("f64n".into(), &f64_null).expect("f64n");
        assert_eq!(s.null_count(), 1);

        let bool_arr = BooleanArray::from(vec![Some(true), None, Some(false)]);
        let s = arrow_column_to_series("b".into(), &bool_arr).expect("bool");
        assert_eq!(s.dtype(), &DataType::Boolean);
        assert_eq!(s.null_count(), 1);

        let str_arr = StringArray::from(vec![Some("a"), None, Some("b")]);
        let s = arrow_column_to_series("s".into(), &str_arr).expect("str");
        assert_eq!(s.dtype(), &DataType::String);
        assert_eq!(s.null_count(), 1);

        let large_str = LargeStringArray::from(vec![Some("hello"), None]);
        let s = arrow_column_to_series("ls".into(), &large_str).expect("large_str");
        assert_eq!(s.dtype(), &DataType::String);
        assert_eq!(s.null_count(), 1);

        let bin_arr = BinaryArray::from_opt_vec(vec![Some(b"abc".as_slice()), None]);
        let s = arrow_column_to_series("bin".into(), &bin_arr).expect("bin");
        assert_eq!(s.dtype(), &DataType::Binary);
        assert_eq!(s.null_count(), 1);

        let date_arr = Date32Array::from(vec![Some(1), None]);
        let s = arrow_column_to_series("d".into(), &date_arr).expect("date32");
        assert_eq!(s.dtype(), &DataType::Date);
        assert_eq!(s.null_count(), 1);

        let large_bin = LargeBinaryArray::from_opt_vec(vec![Some(b"xyz".as_slice()), None]);
        let s = arrow_column_to_series("lb".into(), &large_bin).expect("large_bin");
        assert_eq!(s.dtype(), &DataType::Binary);
        assert_eq!(s.null_count(), 1);

        let null_arr = NullArray::new(2);
        let s = arrow_column_to_series("n".into(), &null_arr).expect("null");
        assert_eq!(s.dtype(), &DataType::Null);

        let ts_arr = TimestampMicrosecondArray::from(vec![Some(1_000_000i64), None]);
        let s = arrow_column_to_series("ts".into(), &ts_arr).expect("timestamp");
        assert_eq!(s.dtype(), &DataType::Datetime(TimeUnit::Microseconds, None));

        let dec_arr = Decimal128Array::from(vec![Some(12345i128), None])
            .with_precision_and_scale(10, 2)
            .expect("decimal");
        let s = arrow_column_to_series("dec".into(), &dec_arr).expect("decimal");
        assert_eq!(s.dtype(), &DataType::String);

        // Truly unsupported type must report only data_type(), never array contents
        let dur_arr = arrow_array::DurationSecondArray::from(vec![9_876_543i64]);
        let err = arrow_column_to_series("dur".into(), &dur_arr).expect_err("unsupported");
        assert!(err.to_string().contains("Duration"));
        assert!(!err.to_string().contains("9876543"));
    }

    #[test]
    fn test_record_batch_to_dataframe() {
        let cols: Vec<(&str, ArrayRef)> = vec![
            ("b", Arc::new(BooleanArray::from(vec![Some(true), None]))),
            ("i", Arc::new(Int64Array::from(vec![Some(10i64), Some(20)]))),
            ("f", Arc::new(Float64Array::from(vec![Some(1.5f64), None]))),
            ("s", Arc::new(StringArray::from(vec![Some("x"), None]))),
            (
                "bin",
                Arc::new(BinaryArray::from_opt_vec(vec![
                    Some(b"hi".as_slice()),
                    None,
                ])),
            ),
            ("d", Arc::new(Date32Array::from(vec![Some(1), None]))),
        ];
        let batch = RecordBatch::try_from_iter(cols).expect("batch");
        let combined = combine_batches(
            [Ok(batch.clone()), Ok(batch.clone())],
            batch.schema(),
            DEFAULT_MAX_ORC_BYTES,
        )
        .unwrap();
        assert_eq!(combined.height(), 4);
        assert_eq!(combined.column("s").unwrap().null_count(), 2);
        let mut budget = DEFAULT_MAX_ORC_BYTES;
        let df =
            record_batch_to_dataframe(&batch, batch.schema().as_ref(), &mut budget).expect("df");
        assert_eq!(df.height(), 2);
        assert_eq!(df.width(), 6);

        let bad_cols: Vec<(&str, ArrayRef)> = vec![(
            "dur",
            Arc::new(arrow_array::DurationSecondArray::from(vec![1i64])),
        )];
        let bad_batch = RecordBatch::try_from_iter(bad_cols).expect("bad batch");
        assert!(
            record_batch_to_dataframe(&bad_batch, bad_batch.schema().as_ref(), &mut budget)
                .is_err()
        );
    }

    #[test]
    fn test_nullable_struct_schema_consistent_across_batches_and_prevalidation() {
        use arrow_array::builder::{Int32Builder, MapBuilder, StringBuilder};
        use arrow_schema::{Fields, Schema};

        let struct_fields = Fields::from(vec![ArrowField::new("a", ArrowDataType::Int32, true)]);
        let schema = Arc::new(Schema::new(vec![ArrowField::new(
            "obj",
            ArrowDataType::Struct(struct_fields.clone()),
            true,
        )]));

        // Batch 1: zero nulls in nullable Struct column
        let s1 = StructArray::try_new(
            struct_fields.clone(),
            vec![Arc::new(Int32Array::from(vec![Some(1), Some(2)]))],
            None,
        )
        .expect("s1");
        let b1 = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(s1)]).expect("b1");

        // Batch 2: contains a top-level null in the same nullable Struct column
        let nulls = Int32Array::from(vec![Some(1), None]).nulls().cloned();
        let s2 = StructArray::try_new(
            struct_fields,
            vec![Arc::new(Int32Array::from(vec![Some(3), Some(4)]))],
            nulls,
        )
        .expect("s2");
        let b2 = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(s2)]).expect("b2");

        let mut budget = DEFAULT_MAX_ORC_BYTES;
        let df1 = record_batch_to_dataframe(&b1, schema.as_ref(), &mut budget).expect("df1");
        let df2 = record_batch_to_dataframe(&b2, schema.as_ref(), &mut budget).expect("df2");
        assert_eq!(df1.column("obj").expect("c1").dtype(), &DataType::String);
        assert_eq!(df2.column("obj").expect("c2").dtype(), &DataType::String);
        assert_eq!(df1.schema(), df2.schema());

        // Map with integer keys & special string values must produce valid JSON
        let mut map_builder = MapBuilder::new(None, Int32Builder::new(), StringBuilder::new());
        map_builder.keys().append_value(42);
        map_builder.values().append_value("line1\n\"quoted\"");
        map_builder.append(true).expect("append");
        let map_arr = map_builder.finish();
        let mut json_buf = String::new();
        format_arrow_elem(&map_arr, 0, &mut json_buf).expect("format map");
        let parsed: serde_json::Value =
            serde_json::from_str(&json_buf).expect("valid JSON from MapArray");
        assert_eq!(
            parsed.get("42").and_then(serde_json::Value::as_str),
            Some("line1\n\"quoted\"")
        );

        // Pre-validation rejects malformed ORC magic / tiny files cleanly
        let bad_path =
            std::env::temp_dir().join(format!("rsql_orc_bad_{}.orc", std::process::id()));
        std::fs::write(&bad_path, b"NOT_ORC_AT_ALL").expect("write");
        let mut f = File::open(&bad_path).expect("open");
        let res = prevalidate_orc_file(&mut f, DEFAULT_MAX_ORC_BYTES);
        drop(f);
        std::fs::remove_file(&bad_path).expect("cleanup");
        assert!(res.is_err());
    }

    fn pb_push_varint(out: &mut Vec<u8>, mut val: u64) {
        loop {
            let byte = u8::try_from(val & 0x7f).expect("7 bits");
            val >>= 7;
            if val == 0 {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
    }

    fn pb_varint_field(out: &mut Vec<u8>, field: u64, val: u64) {
        pb_push_varint(out, field << 3);
        pb_push_varint(out, val);
    }

    fn pb_bytes_field(out: &mut Vec<u8>, field: u64, data: &[u8]) {
        pb_push_varint(out, (field << 3) | 2);
        pb_push_varint(out, u64::try_from(data.len()).expect("len fits u64"));
        out.extend_from_slice(data);
    }

    fn pb_orc_type(
        kind: u64,
        subtypes: &[u64],
        field_names: &[&str],
        precision: Option<u64>,
        scale: Option<u64>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        pb_varint_field(&mut out, 1, kind);
        for &sub in subtypes {
            pb_varint_field(&mut out, 2, sub);
        }
        for &name in field_names {
            pb_bytes_field(&mut out, 3, name.as_bytes());
        }
        if let Some(p) = precision {
            pb_varint_field(&mut out, 5, p);
        }
        if let Some(s) = scale {
            pb_varint_field(&mut out, 6, s);
        }
        out
    }

    fn pb_orc_stream(kind: u64, column: u64, length: u64) -> Vec<u8> {
        let mut out = Vec::new();
        pb_varint_field(&mut out, 1, kind);
        pb_varint_field(&mut out, 2, column);
        pb_varint_field(&mut out, 3, length);
        out
    }

    fn pb_orc_col_enc(kind: u64, dict_size: Option<u64>) -> Vec<u8> {
        let mut out = Vec::new();
        pb_varint_field(&mut out, 1, kind);
        if let Some(ds) = dict_size {
            pb_varint_field(&mut out, 2, ds);
        }
        out
    }

    #[derive(Clone, Copy)]
    struct SyntheticStripeSpec<'a> {
        rows: u64,
        streams: &'a [(u64, u64, &'a [u8])],
        encodings: &'a [(u64, Option<u64>)],
        writer_timezone: Option<&'a str>,
    }

    fn build_synthetic_orc_file(
        types: &[Vec<u8>],
        stripe: Option<&SyntheticStripeSpec<'_>>,
    ) -> Vec<u8> {
        let mut file = b"ORC".to_vec();
        let mut footer = Vec::new();
        pb_varint_field(&mut footer, 1, 3);

        let total_rows = if let Some(st) = stripe {
            let stripe_offset = u64::try_from(file.len()).expect("offset");
            let mut stripe_footer = Vec::new();
            let mut data_len = 0u64;
            for &(kind, col, payload) in st.streams {
                let len = u64::try_from(payload.len()).expect("len");
                file.extend_from_slice(payload);
                data_len += len;
                pb_bytes_field(&mut stripe_footer, 1, &pb_orc_stream(kind, col, len));
            }
            for &(enc_kind, dict_size) in st.encodings {
                pb_bytes_field(&mut stripe_footer, 2, &pb_orc_col_enc(enc_kind, dict_size));
            }
            if let Some(tz) = st.writer_timezone {
                pb_bytes_field(&mut stripe_footer, 3, tz.as_bytes());
            }
            let sf_len = u64::try_from(stripe_footer.len()).expect("sf len");
            file.extend_from_slice(&stripe_footer);

            let mut stripe_info = Vec::new();
            pb_varint_field(&mut stripe_info, 1, stripe_offset);
            pb_varint_field(&mut stripe_info, 2, 0);
            pb_varint_field(&mut stripe_info, 3, data_len);
            pb_varint_field(&mut stripe_info, 4, sf_len);
            pb_varint_field(&mut stripe_info, 5, st.rows);
            pb_bytes_field(&mut footer, 3, &stripe_info);
            st.rows
        } else {
            0u64
        };

        let content_len = u64::try_from(file.len()).expect("content len");
        pb_varint_field(&mut footer, 2, content_len);
        for ty in types {
            pb_bytes_field(&mut footer, 4, ty);
        }
        pb_varint_field(&mut footer, 6, total_rows);
        pb_varint_field(&mut footer, 8, 10_000);

        file.extend_from_slice(&footer);
        let mut postscript = Vec::new();
        pb_varint_field(
            &mut postscript,
            1,
            u64::try_from(footer.len()).expect("footer len"),
        );
        pb_varint_field(&mut postscript, 2, 0);
        pb_varint_field(&mut postscript, 3, 256 * 1024);
        pb_varint_field(&mut postscript, 4, 0);
        pb_varint_field(&mut postscript, 4, 12);
        pb_varint_field(&mut postscript, 5, 0);
        pb_bytes_field(&mut postscript, 8000, b"ORC");
        let ps_len = u8::try_from(postscript.len()).expect("ps len <= 255");
        file.extend_from_slice(&postscript);
        file.push(ps_len);
        file
    }

    fn read_synthetic_orc(name: &str, bytes: &[u8], max_bytes: usize) -> Result<DataFrame> {
        let path =
            std::env::temp_dir().join(format!("rsql_orc_reg_{name}_{}.orc", std::process::id()));
        std::fs::write(&path, bytes)?;
        let res = read_orc(&path.to_string_lossy(), max_bytes);
        drop(std::fs::remove_file(&path));
        res
    }

    fn pack_bits_msb(values: &[u64], bit_width: usize) -> Vec<u8> {
        let total_bits = values.len() * bit_width;
        let mut out = vec![0u8; total_bits.div_ceil(8)];
        let mut bit_idx = 0usize;
        for &val in values {
            for b in (0..bit_width).rev() {
                if ((val >> b) & 1) != 0 {
                    out[bit_idx / 8] |= 1u8 << (7 - (bit_idx % 8));
                }
                bit_idx += 1;
            }
        }
        out
    }

    #[test]
    fn test_orc_schema_60_level_binary_dag_rejected_instantly() {
        let mut types = Vec::with_capacity(61);
        for i in 0..60u64 {
            types.push(pb_orc_type(12, &[i + 1, i + 1], &["a", "b"], None, None));
        }
        types.push(pb_orc_type(3, &[], &[], None, None));

        let orc_bytes = build_synthetic_orc_file(&types, None);
        let err = read_synthetic_orc("dag_60", &orc_bytes, DEFAULT_MAX_ORC_BYTES)
            .expect_err("60-level binary DAG must be rejected in O(N)");
        assert!(err.to_string().contains("Duplicate or cyclic"));

        // Also reject backward pre-order reference (child <= idx).
        let backward_types = vec![
            pb_orc_type(12, &[1], &["s"], None, None),
            pb_orc_type(10, &[1], &[], None, None),
        ];
        let back_bytes = build_synthetic_orc_file(&backward_types, None);
        let err = read_synthetic_orc("preorder", &back_bytes, DEFAULT_MAX_ORC_BYTES)
            .expect_err("non-preorder subtype must be rejected");
        assert!(err.to_string().contains("pre-order"));
    }

    #[test]
    fn test_orc_empty_writer_timezone_rejected_without_panic() {
        let types = vec![
            pb_orc_type(12, &[1], &["x"], None, None),
            pb_orc_type(4, &[], &[], None, None),
        ];
        // RLE v2 Short Repeat: 3 copies of signed 0 (zigzag 0) -> [0x00, 0x00]
        let data = [0x00u8, 0x00];
        let stripe = SyntheticStripeSpec {
            rows: 3,
            streams: &[(1, 1, &data)],
            encodings: &[(2, None), (2, None)],
            writer_timezone: Some(""),
        };
        let orc_bytes = build_synthetic_orc_file(&types, Some(&stripe));
        let err = read_synthetic_orc("empty_tz", &orc_bytes, DEFAULT_MAX_ORC_BYTES)
            .expect_err("empty writer_timezone must be rejected before orc-rust panics");
        assert!(err.to_string().contains("writer_timezone"));

        // Valid timezone succeeds cleanly.
        let valid_stripe = SyntheticStripeSpec {
            writer_timezone: Some("UTC"),
            ..stripe
        };
        let valid_bytes = build_synthetic_orc_file(&types, Some(&valid_stripe));
        let df = read_synthetic_orc("valid_tz", &valid_bytes, DEFAULT_MAX_ORC_BYTES)
            .expect("valid UTC timezone should succeed");
        assert_eq!(df.height(), 3);
    }

    #[test]
    fn test_orc_rle_v2_patched_base_closest_fixed_bits_and_panic_guards() {
        // 1. Valid Patched Base where patch_bit_width (24) + patch_gap_bit_width (1) = 25,
        //    which wire-packs at get_closest_fixed_bits(25) == 26 bits (4 bytes), NOT 25 bits!
        //    Values: base=0, value_bit_width=8 (enc=7), run_len=3 (h0=2):
        //    base-reduced = [1, 2, 3], patch at gap=1 with patch=1 -> [1, 2 | (1<<8) = 258, 3].
        //    Followed by a Direct run of [7, 8] to prove stream cursor stays aligned!
        let mut pb_stream = vec![
            0b1000_1110, // Patched Base, value_bit_width=8 (enc=7), len high bit=0
            2,           // len=3
            23,          // base_byte_width=1 (0 << 5) | patch_bit_width=24 (enc=23)
            1,           // patch_gap_bit_width=1 (0 << 5) | patch_list_len=1
            0,           // base=0
            1,
            2,
            3, // 3 base-reduced 8-bit values
        ];
        // 1 patch entry: gap=1, patch=1 -> (1 << 24) | 1 packed at 26 bits (closest fixed bits)
        pb_stream.extend_from_slice(&pack_bits_msb(&[(1u64 << 24) | 1], 26));
        // Second run: Direct (01), bit_width=8 (enc=7), len=2 (second=1), unsigned values [7, 8]
        pb_stream.extend_from_slice(&[0b0100_1110, 1, 7, 8]);

        let mut decoded = Vec::new();
        decode_orc_rle_stream(
            &pb_stream,
            OrcRleConfig {
                is_v2: true,
                is_signed: false,
                target_bit_width: 64,
                max_value_count: 100,
            },
            |v| {
                decoded.push(v);
                Ok(())
            },
        )
        .expect("valid patched base with closest-fixed-bits 26 must decode");
        assert_eq!(decoded, vec![1, 258, 3, 7, 8]);

        // Also verify end-to-end with orc-rust on a LONG column using that Patched Base stream.
        let long_types = vec![
            pb_orc_type(12, &[1], &["n"], None, None),
            pb_orc_type(4, &[], &[], None, None),
        ];
        let stripe_valid_pb = SyntheticStripeSpec {
            rows: 5,
            streams: &[(1, 1, &pb_stream)],
            encodings: &[(2, None), (2, None)],
            writer_timezone: None,
        };
        let valid_pb_orc = build_synthetic_orc_file(&long_types, Some(&stripe_valid_pb));
        let df = read_synthetic_orc("valid_pb_26", &valid_pb_orc, DEFAULT_MAX_ORC_BYTES)
            .expect("valid patched base ORC file must succeed");
        assert_eq!(df.height(), 5);

        // 2. Patched Base with patch_list_len == 0 must be rejected (guards orc-rust patches[0] panic).
        let pb_empty_patches = [0b1000_1110, 0, 0, 0, 0, 1];
        let stripe_empty_pb = SyntheticStripeSpec {
            rows: 1,
            streams: &[(1, 1, &pb_empty_patches)],
            encodings: &[(2, None), (2, None)],
            writer_timezone: None,
        };
        let empty_pb_orc = build_synthetic_orc_file(&long_types, Some(&stripe_empty_pb));
        let err = read_synthetic_orc("pb_zero_patches", &empty_pb_orc, DEFAULT_MAX_ORC_BYTES)
            .expect_err("patch_list_len == 0 must be rejected");
        assert!(err.to_string().contains("patch_list_len"));

        // 3. Patched Base with trailing (gap == 255, patch == 0) jump patch must be rejected.
        //    patch_bit_width=1 (enc=0), patch_gap_bit_width=8 (enc=7), total=9 bits -> 9 bits (2 bytes)
        let mut pb_trailing_jump = vec![
            0b1000_1110,
            1,            // run_len = 2
            0,            // base_byte_width=1, patch_bit_width=1
            (7 << 5) | 2, // patch_gap_bit_width=8, patch_list_len=2
            0,            // base=0
            1,
            2, // 2 base-reduced values
        ];
        // Patch 0: (gap=0, patch=1); Patch 1: trailing jump patch (gap=255, patch=0)
        pb_trailing_jump.extend_from_slice(&pack_bits_msb(&[1u64, 255u64 << 1], 9));
        let stripe_jump_pb = SyntheticStripeSpec {
            rows: 2,
            streams: &[(1, 1, &pb_trailing_jump)],
            encodings: &[(2, None), (2, None)],
            writer_timezone: None,
        };
        let jump_pb_orc = build_synthetic_orc_file(&long_types, Some(&stripe_jump_pb));
        let err = read_synthetic_orc("pb_trailing_jump", &jump_pb_orc, DEFAULT_MAX_ORC_BYTES)
            .expect_err("trailing (255, 0) jump patch must be rejected");
        assert!(err.to_string().contains("trailing jump patch"));
    }

    #[test]
    fn test_orc_rle_v2_delta_panic_guards_and_zero_sign() {
        let long_types = vec![
            pb_orc_type(12, &[1], &["n"], None, None),
            pb_orc_type(4, &[], &[], None, None),
        ];

        // 1. Delta with delta_base == i64::MIN must be rejected (guards orc-rust delta_base.abs() panic).
        let mut delta_min = vec![0b1100_0000, 2, 0]; // fixed delta, len=3, base=0
        pb_push_varint(&mut delta_min, u64::MAX); // zigzag(u64::MAX) == i64::MIN
        let stripe_delta_min = SyntheticStripeSpec {
            rows: 3,
            streams: &[(1, 1, &delta_min)],
            encodings: &[(2, None), (2, None)],
            writer_timezone: None,
        };
        let delta_min_orc = build_synthetic_orc_file(&long_types, Some(&stripe_delta_min));
        let err = read_synthetic_orc("delta_min", &delta_min_orc, DEFAULT_MAX_ORC_BYTES)
            .expect_err("delta_base == i64::MIN must be rejected");
        assert!(err.to_string().contains("i64::MIN"));

        // 2. Delta with delta_bit_width != 0 && run_len == 1 must be rejected (guards length - 2 underflow).
        let delta_len1 = [0b1100_0010, 0, 0, 2]; // delta_bit_width=2, run_len=1, base=0, delta_base=1
        let stripe_delta_len1 = SyntheticStripeSpec {
            rows: 1,
            streams: &[(1, 1, &delta_len1)],
            encodings: &[(2, None), (2, None)],
            writer_timezone: None,
        };
        let delta_len1_orc = build_synthetic_orc_file(&long_types, Some(&stripe_delta_len1));
        let err = read_synthetic_orc("delta_len1", &delta_len1_orc, DEFAULT_MAX_ORC_BYTES)
            .expect_err("varying delta with run_len == 1 must be rejected");
        assert!(err.to_string().contains("run length must be >= 2"));

        // 3. Delta with delta_base == 0 matches orc-rust's subtraction (`!0i64.is_positive()`).
        //    enc_width=3 -> delta_bit_width=4, run_len=4 (second=3), base=100, delta_base=0, deltas=[5, 10]
        let mut delta_zero = vec![0b1100_0110, 3];
        pb_push_varint(&mut delta_zero, 100); // unsigned base=100
        pb_push_varint(&mut delta_zero, 0); // zigzag delta_base=0
        delta_zero.push((5u8 << 4) | 0x0Au8); // two 4-bit deltas: 5 and 10
        let mut zero_decoded = Vec::new();
        decode_orc_rle_stream(
            &delta_zero,
            OrcRleConfig {
                is_v2: true,
                is_signed: false,
                target_bit_width: 64,
                max_value_count: 100,
            },
            |v| {
                zero_decoded.push(v);
                Ok(())
            },
        )
        .expect("delta_base == 0 should decode with subtraction");
        assert_eq!(zero_decoded, vec![100, 100, 95, 85]);
    }

    #[test]
    fn test_orc_decimal_schema_and_secondary_scale_validation() {
        // Invalid schema: scale > 38, precision > 38, scale > precision.
        for (name, p, s) in [
            ("dec_scale_39", 38, 39),
            ("dec_prec_39", 39, 2),
            ("dec_scale_gt_prec", 5, 10),
        ] {
            let types = vec![
                pb_orc_type(12, &[1], &["d"], None, None),
                pb_orc_type(14, &[], &[], Some(p), Some(s)),
            ];
            let orc_bytes = build_synthetic_orc_file(&types, None);
            let err = read_synthetic_orc(name, &orc_bytes, DEFAULT_MAX_ORC_BYTES)
                .expect_err("invalid decimal schema must be rejected");
            assert!(err.to_string().contains("DECIMAL"));
        }

        // Valid schema Decimal(10, 2) with invalid SECONDARY scale (> 38 and negative) in RLE v1 & v2.
        let dec_types = vec![
            pb_orc_type(12, &[1], &["d"], None, None),
            pb_orc_type(14, &[], &[], Some(10), Some(2)),
        ];
        // DATA: 1 unbounded zigzag varint (value 100 -> zigzag 200 -> [0xC8, 0x01])
        let dec_data = [0xC8u8, 0x01];

        // RLE v2 Direct (enc=7 -> 8 bits, len=1): signed zigzag(39) = 78, zigzag(-1) = 1
        for (name, enc_kind, sec_bytes) in [
            ("dec_sec_v2_39", 2u64, vec![0b0100_1110, 0, 78]),
            ("dec_sec_v2_neg1", 2u64, vec![0b0100_1110, 0, 1]),
            // RLE v1 literal (header = -1 = 0xFF): varint zigzag(39)=78, zigzag(-1)=1
            ("dec_sec_v1_39", 0u64, vec![0xFF, 78]),
            ("dec_sec_v1_neg1", 0u64, vec![0xFF, 1]),
        ] {
            let stripe = SyntheticStripeSpec {
                rows: 1,
                streams: &[(1, 1, &dec_data), (5, 1, &sec_bytes)],
                encodings: &[(enc_kind, None), (enc_kind, None)],
                writer_timezone: None,
            };
            let orc_bytes = build_synthetic_orc_file(&dec_types, Some(&stripe));
            let err = read_synthetic_orc(name, &orc_bytes, DEFAULT_MAX_ORC_BYTES)
                .expect_err("out-of-range decimal SECONDARY scale must be rejected");
            assert!(err.to_string().contains("DECIMAL scale"));
        }

        // Valid Decimal(10, 2) with SECONDARY scale = 2 (zigzag 4) succeeds end-to-end.
        let valid_sec = [0b0100_1110, 0, 4];
        let valid_stripe = SyntheticStripeSpec {
            rows: 1,
            streams: &[(1, 1, &dec_data), (5, 1, &valid_sec)],
            encodings: &[(2, None), (2, None)],
            writer_timezone: None,
        };
        let valid_orc = build_synthetic_orc_file(&dec_types, Some(&valid_stripe));
        let df = read_synthetic_orc("dec_valid", &valid_orc, DEFAULT_MAX_ORC_BYTES)
            .expect("valid decimal ORC file must succeed");
        assert_eq!(df.height(), 1);
    }

    #[test]
    fn test_orc_length_stream_not_double_charged_against_remaining_budget() {
        let types = vec![
            pb_orc_type(12, &[1], &["s"], None, None),
            pb_orc_type(7, &[], &[], None, None),
        ];
        // 100 rows of 1-byte string "a":
        //   DATA = 100 bytes
        //   LENGTH = RLE v2 Direct with 64-bit values (2 + 100*8 = 802 bytes)
        //   StripeFooter ~= 30 bytes
        //   Total uncompressed streams ~= 932 bytes <= max_bytes (1100),
        //   leaving remaining_budget ~= 168 < LENGTH (802)!
        let rows = 100usize;
        let data = vec![b'a'; rows];
        let mut lengths = Vec::with_capacity(2 + rows * 8);
        // Direct (01), bit_width=64 (enc=31), run_len=100 (second=99)
        lengths.push(0b0111_1110);
        lengths.push(u8::try_from(rows - 1).expect("99"));
        for _ in 0..rows {
            lengths.extend_from_slice(&[0u8, 0, 0, 0, 0, 0, 0, 1]);
        }
        let stripe = SyntheticStripeSpec {
            rows: u64::try_from(rows).expect("rows"),
            streams: &[(1, 1, &data), (2, 1, &lengths)],
            encodings: &[(2, None), (2, None)],
            writer_timezone: None,
        };
        let orc_bytes = build_synthetic_orc_file(&types, Some(&stripe));
        let df = read_synthetic_orc("no_double_charge", &orc_bytes, 1_100)
            .expect("valid ORC file with DATA + LENGTH <= max_bytes must not be double-charged");
        assert_eq!(df.height(), rows);
    }

    #[test]
    fn test_orc_dictionary_string_amplification_rejected_and_rare_long_entry_allowed() {
        let types = vec![
            pb_orc_type(12, &[1], &["s"], None, None),
            pb_orc_type(7, &[], &[], None, None),
        ];
        // Dictionary amplification bomb: 1 dict entry of 8192 bytes repeated 200 times = 1.6 MiB
        // materialized from ~8.3 KiB on disk; must be rejected under a 64 KiB budget.
        let dict_data = vec![b'A'; 8_192];
        // LENGTH: Direct 16-bit (enc=15), len=1, value=8192
        let dict_lengths = [0b0101_1110, 0, 0x20, 0x00];
        // DATA: Delta fixed (enc=0), run_len=200 (second=199), base=0, delta_base=0 -> 200 zeros
        let dict_indices = [0b1100_0000, 199, 0, 0];
        let bomb_stripe = SyntheticStripeSpec {
            rows: 200,
            streams: &[
                (1, 1, &dict_indices),
                (2, 1, &dict_lengths),
                (3, 1, &dict_data),
            ],
            encodings: &[(2, None), (3, Some(1))],
            writer_timezone: None,
        };
        let bomb_orc = build_synthetic_orc_file(&types, Some(&bomb_stripe));
        let err = read_synthetic_orc("dict_bomb", &bomb_orc, 64 * 1024)
            .expect_err("dictionary string amplification bomb must be rejected");
        assert!(err.to_string().contains("materialized dictionary strings"));

        // Nested LIST<STRING> with DICTIONARY_V2 child must also be rejected.
        let list_types = vec![
            pb_orc_type(12, &[1], &["arr"], None, None),
            pb_orc_type(10, &[2], &[], None, None),
            pb_orc_type(7, &[], &[], None, None),
        ];
        // List of 1 row with 200 elements: Direct 8-bit, len=1, value=200
        let list_lengths = [0b0100_1110, 0, 200];
        let nested_stripe = SyntheticStripeSpec {
            rows: 1,
            streams: &[
                (2, 1, &list_lengths),
                (1, 2, &dict_indices),
                (2, 2, &dict_lengths),
                (3, 2, &dict_data),
            ],
            encodings: &[(2, None), (2, None), (3, Some(1))],
            writer_timezone: None,
        };
        let nested_orc = build_synthetic_orc_file(&list_types, Some(&nested_stripe));
        let err = read_synthetic_orc("nested_dict_bomb", &nested_orc, 64 * 1024)
            .expect_err("nested LIST<STRING> dictionary amplification bomb must be rejected");
        assert!(err.to_string().contains("materialized dictionary strings"));

        // Legitimate small-dictionary file with one rare 4000-byte entry and 100 short 1-byte
        // entries (total materialized = 4100 bytes) must succeed under a 32 KiB budget!
        let mut mixed_dict_data = vec![b'x'];
        mixed_dict_data.extend(std::iter::repeat_n(b'B', 4_000));
        // LENGTH: Direct 16-bit (enc=15), len=2, values=[1, 4000]
        let mixed_lengths = [0b0101_1110, 1, 0x00, 0x01, 0x0F, 0xA0];
        // DATA: 100 zeros (Delta fixed len=100) + 1 one (Direct 8-bit len=1 value=1)
        let mixed_indices = [0b1100_0000, 99, 0, 0, 0b0100_1110, 0, 1];
        let legit_stripe = SyntheticStripeSpec {
            rows: 101,
            streams: &[
                (1, 1, &mixed_indices),
                (2, 1, &mixed_lengths),
                (3, 1, &mixed_dict_data),
            ],
            encodings: &[(2, None), (3, Some(2))],
            writer_timezone: None,
        };
        let legit_orc = build_synthetic_orc_file(&types, Some(&legit_stripe));
        let df = read_synthetic_orc("dict_rare_long", &legit_orc, 32 * 1024)
            .expect("legitimate dictionary file with one rare long string must succeed");
        assert_eq!(df.height(), 101);
    }

    fn build_synthetic_orc_with_stats(
        types: &[Vec<u8>],
        stripe: Option<&SyntheticStripeSpec<'_>>,
        footer_stats: &[Vec<u8>],
        metadata_bytes: &[u8],
    ) -> Vec<u8> {
        let mut file = b"ORC".to_vec();
        let mut footer = Vec::new();
        pb_varint_field(&mut footer, 1, 3);

        let total_rows = if let Some(st) = stripe {
            let stripe_offset = u64::try_from(file.len()).expect("offset");
            let mut stripe_footer = Vec::new();
            let mut data_len = 0u64;
            for &(kind, col, payload) in st.streams {
                let len = u64::try_from(payload.len()).expect("len");
                file.extend_from_slice(payload);
                data_len += len;
                pb_bytes_field(&mut stripe_footer, 1, &pb_orc_stream(kind, col, len));
            }
            for &(enc_kind, dict_size) in st.encodings {
                pb_bytes_field(&mut stripe_footer, 2, &pb_orc_col_enc(enc_kind, dict_size));
            }
            if let Some(tz) = st.writer_timezone {
                pb_bytes_field(&mut stripe_footer, 3, tz.as_bytes());
            }
            let sf_len = u64::try_from(stripe_footer.len()).expect("sf len");
            file.extend_from_slice(&stripe_footer);

            let mut stripe_info = Vec::new();
            pb_varint_field(&mut stripe_info, 1, stripe_offset);
            pb_varint_field(&mut stripe_info, 2, 0);
            pb_varint_field(&mut stripe_info, 3, data_len);
            pb_varint_field(&mut stripe_info, 4, sf_len);
            pb_varint_field(&mut stripe_info, 5, st.rows);
            pb_bytes_field(&mut footer, 3, &stripe_info);
            st.rows
        } else {
            0u64
        };

        let content_len = u64::try_from(file.len()).expect("content len");
        pb_varint_field(&mut footer, 2, content_len);
        for ty in types {
            pb_bytes_field(&mut footer, 4, ty);
        }
        pb_varint_field(&mut footer, 6, total_rows);
        for stat in footer_stats {
            pb_bytes_field(&mut footer, 7, stat);
        }
        pb_varint_field(&mut footer, 8, 10_000);

        file.extend_from_slice(metadata_bytes);
        file.extend_from_slice(&footer);
        let mut postscript = Vec::new();
        pb_varint_field(
            &mut postscript,
            1,
            u64::try_from(footer.len()).expect("footer len"),
        );
        pb_varint_field(&mut postscript, 2, 0);
        pb_varint_field(&mut postscript, 3, 256 * 1024);
        pb_varint_field(&mut postscript, 4, 0);
        pb_varint_field(&mut postscript, 4, 12);
        pb_varint_field(
            &mut postscript,
            5,
            u64::try_from(metadata_bytes.len()).expect("meta len"),
        );
        pb_bytes_field(&mut postscript, 8000, b"ORC");
        let ps_len = u8::try_from(postscript.len()).expect("ps len <= 255");
        file.extend_from_slice(&postscript);
        file.push(ps_len);
        file
    }

    #[test]
    fn test_orc_empty_bucket_statistics_in_footer_and_metadata_rejected_without_panic() {
        let types = vec![
            pb_orc_type(12, &[1], &["flag"], None, None),
            pb_orc_type(0, &[], &[], None, None),
        ];
        // ColumnStatistics with number_of_values = 1 and empty bucket_statistics (field 5 = {}).
        let mut bad_col_stats = Vec::new();
        pb_varint_field(&mut bad_col_stats, 1, 1);
        pb_bytes_field(&mut bad_col_stats, 5, &[]);

        // 1. Empty bucket_statistics in Footer.statistics (field 7) must be rejected before orc-rust.
        let footer_bad_orc =
            build_synthetic_orc_with_stats(&types, None, std::slice::from_ref(&bad_col_stats), &[]);
        let err = read_synthetic_orc(
            "footer_empty_bucket",
            &footer_bad_orc,
            DEFAULT_MAX_ORC_BYTES,
        )
        .expect_err("Footer.statistics empty bucket_statistics must be rejected");
        assert!(err.to_string().contains("bucket_statistics"));

        // 2. Empty bucket_statistics in Metadata.stripe_stats (uncompressed) must be rejected.
        //    Stripe: 1 row with 1 boolean value (Byte RLE literal run of 1 byte: [0xFF, 0x80]).
        let bool_data = [0xFFu8, 0x80];
        let stripe = SyntheticStripeSpec {
            rows: 1,
            streams: &[(1, 1, &bool_data)],
            encodings: &[(2, None), (2, None)],
            writer_timezone: None,
        };
        let mut stripe_stats = Vec::new();
        pb_bytes_field(&mut stripe_stats, 1, &bad_col_stats);
        let mut metadata = Vec::new();
        pb_bytes_field(&mut metadata, 1, &stripe_stats);
        let meta_bad_orc = build_synthetic_orc_with_stats(&types, Some(&stripe), &[], &metadata);
        let err = read_synthetic_orc("meta_empty_bucket", &meta_bad_orc, DEFAULT_MAX_ORC_BYTES)
            .expect_err("Metadata.stripe_stats empty bucket_statistics must be rejected");
        assert!(err.to_string().contains("bucket_statistics"));

        // 3. Valid bucket_statistics with 1 count entry succeeds end-to-end.
        let mut valid_bucket = Vec::new();
        pb_varint_field(&mut valid_bucket, 1, 1);
        let mut good_col_stats = Vec::new();
        pb_varint_field(&mut good_col_stats, 1, 1);
        pb_bytes_field(&mut good_col_stats, 5, &valid_bucket);
        let mut good_stripe_stats = Vec::new();
        pb_bytes_field(&mut good_stripe_stats, 1, &good_col_stats);
        let mut good_metadata = Vec::new();
        pb_bytes_field(&mut good_metadata, 1, &good_stripe_stats);
        let good_orc = build_synthetic_orc_with_stats(
            &types,
            Some(&stripe),
            &[good_col_stats],
            &good_metadata,
        );
        let df = read_synthetic_orc("valid_bucket", &good_orc, DEFAULT_MAX_ORC_BYTES)
            .expect("valid bucket_statistics must succeed");
        assert_eq!(df.height(), 1);
    }

    #[test]
    fn test_orc_lz4_and_snappy_parser_differentials_rejected_without_panic() {
        // 1. Empty LZ4 block (&[]) is rejected by both size validator and decompressor.
        let err = validate_lz4_raw_block_size(&[], 256 * 1024, "test")
            .expect_err("empty LZ4 block must be rejected");
        assert!(err.to_string().contains("Empty LZ4"));
        let mut out = Vec::new();
        let err = decompress_lz4_raw_block(&[], 256 * 1024, "test", &mut out)
            .expect_err("empty LZ4 block must be rejected by decompressor");
        assert!(err.to_string().contains("Empty LZ4"));

        // 2. LZ4 block ending immediately after a match (no trailing literal sequence):
        //    token=0x10 (1 literal, match_len=4), literal=b'A', offset=1 (LE: 0x01, 0x00).
        let lz4_ends_with_match = [0x10u8, b'A', 0x01, 0x00];
        let err = validate_lz4_raw_block_size(&lz4_ends_with_match, 256 * 1024, "test")
            .expect_err("LZ4 block ending after match must be rejected");
        assert!(err.to_string().contains("missing trailing literal"));
        out.clear();
        let err = decompress_lz4_raw_block(&lz4_ends_with_match, 256 * 1024, "test", &mut out)
            .expect_err("LZ4 block ending after match must be rejected by decompressor");
        assert!(err.to_string().contains("missing trailing literal"));

        // 3. Snappy empty block and 6-byte overlong varint length header must be rejected.
        out.clear();
        let err = decompress_snappy_raw_block(&[], 256 * 1024, "test", &mut out)
            .expect_err("empty Snappy block must be rejected");
        assert!(err.to_string().contains("Empty Snappy"));

        let snappy_overlong_varint = [0x80u8, 0x80, 0x80, 0x80, 0x80, 0x00];
        out.clear();
        let err =
            decompress_snappy_raw_block(&snappy_overlong_varint, 256 * 1024, "test", &mut out)
                .expect_err("Snappy 6-byte overlong varint header must be rejected");
        assert!(err.to_string().contains("Overlong Snappy"));

        // 4. End-to-end: ORC file with LZ4-compressed footer ending in a match fails with Error::io
        //    (never panics in orc-rust's `Decompressor::read`).
        let mut bad_lz4_file = b"ORC".to_vec();
        // 3-byte ORC block header: compressed (bit 0 = 0), length = 4 -> (4 << 1) = 8
        let footer_chunk = [
            0x08u8,
            0x00,
            0x00,
            lz4_ends_with_match[0],
            lz4_ends_with_match[1],
            lz4_ends_with_match[2],
            lz4_ends_with_match[3],
        ];
        bad_lz4_file.extend_from_slice(&footer_chunk);
        let mut ps = Vec::new();
        pb_varint_field(&mut ps, 1, u64::try_from(footer_chunk.len()).expect("len"));
        pb_varint_field(&mut ps, 2, 4); // CompressionKind::Lz4
        pb_varint_field(&mut ps, 3, 256 * 1024);
        pb_varint_field(&mut ps, 5, 0);
        pb_bytes_field(&mut ps, 8000, b"ORC");
        let ps_len = u8::try_from(ps.len()).expect("ps len");
        bad_lz4_file.extend_from_slice(&ps);
        bad_lz4_file.push(ps_len);
        let err = read_synthetic_orc("lz4_match_end", &bad_lz4_file, DEFAULT_MAX_ORC_BYTES)
            .expect_err("ORC with LZ4 block ending in match must fail cleanly");
        assert!(err.to_string().contains("missing trailing literal"));
    }

    #[test]
    fn test_orc_wide_list_of_struct_all_null_present_rejected_without_oom() {
        // Build `STRUCT<arr: LIST<STRUCT<d0..d2046: DECIMAL(10, 2)>>>` with 1 row, list length
        // 5,000,000, and an all-null PRESENT stream on the inner STRUCT: `orc-rust` would allocate
        // 5,000,000 * 2,047 * 16 ~= 163.8 GiB in a single `reader.next()` call!
        const NUM_DECIMALS: usize = 2_047;
        let mut types = Vec::with_capacity(3 + NUM_DECIMALS);
        types.push(pb_orc_type(12, &[1], &["arr"], None, None)); // col 0: root STRUCT
        types.push(pb_orc_type(10, &[2], &[], None, None)); // col 1: LIST
        let struct_children: Vec<u64> = (0..NUM_DECIMALS)
            .map(|i| u64::try_from(3 + i).expect("col id"))
            .collect();
        let field_names: Vec<String> = (0..NUM_DECIMALS).map(|i| format!("d{i}")).collect();
        let field_name_refs: Vec<&str> = field_names.iter().map(String::as_str).collect();
        types.push(pb_orc_type(
            12,
            &struct_children,
            &field_name_refs,
            None,
            None,
        )); // col 2: STRUCT
        for _ in 0..NUM_DECIMALS {
            types.push(pb_orc_type(14, &[], &[], Some(10), Some(2))); // cols 3..2050: DECIMAL
        }

        // LIST (col 1) LENGTH stream: RLE v2 Direct 32-bit (enc=27 -> 32 bits), len=1,
        // value=5_000_000 (0x004C_4B40 big-endian).
        let list_lengths = [0b0100_0000 | (27 << 1), 0, 0x00, 0x4C, 0x4B, 0x40];
        // Inner STRUCT (col 2) PRESENT stream: all-null Boolean RLE (5,000,000 / 8 = 625,000 zero
        // bytes, encoded as Byte RLE repeat runs of 130 zero bytes: [127, 0]).
        let mut present_all_null = Vec::new();
        let mut zero_bytes_needed = 625_000usize;
        while zero_bytes_needed > 0 {
            let run = zero_bytes_needed.min(130);
            if run >= 3 {
                present_all_null.push(u8::try_from(run - 3).expect("run"));
                present_all_null.push(0x00);
            } else {
                present_all_null.push(u8::try_from(256 - run).expect("lit"));
                present_all_null.extend(std::iter::repeat_n(0x00, run));
            }
            zero_bytes_needed -= run;
        }

        let encodings: Vec<(u64, Option<u64>)> = vec![(2, None); types.len()];
        let stripe = SyntheticStripeSpec {
            rows: 1,
            streams: &[(2, 1, &list_lengths), (0, 2, &present_all_null)],
            encodings: &encodings,
            writer_timezone: None,
        };
        let orc_bytes = build_synthetic_orc_file(&types, Some(&stripe));
        let err = read_synthetic_orc(
            "list_struct_all_null_oom",
            &orc_bytes,
            DEFAULT_MAX_ORC_BYTES,
        )
        .expect_err("wide LIST<STRUCT<...>> all-null PRESENT OOM must be rejected before decoding");
        assert!(err.to_string().contains("exceeds maximum allowed limit"));
    }

    fn orc_original_block(payload: &[u8]) -> Vec<u8> {
        let packed = (u32::try_from(payload.len()).expect("len") << 1) | 1;
        let mut out = Vec::with_capacity(3 + payload.len());
        out.push(u8::try_from(packed & 0xFF).expect("b0"));
        out.push(u8::try_from((packed >> 8) & 0xFF).expect("b1"));
        out.push(u8::try_from((packed >> 16) & 0xFF).expect("b2"));
        out.extend_from_slice(payload);
        out
    }

    fn orc_compressed_block(compressed: &[u8]) -> Vec<u8> {
        let packed = u32::try_from(compressed.len()).expect("len") << 1;
        let mut out = Vec::with_capacity(3 + compressed.len());
        out.push(u8::try_from(packed & 0xFF).expect("b0"));
        out.push(u8::try_from((packed >> 8) & 0xFF).expect("b1"));
        out.push(u8::try_from((packed >> 16) & 0xFF).expect("b2"));
        out.extend_from_slice(compressed);
        out
    }

    #[test]
    fn test_orc_zero_length_compression_block_and_duplicate_stream_rejected() {
        let types = vec![
            pb_orc_type(12, &[1], &["x"], None, None),
            pb_orc_type(4, &[], &[], None, None),
        ];

        // 1. Zlib-compressed ORC with an `Original(0)` block (`[0x01, 0x00, 0x00]`) inside
        //    StripeFooter splitting an invalid empty `writer_timezone` from a trailing `"UTC"`
        //    block (which would otherwise bypass prevalidation and panic in `orc-rust`).
        let mut file = b"ORC".to_vec();
        let stripe_offset = u64::try_from(file.len()).expect("offset");
        let data_block = orc_original_block(&[0x00u8, 0x00]); // 3 zeros
        file.extend_from_slice(&data_block);
        let data_len = u64::try_from(data_block.len()).expect("data len");

        let mut sf_part1 = Vec::new();
        pb_bytes_field(&mut sf_part1, 1, &pb_orc_stream(1, 1, data_len));
        pb_bytes_field(&mut sf_part1, 2, &pb_orc_col_enc(2, None));
        pb_bytes_field(&mut sf_part1, 2, &pb_orc_col_enc(2, None));
        pb_bytes_field(&mut sf_part1, 3, b""); // evil empty writer_timezone
        let mut sf_part2 = Vec::new();
        pb_bytes_field(&mut sf_part2, 3, b"UTC"); // benign override after Original(0)

        let mut sf_compressed = Vec::new();
        sf_compressed.extend_from_slice(&orc_original_block(&sf_part1));
        sf_compressed.extend_from_slice(&orc_original_block(&[])); // Original(0): [0x01, 0x00, 0x00]
        sf_compressed.extend_from_slice(&orc_original_block(&sf_part2));
        let sf_len = u64::try_from(sf_compressed.len()).expect("sf len");
        file.extend_from_slice(&sf_compressed);

        let mut footer = Vec::new();
        pb_varint_field(&mut footer, 1, 3);
        let mut stripe_info = Vec::new();
        pb_varint_field(&mut stripe_info, 1, stripe_offset);
        pb_varint_field(&mut stripe_info, 2, 0);
        pb_varint_field(&mut stripe_info, 3, data_len);
        pb_varint_field(&mut stripe_info, 4, sf_len);
        pb_varint_field(&mut stripe_info, 5, 3);
        pb_bytes_field(&mut footer, 3, &stripe_info);
        let content_len = u64::try_from(file.len()).expect("content len");
        pb_varint_field(&mut footer, 2, content_len);
        for ty in &types {
            pb_bytes_field(&mut footer, 4, ty);
        }
        pb_varint_field(&mut footer, 6, 3);
        pb_varint_field(&mut footer, 8, 10_000);
        let footer_block = orc_original_block(&footer);
        file.extend_from_slice(&footer_block);

        let mut ps = Vec::new();
        pb_varint_field(
            &mut ps,
            1,
            u64::try_from(footer_block.len()).expect("footer len"),
        );
        pb_varint_field(&mut ps, 2, 1); // CompressionKind::Zlib
        pb_varint_field(&mut ps, 3, 256 * 1024);
        pb_varint_field(&mut ps, 5, 0);
        pb_bytes_field(&mut ps, 8000, b"ORC");
        let ps_len = u8::try_from(ps.len()).expect("ps len");
        file.extend_from_slice(&ps);
        file.push(ps_len);

        let err = read_synthetic_orc("orig0_stripe_footer", &file, DEFAULT_MAX_ORC_BYTES)
            .expect_err("Original(0) block in StripeFooter must be rejected");
        assert!(err.to_string().contains("zero-length"));

        // 2. Compressed Zlib block that decompresses to 0 bytes (empty raw deflate `[0x03, 0x00]`)
        //    must also be rejected by `decompress_orc_compressed_slice`.
        let empty_deflate_chunk = orc_compressed_block(&[0x03, 0x00]);
        let err = decompress_orc_compressed_slice(
            &empty_deflate_chunk,
            1,
            256 * 1024,
            256 * 1024,
            "test",
        )
        .expect_err("0-byte decompressed Zlib block must be rejected");
        assert!(err.to_string().contains("zero-length"));

        // 3. Duplicate `(column, kind)` stream entries in StripeFooter must be rejected.
        let data = [0x00u8, 0x00];
        let dup_stripe = SyntheticStripeSpec {
            rows: 3,
            streams: &[(1, 1, &data), (1, 1, &data)],
            encodings: &[(2, None), (2, None)],
            writer_timezone: None,
        };
        let dup_orc = build_synthetic_orc_file(&types, Some(&dup_stripe));
        let err = read_synthetic_orc("dup_stream_key", &dup_orc, DEFAULT_MAX_ORC_BYTES)
            .expect_err("duplicate (column, kind) stream entry must be rejected");
        assert!(err.to_string().contains("duplicate stream entry"));
    }

    #[test]
    fn test_orc_wide_long_field_name_struct_and_json_budget_rejected_without_oom() {
        use arrow_schema::{Fields, Schema};

        // 1. Wide STRUCT with long field names: 200 BOOLEAN fields * 20 KiB field name ~= 4 MiB/row
        //    * 200 rows ~= 800 MiB JSON (> 512 MiB DEFAULT_MAX_ORC_BYTES), rejected before build()!
        const NUM_FIELDS: usize = 200;
        let long_prefix = "f".repeat(20_000);
        let field_names: Vec<String> = (0..NUM_FIELDS)
            .map(|i| format!("{long_prefix}_{i}"))
            .collect();
        let field_name_refs: Vec<&str> = field_names.iter().map(String::as_str).collect();
        let child_ids: Vec<u64> = (0..NUM_FIELDS)
            .map(|i| u64::try_from(2 + i).expect("col id"))
            .collect();

        let mut types = Vec::with_capacity(2 + NUM_FIELDS);
        types.push(pb_orc_type(12, &[1], &["obj"], None, None)); // col 0: root STRUCT
        types.push(pb_orc_type(12, &child_ids, &field_name_refs, None, None)); // col 1: nested STRUCT
        for _ in 0..NUM_FIELDS {
            types.push(pb_orc_type(0, &[], &[], None, None)); // cols 2..: BOOLEAN
        }

        // 200 rows = 25 bytes of all-true booleans per field (Byte RLE repeat: [22, 0xFF])
        let bool_data = [22u8, 0xFF];
        let mut streams: Vec<(u64, u64, &[u8])> = Vec::with_capacity(NUM_FIELDS);
        for &cid in &child_ids {
            streams.push((1, cid, &bool_data));
        }
        let encodings: Vec<(u64, Option<u64>)> = vec![(2, None); types.len()];
        let stripe = SyntheticStripeSpec {
            rows: 200,
            streams: &streams,
            encodings: &encodings,
            writer_timezone: None,
        };
        let orc_bytes = build_synthetic_orc_file(&types, Some(&stripe));
        let err = read_synthetic_orc("long_field_struct_oom", &orc_bytes, DEFAULT_MAX_ORC_BYTES)
            .expect_err("wide long-field-name STRUCT JSON bomb must be rejected before decoding");
        assert!(err.to_string().contains("materialized array allocation"));

        // 2. Runtime JSON budget strictly bounds `record_batch_to_dataframe` across batches before
        //    pushing past the remaining budget.
        let struct_fields = Fields::from(vec![ArrowField::new(
            "long_field_name_payload",
            ArrowDataType::Boolean,
            true,
        )]);
        let schema = Arc::new(Schema::new(vec![ArrowField::new(
            "obj",
            ArrowDataType::Struct(struct_fields.clone()),
            true,
        )]));
        let st = StructArray::try_new(
            struct_fields,
            vec![Arc::new(BooleanArray::from(vec![Some(true), Some(false)]))],
            None,
        )
        .expect("struct");
        let batch = RecordBatch::try_new(schema, vec![Arc::new(st)]).expect("batch");

        // Each row serializes to `{"long_field_name_payload":true}` (31 bytes); 2 rows = 63 bytes.
        // Budget of 80 bytes accepts Batch 1, then rejects Batch 2 sharing the same budget!
        let mut shared_budget = 80usize;
        let df1 = record_batch_to_dataframe(&batch, batch.schema().as_ref(), &mut shared_budget)
            .expect("first batch within JSON budget should succeed");
        assert_eq!(df1.height(), 2);
        let err = record_batch_to_dataframe(&batch, batch.schema().as_ref(), &mut shared_budget)
            .expect_err("second batch exceeding cumulative JSON budget must fail");
        assert!(err.to_string().contains("JSON serialization exceeds"));
    }

    #[test]
    fn test_orc_protobuf_64bit_varint_and_unknown_enum_rejected() {
        // 1. Type.kind with high 32-bit bits set (`(1u64 << 32) | 4`, `(1u64 << 32) | 10`,
        //    `(1u64 << 32) | 13`) must be rejected instead of bypassing prevalidation while prost
        //    truncates `value as i32`.
        for (name, bad_kind, subtypes) in [
            ("type_long_hi", (1u64 << 32) | 0x04, &[][..]),
            ("type_list_hi", (1u64 << 32) | 0x0A, &[2u64][..]),
            ("type_union_hi", (1u64 << 32) | 0x0D, &[][..]),
            ("type_unknown", 99u64, &[][..]),
        ] {
            let mut types = vec![
                pb_orc_type(12, &[1], &["c"], None, None),
                pb_orc_type(bad_kind, subtypes, &[], None, None),
            ];
            if !subtypes.is_empty() {
                types.push(pb_orc_type(4, &[], &[], None, None));
            }
            let orc_bytes = build_synthetic_orc_file(&types, None);
            let err = read_synthetic_orc(name, &orc_bytes, DEFAULT_MAX_ORC_BYTES)
                .expect_err("invalid or 64-bit truncated Type.kind must be rejected");
            assert!(err.to_string().contains("Invalid ORC Type kind"));
        }

        // 2. ColumnEncoding.kind = (1u64 << 32) | 3 (DictionaryV2) must be rejected.
        let str_types = vec![
            pb_orc_type(12, &[1], &["s"], None, None),
            pb_orc_type(7, &[], &[], None, None),
        ];
        let dummy = [0u8; 2];
        let bad_enc_stripe = SyntheticStripeSpec {
            rows: 1,
            streams: &[(1, 1, &dummy)],
            encodings: &[(2, None), ((1u64 << 32) | 3, Some(10))],
            writer_timezone: None,
        };
        let bad_enc_orc = build_synthetic_orc_file(&str_types, Some(&bad_enc_stripe));
        let err = read_synthetic_orc("col_enc_hi", &bad_enc_orc, DEFAULT_MAX_ORC_BYTES)
            .expect_err("64-bit truncated ColumnEncoding.kind must be rejected");
        assert!(err.to_string().contains("Invalid ORC ColumnEncoding kind"));

        // 3. Stream.kind = 99 (unknown enum that prost maps to 0 = Present) and
        //    Stream.kind = (1u64 << 32) | 1 must both be rejected.
        for (name, bad_stream_kind) in [
            ("stream_kind_99", 99u64),
            ("stream_kind_hi", (1u64 << 32) | 1),
        ] {
            let bad_stream_stripe = SyntheticStripeSpec {
                rows: 1,
                streams: &[(bad_stream_kind, 1, &dummy)],
                encodings: &[(2, None), (2, None)],
                writer_timezone: None,
            };
            let bad_stream_orc = build_synthetic_orc_file(&str_types, Some(&bad_stream_stripe));
            let err = read_synthetic_orc(name, &bad_stream_orc, DEFAULT_MAX_ORC_BYTES)
                .expect_err("unknown or 64-bit truncated Stream.kind must be rejected");
            assert!(err.to_string().contains("Invalid ORC Stream kind"));
        }

        // 4. PostScript.compression_kind = (1u64 << 32) | 1 or 99 must be rejected.
        for bad_comp in [(1u64 << 32) | 1, 99u64] {
            let mut ps = Vec::new();
            pb_varint_field(&mut ps, 1, 4);
            pb_varint_field(&mut ps, 2, bad_comp);
            pb_varint_field(&mut ps, 3, 256 * 1024);
            pb_bytes_field(&mut ps, 8000, b"ORC");
            let err = parse_orc_postscript(&ps)
                .expect_err("unknown or 64-bit truncated PostScript compression kind must fail");
            assert!(
                err.to_string()
                    .contains("Invalid ORC PostScript compression kind")
            );
        }
    }

    #[test]
    fn test_orc_metadata_stripe_stats_and_footer_stripes_amplification_rejected() {
        // 1. Cumulative Metadata.stripe_stats ColumnStatistics amplification:
        //    300 columns * 500 stripes = 150,000 empty ColumnStatistics entries
        //    (150,000 * 512 = 76.8 MiB > 64 MiB tail budget), while wire size is ~300 KiB.
        const NUM_COLS: usize = 300;
        const NUM_STRIPES: usize = 500;
        let child_ids: Vec<u64> = (1..=NUM_COLS)
            .map(|i| u64::try_from(i).expect("col id"))
            .collect();
        let field_names: Vec<String> = (0..NUM_COLS).map(|i| format!("c{i}")).collect();
        let field_refs: Vec<&str> = field_names.iter().map(String::as_str).collect();
        let mut wide_types = Vec::with_capacity(1 + NUM_COLS);
        wide_types.push(pb_orc_type(12, &child_ids, &field_refs, None, None));
        for _ in 0..NUM_COLS {
            wide_types.push(pb_orc_type(4, &[], &[], None, None));
        }

        let mut one_stripe_stats = Vec::new();
        for _ in 0..NUM_COLS {
            pb_bytes_field(&mut one_stripe_stats, 1, &[]);
        }
        let mut big_metadata = Vec::with_capacity(one_stripe_stats.len() * NUM_STRIPES);
        for _ in 0..NUM_STRIPES {
            pb_bytes_field(&mut big_metadata, 1, &one_stripe_stats);
        }
        let meta_bomb = build_synthetic_orc_with_stats(&wide_types, None, &[], &big_metadata);
        let err = read_synthetic_orc("meta_col_stats_bomb", &meta_bomb, DEFAULT_MAX_ORC_BYTES)
            .expect_err("cumulative Metadata.stripe_stats amplification must be rejected");
        assert!(err.to_string().contains("cumulative ColumnStatistics"));

        // 2. Per-stripe col_stats exceeding schema column count (orc_types.len()) must fail.
        let small_types = vec![
            pb_orc_type(12, &[1], &["a"], None, None),
            pb_orc_type(4, &[], &[], None, None),
        ];
        let mut extra_stripe_stats = Vec::new();
        for _ in 0..3 {
            pb_bytes_field(&mut extra_stripe_stats, 1, &[]);
        }
        let mut extra_meta = Vec::new();
        pb_bytes_field(&mut extra_meta, 1, &extra_stripe_stats);
        let extra_meta_orc = build_synthetic_orc_with_stats(&small_types, None, &[], &extra_meta);
        let err = read_synthetic_orc(
            "meta_per_stripe_excess",
            &extra_meta_orc,
            DEFAULT_MAX_ORC_BYTES,
        )
        .expect_err("StripeStatistics col_stats exceeding schema column count must fail");
        assert!(err.to_string().contains("StripeStatistics column count"));

        // 3. Excess Footer.stripes (> MAX_ORC_STRIPES) rejected BEFORE ArrowReaderBuilder::try_new.
        let mut excess_stripes_footer = Vec::new();
        pb_varint_field(&mut excess_stripes_footer, 1, 3);
        pb_varint_field(&mut excess_stripes_footer, 2, 3);
        for _ in 0..=MAX_ORC_STRIPES {
            pb_bytes_field(&mut excess_stripes_footer, 3, &[]);
        }
        for ty in &small_types {
            pb_bytes_field(&mut excess_stripes_footer, 4, ty);
        }
        let mut footer_stripes_file = b"ORC".to_vec();
        footer_stripes_file.extend_from_slice(&excess_stripes_footer);
        let mut ps = Vec::new();
        pb_varint_field(
            &mut ps,
            1,
            u64::try_from(excess_stripes_footer.len()).expect("len"),
        );
        pb_varint_field(&mut ps, 2, 0);
        pb_varint_field(&mut ps, 3, 256 * 1024);
        pb_varint_field(&mut ps, 5, 0);
        pb_bytes_field(&mut ps, 8000, b"ORC");
        let ps_len = u8::try_from(ps.len()).expect("ps len");
        footer_stripes_file.extend_from_slice(&ps);
        footer_stripes_file.push(ps_len);
        let err = read_synthetic_orc(
            "excess_footer_stripes",
            &footer_stripes_file,
            DEFAULT_MAX_ORC_BYTES,
        )
        .expect_err("excess Footer.stripes must be rejected before ArrowReaderBuilder::try_new");
        assert!(err.to_string().contains("ORC Footer stripe count"));

        // 4. Excess Footer.metadata (UserMetadataItem > MAX_ORC_COLUMNS) rejected before builder.
        let mut excess_user_meta_footer = Vec::new();
        pb_varint_field(&mut excess_user_meta_footer, 1, 3);
        pb_varint_field(&mut excess_user_meta_footer, 2, 3);
        for ty in &small_types {
            pb_bytes_field(&mut excess_user_meta_footer, 4, ty);
        }
        for _ in 0..=MAX_ORC_COLUMNS {
            pb_bytes_field(&mut excess_user_meta_footer, 5, &[]);
        }
        let err = parse_and_validate_orc_footer_types(
            &excess_user_meta_footer,
            MAX_ORC_TAIL_SECTION_BYTES,
        )
        .expect_err("excess Footer.metadata must be rejected");
        assert!(err.to_string().contains("ORC Footer user metadata count"));
    }

    #[test]
    fn test_orc_cumulative_dictionary_size_across_columns_rejected_without_oom() {
        // 10 STRING columns each with DICTIONARY_V2 dictionary_size = 4,000,000:
        // Individually 4,000,000 * 16 = 64 MB (< 512 MiB), but combined 10 * 64 MB = 640 MB
        // (> 512 MiB DEFAULT_MAX_ORC_BYTES), which NaiveStripeDecoder would allocate simultaneously!
        const NUM_DICT_COLS: usize = 10;
        let child_ids: Vec<u64> = (1..=NUM_DICT_COLS)
            .map(|i| u64::try_from(i).expect("col id"))
            .collect();
        let field_names: Vec<String> = (0..NUM_DICT_COLS).map(|i| format!("s{i}")).collect();
        let field_refs: Vec<&str> = field_names.iter().map(String::as_str).collect();
        let mut types = Vec::with_capacity(1 + NUM_DICT_COLS);
        types.push(pb_orc_type(12, &child_ids, &field_refs, None, None));
        for _ in 0..NUM_DICT_COLS {
            types.push(pb_orc_type(7, &[], &[], None, None));
        }

        let mut encodings = Vec::with_capacity(1 + NUM_DICT_COLS);
        encodings.push((2u64, None));
        for _ in 0..NUM_DICT_COLS {
            encodings.push((3u64, Some(4_000_000)));
        }
        let stripe = SyntheticStripeSpec {
            rows: 1,
            streams: &[],
            encodings: &encodings,
            writer_timezone: None,
        };
        let orc_bytes = build_synthetic_orc_file(&types, Some(&stripe));
        let err = read_synthetic_orc("multi_col_dict_oom", &orc_bytes, DEFAULT_MAX_ORC_BYTES)
            .expect_err("combined dictionary_size across columns exceeding max_bytes must fail");
        assert!(err.to_string().contains("dictionary_size"));
    }

    fn build_synthetic_multi_stripe_orc_file(
        types: &[Vec<u8>],
        stripes: &[SyntheticStripeSpec<'_>],
    ) -> Vec<u8> {
        let mut file = b"ORC".to_vec();
        let mut footer = Vec::new();
        pb_varint_field(&mut footer, 1, 3);
        let mut total_rows = 0u64;

        for st in stripes {
            let stripe_offset = u64::try_from(file.len()).expect("offset");
            let mut stripe_footer = Vec::new();
            let mut data_len = 0u64;
            for &(kind, col, payload) in st.streams {
                let len = u64::try_from(payload.len()).expect("len");
                file.extend_from_slice(payload);
                data_len += len;
                pb_bytes_field(&mut stripe_footer, 1, &pb_orc_stream(kind, col, len));
            }
            for &(enc_kind, dict_size) in st.encodings {
                pb_bytes_field(&mut stripe_footer, 2, &pb_orc_col_enc(enc_kind, dict_size));
            }
            if let Some(tz) = st.writer_timezone {
                pb_bytes_field(&mut stripe_footer, 3, tz.as_bytes());
            }
            let sf_len = u64::try_from(stripe_footer.len()).expect("sf len");
            file.extend_from_slice(&stripe_footer);

            let mut stripe_info = Vec::new();
            pb_varint_field(&mut stripe_info, 1, stripe_offset);
            pb_varint_field(&mut stripe_info, 2, 0);
            pb_varint_field(&mut stripe_info, 3, data_len);
            pb_varint_field(&mut stripe_info, 4, sf_len);
            pb_varint_field(&mut stripe_info, 5, st.rows);
            pb_bytes_field(&mut footer, 3, &stripe_info);
            total_rows += st.rows;
        }

        let content_len = u64::try_from(file.len()).expect("content len");
        pb_varint_field(&mut footer, 2, content_len);
        for ty in types {
            pb_bytes_field(&mut footer, 4, ty);
        }
        pb_varint_field(&mut footer, 6, total_rows);
        pb_varint_field(&mut footer, 8, 10_000);

        file.extend_from_slice(&footer);
        let mut postscript = Vec::new();
        pb_varint_field(
            &mut postscript,
            1,
            u64::try_from(footer.len()).expect("footer len"),
        );
        pb_varint_field(&mut postscript, 2, 0);
        pb_varint_field(&mut postscript, 3, 256 * 1024);
        pb_varint_field(&mut postscript, 4, 0);
        pb_varint_field(&mut postscript, 4, 12);
        pb_varint_field(&mut postscript, 5, 0);
        pb_bytes_field(&mut postscript, 8000, b"ORC");
        let ps_len = u8::try_from(postscript.len()).expect("ps len <= 255");
        file.extend_from_slice(&postscript);
        file.push(ps_len);
        file
    }

    #[test]
    fn test_orc_multi_stripe_nullable_struct_consistent_schema() {
        // Schema: root STRUCT<obj: STRUCT<a: INT>>
        let types = vec![
            pb_orc_type(12, &[1], &["obj"], None, None), // col 0: root STRUCT
            pb_orc_type(12, &[2], &["a"], None, None),   // col 1: top-level STRUCT
            pb_orc_type(3, &[], &[], None, None),        // col 2: INT
        ];
        // Stripe 1: 2 non-null rows (a = 10, 20), NO PRESENT stream on col 1 ->
        // orc-rust's `RecordBatch::try_from_iter` marks batch 1's `obj` field as `nullable = false`.
        // RLE v2 Direct 8-bit (enc=7 -> 8 bits), len=2, zigzag(10)=20, zigzag(20)=40.
        let stripe1_ints = [0b0100_1110u8, 1, 20, 40];
        let stripe1 = SyntheticStripeSpec {
            rows: 2,
            streams: &[(1, 2, &stripe1_ints)],
            encodings: &[(2, None), (2, None), (2, None)],
            writer_timezone: None,
        };

        // Stripe 2: 2 rows, row 0 non-null (a = 30), row 1 NULL ->
        // PRESENT stream on col 1: Byte RLE literal 1 byte 0x80 (bits: 1, 0, ...) ->
        // orc-rust marks batch 2's `obj` field as `nullable = true`.
        let stripe2_present = [0xFFu8, 0x80];
        // RLE v2 Direct 8-bit, len=1, zigzag(30)=60.
        let stripe2_ints = [0b0100_1110u8, 0, 60];
        let stripe2 = SyntheticStripeSpec {
            rows: 2,
            streams: &[(0, 1, &stripe2_present), (1, 2, &stripe2_ints)],
            encodings: &[(2, None), (2, None), (2, None)],
            writer_timezone: None,
        };

        let multi_stripe_orc = build_synthetic_multi_stripe_orc_file(&types, &[stripe1, stripe2]);
        let df = read_synthetic_orc(
            "multi_stripe_nullable_struct",
            &multi_stripe_orc,
            DEFAULT_MAX_ORC_BYTES,
        )
        .expect("multi-stripe ORC with mixed non-null and nullable STRUCT stripes must succeed");
        assert_eq!(df.height(), 4);
        let col = df.column("obj").expect("obj column");
        assert_eq!(col.dtype(), &DataType::String);
        let values: Vec<Option<&str>> = col.str().expect("string col").iter().collect();
        assert_eq!(
            values,
            vec![
                Some(r#"{"a":10}"#),
                Some(r#"{"a":20}"#),
                Some(r#"{"a":30}"#),
                None,
            ]
        );

        // Empty (0-row) file with the same schema must have the exact same Polars dtype (String).
        let empty_orc = build_synthetic_multi_stripe_orc_file(&types, &[]);
        let empty_df =
            read_synthetic_orc("empty_nullable_struct", &empty_orc, DEFAULT_MAX_ORC_BYTES)
                .expect("0-row ORC with STRUCT column must succeed");
        assert_eq!(empty_df.height(), 0);
        assert_eq!(
            empty_df.column("obj").expect("obj col").dtype(),
            &DataType::String
        );
    }

    #[test]
    fn test_orc_zero_value_empty_bucket_statistics_accepted() {
        let types = vec![
            pb_orc_type(12, &[1], &["flag"], None, None),
            pb_orc_type(0, &[], &[], None, None),
        ];

        // 1. Standard Apache ORC output for 0-row BOOLEAN column: number_of_values = 0 + empty
        //    bucket_statistics {} in Footer.statistics must be ACCEPTED and load cleanly.
        let mut zero_col_stats = Vec::new();
        pb_varint_field(&mut zero_col_stats, 1, 0);
        pb_bytes_field(&mut zero_col_stats, 5, &[]);
        let empty_orc = build_synthetic_orc_with_stats(
            &types,
            None,
            &[zero_col_stats.clone(), zero_col_stats.clone()],
            &[],
        );
        let df_empty =
            read_synthetic_orc("zero_row_empty_bucket", &empty_orc, DEFAULT_MAX_ORC_BYTES).expect(
                "0-row ORC with number_of_values=0 and empty bucket_statistics must succeed",
            );
        assert_eq!(df_empty.height(), 0);

        // 2. All-null 2-row BOOLEAN column with omitted number_of_values (defaults to 0) + empty
        //    bucket_statistics {} in both Footer.statistics and Metadata.stripe_stats must succeed.
        let mut omitted_nov_stats = Vec::new();
        pb_bytes_field(&mut omitted_nov_stats, 5, &[]);
        pb_varint_field(&mut omitted_nov_stats, 10, 1); // has_null = true

        let all_null_present = [0xFFu8, 0x00]; // Byte RLE literal 1 byte 0x00 -> all null
        let stripe = SyntheticStripeSpec {
            rows: 2,
            streams: &[(0, 1, &all_null_present), (1, 1, &[])],
            encodings: &[(2, None), (2, None)],
            writer_timezone: None,
        };
        let mut stripe_stats = Vec::new();
        pb_bytes_field(&mut stripe_stats, 1, &zero_col_stats);
        pb_bytes_field(&mut stripe_stats, 1, &omitted_nov_stats);
        let mut metadata = Vec::new();
        pb_bytes_field(&mut metadata, 1, &stripe_stats);

        let all_null_orc = build_synthetic_orc_with_stats(
            &types,
            Some(&stripe),
            &[zero_col_stats, omitted_nov_stats],
            &metadata,
        );
        let df_null = read_synthetic_orc(
            "all_null_empty_bucket",
            &all_null_orc,
            DEFAULT_MAX_ORC_BYTES,
        )
        .expect("all-null BOOLEAN ORC with empty bucket_statistics must succeed");
        assert_eq!(df_null.height(), 2);
        assert_eq!(df_null.column("flag").expect("flag").null_count(), 2);

        // 3. Non-zero number_of_values (1) + empty bucket_statistics {} is STILL rejected.
        let mut bad_col_stats = Vec::new();
        pb_varint_field(&mut bad_col_stats, 1, 1);
        pb_bytes_field(&mut bad_col_stats, 5, &[]);
        let err = validate_orc_column_statistics(&bad_col_stats)
            .expect_err("number_of_values > 0 with empty bucket_statistics must be rejected");
        assert!(err.to_string().contains("bucket_statistics"));
    }

    #[test]
    fn test_orc_protobuf_encryption_and_type_attributes_amplification_rejected() {
        let small_types = vec![
            pb_orc_type(12, &[1], &["a"], None, None),
            pb_orc_type(4, &[], &[], None, None),
        ];

        // 1. Footer.encryption (tag 10) amplification bomb rejected before ArrowReaderBuilder.
        let mut enc_msg = Vec::new();
        for _ in 0..1_000 {
            pb_bytes_field(&mut enc_msg, 3, &[]); // repeated EncryptionVariant
        }
        let mut enc_footer = Vec::new();
        pb_varint_field(&mut enc_footer, 1, 3);
        pb_varint_field(&mut enc_footer, 2, 3);
        for ty in &small_types {
            pb_bytes_field(&mut enc_footer, 4, ty);
        }
        pb_bytes_field(&mut enc_footer, 10, &enc_msg);
        let err = parse_and_validate_orc_footer_types(&enc_footer, MAX_ORC_TAIL_SECTION_BYTES)
            .expect_err("Footer.encryption must be rejected");
        assert!(err.to_string().contains("Footer.encryption"));

        // 2. Type.attributes (tag 7): per-type cap (> MAX_ORC_COLUMNS) and cumulative budget cap.
        let mut attr_bomb_type = pb_orc_type(4, &[], &[], None, None);
        for _ in 0..=MAX_ORC_COLUMNS {
            pb_bytes_field(&mut attr_bomb_type, 7, &[]);
        }
        let mut attr_footer = Vec::new();
        pb_varint_field(&mut attr_footer, 1, 3);
        pb_varint_field(&mut attr_footer, 2, 3);
        pb_bytes_field(&mut attr_footer, 4, &small_types[0]);
        pb_bytes_field(&mut attr_footer, 4, &attr_bomb_type);
        let err = parse_and_validate_orc_footer_types(&attr_footer, MAX_ORC_TAIL_SECTION_BYTES)
            .expect_err("Type.attributes exceeding per-type cap must be rejected");
        assert!(err.to_string().contains("Type attributes count"));

        // Cumulative Type.attributes budget across multiple types (20 cols * 100 attrs * 64 B = 128 KiB > 64 KiB).
        let mut cum_attr_footer = Vec::new();
        pb_varint_field(&mut cum_attr_footer, 1, 3);
        pb_varint_field(&mut cum_attr_footer, 2, 3);
        let child_ids: Vec<u64> = (1..=20).collect();
        let names: Vec<String> = (0..20).map(|i| format!("c{i}")).collect();
        let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
        pb_bytes_field(
            &mut cum_attr_footer,
            4,
            &pb_orc_type(12, &child_ids, &name_refs, None, None),
        );
        let mut col_with_100_attrs = pb_orc_type(4, &[], &[], None, None);
        for _ in 0..100 {
            pb_bytes_field(&mut col_with_100_attrs, 7, &[]);
        }
        for _ in 0..20 {
            pb_bytes_field(&mut cum_attr_footer, 4, &col_with_100_attrs);
        }
        let err = parse_and_validate_orc_footer_types(&cum_attr_footer, 64 * 1024)
            .expect_err("cumulative Type.attributes exceeding budget must be rejected");
        assert!(err.to_string().contains("cumulative attributes"));

        // Valid Type.attributes (e.g. Iceberg field id) succeeds cleanly.
        let mut valid_attr_pair = Vec::new();
        pb_bytes_field(&mut valid_attr_pair, 1, b"iceberg.id");
        pb_bytes_field(&mut valid_attr_pair, 2, b"1");
        let mut valid_col_type = pb_orc_type(4, &[], &[], None, None);
        pb_bytes_field(&mut valid_col_type, 7, &valid_attr_pair);
        let valid_orc = build_synthetic_orc_file(&[small_types[0].clone(), valid_col_type], None);
        let df = read_synthetic_orc("valid_type_attrs", &valid_orc, DEFAULT_MAX_ORC_BYTES)
            .expect("valid ORC file with Type.attributes must succeed");
        assert_eq!(df.height(), 0);

        // 3. StripeInformation.encrypted_local_keys (tag 7) rejected before ArrowReaderBuilder.
        let mut bad_stripe_info = Vec::new();
        pb_varint_field(&mut bad_stripe_info, 1, 3);
        pb_varint_field(&mut bad_stripe_info, 5, 1);
        for _ in 0..100 {
            pb_bytes_field(&mut bad_stripe_info, 7, &[]);
        }
        let mut stripe_keys_footer = Vec::new();
        pb_varint_field(&mut stripe_keys_footer, 1, 3);
        pb_varint_field(&mut stripe_keys_footer, 2, 3);
        pb_bytes_field(&mut stripe_keys_footer, 3, &bad_stripe_info);
        for ty in &small_types {
            pb_bytes_field(&mut stripe_keys_footer, 4, ty);
        }
        let err =
            parse_and_validate_orc_footer_types(&stripe_keys_footer, MAX_ORC_TAIL_SECTION_BYTES)
                .expect_err("StripeInformation.encrypted_local_keys must be rejected");
        assert!(err.to_string().contains("encrypted_local_keys"));

        // 4. StripeFooter.encryption (tag 4) amplification bomb rejected before Stripe::new.
        let mut bad_sf = Vec::new();
        pb_bytes_field(&mut bad_sf, 2, &pb_orc_col_enc(2, None));
        pb_bytes_field(&mut bad_sf, 2, &pb_orc_col_enc(2, None));
        for _ in 0..1_000 {
            pb_bytes_field(&mut bad_sf, 4, &[]); // repeated StripeEncryptionVariant
        }
        let err =
            parse_orc_stripe_footer(&bad_sf).expect_err("StripeFooter.encryption must be rejected");
        assert!(err.to_string().contains("StripeFooter.encryption"));
    }

    #[test]
    fn test_orc_consecutive_and_total_zero_row_stripes_rejected_without_stack_overflow() {
        let types = vec![
            pb_orc_type(12, &[1], &["a"], None, None),
            pb_orc_type(3, &[], &[], None, None),
        ];
        let empty_stripe = SyntheticStripeSpec {
            rows: 0,
            streams: &[],
            encodings: &[(2, None), (2, None)],
            writer_timezone: None,
        };
        // RLE v2 Direct 8-bit, len=1, zigzag(7)=14.
        let one_row_int = [0b0100_1110u8, 0, 14];
        let one_row_stripe = SyntheticStripeSpec {
            rows: 1,
            streams: &[(1, 1, &one_row_int)],
            encodings: &[(2, None), (2, None)],
            writer_timezone: None,
        };

        // 1. 64 consecutive zero-row stripes (> MAX_CONSECUTIVE_EMPTY_ORC_STRIPES = 32) must fail
        //    cleanly before `ArrowReader` mutually recurses in `try_advance_stripe` <-> `next`.
        let consecutive_empty = vec![empty_stripe; 64];
        let consecutive_orc = build_synthetic_multi_stripe_orc_file(&types, &consecutive_empty);
        let err = read_synthetic_orc(
            "consecutive_empty_stripes",
            &consecutive_orc,
            DEFAULT_MAX_ORC_BYTES,
        )
        .expect_err("64 consecutive zero-row stripes must be rejected before builder.build()");
        assert!(err.to_string().contains("consecutive empty stripe"));

        // 2. Non-consecutive empty stripes exceeding MAX_EMPTY_ORC_STRIPES (129 empty interleaved
        //    with 1-row stripes) must also be rejected cleanly.
        let mut interleaved = Vec::with_capacity((MAX_EMPTY_ORC_STRIPES + 1) * 2);
        for _ in 0..=MAX_EMPTY_ORC_STRIPES {
            interleaved.push(empty_stripe);
            interleaved.push(one_row_stripe);
        }
        let interleaved_orc = build_synthetic_multi_stripe_orc_file(&types, &interleaved);
        let err = read_synthetic_orc(
            "excess_total_empty_stripes",
            &interleaved_orc,
            DEFAULT_MAX_ORC_BYTES,
        )
        .expect_err("excess total empty stripes must be rejected");
        assert!(err.to_string().contains("empty stripe count"));

        // 3. A small valid file with a single empty stripe followed by a 1-row stripe succeeds.
        let valid_orc =
            build_synthetic_multi_stripe_orc_file(&types, &[empty_stripe, one_row_stripe]);
        let df = read_synthetic_orc("single_empty_stripe", &valid_orc, DEFAULT_MAX_ORC_BYTES)
            .expect("single empty stripe followed by data stripe must succeed");
        assert_eq!(df.height(), 1);
    }

    #[test]
    fn test_orc_excess_stripes_and_quadratic_clone_work_rejected() {
        const NUM_COLS: usize = 80;
        const NUM_STRIPES: usize = 250;

        let small_types = vec![
            pb_orc_type(12, &[1], &["a"], None, None),
            pb_orc_type(3, &[], &[], None, None),
        ];
        // RLE v2 Direct 8-bit, len=1, zigzag(1)=2.
        let one_row_int = [0b0100_1110u8, 0, 2];
        let one_row_stripe = SyntheticStripeSpec {
            rows: 1,
            streams: &[(1, 1, &one_row_int)],
            encodings: &[(2, None), (2, None)],
            writer_timezone: None,
        };

        // 1. > MAX_ORC_STRIPES (2,049 stripes) rejected immediately in Footer prevalidation.
        let too_many_stripes = vec![one_row_stripe; MAX_ORC_STRIPES + 1];
        let excess_orc = build_synthetic_multi_stripe_orc_file(&small_types, &too_many_stripes);
        let err = read_synthetic_orc("excess_2049_stripes", &excess_orc, DEFAULT_MAX_ORC_BYTES)
            .expect_err("> MAX_ORC_STRIPES stripes must be rejected");
        assert!(err.to_string().contains("ORC Footer stripe count"));

        // 2. Quadratic `stripes * (stripes + total_col_stats)` > MAX_ORC_STRIPE_CLONE_WORK:
        //    250 stripes (<< 2,048) with 80 columns -> 20,000 col_stats (20,000 * 512 = 10.24 MiB
        //    << 64 MiB linear stats cap), but 250 * (250 + 20,000) = 5,062,500 > 4,000,000!
        let child_ids: Vec<u64> = (1..=NUM_COLS)
            .map(|i| u64::try_from(i).expect("col id"))
            .collect();
        let field_names: Vec<String> = (0..NUM_COLS).map(|i| format!("c{i}")).collect();
        let field_refs: Vec<&str> = field_names.iter().map(String::as_str).collect();
        let mut wide_types = Vec::with_capacity(1 + NUM_COLS);
        wide_types.push(pb_orc_type(12, &child_ids, &field_refs, None, None));
        for _ in 0..NUM_COLS {
            wide_types.push(pb_orc_type(4, &[], &[], None, None));
        }

        let mut footer = Vec::new();
        pb_varint_field(&mut footer, 1, 3);
        pb_varint_field(&mut footer, 2, 3);
        let mut stripe_info = Vec::new();
        pb_varint_field(&mut stripe_info, 1, 3);
        pb_varint_field(&mut stripe_info, 5, 1);
        for _ in 0..NUM_STRIPES {
            pb_bytes_field(&mut footer, 3, &stripe_info);
        }
        for ty in &wide_types {
            pb_bytes_field(&mut footer, 4, ty);
        }
        pb_varint_field(&mut footer, 6, u64::try_from(NUM_STRIPES).expect("rows"));

        let mut one_stripe_stats = Vec::new();
        for _ in 0..NUM_COLS {
            pb_bytes_field(&mut one_stripe_stats, 1, &[]);
        }
        let mut metadata = Vec::with_capacity(one_stripe_stats.len() * NUM_STRIPES);
        for _ in 0..NUM_STRIPES {
            pb_bytes_field(&mut metadata, 1, &one_stripe_stats);
        }

        let mut quad_file = b"ORC".to_vec();
        quad_file.extend_from_slice(&metadata);
        quad_file.extend_from_slice(&footer);
        let mut ps = Vec::new();
        pb_varint_field(&mut ps, 1, u64::try_from(footer.len()).expect("footer len"));
        pb_varint_field(&mut ps, 2, 0);
        pb_varint_field(&mut ps, 3, 256 * 1024);
        pb_varint_field(&mut ps, 5, u64::try_from(metadata.len()).expect("meta len"));
        pb_bytes_field(&mut ps, 8000, b"ORC");
        let ps_len = u8::try_from(ps.len()).expect("ps len");
        quad_file.extend_from_slice(&ps);
        quad_file.push(ps_len);

        let err = read_synthetic_orc("quad_stripe_clone_work", &quad_file, DEFAULT_MAX_ORC_BYTES)
            .expect_err("quadratic stripe * (stripe + col_stats) clone work must be rejected");
        assert!(err.to_string().contains("stripe metadata clone work"));

        // 3. Even with 0 column stats, 2,001 stripes (<= MAX_ORC_STRIPES) exceeds
        //    MAX_ORC_STRIPE_CLONE_WORK (2,001 * 2,001 = 4,004,001 > 4,000,000).
        let quad_no_stats =
            build_synthetic_multi_stripe_orc_file(&small_types, &vec![one_row_stripe; 2_001]);
        let err = read_synthetic_orc(
            "quad_stripe_no_stats",
            &quad_no_stats,
            DEFAULT_MAX_ORC_BYTES,
        )
        .expect_err("2,001 stripes exceeding quadratic clone-work cap must be rejected");
        assert!(err.to_string().contains("stripe metadata clone work"));
    }

    #[test]
    fn test_orc_deeply_nested_empty_lists_end_to_end() {
        // End-to-end ORC file with `LIST<LIST<...40 levels...<INT>>>` and 50,000 empty inner
        // lists: flattened `convert_list_like` allocates O(depth) Series instead of O(len * depth).
        const DEPTH: usize = 40;
        const NUM_LISTS: usize = 50_000;

        let mut types = Vec::with_capacity(DEPTH + 2);
        types.push(pb_orc_type(12, &[1], &["deep"], None, None));
        for level in 1..=DEPTH {
            let child = u64::try_from(level + 1).expect("child");
            types.push(pb_orc_type(10, &[child], &[], None, None));
        }
        types.push(pb_orc_type(3, &[], &[], None, None));

        // Outer LIST (col 1) LENGTH stream: 50,000 zeros encoded as RLE v1 runs of 130 zeros
        // (`header = 127` -> repeat 130, `delta = 0`, `base = 0`).
        let mut len_stream = Vec::new();
        let mut rem = NUM_LISTS;
        while rem >= 3 {
            let run = rem.min(130);
            len_stream.push(u8::try_from(run - 3).expect("rle1 run"));
            len_stream.push(0); // delta = 0
            len_stream.push(0); // base = 0
            rem -= run;
        }
        if rem > 0 {
            // Literal run of `rem` zeros: header = (-rem) as i8 as u8.
            let neg = i8::try_from(rem).expect("rem").wrapping_neg();
            len_stream.push(neg.cast_unsigned());
            len_stream.resize(len_stream.len() + rem, 0);
        }

        let mut streams: Vec<(u64, u64, &[u8])> = Vec::with_capacity(DEPTH + 1);
        streams.push((2, 1, &len_stream));
        for col in 2..=DEPTH {
            streams.push((2, u64::try_from(col).expect("col"), &[]));
        }
        streams.push((1, u64::try_from(DEPTH + 1).expect("leaf"), &[]));
        let encodings = vec![(0u64, None); DEPTH + 2]; // DIRECT RLE v1

        let stripe = SyntheticStripeSpec {
            rows: u64::try_from(NUM_LISTS).expect("rows"),
            streams: &streams,
            encodings: &encodings,
            writer_timezone: None,
        };
        let orc_bytes = build_synthetic_orc_file(&types, Some(&stripe));
        let df = read_synthetic_orc("deep_nested_empty_lists", &orc_bytes, DEFAULT_MAX_ORC_BYTES)
            .expect("deeply nested empty LIST ORC file must load cleanly without OOM");
        assert_eq!(df.height(), NUM_LISTS);
        let mut expected_dtype = PolarsDataType::Int32;
        for _ in 0..DEPTH {
            expected_dtype = PolarsDataType::List(Box::new(expected_dtype));
        }
        assert_eq!(
            df.column("deep").expect("col deep").dtype(),
            &expected_dtype
        );
    }

    #[test]
    fn test_orc_nested_list_conversion_values_nulls_slicing_and_logical_types() {
        use arrow_array::builder::{Date32Builder, Int32Builder, LargeListBuilder, ListBuilder};
        use polars::datatypes::AnyValue;

        // 1. Valid nested `List<List<Int32>>` with mixed non-empty, empty, and null lists, plus
        //    slicing (`first_offset > 0`) and a null entry with non-empty underlying child span.
        let mut outer = ListBuilder::new(ListBuilder::new(Int32Builder::new()));
        // Row 0 (will be sliced off): [[99]]
        outer.values().values().append_value(99);
        outer.values().append(true);
        outer.append(true);
        // Row 1: [[1, null], []]
        outer.values().values().append_value(1);
        outer.values().values().append_null();
        outer.values().append(true);
        outer.values().append(true);
        outer.append(true);
        // Row 2: []
        outer.append(true);
        // Row 3: NULL with non-empty underlying child span ([[2], [77]])!
        outer.values().values().append_value(2);
        outer.values().append(true);
        outer.values().values().append_value(77);
        outer.values().append(true);
        outer.append(false);
        // Row 4: [[3]]
        outer.values().values().append_value(3);
        outer.values().append(true);
        outer.append(true);

        let outer_full = outer.finish();
        let sliced = outer_full.slice(1, 4);

        let nested = arrow_column_to_series(PlSmallStr::from("nested"), &sliced)
            .expect("nested sliced List<List<Int32>> with non-empty null span must convert");
        assert_eq!(nested.len(), 4);
        assert_eq!(
            nested.dtype(),
            &PolarsDataType::List(Box::new(PolarsDataType::List(Box::new(
                PolarsDataType::Int32
            ))))
        );
        // Row 0: [[1, null], []]
        let AnyValue::List(row0) = nested.get(0).expect("row0") else {
            panic!("expected List at row 0");
        };
        assert_eq!(row0.len(), 2);
        let AnyValue::List(row0_0) = row0.get(0).expect("row0[0]") else {
            panic!("expected inner List at row0[0]");
        };
        assert_eq!(row0_0.get(0).expect("v0"), AnyValue::Int32(1));
        assert_eq!(row0_0.get(1).expect("v1"), AnyValue::Null);
        let AnyValue::List(row0_1) = row0.get(1).expect("row0[1]") else {
            panic!("expected inner List at row0[1]");
        };
        assert_eq!(row0_1.len(), 0);
        // Row 1: []
        let AnyValue::List(row1) = nested.get(1).expect("row1") else {
            panic!("expected List at row 1");
        };
        assert_eq!(row1.len(), 0);
        // Row 2: Null
        assert_eq!(nested.get(2).expect("row2"), AnyValue::Null);
        // Row 3: [[3]]
        let AnyValue::List(row3) = nested.get(3).expect("row3") else {
            panic!("expected List at row 3");
        };
        assert_eq!(row3.len(), 1);
        let AnyValue::List(row3_0) = row3.get(0).expect("row3[0]") else {
            panic!("expected inner List at row3[0]");
        };
        assert_eq!(row3_0.get(0).expect("v3"), AnyValue::Int32(3));

        // 2. Logical dtype preservation inside `LargeList<Date32>`.
        let mut date_builder = LargeListBuilder::new(Date32Builder::new());
        date_builder.values().append_value(10);
        date_builder.values().append_null();
        date_builder.append(true);
        date_builder.append(false);
        date_builder.values().append_value(20);
        date_builder.append(true);
        let date_list = date_builder.finish();
        let date_series = arrow_column_to_series(PlSmallStr::from("dates"), &date_list)
            .expect("LargeList<Date32> must preserve logical Date dtype");
        assert_eq!(
            date_series.dtype(),
            &PolarsDataType::List(Box::new(PolarsDataType::Date))
        );
        assert_eq!(date_series.len(), 3);
        let AnyValue::List(d0) = date_series.get(0).expect("d0") else {
            panic!("expected List at d0");
        };
        assert_eq!(d0.get(0).expect("d0[0]"), AnyValue::Date(10));
        assert_eq!(d0.get(1).expect("d0[1]"), AnyValue::Null);
        assert_eq!(date_series.get(1).expect("d1"), AnyValue::Null);
        let AnyValue::List(d2) = date_series.get(2).expect("d2") else {
            panic!("expected List at d2");
        };
        assert_eq!(d2.get(0).expect("d2[0]"), AnyValue::Date(20));
    }

    fn lz4_literal_chunk(literal: &[u8]) -> Vec<u8> {
        assert!(!literal.is_empty() && literal.len() <= 14);
        let mut raw = Vec::with_capacity(1 + literal.len());
        raw.push(u8::try_from(literal.len() << 4).expect("token"));
        raw.extend_from_slice(literal);
        orc_compressed_block(&raw)
    }

    fn build_synthetic_lz4_single_int_orc(data_stream: &[u8], block_size: u64) -> Vec<u8> {
        let types = vec![
            pb_orc_type(12, &[1], &["a"], None, None),
            pb_orc_type(3, &[], &[], None, None),
        ];
        let mut sf_raw = Vec::new();
        pb_bytes_field(
            &mut sf_raw,
            1,
            &pb_orc_stream(1, 1, u64::try_from(data_stream.len()).expect("len")),
        );
        pb_bytes_field(&mut sf_raw, 2, &pb_orc_col_enc(2, None));
        pb_bytes_field(&mut sf_raw, 2, &pb_orc_col_enc(2, None));
        let sf_chunk = orc_original_block(&sf_raw);

        let mut footer_raw = Vec::new();
        pb_varint_field(&mut footer_raw, 1, 3);
        pb_varint_field(
            &mut footer_raw,
            2,
            u64::try_from(3 + data_stream.len() + sf_chunk.len()).expect("content len"),
        );
        let mut stripe_info = Vec::new();
        pb_varint_field(&mut stripe_info, 1, 3);
        pb_varint_field(&mut stripe_info, 2, 0);
        pb_varint_field(
            &mut stripe_info,
            3,
            u64::try_from(data_stream.len()).expect("data len"),
        );
        pb_varint_field(
            &mut stripe_info,
            4,
            u64::try_from(sf_chunk.len()).expect("sf len"),
        );
        pb_varint_field(&mut stripe_info, 5, 1);
        pb_bytes_field(&mut footer_raw, 3, &stripe_info);
        for ty in &types {
            pb_bytes_field(&mut footer_raw, 4, ty);
        }
        pb_varint_field(&mut footer_raw, 6, 1);
        let footer_chunk = orc_original_block(&footer_raw);

        let mut file = b"ORC".to_vec();
        file.extend_from_slice(data_stream);
        file.extend_from_slice(&sf_chunk);
        file.extend_from_slice(&footer_chunk);
        let mut ps = Vec::new();
        pb_varint_field(
            &mut ps,
            1,
            u64::try_from(footer_chunk.len()).expect("footer len"),
        );
        pb_varint_field(&mut ps, 2, 4); // CompressionKind::Lz4
        pb_varint_field(&mut ps, 3, block_size);
        pb_varint_field(&mut ps, 5, 0);
        pb_bytes_field(&mut ps, 8000, b"ORC");
        let ps_len = u8::try_from(ps.len()).expect("ps len");
        file.extend_from_slice(&ps);
        file.push(ps_len);
        file
    }

    #[test]
    fn test_orc_lz4_small_chunk_large_block_size_bomb_rejected_and_valid_lz4_allowed() {
        // 1. `compression_block_size = 1 << 23` (8 MiB, exceeding MAX_ORC_BLOCK_SIZE = (1 << 23) - 1)
        //    must be rejected in PostScript prevalidation.
        let oversized =
            build_synthetic_lz4_single_int_orc(&lz4_literal_chunk(&[0b0100_1110, 0, 84]), 1 << 23);
        let err = read_synthetic_orc("lz4_oversized_block", &oversized, DEFAULT_MAX_ORC_BYTES)
            .expect_err("compression_block_size >= 1 << 23 must be rejected");
        assert!(err.to_string().contains("compression block size"));

        // 2. Many tiny compressed LZ4 chunks with `block_size = MAX_ORC_BLOCK_SIZE` (~8 MiB):
        //    10 chunks in a tail section (10 * 8 MiB = 80 MiB > 64 MiB tail budget) rejected by
        //    `decompress_orc_compressed_slice`.
        let mut tail_bomb = Vec::new();
        for _ in 0..10 {
            tail_bomb.extend_from_slice(&lz4_literal_chunk(b"a"));
        }
        let err = decompress_orc_compressed_slice(
            &tail_bomb,
            4,
            MAX_ORC_BLOCK_SIZE,
            MAX_ORC_TAIL_SECTION_BYTES,
            "footer",
        )
        .expect_err("10 tiny LZ4 chunks with 8 MiB block_size must exceed 64 MiB tail budget");
        assert!(err.to_string().contains("LZ4 decompression allocation"));

        // 3. End-to-end ORC file with 80 tiny compressed LZ4 chunks in a stripe stream and
        //    `block_size = MAX_ORC_BLOCK_SIZE` (80 * 8 MiB ~= 640 MiB > 512 MiB budget) rejected.
        let mut stripe_lz4_stream = Vec::new();
        for _ in 0..80 {
            stripe_lz4_stream.extend_from_slice(&lz4_literal_chunk(&[0x00]));
        }
        let stripe_bomb_file =
            build_synthetic_lz4_single_int_orc(&stripe_lz4_stream, MAX_ORC_BLOCK_SIZE);
        let err = read_synthetic_orc(
            "lz4_stripe_zero_fill_bomb",
            &stripe_bomb_file,
            DEFAULT_MAX_ORC_BYTES,
        )
        .expect_err("80 tiny LZ4 stripe chunks with 8 MiB block_size must be rejected");
        assert!(err.to_string().contains("LZ4 decompression allocation"));

        // 4. Valid LZ4-compressed ORC file (with LZ4-compressed INT data stream, 256 KiB block
        //    size) loads cleanly end-to-end and returns the exact integer value 42.
        //    RLE v2 Direct 8-bit, len=1, zigzag(42)=84 -> [0b0100_1110, 0, 84].
        let valid_lz4_file = build_synthetic_lz4_single_int_orc(
            &lz4_literal_chunk(&[0b0100_1110, 0, 84]),
            DEFAULT_ORC_BLOCK_SIZE,
        );
        let df = read_synthetic_orc("lz4_valid_int", &valid_lz4_file, DEFAULT_MAX_ORC_BYTES)
            .expect("valid LZ4-compressed ORC file must succeed");
        assert_eq!(df.height(), 1);
        assert_eq!(
            df.column("a").expect("col a").i32().expect("i32").get(0),
            Some(42)
        );
    }

    #[test]
    fn test_orc_decimal_zero_precision_nonzero_scale_and_binary_dict_stream() {
        // 1. DECIMAL(0, scale > 0) must be rejected.
        let bad_dec_types = vec![
            pb_orc_type(12, &[1], &["d"], None, None),
            pb_orc_type(14, &[], &[], Some(0), Some(2)),
        ];
        let bad_dec_orc = build_synthetic_orc_file(&bad_dec_types, None);
        let err = read_synthetic_orc("dec_prec0_scale2", &bad_dec_orc, DEFAULT_MAX_ORC_BYTES)
            .expect_err("DECIMAL(0, 2) must be rejected");
        assert!(err.to_string().contains("DECIMAL"));

        // 2. BINARY (kind 8) with DICTIONARY_V2 encoding (3) reads `Kind::Data` (1), not
        //    `Kind::DictionaryData` (3), so a valid 1-row binary column with `Kind::Data` succeeds.
        let bin_types = vec![
            pb_orc_type(12, &[1], &["b"], None, None),
            pb_orc_type(8, &[], &[], None, None),
        ];
        // RLE v2 Direct 8-bit unsigned, len=1, value=2 (2 bytes of binary data `b"hi"`).
        let bin_len = [0b0100_1110u8, 0, 2];
        let bin_data = b"hi";
        let stripe = SyntheticStripeSpec {
            rows: 1,
            streams: &[(1, 1, bin_data), (2, 1, &bin_len)],
            encodings: &[(2, None), (3, Some(0))],
            writer_timezone: None,
        };
        let bin_orc = build_synthetic_orc_file(&bin_types, Some(&stripe));
        let df = read_synthetic_orc("binary_dict_enc", &bin_orc, DEFAULT_MAX_ORC_BYTES)
            .expect("BINARY column using Kind::Data with dictionary encoding must succeed");
        assert_eq!(df.height(), 1);
        assert_eq!(
            df.column("b")
                .expect("col b")
                .binary()
                .expect("binary")
                .get(0),
            Some(&b"hi"[..])
        );
    }

    fn build_synthetic_zstd_single_int_orc(data_stream: &[u8], block_size: u64) -> Vec<u8> {
        let types = vec![
            pb_orc_type(12, &[1], &["a"], None, None),
            pb_orc_type(3, &[], &[], None, None),
        ];
        let mut sf_raw = Vec::new();
        pb_bytes_field(
            &mut sf_raw,
            1,
            &pb_orc_stream(1, 1, u64::try_from(data_stream.len()).expect("len")),
        );
        pb_bytes_field(&mut sf_raw, 2, &pb_orc_col_enc(2, None));
        pb_bytes_field(&mut sf_raw, 2, &pb_orc_col_enc(2, None));
        let sf_chunk = orc_original_block(&sf_raw);

        let mut footer_raw = Vec::new();
        pb_varint_field(&mut footer_raw, 1, 3);
        pb_varint_field(
            &mut footer_raw,
            2,
            u64::try_from(3 + data_stream.len() + sf_chunk.len()).expect("content len"),
        );
        let mut stripe_info = Vec::new();
        pb_varint_field(&mut stripe_info, 1, 3);
        pb_varint_field(&mut stripe_info, 2, 0);
        pb_varint_field(
            &mut stripe_info,
            3,
            u64::try_from(data_stream.len()).expect("data len"),
        );
        pb_varint_field(
            &mut stripe_info,
            4,
            u64::try_from(sf_chunk.len()).expect("sf len"),
        );
        pb_varint_field(&mut stripe_info, 5, 1);
        pb_bytes_field(&mut footer_raw, 3, &stripe_info);
        for ty in &types {
            pb_bytes_field(&mut footer_raw, 4, ty);
        }
        pb_varint_field(&mut footer_raw, 6, 1);
        let footer_chunk = orc_original_block(&footer_raw);

        let mut file = b"ORC".to_vec();
        file.extend_from_slice(data_stream);
        file.extend_from_slice(&sf_chunk);
        file.extend_from_slice(&footer_chunk);
        let mut ps = Vec::new();
        pb_varint_field(
            &mut ps,
            1,
            u64::try_from(footer_chunk.len()).expect("footer len"),
        );
        pb_varint_field(&mut ps, 2, 5); // CompressionKind::Zstd
        pb_varint_field(&mut ps, 3, block_size);
        pb_varint_field(&mut ps, 5, 0);
        pb_bytes_field(&mut ps, 8000, b"ORC");
        let ps_len = u8::try_from(ps.len()).expect("ps len");
        file.extend_from_slice(&ps);
        file.push(ps_len);
        file
    }

    #[test]
    fn test_orc_zstd_large_window_allocation_amplification_rejected_and_valid_zstd_allowed() {
        // 10-byte ZSTD frame: magic 0xFD2FB528, FHD=0x00 (Single_Segment=0, FCS=UNKNOWN),
        // Window_Descriptor=0x88 (exponent=17 -> windowLog=27, 128 MiB), 1-byte raw last block.
        let win27_frame: [u8; 10] = [0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x88, 0x09, 0x00, 0x00, 0x00];
        let win27_chunk = orc_compressed_block(&win27_frame);

        // 1. Single `windowLog = 27` chunk rejected under tight `max_decompressed_bytes` (64 KiB)
        //    and under default 512 MiB budget without allocating 128 MiB.
        let single_win27_orc =
            build_synthetic_zstd_single_int_orc(&win27_chunk, DEFAULT_ORC_BLOCK_SIZE);
        let err = read_synthetic_orc("zstd_win27_tight", &single_win27_orc, 64 * 1024)
            .expect_err("single windowLog=27 ZSTD chunk must fail under 64 KiB budget");
        assert!(err.to_string().contains("Zstd frame window size"));

        let err = read_synthetic_orc(
            "zstd_win27_default",
            &single_win27_orc,
            DEFAULT_MAX_ORC_BYTES,
        )
        .expect_err("single windowLog=27 ZSTD chunk must fail under default budget");
        assert!(err.to_string().contains("Zstd frame window size"));

        // 2. Repeated `windowLog = 23` (8 MiB window, Window_Descriptor=0x68, unknown FCS ->
        //    ~8.38 MiB alloc per chunk) rejected by budget accounting in both tail and stripe.
        let win23_frame: [u8; 10] = [0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x68, 0x09, 0x00, 0x00, 0x00];
        let win23_chunk = orc_compressed_block(&win23_frame);

        // 10 chunks in a tail section (~83.8 MiB > 64 MiB tail budget) rejected.
        let mut tail_win23 = Vec::new();
        for _ in 0..10 {
            tail_win23.extend_from_slice(&win23_chunk);
        }
        let err = decompress_orc_compressed_slice(
            &tail_win23,
            5,
            DEFAULT_ORC_BLOCK_SIZE,
            MAX_ORC_TAIL_SECTION_BYTES,
            "footer",
        )
        .expect_err("10 tiny windowLog=23 ZSTD chunks must exceed 64 MiB tail budget");
        assert!(err.to_string().contains("Zstd decompression allocation"));

        // 70 chunks in a stripe stream (~586 MiB > 512 MiB default budget) rejected.
        let mut stripe_win23 = Vec::new();
        for _ in 0..70 {
            stripe_win23.extend_from_slice(&win23_chunk);
        }
        let stripe_win23_orc =
            build_synthetic_zstd_single_int_orc(&stripe_win23, DEFAULT_ORC_BLOCK_SIZE);
        let err = read_synthetic_orc(
            "zstd_win23_repeated",
            &stripe_win23_orc,
            DEFAULT_MAX_ORC_BYTES,
        )
        .expect_err("70 tiny windowLog=23 ZSTD chunks must exceed 512 MiB default budget");
        assert!(err.to_string().contains("Zstd decompression allocation"));

        // 3. Concatenated frames inside a single chunk (valid small frame + skippable frame +
        //    `windowLog = 27` bomb frame) rejected cleanly before decoding.
        let small_valid = zstd::bulk::compress(b"x", 0).expect("compress");
        let mut concat_bomb = Vec::new();
        concat_bomb.extend_from_slice(&small_valid);
        concat_bomb.extend_from_slice(&[0x50, 0x2A, 0x4D, 0x18]); // skippable frame magic 0x184D2A50
        concat_bomb.extend_from_slice(&[0x02, 0x00, 0x00, 0x00]); // skippable payload len = 2
        concat_bomb.extend_from_slice(&[0xAA, 0xBB]);
        concat_bomb.extend_from_slice(&win27_frame);
        let concat_chunk = orc_compressed_block(&concat_bomb);
        let err = decompress_orc_compressed_slice(
            &concat_chunk,
            5,
            DEFAULT_ORC_BLOCK_SIZE,
            MAX_ORC_TAIL_SECTION_BYTES,
            "footer",
        )
        .expect_err("concatenated ZSTD chunk containing windowLog=27 frame must be rejected");
        assert!(err.to_string().contains("Zstd frame window size"));

        // 4. Valid ZSTD-compressed ORC file (RLE v2 Direct 8-bit, len=1, zigzag(42)=84) succeeds
        //    end-to-end under both default and tight 64 KiB budgets.
        let zstd_int_payload = zstd::bulk::compress(&[0b0100_1110, 0, 84], 0).expect("compress");
        let valid_zstd_orc = build_synthetic_zstd_single_int_orc(
            &orc_compressed_block(&zstd_int_payload),
            DEFAULT_ORC_BLOCK_SIZE,
        );
        for (tag, limit) in [
            ("zstd_valid_default", DEFAULT_MAX_ORC_BYTES),
            ("zstd_valid_tight_64k", 64 * 1024),
        ] {
            let df = read_synthetic_orc(tag, &valid_zstd_orc, limit)
                .expect("valid ZSTD-compressed ORC file must succeed");
            assert_eq!(df.height(), 1);
            assert_eq!(
                df.column("a").expect("col a").i32().expect("i32").get(0),
                Some(42)
            );
        }
    }

    fn build_synthetic_compressed_single_int_orc(
        compression_kind: u64,
        data_stream: &[u8],
        block_size: u64,
    ) -> Vec<u8> {
        let types = vec![
            pb_orc_type(12, &[1], &["a"], None, None),
            pb_orc_type(4, &[], &[], None, None),
        ];
        let mut sf_raw = Vec::new();
        pb_bytes_field(
            &mut sf_raw,
            1,
            &pb_orc_stream(1, 1, u64::try_from(data_stream.len()).expect("len")),
        );
        pb_bytes_field(&mut sf_raw, 2, &pb_orc_col_enc(2, None));
        pb_bytes_field(&mut sf_raw, 2, &pb_orc_col_enc(2, None));
        let sf_chunk = orc_original_block(&sf_raw);

        let mut footer_raw = Vec::new();
        pb_varint_field(&mut footer_raw, 1, 3);
        pb_varint_field(
            &mut footer_raw,
            2,
            u64::try_from(3 + data_stream.len() + sf_chunk.len()).expect("content len"),
        );
        let mut stripe_info = Vec::new();
        pb_varint_field(&mut stripe_info, 1, 3);
        pb_varint_field(&mut stripe_info, 2, 0);
        pb_varint_field(
            &mut stripe_info,
            3,
            u64::try_from(data_stream.len()).expect("data len"),
        );
        pb_varint_field(
            &mut stripe_info,
            4,
            u64::try_from(sf_chunk.len()).expect("sf len"),
        );
        pb_varint_field(&mut stripe_info, 5, 1);
        pb_bytes_field(&mut footer_raw, 3, &stripe_info);
        for ty in &types {
            pb_bytes_field(&mut footer_raw, 4, ty);
        }
        pb_varint_field(&mut footer_raw, 6, 1);
        let footer_chunk = orc_original_block(&footer_raw);

        let mut file = b"ORC".to_vec();
        file.extend_from_slice(data_stream);
        file.extend_from_slice(&sf_chunk);
        file.extend_from_slice(&footer_chunk);
        let mut ps = Vec::new();
        pb_varint_field(
            &mut ps,
            1,
            u64::try_from(footer_chunk.len()).expect("footer len"),
        );
        pb_varint_field(&mut ps, 2, compression_kind);
        pb_varint_field(&mut ps, 3, block_size);
        pb_varint_field(&mut ps, 5, 0);
        pb_bytes_field(&mut ps, 8000, b"ORC");
        let ps_len = u8::try_from(ps.len()).expect("ps len");
        file.extend_from_slice(&ps);
        file.push(ps_len);
        file
    }

    #[test]
    fn test_orc_zlib_empty_stored_blocks_and_zstd_skippable_frame_raw_budget_rejected() {
        // 1. ZLIB raw deflate stream with 20,000 empty stored deflate blocks (100,000 raw bytes)
        //    followed by a final 3-byte stored block -> decompresses to 3 bytes, yet raw stream
        //    is ~100 KiB > 64 KiB budget.
        let mut zlib_empty_blocks = Vec::with_capacity(20_000 * 5 + 8);
        for _ in 0..20_000 {
            // BFINAL=0, BTYPE=00 (stored), LEN=0, NLEN=0xFFFF
            zlib_empty_blocks.extend_from_slice(&[0x00, 0x00, 0x00, 0xFF, 0xFF]);
        }
        // Final stored block: BFINAL=1, BTYPE=00, LEN=3, NLEN=!3, payload=[0b0100_1110, 0, 84]
        zlib_empty_blocks.extend_from_slice(&[0x01, 0x03, 0x00, 0xFC, 0xFF, 0b0100_1110, 0, 84]);
        let zlib_chunk = orc_compressed_block(&zlib_empty_blocks);
        let zlib_orc =
            build_synthetic_compressed_single_int_orc(1, &zlib_chunk, DEFAULT_ORC_BLOCK_SIZE);
        let err = read_synthetic_orc("zlib_empty_stored_raw_budget", &zlib_orc, 64 * 1024)
            .expect_err("100 KiB ZLIB empty stored blocks must be rejected under 64 KiB budget");
        assert!(err.to_string().contains("exceeds maximum allowed"));

        // Also rejected when used inside a compressed tail slice under 64 KiB budget.
        let err = decompress_orc_compressed_slice(
            &zlib_chunk,
            1,
            DEFAULT_ORC_BLOCK_SIZE,
            64 * 1024,
            "footer",
        )
        .expect_err("100 KiB ZLIB tail chunk must be rejected under 64 KiB budget");
        assert!(err.to_string().contains("exceeds maximum allowed budget"));

        // 2. ZSTD stream containing a 100 KiB skippable frame + 3-byte valid frame -> decompresses
        //    to 3 bytes, yet raw stream is ~100 KiB > 64 KiB budget.
        let small_zstd = zstd::bulk::compress(&[0b0100_1110, 0, 84], 0).expect("compress");
        let mut zstd_skip_payload = Vec::with_capacity(8 + 100_000 + small_zstd.len());
        zstd_skip_payload.extend_from_slice(&[0x50, 0x2A, 0x4D, 0x18]); // magic 0x184D2A50 LE
        zstd_skip_payload.extend_from_slice(&[0xA0, 0x86, 0x01, 0x00]); // frame_size = 100_000 LE
        zstd_skip_payload.resize(8 + 100_000, 0);
        zstd_skip_payload.extend_from_slice(&small_zstd);
        let zstd_skip_chunk = orc_compressed_block(&zstd_skip_payload);
        let zstd_orc =
            build_synthetic_compressed_single_int_orc(5, &zstd_skip_chunk, DEFAULT_ORC_BLOCK_SIZE);
        let err = read_synthetic_orc("zstd_skippable_raw_budget", &zstd_orc, 64 * 1024)
            .expect_err("100 KiB ZSTD skippable frame must be rejected under 64 KiB budget");
        assert!(err.to_string().contains("exceeds maximum allowed"));

        let err = decompress_orc_compressed_slice(
            &zstd_skip_chunk,
            5,
            DEFAULT_ORC_BLOCK_SIZE,
            64 * 1024,
            "footer",
        )
        .expect_err("100 KiB ZSTD skippable tail chunk must be rejected under 64 KiB budget");
        assert!(err.to_string().contains("exceeds maximum allowed budget"));
    }

    #[test]
    fn test_orc_tail_and_stripe_footer_exceeding_small_budget_rejected_before_alloc() {
        // 1. Tail Footer length > small `max_decompressed_bytes` (64 KiB) rejected cleanly before
        //    allocating the raw footer buffer.
        let mut big_footer_file = b"ORC".to_vec();
        let footer_bytes = vec![0u8; 100 * 1024];
        big_footer_file.extend_from_slice(&footer_bytes);
        let mut ps = Vec::new();
        pb_varint_field(
            &mut ps,
            1,
            u64::try_from(footer_bytes.len()).expect("footer len"),
        );
        pb_varint_field(&mut ps, 2, 0); // NONE
        pb_varint_field(&mut ps, 5, 0);
        pb_bytes_field(&mut ps, 8000, b"ORC");
        big_footer_file.extend_from_slice(&ps);
        big_footer_file.push(u8::try_from(ps.len()).expect("ps len"));
        let err = read_synthetic_orc("tail_footer_small_budget", &big_footer_file, 64 * 1024)
            .expect_err("100 KiB Footer must be rejected under 64 KiB budget");
        assert!(err.to_string().contains("ORC footer size"));

        // 2. Tail Metadata length > small `max_decompressed_bytes` (64 KiB) rejected cleanly
        //    before allocating the raw metadata buffer.
        let types = vec![
            pb_orc_type(12, &[1], &["a"], None, None),
            pb_orc_type(4, &[], &[], None, None),
        ];
        let mut valid_footer = Vec::new();
        pb_varint_field(&mut valid_footer, 1, 3);
        pb_varint_field(&mut valid_footer, 2, 3);
        for ty in &types {
            pb_bytes_field(&mut valid_footer, 4, ty);
        }
        pb_varint_field(&mut valid_footer, 6, 0);

        let mut big_meta_file = b"ORC".to_vec();
        let meta_bytes = vec![0u8; 100 * 1024];
        big_meta_file.extend_from_slice(&meta_bytes);
        big_meta_file.extend_from_slice(&valid_footer);
        let mut ps_meta = Vec::new();
        pb_varint_field(
            &mut ps_meta,
            1,
            u64::try_from(valid_footer.len()).expect("footer len"),
        );
        pb_varint_field(&mut ps_meta, 2, 0);
        pb_varint_field(
            &mut ps_meta,
            5,
            u64::try_from(meta_bytes.len()).expect("meta len"),
        );
        pb_bytes_field(&mut ps_meta, 8000, b"ORC");
        big_meta_file.extend_from_slice(&ps_meta);
        big_meta_file.push(u8::try_from(ps_meta.len()).expect("ps len"));
        let err = read_synthetic_orc("tail_meta_small_budget", &big_meta_file, 64 * 1024)
            .expect_err("100 KiB Metadata must be rejected under 64 KiB budget");
        assert!(err.to_string().contains("ORC metadata size"));

        // 3. StripeFooter length > small `max_decompressed_bytes` (64 KiB) rejected cleanly
        //    before allocating the raw stripe footer buffer.
        let mut big_sf_file = b"ORC".to_vec();
        let sf_bytes = vec![0u8; 100 * 1024];
        big_sf_file.extend_from_slice(&sf_bytes);
        let mut sf_footer = Vec::new();
        pb_varint_field(&mut sf_footer, 1, 3);
        pb_varint_field(
            &mut sf_footer,
            2,
            u64::try_from(3 + sf_bytes.len()).expect("content len"),
        );
        let mut stripe_info = Vec::new();
        pb_varint_field(&mut stripe_info, 1, 3);
        pb_varint_field(&mut stripe_info, 2, 0);
        pb_varint_field(&mut stripe_info, 3, 0);
        pb_varint_field(
            &mut stripe_info,
            4,
            u64::try_from(sf_bytes.len()).expect("sf len"),
        );
        pb_varint_field(&mut stripe_info, 5, 1);
        pb_bytes_field(&mut sf_footer, 3, &stripe_info);
        for ty in &types {
            pb_bytes_field(&mut sf_footer, 4, ty);
        }
        pb_varint_field(&mut sf_footer, 6, 1);
        big_sf_file.extend_from_slice(&sf_footer);
        let mut ps_sf = Vec::new();
        pb_varint_field(
            &mut ps_sf,
            1,
            u64::try_from(sf_footer.len()).expect("footer len"),
        );
        pb_varint_field(&mut ps_sf, 2, 0);
        pb_varint_field(&mut ps_sf, 5, 0);
        pb_bytes_field(&mut ps_sf, 8000, b"ORC");
        big_sf_file.extend_from_slice(&ps_sf);
        big_sf_file.push(u8::try_from(ps_sf.len()).expect("ps len"));
        let err = read_synthetic_orc("stripe_footer_small_budget", &big_sf_file, 64 * 1024)
            .expect_err("100 KiB StripeFooter must be rejected under 64 KiB budget");
        assert!(err.to_string().contains("exceeds maximum allowed budget"));
    }

    #[test]
    fn test_orc_bucket_statistics_packed_varint_amplification_rejected() {
        // 1. Single packed `BucketStatistics.count` with `MAX_ORC_BUCKET_STATISTICS_ENTRIES + 1`
        //    zero varint bytes (8x-16x prost Vec<u64> amplification) rejected directly and via Footer.
        let mut bucket_msg = Vec::new();
        pb_bytes_field(
            &mut bucket_msg,
            1,
            &vec![0u8; MAX_ORC_BUCKET_STATISTICS_ENTRIES + 1],
        );
        let mut col_stats = Vec::new();
        pb_varint_field(&mut col_stats, 1, 1);
        pb_bytes_field(&mut col_stats, 5, &bucket_msg);
        let err = validate_orc_column_statistics(&col_stats)
            .expect_err("oversized packed BucketStatistics.count must be rejected");
        assert!(
            err.to_string()
                .contains("BucketStatistics count entry count")
        );

        // 2. Repeated field 5 `bucket_statistics` submessages that individually fit under the cap
        //    but merge past `MAX_ORC_BUCKET_STATISTICS_ENTRIES` are rejected.
        let mut half_bucket = Vec::new();
        pb_bytes_field(
            &mut half_bucket,
            1,
            &vec![0u8; MAX_ORC_BUCKET_STATISTICS_ENTRIES / 2 + 1],
        );
        let mut merged_col_stats = Vec::new();
        pb_varint_field(&mut merged_col_stats, 1, 1);
        pb_bytes_field(&mut merged_col_stats, 5, &half_bucket);
        pb_bytes_field(&mut merged_col_stats, 5, &half_bucket);
        let err = validate_orc_column_statistics(&merged_col_stats)
            .expect_err("merged repeated BucketStatistics exceeding cap must be rejected");
        assert!(
            err.to_string()
                .contains("BucketStatistics count entry count")
        );

        // 3. Cumulative `BucketStatistics.count` across multiple `ColumnStatistics` entries in
        //    Metadata exceeding a small budget (64 KiB) is rejected:
        //    10 entries * 1,000 counts * 16 B = 160 KiB > 64 KiB.
        let mut ok_bucket = Vec::new();
        pb_bytes_field(&mut ok_bucket, 1, &vec![0u8; 1_000]);
        let mut ok_col_stats = Vec::new();
        pb_varint_field(&mut ok_col_stats, 1, 1);
        pb_bytes_field(&mut ok_col_stats, 5, &ok_bucket);
        assert_eq!(
            validate_orc_column_statistics(&ok_col_stats).expect("single 1000-entry bucket ok"),
            1_000
        );

        let mut stripe_stats = Vec::new();
        for _ in 0..10 {
            pb_bytes_field(&mut stripe_stats, 1, &ok_col_stats);
        }
        let mut metadata = Vec::new();
        pb_bytes_field(&mut metadata, 1, &stripe_stats);
        let err = validate_orc_metadata(&metadata, 16, 64 * 1024)
            .expect_err("cumulative Metadata BucketStatistics > 64 KiB must be rejected");
        assert!(err.to_string().contains("ColumnStatistics allocation"));
    }
}
