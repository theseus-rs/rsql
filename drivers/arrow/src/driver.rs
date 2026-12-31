use file_type::FileType;
use polars::io::SerReader;
use polars::io::ipc::IpcReader;
use polars::prelude::{IntoLazy, LazyFrame, POLARS_OBJECT_EXTENSION_NAME, TimeZone};
use polars_arrow::array::PrimitiveArray;
use polars_arrow::datatypes::{
    ArrowDataType, ArrowSchema, DTYPE_CATEGORICAL_NEW, DTYPE_ENUM_VALUES_LEGACY,
    DTYPE_ENUM_VALUES_NEW, Field, IntegerType, PhysicalType,
};
use polars_arrow::io::ipc::read::{
    FileMetadata, StreamMetadata, StreamReader, StreamState, deserialize_footer,
};
use polars_arrow::io::ipc::{IpcField, IpcSchema};
use polars_arrow::types::PrimitiveType;
use polars_arrow_format::ipc::planus::{Builder, Error as PlanusError, ReadAsRoot, Vector};
use polars_arrow_format::ipc::{
    Block, BodyCompressionMethod, BufferRef, CompressionType, FieldNodeRef, FieldRef, FooterRef,
    KeyValueRef, MessageHeaderRef, MessageRef, MetadataVersion, RecordBatchRef, TypeRef,
};
use polars_sql::SQLContext;
use rsql_driver::{
    Error, Result, TypedDriver, UrlExtension, open_regular_file, parse_bounded_byte_limit,
};
use rsql_driver_polars::Connection;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use url::Url;

const DEFAULT_MAX_ARROW_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ARROW_FOOTER_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ARROW_MESSAGE_META_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ARROW_BLOCKS: usize = 100_000;
const MAX_ARROW_COLUMNS: usize = 4_096;
const MAX_ARROW_SCHEMA_NODES: usize = MAX_ARROW_COLUMNS * 4;
const MAX_ARROW_BLOCK_NODES: usize = 1_000_000;
const ARROW_BLOCK_NODE_OVERHEAD_BYTES: u64 = 256;
const MAX_ARROW_METADATA_ENTRIES: usize = 65_536;
const MAX_ARROW_ENUM_CATEGORIES: usize = 1_000_000;
const MAX_ARROW_ROWS: u64 = 5_000_000;
const MAX_ARROW_SCHEMA_DEPTH: usize = 64;
const MAX_ARROW_TIMEZONE_LEN: usize = 128;
const MAX_ARROW_COMPRESSION_RATIO: u64 = 200;
const MIN_RATIO_CHECK_BYTES: u64 = 1024 * 1024;
const MAX_ZSTD_WINDOW_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ZSTD_FRAMES_PER_BUFFER: usize = 1_024;
const ZSTD_MAGIC_NUMBER: u32 = 0xFD2F_B528;
const ZSTD_SKIPPABLE_MAGIC_MASK: u32 = 0xFFFF_FFF0;
const ZSTD_SKIPPABLE_MAGIC_START: u32 = 0x184D_2A50;
const ZSTD_WINDOW_LOG_MIN: u32 = 10;
const ZSTD_WINDOW_LOG_MAX: u32 = 31;
const ZSTD_BLOCK_SIZE_MAX: u64 = 128 * 1024;
const ARROW_MAGIC: &[u8; 6] = b"ARROW1";
const ARROW_EXTENSION_NAME_KEY: &str = "ARROW:extension:name";

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "arrow"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url)?;
        let file_name = parsed_url.to_file()?.to_string_lossy().to_string();
        let max_bytes = parse_bounded_byte_limit(
            &parsed_url,
            "max_decompressed_bytes",
            DEFAULT_MAX_ARROW_BYTES,
            DEFAULT_MAX_ARROW_BYTES,
        )?;
        let table_name = rsql_driver_polars::get_table_name(&file_name)?;

        #[cfg(not(target_family = "wasm"))]
        let lazy_frame =
            tokio::task::spawn_blocking(move || open_and_scan_arrow(&file_name, max_bytes))
                .await
                .map_err(Error::io_from)??;

        #[cfg(target_family = "wasm")]
        let lazy_frame = open_and_scan_arrow(&file_name, max_bytes)?;

        let context = SQLContext::new();
        context.register(table_name.as_str(), lazy_frame);

        Connection::new(url, context).await
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type
            .media_types()
            .contains(&"application/vnd.apache.arrow.file")
    }
}

fn push_i32_le(out: &mut Vec<u8>, value: i32) {
    let raw = value.cast_unsigned();
    out.push((raw & 0xff) as u8);
    out.push(((raw >> 8) & 0xff) as u8);
    out.push(((raw >> 16) & 0xff) as u8);
    out.push(((raw >> 24) & 0xff) as u8);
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

fn read_i32_le(bytes: [u8; 4]) -> i32 {
    read_u32_le(bytes).cast_signed()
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

fn read_i64_le(bytes: [u8; 8]) -> i64 {
    read_u64_le(bytes).cast_signed()
}

struct ParsedZstdFrameHeader {
    needed_bytes: u64,
    fcs: Option<u64>,
    has_checksum: bool,
}

fn read_zstd_u8<R: Read>(reader: &mut R, pos: &mut u64, end: u64) -> Result<u8> {
    if *pos >= end {
        return Err(Error::io("Truncated ZSTD frame header in Arrow IPC buffer"));
    }
    let mut b = [0u8; 1];
    reader.read_exact(&mut b)?;
    *pos = pos.saturating_add(1);
    Ok(b[0])
}

fn read_zstd_fcs<R: Read>(
    reader: &mut R,
    pos: &mut u64,
    end: u64,
    fcs_flag: u8,
    single_segment: bool,
) -> Result<Option<u64>> {
    match fcs_flag {
        0 => {
            if single_segment {
                Ok(Some(u64::from(read_zstd_u8(reader, pos, end)?)))
            } else {
                Ok(None)
            }
        }
        1 => {
            if end.saturating_sub(*pos) < 2 {
                return Err(Error::io(
                    "Truncated ZSTD frame content size in Arrow IPC buffer",
                ));
            }
            let mut b = [0u8; 2];
            reader.read_exact(&mut b)?;
            *pos = pos.saturating_add(2);
            Ok(Some(u64::from(read_u16_le(b)).saturating_add(256)))
        }
        2 => {
            if end.saturating_sub(*pos) < 4 {
                return Err(Error::io(
                    "Truncated ZSTD frame content size in Arrow IPC buffer",
                ));
            }
            let mut b = [0u8; 4];
            reader.read_exact(&mut b)?;
            *pos = pos.saturating_add(4);
            Ok(Some(u64::from(read_u32_le(b))))
        }
        _ => {
            if end.saturating_sub(*pos) < 8 {
                return Err(Error::io(
                    "Truncated ZSTD frame content size in Arrow IPC buffer",
                ));
            }
            let mut b = [0u8; 8];
            reader.read_exact(&mut b)?;
            *pos = pos.saturating_add(8);
            Ok(Some(read_u64_le(b)))
        }
    }
}

fn parse_zstd_frame_header<R: Read>(
    reader: &mut R,
    pos: &mut u64,
    end: u64,
    declared_uncompressed: u64,
    max_bytes: u64,
) -> Result<ParsedZstdFrameHeader> {
    let fhd = read_zstd_u8(reader, pos, end)?;
    let dict_id_flag = fhd & 0x03;
    let has_checksum = ((fhd >> 2) & 0x01) != 0;
    if ((fhd >> 3) & 0x01) != 0 {
        return Err(Error::io(
            "Invalid ZSTD frame header in Arrow IPC buffer: reserved bit must be zero",
        ));
    }
    let single_segment = ((fhd >> 5) & 0x01) != 0;
    let fcs_flag = fhd >> 6;

    let header_window_size = if single_segment {
        0u64
    } else {
        let wd = read_zstd_u8(reader, pos, end)?;
        let window_log = u32::from(wd >> 3) + ZSTD_WINDOW_LOG_MIN;
        if window_log > ZSTD_WINDOW_LOG_MAX {
            return Err(Error::io(
                "Invalid ZSTD frame header in Arrow IPC buffer: window log exceeds maximum",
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
    let dict_id_len_u64 = u64::try_from(dict_id_len).unwrap_or(u64::MAX);
    if end.saturating_sub(*pos) < dict_id_len_u64 {
        return Err(Error::io(
            "Truncated ZSTD dictionary id in Arrow IPC buffer",
        ));
    }
    if dict_id_len > 0 {
        let mut dict_buf = [0u8; 4];
        if let Some(slice) = dict_buf.get_mut(..dict_id_len) {
            reader.read_exact(slice)?;
        }
        *pos = pos.saturating_add(dict_id_len_u64);
    }

    let fcs = read_zstd_fcs(reader, pos, end, fcs_flag, single_segment)?;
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
                "Arrow IPC ZSTD frame content size ({content_size} bytes) exceeds declared uncompressed length ({declared_uncompressed} bytes) or maximum allowed budget ({max_bytes} bytes)"
            )));
        }
        let window_limit = max_bytes.min(declared_uncompressed.max(MAX_ZSTD_WINDOW_BYTES));
        if window_size > window_limit || needed > max_bytes {
            return Err(Error::io(format!(
                "Arrow IPC ZSTD frame window/decode buffer ({window_size} / {needed} bytes) exceeds maximum allowed limit ({window_limit} / {max_bytes} bytes)"
            )));
        }
    } else {
        let window_limit = max_bytes.min(MAX_ZSTD_WINDOW_BYTES);
        let needed_limit =
            max_bytes.min(declared_uncompressed.saturating_add(MAX_ZSTD_WINDOW_BYTES));
        if window_size > window_limit || needed > needed_limit {
            return Err(Error::io(format!(
                "Arrow IPC ZSTD frame window/decode buffer ({window_size} / {needed} bytes) exceeds maximum allowed limit of {window_limit} bytes"
            )));
        }
    }

    Ok(ParsedZstdFrameHeader {
        needed_bytes: needed,
        fcs,
        has_checksum,
    })
}

fn skip_zstd_frame_blocks<R: Read + Seek>(
    reader: &mut R,
    pos: &mut u64,
    end: u64,
    has_checksum: bool,
) -> Result<()> {
    loop {
        if end.saturating_sub(*pos) < 3 {
            return Err(Error::io("Truncated ZSTD block header in Arrow IPC buffer"));
        }
        let mut bh_bytes = [0u8; 3];
        reader.read_exact(&mut bh_bytes)?;
        *pos = pos.saturating_add(3);
        let bh =
            u32::from(bh_bytes[0]) | (u32::from(bh_bytes[1]) << 8) | (u32::from(bh_bytes[2]) << 16);
        let last_block = (bh & 1) != 0;
        let block_type = (bh >> 1) & 3;
        let block_size = u64::from(bh >> 3);
        if block_size > ZSTD_BLOCK_SIZE_MAX {
            return Err(Error::io(
                "Invalid ZSTD block size in Arrow IPC buffer: exceeds 128 KiB maximum",
            ));
        }
        let payload_bytes = match block_type {
            0 | 2 => block_size,
            1 => 1,
            _ => {
                return Err(Error::io(
                    "Invalid ZSTD reserved block type in Arrow IPC buffer",
                ));
            }
        };
        let next_pos = pos
            .checked_add(payload_bytes)
            .ok_or_else(|| Error::io("ZSTD block offset overflow in Arrow IPC buffer"))?;
        if next_pos > end {
            return Err(Error::io(
                "Truncated ZSTD block payload in Arrow IPC buffer",
            ));
        }
        if payload_bytes > 0 {
            reader.seek(SeekFrom::Start(next_pos))?;
        }
        *pos = next_pos;
        if last_block {
            break;
        }
    }
    if has_checksum {
        let next_pos = pos
            .checked_add(4)
            .ok_or_else(|| Error::io("ZSTD checksum offset overflow in Arrow IPC buffer"))?;
        if next_pos > end {
            return Err(Error::io(
                "Truncated ZSTD frame content checksum in Arrow IPC buffer",
            ));
        }
        reader.seek(SeekFrom::Start(next_pos))?;
        *pos = next_pos;
    }
    Ok(())
}

fn validate_zstd_frames_from_reader<R: Read + Seek>(
    reader: &mut R,
    start: u64,
    payload_len: u64,
    expected_uncomp: u64,
    max_bytes: u64,
) -> Result<u64> {
    if payload_len == 0 {
        if expected_uncomp == 0 {
            return Ok(0);
        }
        return Err(Error::io(
            "Invalid empty ZSTD compressed payload for non-empty Arrow IPC buffer",
        ));
    }
    let end = start
        .checked_add(payload_len)
        .ok_or_else(|| Error::io("Arrow IPC ZSTD payload offset overflow"))?;
    let mut pos = start;
    reader.seek(SeekFrom::Start(pos))?;
    let mut frame_count = 0usize;
    let mut total_needed = 0u64;
    let mut total_fcs = 0u64;
    while pos < end {
        frame_count = frame_count.saturating_add(1);
        if frame_count > MAX_ZSTD_FRAMES_PER_BUFFER {
            return Err(Error::io(format!(
                "Arrow IPC ZSTD buffer frame count exceeds maximum allowed limit of {MAX_ZSTD_FRAMES_PER_BUFFER}"
            )));
        }
        if end.saturating_sub(pos) < 4 {
            return Err(Error::io("Truncated ZSTD frame magic in Arrow IPC buffer"));
        }
        let mut magic_bytes = [0u8; 4];
        reader.read_exact(&mut magic_bytes)?;
        pos = pos.saturating_add(4);
        let magic = read_u32_le(magic_bytes);
        if (magic & ZSTD_SKIPPABLE_MAGIC_MASK) == ZSTD_SKIPPABLE_MAGIC_START {
            if end.saturating_sub(pos) < 4 {
                return Err(Error::io(
                    "Truncated ZSTD skippable frame size in Arrow IPC buffer",
                ));
            }
            let mut skip_bytes = [0u8; 4];
            reader.read_exact(&mut skip_bytes)?;
            pos = pos.saturating_add(4);
            let skip_len = u64::from(read_u32_le(skip_bytes));
            let next_pos = pos
                .checked_add(skip_len)
                .ok_or_else(|| Error::io("ZSTD skippable frame offset overflow"))?;
            if next_pos > end {
                return Err(Error::io(
                    "Truncated ZSTD skippable frame payload in Arrow IPC buffer",
                ));
            }
            if skip_len > 0 {
                reader.seek(SeekFrom::Start(next_pos))?;
            }
            pos = next_pos;
        } else if magic == ZSTD_MAGIC_NUMBER {
            let hdr = parse_zstd_frame_header(reader, &mut pos, end, expected_uncomp, max_bytes)?;
            if let Some(content_size) = hdr.fcs {
                total_fcs = total_fcs.saturating_add(content_size);
                if total_fcs > expected_uncomp {
                    return Err(Error::io(format!(
                        "Arrow IPC ZSTD cumulative frame content size ({total_fcs} bytes) exceeds declared uncompressed length ({expected_uncomp} bytes)"
                    )));
                }
            }
            skip_zstd_frame_blocks(reader, &mut pos, end, hdr.has_checksum)?;
            total_needed = total_needed.saturating_add(hdr.needed_bytes);
        } else {
            return Err(Error::io(
                "Invalid ZSTD frame magic number in Arrow IPC buffer",
            ));
        }
    }
    Ok(total_needed)
}

#[derive(Clone, Copy)]
struct ExpectedIpcBuffer {
    allow_zero_len_compressed: bool,
    min_uncompressed_bytes: u64,
    elem_align: usize,
}

#[derive(Clone, Copy)]
struct ValidatedIpcBuffer {
    abs_start: u64,
    buf_len: u64,
    declared_uncompressed: Option<i64>,
    uncompressed_bytes: u64,
}

const fn primitive_align(primitive: PrimitiveType) -> usize {
    match primitive {
        PrimitiveType::Int8 | PrimitiveType::UInt8 => 1,
        PrimitiveType::Int16 | PrimitiveType::UInt16 | PrimitiveType::Float16 => 2,
        PrimitiveType::Int32
        | PrimitiveType::UInt32
        | PrimitiveType::Float32
        | PrimitiveType::DaysMs
        | PrimitiveType::MonthDayMillis => 4,
        PrimitiveType::Int64
        | PrimitiveType::UInt64
        | PrimitiveType::Float64
        | PrimitiveType::MonthDayNano => 8,
        PrimitiveType::Int128 | PrimitiveType::UInt128 | PrimitiveType::Int256 => 16,
    }
}

const fn primitive_byte_width(primitive: PrimitiveType) -> u64 {
    match primitive {
        PrimitiveType::Int8 | PrimitiveType::UInt8 => 1,
        PrimitiveType::Int16 | PrimitiveType::UInt16 | PrimitiveType::Float16 => 2,
        PrimitiveType::Int32
        | PrimitiveType::UInt32
        | PrimitiveType::Float32
        | PrimitiveType::DaysMs
        | PrimitiveType::MonthDayMillis => 4,
        PrimitiveType::Int64 | PrimitiveType::UInt64 | PrimitiveType::Float64 => 8,
        PrimitiveType::Int128 | PrimitiveType::UInt128 | PrimitiveType::MonthDayNano => 16,
        PrimitiveType::Int256 => 32,
    }
}

const fn integer_align(key_type: IntegerType) -> usize {
    match key_type {
        IntegerType::Int8 | IntegerType::UInt8 => 1,
        IntegerType::Int16 | IntegerType::UInt16 => 2,
        IntegerType::Int32 | IntegerType::UInt32 => 4,
        IntegerType::Int64 | IntegerType::UInt64 => 8,
        IntegerType::Int128 | IntegerType::UInt128 => 16,
    }
}

const fn integer_byte_width(key_type: IntegerType) -> u64 {
    match key_type {
        IntegerType::Int8 | IntegerType::UInt8 => 1,
        IntegerType::Int16 | IntegerType::UInt16 => 2,
        IntegerType::Int32 | IntegerType::UInt32 => 4,
        IntegerType::Int64 | IntegerType::UInt64 => 8,
        IntegerType::Int128 | IntegerType::UInt128 => 16,
    }
}

fn validate_sentinel_elem_count(
    buf: ValidatedIpcBuffer,
    expected_slots: u64,
    elem_width: u64,
) -> Result<u64> {
    if buf.declared_uncompressed != Some(-1) || expected_slots == 0 {
        return Ok(expected_slots);
    }
    if elem_width == 0 {
        if buf.uncompressed_bytes > 64 {
            return Err(Error::io(
                "Invalid compressed Arrow IPC buffer (-1 sentinel): payload exceeds alignment padding for zero-width elements",
            ));
        }
        return Ok(expected_slots);
    }
    if !buf.uncompressed_bytes.is_multiple_of(elem_width) {
        return Err(Error::io(
            "Invalid compressed Arrow IPC buffer (-1 sentinel): payload length is not a multiple of element width",
        ));
    }
    let max_allowed_bytes = expected_slots.saturating_mul(elem_width).saturating_add(64);
    if buf.uncompressed_bytes > max_allowed_bytes {
        return Err(Error::io(format!(
            "Invalid compressed Arrow IPC buffer (-1 sentinel): payload ({} bytes) exceeds expected {expected_slots} elements plus alignment padding",
            buf.uncompressed_bytes
        )));
    }
    let avail_elems = buf.uncompressed_bytes / elem_width;
    Ok(expected_slots.max(avail_elems))
}

const fn is_categorical_dict_value_type(dtype: &ArrowDataType) -> bool {
    matches!(
        dtype,
        ArrowDataType::Utf8 | ArrowDataType::LargeUtf8 | ArrowDataType::Utf8View
    )
}

fn fixed_entry_bytes(dtype: &ArrowDataType) -> Option<u64> {
    match dtype {
        ArrowDataType::Boolean => Some(1),
        ArrowDataType::Null | ArrowDataType::Time32(_) => Some(8),
        ArrowDataType::Decimal(_, _)
        | ArrowDataType::Decimal32(_, _)
        | ArrowDataType::Decimal64(_, _) => Some(16),
        ArrowDataType::FixedSizeBinary(elem_size) => {
            // Polars converts FixedSizeBinary to BinaryView (16-byte view header + payload).
            16u64.checked_add(u64::try_from(*elem_size).ok()?)
        }
        ArrowDataType::FixedSizeList(child, len) => {
            let child_bytes = fixed_entry_bytes(child.dtype())?;
            child_bytes.checked_mul(u64::try_from(*len).ok()?)
        }
        ArrowDataType::Struct(fields) => {
            let mut total = 0u64;
            for field in fields {
                total = total.checked_add(fixed_entry_bytes(field.dtype())?)?;
            }
            Some(total.max(1))
        }
        _ => match dtype.to_physical_type() {
            PhysicalType::Primitive(primitive) => Some(primitive_byte_width(primitive)),
            _ => None,
        },
    }
}

fn min_entry_bytes(dtype: &ArrowDataType) -> Option<u64> {
    match dtype {
        ArrowDataType::Boolean => Some(1),
        ArrowDataType::Null | ArrowDataType::Time32(_) => Some(8),
        ArrowDataType::Decimal(_, _)
        | ArrowDataType::Decimal32(_, _)
        | ArrowDataType::Decimal64(_, _)
        | ArrowDataType::Utf8
        | ArrowDataType::Binary
        | ArrowDataType::LargeUtf8
        | ArrowDataType::LargeBinary
        | ArrowDataType::Utf8View
        | ArrowDataType::BinaryView
        | ArrowDataType::List(_)
        | ArrowDataType::LargeList(_)
        | ArrowDataType::Map(_, _) => Some(16),
        ArrowDataType::FixedSizeBinary(elem_size) => {
            16u64.checked_add(u64::try_from(*elem_size).ok()?)
        }
        ArrowDataType::Dictionary(_, value_type, _) => {
            Some(min_entry_bytes(value_type.as_ref())?.max(16))
        }
        ArrowDataType::FixedSizeList(child, len) => {
            let width = u64::try_from(*len).ok()?;
            width.checked_mul(min_entry_bytes(child.dtype())?)
        }
        ArrowDataType::Struct(fields) => {
            let mut total = 0u64;
            for field in fields {
                total = total.checked_add(min_entry_bytes(field.dtype())?)?;
            }
            Some(total.max(1))
        }
        _ => match dtype.to_physical_type() {
            PhysicalType::Primitive(primitive) => Some(primitive_byte_width(primitive)),
            _ => Some(16),
        },
    }
}

fn arrow_fsl_element_width_product(dtype: &ArrowDataType) -> Option<u64> {
    match dtype.to_storage() {
        ArrowDataType::FixedSizeList(child, len) => {
            let width = u64::try_from(*len).ok()?;
            let inner = arrow_fsl_element_width_product(child.dtype())?;
            width.checked_mul(inner)
        }
        ArrowDataType::Struct(fields) => {
            let mut sum = 0u64;
            for field in fields {
                sum = sum.checked_add(arrow_fsl_element_width_product(field.dtype())?)?;
            }
            Some(sum.max(1))
        }
        ArrowDataType::Dictionary(_, value_type, _) => {
            arrow_fsl_element_width_product(value_type.as_ref())
        }
        _ => Some(1),
    }
}

fn contains_fixed_size_list(dtype: &ArrowDataType) -> bool {
    match dtype.to_storage() {
        ArrowDataType::FixedSizeList(_, _) => true,
        ArrowDataType::Struct(fields) => fields
            .iter()
            .any(|field| contains_fixed_size_list(field.dtype())),
        ArrowDataType::Dictionary(_, value_type, _) => {
            contains_fixed_size_list(value_type.as_ref())
        }
        _ => false,
    }
}

fn validate_arrow_decimal_params(precision: usize, scale: usize) -> Result<()> {
    if !(1..=38).contains(&precision) || scale > precision {
        return Err(Error::io(format!(
            "Invalid Arrow Decimal({precision}, {scale}): precision must be in 1..=38 and scale <= precision"
        )));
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
        if budget.total_categories > MAX_ARROW_ENUM_CATEGORIES
            || u32::try_from(field_count).is_err()
        {
            return Err(Error::io(format!(
                "Polars enum metadata cumulative category count exceeds maximum allowed limit of {MAX_ARROW_ENUM_CATEGORIES}"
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
    // overflow and panic via `.unwrap()` in `DataFrame::from(batch)` after 255 / 65,535 values.
    if physical != "u32" {
        return Err(Error::io(format!(
            "Invalid Polars categorical metadata: unsupported physical type '{physical}'"
        )));
    }
    Ok(())
}

fn validate_arrow_field_metadata(
    field: &Field,
    enum_budget: Option<&mut EnumMetadataBudget>,
) -> Result<()> {
    let Some(md) = field.metadata.as_deref() else {
        return Ok(());
    };
    if let Some(ext_name) = md.get(ARROW_EXTENSION_NAME_KEY) {
        if ext_name.as_str() == POLARS_OBJECT_EXTENSION_NAME {
            return Err(Error::io(
                "Unsupported Polars Python object extension data type",
            ));
        }
        return Err(Error::io(format!(
            "Unsupported Arrow IPC extension metadata '{ext_name}'"
        )));
    }
    if let Some(budget) = enum_budget {
        if let Some(enum_md) = md.get(DTYPE_ENUM_VALUES_NEW) {
            validate_polars_enum_metadata(enum_md.as_str(), budget)?;
        }
        if let Some(enum_md) = md.get(DTYPE_ENUM_VALUES_LEGACY) {
            validate_polars_enum_metadata(enum_md.as_str(), budget)?;
        }
    }
    if let Some(cat_md) = md.get(DTYPE_CATEGORICAL_NEW) {
        validate_polars_categorical_metadata(cat_md.as_str())?;
    }
    let has_polars_cat_or_enum = md.contains_key(DTYPE_ENUM_VALUES_NEW)
        || md.contains_key(DTYPE_ENUM_VALUES_LEGACY)
        || md.contains_key(DTYPE_CATEGORICAL_NEW);
    if has_polars_cat_or_enum
        && let ArrowDataType::Dictionary(_, value_type, _) = &field.dtype
        && !is_categorical_dict_value_type(value_type.as_ref())
    {
        return Err(Error::io(
            "Polars enum/categorical metadata requires a string dictionary value type",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct SchemaRowCost {
    min_bytes: u64,
    fsl_elems: u64,
}

fn validate_arrow_field(
    field: &Field,
    depth: usize,
    max_bytes: u64,
    mut enum_budget: Option<&mut EnumMetadataBudget>,
) -> Result<SchemaRowCost> {
    validate_arrow_field_metadata(field, enum_budget.as_deref_mut())?;
    validate_arrow_schema_dtype(&field.dtype, depth, max_bytes, enum_budget)
}

fn validate_fixed_size_list_schema(
    child: &Field,
    width: usize,
    depth: usize,
    max_bytes: u64,
    enum_budget: Option<&mut EnumMetadataBudget>,
) -> Result<SchemaRowCost> {
    let width_u64 =
        u64::try_from(width).map_err(|_err| Error::io("Arrow IPC FixedSizeList width overflow"))?;
    if width_u64 == 0 {
        return Err(Error::io(
            "Invalid Arrow IPC FixedSizeList: width must be positive",
        ));
    }
    if width_u64 > MAX_ARROW_ROWS {
        return Err(Error::io(format!(
            "Arrow IPC FixedSizeList width ({width_u64}) exceeds maximum allowed limit of {MAX_ARROW_ROWS}"
        )));
    }
    let inner = validate_arrow_field(child, depth + 1, max_bytes, enum_budget)?;
    let slot_elems = width_u64
        .checked_mul(inner.fsl_elems)
        .ok_or_else(|| Error::io("Arrow IPC FixedSizeList nested element count overflow"))?;
    let slot_bytes = width_u64
        .checked_mul(inner.min_bytes)
        .ok_or_else(|| Error::io("Arrow IPC FixedSizeList single-row byte size overflow"))?;
    if usize::try_from(slot_elems).is_err()
        || usize::try_from(slot_bytes).is_err()
        || slot_elems > MAX_ARROW_ROWS
        || slot_bytes > max_bytes
    {
        return Err(Error::io(format!(
            "Arrow IPC FixedSizeList slot expansion ({slot_elems} elements, {slot_bytes} bytes) exceeds maximum allowed limit"
        )));
    }
    Ok(SchemaRowCost {
        min_bytes: slot_bytes,
        fsl_elems: slot_elems,
    })
}

fn validate_struct_schema(
    fields: &[Field],
    depth: usize,
    max_bytes: u64,
    mut enum_budget: Option<&mut EnumMetadataBudget>,
) -> Result<SchemaRowCost> {
    let mut seen_names: HashSet<&str> = HashSet::with_capacity(fields.len());
    let mut total_bytes = 0u64;
    let mut total_elems = 0u64;
    for field in fields {
        if !seen_names.insert(field.name.as_str()) {
            return Err(Error::io(format!(
                "Invalid Arrow IPC Struct: duplicate field name '{}'",
                field.name
            )));
        }
        let child_cost =
            validate_arrow_field(field, depth + 1, max_bytes, enum_budget.as_deref_mut())?;
        total_bytes = total_bytes
            .checked_add(child_cost.min_bytes)
            .ok_or_else(|| Error::io("Arrow IPC Struct single-row byte size overflow"))?;
        total_elems = total_elems
            .checked_add(child_cost.fsl_elems)
            .ok_or_else(|| Error::io("Arrow IPC Struct nested element count overflow"))?;
    }
    let min_bytes = total_bytes.max(1);
    let fsl_elems = total_elems.max(1);
    if usize::try_from(fsl_elems).is_err()
        || usize::try_from(min_bytes).is_err()
        || fsl_elems > MAX_ARROW_ROWS
        || min_bytes > max_bytes
    {
        return Err(Error::io(format!(
            "Arrow IPC Struct single-row expansion ({fsl_elems} elements, {min_bytes} bytes) exceeds maximum allowed limit"
        )));
    }
    Ok(SchemaRowCost {
        min_bytes,
        fsl_elems,
    })
}

fn validate_fixed_size_binary_schema(elem_size: usize, max_bytes: u64) -> Result<SchemaRowCost> {
    let bytes = u64::try_from(elem_size)
        .ok()
        .and_then(|n| 16u64.checked_add(n))
        .ok_or_else(|| Error::io("Arrow IPC FixedSizeBinary width overflow"))?;
    if usize::try_from(bytes).is_err() || bytes > max_bytes {
        return Err(Error::io(format!(
            "Arrow IPC FixedSizeBinary single-row size ({bytes} bytes) exceeds maximum allowed budget of {max_bytes} bytes"
        )));
    }
    Ok(SchemaRowCost {
        min_bytes: bytes,
        fsl_elems: 1,
    })
}

fn validate_dictionary_schema(
    key_type: IntegerType,
    value_type: &ArrowDataType,
    depth: usize,
    max_bytes: u64,
    enum_budget: Option<&mut EnumMetadataBudget>,
) -> Result<SchemaRowCost> {
    if matches!(key_type, IntegerType::Int128 | IntegerType::UInt128) {
        return Err(Error::io(
            "Unsupported Arrow IPC 128-bit integer dictionary key type",
        ));
    }
    let inner = validate_arrow_schema_dtype(value_type, depth + 1, max_bytes, enum_budget)?;
    let min_bytes = inner.min_bytes.max(16);
    if usize::try_from(min_bytes).is_err() || min_bytes > max_bytes {
        return Err(Error::io(format!(
            "Arrow IPC Dictionary single-row size ({min_bytes} bytes) exceeds maximum allowed budget of {max_bytes} bytes"
        )));
    }
    Ok(SchemaRowCost {
        min_bytes,
        fsl_elems: inner.fsl_elems,
    })
}

fn validate_arrow_schema_dtype(
    dtype: &ArrowDataType,
    depth: usize,
    max_bytes: u64,
    enum_budget: Option<&mut EnumMetadataBudget>,
) -> Result<SchemaRowCost> {
    if depth > MAX_ARROW_SCHEMA_DEPTH {
        return Err(Error::io(format!(
            "Arrow IPC schema nesting depth exceeds maximum allowed limit of {MAX_ARROW_SCHEMA_DEPTH}"
        )));
    }
    match dtype {
        ArrowDataType::Extension(_) => Err(Error::io("Unsupported Arrow IPC Extension data type")),
        ArrowDataType::Unknown => Err(Error::io("Unsupported Arrow IPC Unknown data type")),
        ArrowDataType::UInt128 => Err(Error::io("Unsupported Arrow IPC UInt128 data type")),
        ArrowDataType::Float16 => Err(Error::io("Unsupported Arrow IPC Float16 data type")),
        ArrowDataType::Interval(_) => Err(Error::io("Unsupported Arrow IPC Interval data type")),
        ArrowDataType::Union(_) => Err(Error::io("Unsupported Arrow IPC Union data type")),
        ArrowDataType::Decimal256(_, _) => {
            Err(Error::io("Unsupported Arrow IPC Decimal256 data type"))
        }
        ArrowDataType::Timestamp(_, Some(tz)) => {
            if tz.len() > MAX_ARROW_TIMEZONE_LEN {
                return Err(Error::io(format!(
                    "Invalid Arrow IPC timestamp timezone: length ({} bytes) exceeds maximum allowed limit of {MAX_ARROW_TIMEZONE_LEN}",
                    tz.len()
                )));
            }
            TimeZone::opt_try_new(Some(tz.as_str())).map_err(|error| {
                Error::io(format!(
                    "Invalid Arrow IPC timestamp timezone '{tz}': {error}"
                ))
            })?;
            Ok(SchemaRowCost {
                min_bytes: 8,
                fsl_elems: 1,
            })
        }
        ArrowDataType::Decimal(precision, scale) => {
            validate_arrow_decimal_params(*precision, *scale)?;
            Ok(SchemaRowCost {
                min_bytes: 16,
                fsl_elems: 1,
            })
        }
        ArrowDataType::Decimal32(precision, scale) | ArrowDataType::Decimal64(precision, scale) => {
            if depth > 0 {
                return Err(Error::io(
                    "Nested Arrow Decimal32/Decimal64 data types are not supported",
                ));
            }
            validate_arrow_decimal_params(*precision, *scale)?;
            Ok(SchemaRowCost {
                min_bytes: 16,
                fsl_elems: 1,
            })
        }
        ArrowDataType::FixedSizeBinary(elem_size) => {
            validate_fixed_size_binary_schema(*elem_size, max_bytes)
        }
        ArrowDataType::Dictionary(key_type, value_type, _) => validate_dictionary_schema(
            *key_type,
            value_type.as_ref(),
            depth,
            max_bytes,
            enum_budget,
        ),
        ArrowDataType::FixedSizeList(child, width) => {
            validate_fixed_size_list_schema(child, *width, depth, max_bytes, enum_budget)
        }
        ArrowDataType::List(child)
        | ArrowDataType::LargeList(child)
        | ArrowDataType::Map(child, _) => {
            let _ = validate_arrow_field(child, depth + 1, max_bytes, enum_budget)?;
            Ok(SchemaRowCost {
                min_bytes: 16,
                fsl_elems: 1,
            })
        }
        ArrowDataType::Struct(fields) => {
            validate_struct_schema(fields, depth, max_bytes, enum_budget)
        }
        _ => {
            let min_bytes = min_entry_bytes(dtype)
                .ok_or_else(|| Error::io("Arrow IPC data type per-row size overflow"))?;
            Ok(SchemaRowCost {
                min_bytes,
                fsl_elems: 1,
            })
        }
    }
}

struct FooterPrevalidationBudget {
    total_nodes: usize,
    total_metadata_entries: usize,
    total_string_bytes: u64,
    max_string_bytes: u64,
}

impl FooterPrevalidationBudget {
    fn charge_string(&mut self, value: &str, context: &str) -> Result<()> {
        let len = u64::try_from(value.len()).unwrap_or(u64::MAX);
        self.total_string_bytes = self.total_string_bytes.saturating_add(len);
        if self.total_string_bytes > self.max_string_bytes {
            return Err(Error::io(format!(
                "Arrow IPC {context} expanded string size ({} bytes) exceeds maximum allowed limit of {} bytes",
                self.total_string_bytes, self.max_string_bytes
            )));
        }
        Ok(())
    }

    fn charge_kv_vector(
        &mut self,
        metadata: Vector<'_, std::result::Result<KeyValueRef<'_>, PlanusError>>,
        context: &str,
    ) -> Result<()> {
        self.total_metadata_entries = self.total_metadata_entries.saturating_add(metadata.len());
        if self.total_metadata_entries > MAX_ARROW_METADATA_ENTRIES {
            return Err(Error::io(format!(
                "Arrow IPC metadata entry count exceeds maximum allowed limit of {MAX_ARROW_METADATA_ENTRIES}"
            )));
        }
        for kv in metadata {
            let kv = kv.map_err(|error| {
                Error::io(format!("Invalid Arrow IPC {context} metadata: {error}"))
            })?;
            if let Some(k) = kv.key().map_err(|error| {
                Error::io(format!("Invalid Arrow IPC {context} metadata key: {error}"))
            })? {
                self.charge_string(k, context)?;
            }
            if let Some(v) = kv.value().map_err(|error| {
                Error::io(format!(
                    "Invalid Arrow IPC {context} metadata value: {error}"
                ))
            })? {
                self.charge_string(v, context)?;
            }
        }
        Ok(())
    }
}

fn prevalidate_arrow_footer_field(
    field: FieldRef<'_>,
    depth: usize,
    budget: &mut FooterPrevalidationBudget,
) -> Result<()> {
    if depth > MAX_ARROW_SCHEMA_DEPTH {
        return Err(Error::io(format!(
            "Arrow IPC schema nesting depth exceeds maximum allowed limit of {MAX_ARROW_SCHEMA_DEPTH}"
        )));
    }
    budget.total_nodes = budget.total_nodes.saturating_add(1);
    if budget.total_nodes > MAX_ARROW_SCHEMA_NODES {
        return Err(Error::io(format!(
            "Arrow IPC schema node count exceeds maximum allowed limit of {MAX_ARROW_SCHEMA_NODES}"
        )));
    }
    if let Some(name) = field
        .name()
        .map_err(|error| Error::io(format!("Invalid Arrow IPC field name: {error}")))?
    {
        budget.charge_string(name, "field name")?;
    }
    if let Some(metadata) = field
        .custom_metadata()
        .map_err(|error| Error::io(format!("Invalid Arrow IPC field metadata: {error}")))?
    {
        budget.charge_kv_vector(metadata, "field")?;
    }
    let field_type = field
        .type_()
        .map_err(|error| Error::io(format!("Invalid Arrow IPC field type: {error}")))?
        .ok_or_else(|| Error::io("Invalid Arrow IPC field: missing type"))?;
    match field_type {
        TypeRef::RunEndEncoded(_) => {
            return Err(Error::io("Unsupported Arrow IPC RunEndEncoded data type"));
        }
        TypeRef::ListView(_) => {
            return Err(Error::io("Unsupported Arrow IPC ListView data type"));
        }
        TypeRef::LargeListView(_) => {
            return Err(Error::io("Unsupported Arrow IPC LargeListView data type"));
        }
        TypeRef::Union(_) => {
            return Err(Error::io("Unsupported Arrow IPC Union data type"));
        }
        TypeRef::Interval(_) => {
            return Err(Error::io("Unsupported Arrow IPC Interval data type"));
        }
        TypeRef::Timestamp(ts) => {
            if let Some(tz) = ts.timezone().map_err(|error| {
                Error::io(format!("Invalid Arrow IPC timestamp timezone: {error}"))
            })? {
                if tz.len() > MAX_ARROW_TIMEZONE_LEN {
                    return Err(Error::io(format!(
                        "Invalid Arrow IPC timestamp timezone: length ({} bytes) exceeds maximum allowed limit of {MAX_ARROW_TIMEZONE_LEN}",
                        tz.len()
                    )));
                }
                budget.charge_string(tz, "timestamp timezone")?;
            }
        }
        _ => {}
    }
    if let Some(children) = field
        .children()
        .map_err(|error| Error::io(format!("Invalid Arrow IPC field children: {error}")))?
    {
        for child in children {
            let child = child
                .map_err(|error| Error::io(format!("Invalid Arrow IPC child field: {error}")))?;
            prevalidate_arrow_footer_field(child, depth + 1, budget)?;
        }
    }
    Ok(())
}

fn prevalidate_arrow_footer(footer_bytes: &[u8], max_string_bytes: u64) -> Result<usize> {
    let footer = FooterRef::read_as_root(footer_bytes)
        .map_err(|error| Error::io(format!("Invalid Arrow IPC footer flatbuffer: {error}")))?;
    let record_batch_count = footer
        .record_batches()
        .map_err(|error| Error::io(format!("Invalid Arrow IPC footer record batches: {error}")))?
        .ok_or_else(|| Error::io("Invalid Arrow IPC footer: missing record batches"))?
        .len();
    let dict_batch_count = footer
        .dictionaries()
        .map_err(|error| Error::io(format!("Invalid Arrow IPC footer dictionaries: {error}")))?
        .map_or(0, Vector::len);
    let total_blocks = record_batch_count.saturating_add(dict_batch_count);
    if total_blocks > MAX_ARROW_BLOCKS {
        return Err(Error::io(format!(
            "Arrow IPC file block count ({total_blocks}) exceeds maximum allowed limit of {MAX_ARROW_BLOCKS}"
        )));
    }
    let mut budget = FooterPrevalidationBudget {
        total_nodes: 0,
        total_metadata_entries: 0,
        total_string_bytes: 0,
        max_string_bytes,
    };
    if let Some(metadata) = footer
        .custom_metadata()
        .map_err(|error| Error::io(format!("Invalid Arrow IPC footer metadata: {error}")))?
    {
        budget.charge_kv_vector(metadata, "footer")?;
    }
    let schema = footer
        .schema()
        .map_err(|error| Error::io(format!("Invalid Arrow IPC footer schema: {error}")))?
        .ok_or_else(|| Error::io("Invalid Arrow IPC footer: missing schema"))?;
    if let Some(metadata) = schema
        .custom_metadata()
        .map_err(|error| Error::io(format!("Invalid Arrow IPC schema metadata: {error}")))?
    {
        budget.charge_kv_vector(metadata, "schema")?;
    }
    let fields = schema
        .fields()
        .map_err(|error| Error::io(format!("Invalid Arrow IPC schema fields: {error}")))?
        .ok_or_else(|| Error::io("Invalid Arrow IPC schema: missing fields"))?;
    if fields.len() > MAX_ARROW_COLUMNS {
        return Err(Error::io(format!(
            "Arrow IPC column count ({}) exceeds maximum allowed limit of {MAX_ARROW_COLUMNS}",
            fields.len()
        )));
    }
    for field in fields {
        let field =
            field.map_err(|error| Error::io(format!("Invalid Arrow IPC schema field: {error}")))?;
        prevalidate_arrow_footer_field(field, 0, &mut budget)?;
    }
    let block_nodes = total_blocks.saturating_mul(budget.total_nodes);
    if block_nodes > MAX_ARROW_BLOCK_NODES {
        return Err(Error::io(format!(
            "Arrow IPC blocks × schema nodes ({block_nodes}) exceeds maximum allowed limit of {MAX_ARROW_BLOCK_NODES}"
        )));
    }
    Ok(budget.total_nodes)
}

fn validate_ipc_block_ranges(
    dicts: Option<&[Block]>,
    blocks: &[Block],
    footer_start: u64,
    max_message_meta_bytes: u64,
) -> Result<()> {
    let total_len = blocks.len().saturating_add(dicts.map_or(0, <[Block]>::len));
    let mut ranges: Vec<(u64, u64)> = Vec::with_capacity(total_len);
    for block in dicts.into_iter().flatten().chain(blocks.iter()) {
        let offset = u64::try_from(block.offset)
            .map_err(|_err| Error::io("Invalid negative Arrow IPC block offset"))?;
        let meta_data_len = u64::try_from(block.meta_data_length)
            .map_err(|_err| Error::io("Invalid negative Arrow IPC metadata length"))?;
        let body_len = u64::try_from(block.body_length)
            .map_err(|_err| Error::io("Invalid negative Arrow IPC body length"))?;
        if meta_data_len == 0 || meta_data_len > max_message_meta_bytes {
            return Err(Error::io(
                "Invalid Arrow IPC block: metadata length out of bounds",
            ));
        }
        let end = offset
            .checked_add(meta_data_len)
            .and_then(|v| v.checked_add(body_len))
            .ok_or_else(|| Error::io("Arrow IPC block end overflow"))?;
        if offset < 6 || end > footer_start {
            return Err(Error::io(
                "Invalid Arrow IPC block: metadata or body extends outside file data region",
            ));
        }
        ranges.push((offset, end));
    }
    ranges.sort_unstable_by_key(|&(start, _)| start);
    for pair in ranges.windows(2) {
        if let [(_, prev_end), (next_start, _)] = pair
            && *prev_end > *next_start
        {
            return Err(Error::io(
                "Invalid Arrow IPC file: duplicate or overlapping block byte ranges detected",
            ));
        }
    }
    Ok(())
}

fn is_bitmap_slot_valid(bitmap: &[u8], idx: u64) -> bool {
    let Ok(byte_idx) = usize::try_from(idx / 8) else {
        return false;
    };
    let bit_shift = u32::try_from(idx % 8).unwrap_or(0);
    bitmap
        .get(byte_idx)
        .is_some_and(|&b| ((u32::from(b) >> bit_shift) & 1) != 0)
}

fn bitmap_has_any_valid(bitmap: &[u8], bit_count: u64) -> bool {
    let avail_bits = u64::try_from(bitmap.len())
        .unwrap_or(u64::MAX)
        .saturating_mul(8);
    let check_bits = bit_count.min(avail_bits);
    let full_bytes = usize::try_from(check_bits / 8).unwrap_or(bitmap.len());
    if bitmap
        .get(..full_bytes)
        .is_some_and(|slice| slice.iter().any(|&b| b != 0))
    {
        return true;
    }
    let rem_bits = u32::try_from(check_bits % 8).unwrap_or(0);
    if rem_bits > 0
        && let Some(&last_byte) = bitmap.get(full_bytes)
    {
        let mask = (1u32 << rem_bits) - 1;
        return (u32::from(last_byte) & mask) != 0;
    }
    false
}

fn check_dict_key_in_bounds(
    key: u64,
    idx: u64,
    dict_len: u64,
    validity: Option<&[u8]>,
) -> Result<()> {
    let slot_valid = validity.is_none_or(|bm| is_bitmap_slot_valid(bm, idx));
    if slot_valid && key >= dict_len {
        return Err(Error::io(format!(
            "Invalid Arrow IPC dictionary key ({key}): must be less than dictionary length ({dict_len})"
        )));
    }
    Ok(())
}

fn update_max_offset_diff(
    raw: i64,
    values_uncompressed_bytes: u64,
    prev: &mut Option<u64>,
    max_diff: &mut u64,
) -> Result<()> {
    let cur = u64::try_from(raw)
        .map_err(|_err| Error::io("Invalid negative Arrow IPC dictionary offset"))?;
    if cur > values_uncompressed_bytes {
        return Err(Error::io(
            "Invalid Arrow IPC dictionary offset: exceeds values buffer length",
        ));
    }
    if let Some(p) = *prev {
        if cur < p {
            return Err(Error::io(
                "Invalid Arrow IPC dictionary offsets: non-monotonic offset sequence",
            ));
        }
        *max_diff = (*max_diff).max(cur - p);
    }
    *prev = Some(cur);
    Ok(())
}

fn accumulate_binview_len(
    view_len: u32,
    max_variadic_buf_len: u64,
    logical_bytes: &mut u64,
    max_allowed_logical: u64,
) -> Result<()> {
    if view_len > 12 {
        let len_u64 = u64::from(view_len);
        if len_u64 > max_variadic_buf_len {
            return Err(Error::io(
                "Invalid Arrow IPC BinaryView/Utf8View: view length exceeds variadic buffer size",
            ));
        }
        *logical_bytes = logical_bytes.saturating_add(len_u64);
        if *logical_bytes > max_allowed_logical {
            return Err(Error::io(
                "Arrow IPC BinaryView/Utf8View logical view bytes exceed maximum allowed memory budget",
            ));
        }
    }
    Ok(())
}

struct IpcBlockValidator<'a> {
    file: &'a mut File,
    file_len: u64,
    max_bytes: u64,
    body_offset: u64,
    body_len: u64,
    compression: Option<CompressionType>,
    remaining_bytes: &'a mut u64,
    remaining_zstd_work_bytes: &'a mut u64,
    total_nested_elements: &'a mut u64,
    dict_entry_bytes: &'a HashMap<i64, u64>,
    dict_lengths: &'a HashMap<i64, u64>,
    track_max_string_len: bool,
    max_string_entry_len: u64,
    nodes: VecDeque<FieldNodeRef<'a>>,
    buffers: VecDeque<BufferRef<'a>>,
    variadic_buffer_counts: VecDeque<i64>,
}

#[derive(Clone, Copy)]
struct NodeValidationCtx {
    node_len: u64,
    null_count: u64,
    depth: usize,
    in_list_child: bool,
}

impl IpcBlockValidator<'_> {
    fn pop_node(&mut self) -> Result<(u64, u64)> {
        let node = self
            .nodes
            .pop_front()
            .ok_or_else(|| Error::io("Invalid Arrow IPC record batch: missing field node"))?;
        let length = u64::try_from(node.length())
            .map_err(|_err| Error::io("Invalid negative Arrow field node length"))?;
        let null_count = u64::try_from(node.null_count())
            .map_err(|_err| Error::io("Invalid negative Arrow field node null_count"))?;
        Ok((length, null_count))
    }

    fn pop_variadic_count(&mut self) -> Result<usize> {
        let raw = self.variadic_buffer_counts.pop_front().ok_or_else(|| {
            Error::io("Invalid Arrow IPC record batch: missing variadic buffer count")
        })?;
        let count = usize::try_from(raw)
            .map_err(|_err| Error::io("Invalid negative Arrow variadic buffer count"))?;
        if count > self.buffers.len() {
            return Err(Error::io(
                "Invalid Arrow IPC record batch: variadic buffer count exceeds available buffers",
            ));
        }
        Ok(count)
    }

    fn validate_compressed_buffer(
        &mut self,
        abs_start: u64,
        buf_len: u64,
        expected: ExpectedIpcBuffer,
    ) -> Result<ValidatedIpcBuffer> {
        if buf_len == 0 {
            if expected.allow_zero_len_compressed {
                return Ok(ValidatedIpcBuffer {
                    abs_start,
                    buf_len,
                    declared_uncompressed: None,
                    uncompressed_bytes: 0,
                });
            }
            return Err(Error::io(
                "Invalid empty compressed Arrow IPC buffer where a compressed payload is required",
            ));
        }
        // `polars-arrow` panics with `scratch[..8].try_into().unwrap()` on compressed buffers < 8 bytes.
        if buf_len < 8 {
            return Err(Error::io(format!(
                "Invalid compressed Arrow IPC buffer: length ({buf_len} bytes) is shorter than 8-byte header"
            )));
        }
        if buf_len > self.max_bytes {
            return Err(Error::io(format!(
                "Arrow IPC compressed buffer size ({buf_len} bytes) exceeds maximum allowed memory budget of {} bytes",
                self.max_bytes
            )));
        }
        self.file.seek(SeekFrom::Start(abs_start))?;
        let mut len_hdr = [0u8; 8];
        self.file.read_exact(&mut len_hdr)?;
        let declared = read_i64_le(len_hdr);
        let uncompressed = if declared == -1 {
            // `polars-arrow` runs `bytemuck::cast_slice::<u8, T>(&scratch[8..])`, which is
            // only 8-byte aligned and panics on 16-byte aligned primitives.
            if expected.elem_align > 8 {
                return Err(Error::io(
                    "Unsupported uncompressed sentinel (-1) in compressed Arrow IPC buffer for >8-byte aligned type",
                ));
            }
            buf_len - 8
        } else {
            u64::try_from(declared).map_err(|_err| {
                Error::io(format!(
                    "Invalid negative Arrow compressed buffer length ({declared})"
                ))
            })?
        };
        if uncompressed < expected.min_uncompressed_bytes {
            return Err(Error::io(format!(
                "Invalid compressed Arrow IPC buffer: declared uncompressed length ({uncompressed} bytes) is smaller than required minimum ({} bytes)",
                expected.min_uncompressed_bytes
            )));
        }
        let compressed_payload = buf_len - 8;
        if uncompressed >= MIN_RATIO_CHECK_BYTES
            && (compressed_payload == 0
                || uncompressed / compressed_payload > MAX_ARROW_COMPRESSION_RATIO)
        {
            return Err(Error::io(format!(
                "Arrow IPC buffer compression ratio exceeds maximum allowed ratio of {MAX_ARROW_COMPRESSION_RATIO}x"
            )));
        }
        let charged = uncompressed.max(buf_len);
        if charged > *self.remaining_bytes {
            return Err(Error::io(
                "Arrow IPC decompressed buffer sizes exceed maximum allowed memory budget",
            ));
        }
        if declared != -1 && self.compression == Some(CompressionType::Zstd) {
            let payload_start = abs_start
                .checked_add(8)
                .ok_or_else(|| Error::io("Arrow IPC compressed buffer offset overflow"))?;
            let zstd_needed = validate_zstd_frames_from_reader(
                self.file,
                payload_start,
                compressed_payload,
                uncompressed,
                self.max_bytes,
            )?;
            if zstd_needed > *self.remaining_zstd_work_bytes {
                return Err(Error::io(
                    "Arrow IPC cumulative ZSTD decode buffer work exceeds maximum allowed memory budget",
                ));
            }
            *self.remaining_zstd_work_bytes =
                self.remaining_zstd_work_bytes.saturating_sub(zstd_needed);
        }
        *self.remaining_bytes = self.remaining_bytes.saturating_sub(charged);
        Ok(ValidatedIpcBuffer {
            abs_start,
            buf_len,
            declared_uncompressed: Some(declared),
            uncompressed_bytes: uncompressed,
        })
    }

    fn validate_next_buffer(&mut self, expected: ExpectedIpcBuffer) -> Result<ValidatedIpcBuffer> {
        let buf = self
            .buffers
            .pop_front()
            .ok_or_else(|| Error::io("Invalid Arrow IPC record batch: missing buffer metadata"))?;
        let buf_off = u64::try_from(buf.offset())
            .map_err(|_err| Error::io("Negative Arrow buffer offset"))?;
        let buf_len = u64::try_from(buf.length())
            .map_err(|_err| Error::io("Negative Arrow buffer length"))?;
        let abs_start = self
            .body_offset
            .checked_add(buf_off)
            .ok_or_else(|| Error::io("Arrow buffer offset overflow"))?;
        let abs_end = abs_start
            .checked_add(buf_len)
            .ok_or_else(|| Error::io("Arrow buffer length overflow"))?;
        if buf_off.saturating_add(buf_len) > self.body_len || abs_end > self.file_len {
            return Err(Error::io(
                "Invalid Arrow IPC buffer: extends past record batch body boundary",
            ));
        }
        if self.compression.is_some() {
            self.validate_compressed_buffer(abs_start, buf_len, expected)
        } else {
            if buf_len > *self.remaining_bytes {
                return Err(Error::io(
                    "Arrow IPC buffer sizes exceed maximum allowed memory budget",
                ));
            }
            *self.remaining_bytes = self.remaining_bytes.saturating_sub(buf_len);
            Ok(ValidatedIpcBuffer {
                abs_start,
                buf_len,
                declared_uncompressed: None,
                uncompressed_bytes: buf_len,
            })
        }
    }

    fn validate_validity_buf(
        &mut self,
        node_len: u64,
        null_count: u64,
    ) -> Result<ValidatedIpcBuffer> {
        self.validate_next_buffer(ExpectedIpcBuffer {
            allow_zero_len_compressed: null_count == 0 || node_len == 0,
            min_uncompressed_bytes: 0,
            elem_align: 1,
        })
    }

    fn validate_validity(&mut self, node_len: u64, null_count: u64) -> Result<()> {
        let _ = self.validate_validity_buf(node_len, null_count)?;
        Ok(())
    }

    fn validate_list_buffers(
        &mut self,
        node_len: u64,
        null_count: u64,
        offset_size: u64,
        in_list_child: bool,
    ) -> Result<(ValidatedIpcBuffer, u64)> {
        self.validate_validity(node_len, null_count)?;
        let expected_offsets = node_len.saturating_add(1);
        let min_offsets = expected_offsets
            .saturating_mul(offset_size)
            .max(offset_size);
        let elem_align = usize::try_from(offset_size).unwrap_or(8);
        let offsets_buf = self.validate_next_buffer(ExpectedIpcBuffer {
            allow_zero_len_compressed: false,
            min_uncompressed_bytes: min_offsets,
            elem_align,
        })?;
        let effective_offsets =
            validate_sentinel_elem_count(offsets_buf, expected_offsets, offset_size)?;
        let effective_len = effective_offsets.saturating_sub(1);
        self.check_effective_len(node_len, effective_len, in_list_child)?;
        Ok((offsets_buf, effective_len))
    }

    fn check_effective_len(
        &mut self,
        node_len: u64,
        effective_len: u64,
        in_list_child: bool,
    ) -> Result<()> {
        if effective_len > MAX_ARROW_ROWS {
            return Err(Error::io(format!(
                "Arrow IPC effective element count ({effective_len}) exceeds maximum allowed limit of {MAX_ARROW_ROWS}"
            )));
        }
        if in_list_child && effective_len > node_len {
            self.charge_nested_elements(effective_len - node_len)?;
        }
        Ok(())
    }

    fn read_uncompressed_sentinel_all_offsets_zero(
        &mut self,
        offsets_buf: ValidatedIpcBuffer,
        offset_size: u64,
    ) -> Result<bool> {
        if offsets_buf.buf_len < 8u64.saturating_add(offset_size)
            || !offsets_buf.uncompressed_bytes.is_multiple_of(offset_size)
        {
            return Ok(false);
        }
        let start = offsets_buf
            .abs_start
            .checked_add(8)
            .ok_or_else(|| Error::io("Arrow IPC offsets seek overflow"))?;
        self.file.seek(SeekFrom::Start(start))?;
        let mut remaining = offsets_buf.uncompressed_bytes;
        let mut chunk = [0u8; 8192];
        while remaining > 0 {
            let take = usize::try_from(remaining.min(8192))
                .map_err(|_err| Error::io("Arrow IPC offsets chunk length overflow"))?;
            if let Some(slice) = chunk.get_mut(..take) {
                self.file.read_exact(slice)?;
                if slice.iter().any(|&b| b != 0) {
                    return Ok(false);
                }
            }
            remaining -= u64::try_from(take).unwrap_or(u64::MAX);
        }
        Ok(true)
    }

    fn decode_compressed_buffer_as_array(
        &mut self,
        buf: ValidatedIpcBuffer,
        elem_count: u64,
        dtype: ArrowDataType,
        codec: CompressionType,
    ) -> Result<Box<dyn polars_arrow::array::Array>> {
        use polars_arrow_format::ipc as ipc_fmt;

        let buf_len_usize = usize::try_from(buf.buf_len)
            .map_err(|_err| Error::io("Arrow IPC compressed buffer length overflow"))?;
        let elem_count_i64 = i64::try_from(elem_count)
            .map_err(|_err| Error::io("Arrow IPC compressed element count overflow"))?;
        let buf_len_i64 = i64::try_from(buf.buf_len)
            .map_err(|_err| Error::io("Arrow IPC compressed buffer length overflow"))?;

        let batch = ipc_fmt::RecordBatch {
            length: elem_count_i64,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: elem_count_i64,
                null_count: 0,
            }]),
            buffers: Some(vec![
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 0,
                },
                ipc_fmt::Buffer {
                    offset: 0,
                    length: buf_len_i64,
                },
            ]),
            compression: Some(Box::new(ipc_fmt::BodyCompression {
                codec,
                method: BodyCompressionMethod::Buffer,
            })),
            variadic_buffer_counts: None,
        };
        let msg = ipc_fmt::Message {
            version: MetadataVersion::V5,
            header: Some(ipc_fmt::MessageHeader::RecordBatch(Box::new(batch))),
            body_length: buf_len_i64,
            custom_metadata: None,
        };
        let mut fb_builder = Builder::new();
        let fb = fb_builder.finish(&msg, None);
        let fb_len_padded = fb.len().div_ceil(8) * 8;
        let fb_len_i32 = i32::try_from(fb_len_padded)
            .map_err(|_err| Error::io("Arrow IPC synthetic message length overflow"))?;

        let mut stream_bytes = Vec::with_capacity(8 + fb_len_padded + buf_len_usize);
        stream_bytes.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
        push_i32_le(&mut stream_bytes, fb_len_i32);
        stream_bytes.extend_from_slice(fb);
        stream_bytes.resize(8 + fb_len_padded, 0);
        let body_start = stream_bytes.len();
        stream_bytes.resize(body_start + buf_len_usize, 0);
        self.file.seek(SeekFrom::Start(buf.abs_start))?;
        if let Some(body_slice) = stream_bytes.get_mut(body_start..) {
            self.file.read_exact(body_slice)?;
        }

        let mut schema = ArrowSchema::with_capacity(1);
        schema.insert("c".into(), Field::new("c".into(), dtype, false));
        let stream_meta = StreamMetadata {
            schema,
            custom_schema_metadata: None,
            version: MetadataVersion::V5,
            ipc_schema: IpcSchema {
                fields: vec![IpcField::default()],
                is_little_endian: cfg!(target_endian = "little"),
            },
        };
        let mut reader = StreamReader::new(Cursor::new(stream_bytes), stream_meta, None);
        let Some(Ok(StreamState::Some(chunk))) = reader.next() else {
            return Err(Error::io("Invalid compressed Arrow IPC buffer payload"));
        };
        chunk
            .into_arrays()
            .into_iter()
            .next()
            .ok_or_else(|| Error::io("Missing decoded column in compressed Arrow IPC buffer"))
    }

    fn decode_compressed_offsets_all_zero(
        &mut self,
        offsets_buf: ValidatedIpcBuffer,
        offset_count: u64,
        offset_size: u64,
        codec: CompressionType,
    ) -> Result<bool> {
        let offset_dtype = match offset_size {
            4 => ArrowDataType::Int32,
            8 => ArrowDataType::Int64,
            _ => return Ok(false),
        };
        let col =
            self.decode_compressed_buffer_as_array(offsets_buf, offset_count, offset_dtype, codec)?;
        let all_zero = match offset_size {
            4 => col
                .as_any()
                .downcast_ref::<PrimitiveArray<i32>>()
                .is_some_and(|arr| {
                    !arr.values().is_empty() && arr.values().iter().all(|&v| v == 0)
                }),
            8 => col
                .as_any()
                .downcast_ref::<PrimitiveArray<i64>>()
                .is_some_and(|arr| {
                    !arr.values().is_empty() && arr.values().iter().all(|&v| v == 0)
                }),
            _ => false,
        };
        Ok(all_zero)
    }

    fn offsets_all_zero(
        &mut self,
        offsets_buf: ValidatedIpcBuffer,
        node_len: u64,
        offset_size: u64,
    ) -> Result<bool> {
        let Some(codec) = self.compression else {
            return Ok(false);
        };
        if offsets_buf.buf_len < 8 || offsets_buf.buf_len > self.max_bytes {
            return Ok(false);
        }
        let offset_count = node_len
            .checked_add(1)
            .ok_or_else(|| Error::io("Arrow IPC offsets count overflow"))?;
        let required_bytes = offset_count
            .checked_mul(offset_size)
            .ok_or_else(|| Error::io("Arrow IPC offsets byte size overflow"))?;
        if offsets_buf.uncompressed_bytes != required_bytes {
            return Ok(false);
        }
        if offsets_buf.declared_uncompressed == Some(-1) {
            return self.read_uncompressed_sentinel_all_offsets_zero(offsets_buf, offset_size);
        }
        self.decode_compressed_offsets_all_zero(offsets_buf, offset_count, offset_size, codec)
    }

    fn compute_uncompressed_max_offset_entry_len(
        &mut self,
        offsets_buf: ValidatedIpcBuffer,
        required_bytes: u64,
        offset_size: u64,
        values_uncompressed_bytes: u64,
    ) -> Result<u64> {
        let is_sentinel = offsets_buf.declared_uncompressed == Some(-1);
        let start = if is_sentinel {
            offsets_buf
                .abs_start
                .checked_add(8)
                .ok_or_else(|| Error::io("Arrow IPC dictionary offsets seek overflow"))?
        } else {
            offsets_buf.abs_start
        };
        let bytes_to_read = if is_sentinel {
            offsets_buf.uncompressed_bytes
        } else {
            required_bytes
        };
        if !bytes_to_read.is_multiple_of(offset_size) {
            return Err(Error::io(
                "Invalid Arrow IPC dictionary offsets buffer alignment",
            ));
        }
        self.file.seek(SeekFrom::Start(start))?;
        let mut prev: Option<u64> = None;
        let mut max_diff = 0u64;
        let mut remaining = bytes_to_read;
        let mut chunk = [0u8; 8192];
        while remaining > 0 {
            let take = usize::try_from(remaining.min(8192))
                .map_err(|_err| Error::io("Arrow IPC dictionary offsets chunk overflow"))?;
            if let Some(slice) = chunk.get_mut(..take) {
                self.file.read_exact(slice)?;
                match offset_size {
                    4 => {
                        let (elems, _) = slice.as_chunks::<4>();
                        for &b in elems {
                            update_max_offset_diff(
                                i64::from(read_i32_le(b)),
                                values_uncompressed_bytes,
                                &mut prev,
                                &mut max_diff,
                            )?;
                        }
                    }
                    8 => {
                        let (elems, _) = slice.as_chunks::<8>();
                        for &b in elems {
                            update_max_offset_diff(
                                read_i64_le(b),
                                values_uncompressed_bytes,
                                &mut prev,
                                &mut max_diff,
                            )?;
                        }
                    }
                    _ => return Ok(values_uncompressed_bytes),
                }
            }
            remaining -= u64::try_from(take).unwrap_or(u64::MAX);
        }
        Ok(max_diff)
    }

    fn compute_max_offset_entry_len(
        &mut self,
        offsets_buf: ValidatedIpcBuffer,
        node_len: u64,
        offset_size: u64,
        values_uncompressed_bytes: u64,
    ) -> Result<u64> {
        let offset_count = node_len
            .checked_add(1)
            .ok_or_else(|| Error::io("Arrow IPC dictionary offsets count overflow"))?;
        let required_bytes = offset_count
            .checked_mul(offset_size)
            .ok_or_else(|| Error::io("Arrow IPC dictionary offsets byte size overflow"))?;
        if offsets_buf.uncompressed_bytes < required_bytes {
            return Err(Error::io(
                "Invalid Arrow IPC dictionary offsets buffer: shorter than required offsets",
            ));
        }
        if self.compression.is_none() || offsets_buf.declared_uncompressed == Some(-1) {
            return self.compute_uncompressed_max_offset_entry_len(
                offsets_buf,
                required_bytes,
                offset_size,
                values_uncompressed_bytes,
            );
        }

        let Some(codec) = self.compression else {
            return Ok(values_uncompressed_bytes);
        };
        let offset_dtype = match offset_size {
            4 => ArrowDataType::Int32,
            8 => ArrowDataType::Int64,
            _ => return Ok(values_uncompressed_bytes),
        };
        let col =
            self.decode_compressed_buffer_as_array(offsets_buf, offset_count, offset_dtype, codec)?;
        let mut prev: Option<u64> = None;
        let mut max_diff = 0u64;
        match offset_size {
            4 => {
                let arr = col
                    .as_any()
                    .downcast_ref::<PrimitiveArray<i32>>()
                    .ok_or_else(|| Error::io("Failed to decode compressed dictionary offsets"))?;
                for &v in arr.values().as_slice() {
                    update_max_offset_diff(
                        i64::from(v),
                        values_uncompressed_bytes,
                        &mut prev,
                        &mut max_diff,
                    )?;
                }
            }
            8 => {
                let arr = col
                    .as_any()
                    .downcast_ref::<PrimitiveArray<i64>>()
                    .ok_or_else(|| Error::io("Failed to decode compressed dictionary offsets"))?;
                for &v in arr.values().as_slice() {
                    update_max_offset_diff(v, values_uncompressed_bytes, &mut prev, &mut max_diff)?;
                }
            }
            _ => return Ok(values_uncompressed_bytes),
        }
        Ok(max_diff)
    }

    fn validate_offsets_and_values(
        &mut self,
        node_len: u64,
        null_count: u64,
        offset_size: u64,
        in_list_child: bool,
    ) -> Result<u64> {
        let (offsets_buf, effective_len) =
            self.validate_list_buffers(node_len, null_count, offset_size, in_list_child)?;
        let values_is_zero_len = self.buffers.front().is_some_and(|buf| buf.length() == 0);
        // `read_utf8`/`read_binary` passes `last_offset` from the (potentially `limit`-truncated
        // under nested `List`/`LargeList`/`Map`) offsets buffer as `row_limit`. A 0-length
        // compressed values buffer is only safe if EVERY offset in the offsets buffer is 0.
        let allow_zero_len_values = self.compression.is_some()
            && values_is_zero_len
            && self.offsets_all_zero(offsets_buf, node_len, offset_size)?;
        let values_buf = self.validate_next_buffer(ExpectedIpcBuffer {
            allow_zero_len_compressed: allow_zero_len_values,
            min_uncompressed_bytes: 0,
            elem_align: 1,
        })?;
        if self.track_max_string_len && node_len > 0 && values_buf.uncompressed_bytes > 0 {
            let max_entry = self.compute_max_offset_entry_len(
                offsets_buf,
                node_len,
                offset_size,
                values_buf.uncompressed_bytes,
            )?;
            self.max_string_entry_len = self.max_string_entry_len.max(max_entry);
        }
        Ok(effective_len)
    }

    fn read_ipc_bitmap_bytes(
        &mut self,
        buf: ValidatedIpcBuffer,
        bit_count: u64,
    ) -> Result<Vec<u8>> {
        let required_bytes = bit_count.div_ceil(8);
        let read_bytes = required_bytes.min(buf.uncompressed_bytes);
        if read_bytes == 0 {
            return Ok(Vec::new());
        }
        let read_len = usize::try_from(read_bytes)
            .map_err(|_err| Error::io("Arrow IPC validity bitmap length overflow"))?;
        if self.compression.is_none() || buf.declared_uncompressed == Some(-1) {
            let start = if buf.declared_uncompressed == Some(-1) {
                buf.abs_start
                    .checked_add(8)
                    .ok_or_else(|| Error::io("Arrow IPC validity bitmap offset overflow"))?
            } else {
                buf.abs_start
            };
            self.file.seek(SeekFrom::Start(start))?;
            let mut out = vec![0u8; read_len];
            self.file.read_exact(&mut out)?;
            return Ok(out);
        }
        let Some(codec) = self.compression else {
            return Ok(Vec::new());
        };
        let col = self.decode_compressed_buffer_as_array(
            buf,
            buf.uncompressed_bytes,
            ArrowDataType::UInt8,
            codec,
        )?;
        let arr = col
            .as_any()
            .downcast_ref::<PrimitiveArray<u8>>()
            .ok_or_else(|| Error::io("Failed to decode compressed Arrow IPC validity bitmap"))?;
        let slice = arr
            .values()
            .as_slice()
            .get(..read_len)
            .ok_or_else(|| Error::io("Truncated compressed Arrow IPC validity bitmap"))?;
        Ok(slice.to_vec())
    }

    fn scan_uncompressed_unsigned_dict_keys(
        &mut self,
        keys_buf: ValidatedIpcBuffer,
        elem_count: u64,
        key_width: u64,
        dict_len: u64,
        validity: Option<&[u8]>,
    ) -> Result<()> {
        let start = if keys_buf.declared_uncompressed == Some(-1) {
            keys_buf
                .abs_start
                .checked_add(8)
                .ok_or_else(|| Error::io("Arrow IPC dictionary keys seek overflow"))?
        } else {
            keys_buf.abs_start
        };
        self.file.seek(SeekFrom::Start(start))?;
        let mut remaining_elems = elem_count;
        let mut idx = 0u64;
        let mut chunk = [0u8; 8192];
        let elems_per_chunk = 8192u64 / key_width;
        while remaining_elems > 0 {
            let take_elems = remaining_elems.min(elems_per_chunk);
            let take_bytes = usize::try_from(take_elems.saturating_mul(key_width))
                .map_err(|_err| Error::io("Arrow IPC dictionary keys chunk overflow"))?;
            if let Some(slice) = chunk.get_mut(..take_bytes) {
                self.file.read_exact(slice)?;
                match key_width {
                    1 => {
                        for &b in slice.iter() {
                            check_dict_key_in_bounds(u64::from(b), idx, dict_len, validity)?;
                            idx = idx.saturating_add(1);
                        }
                    }
                    2 => {
                        let (elems, _) = slice.as_chunks::<2>();
                        for &b in elems {
                            check_dict_key_in_bounds(
                                u64::from(read_u16_le(b)),
                                idx,
                                dict_len,
                                validity,
                            )?;
                            idx = idx.saturating_add(1);
                        }
                    }
                    4 => {
                        let (elems, _) = slice.as_chunks::<4>();
                        for &b in elems {
                            check_dict_key_in_bounds(
                                u64::from(read_u32_le(b)),
                                idx,
                                dict_len,
                                validity,
                            )?;
                            idx = idx.saturating_add(1);
                        }
                    }
                    8 => {
                        let (elems, _) = slice.as_chunks::<8>();
                        for &b in elems {
                            check_dict_key_in_bounds(read_u64_le(b), idx, dict_len, validity)?;
                            idx = idx.saturating_add(1);
                        }
                    }
                    _ => {}
                }
            }
            remaining_elems -= take_elems;
        }
        Ok(())
    }

    fn scan_compressed_unsigned_dict_keys(
        &mut self,
        keys_buf: ValidatedIpcBuffer,
        elem_count: u64,
        key_type: IntegerType,
        codec: CompressionType,
        dict_len: u64,
        validity: Option<&[u8]>,
    ) -> Result<()> {
        let arrow_key_type = ArrowDataType::from(key_type);
        let col =
            self.decode_compressed_buffer_as_array(keys_buf, elem_count, arrow_key_type, codec)?;
        match key_type {
            IntegerType::UInt8 => {
                let arr = col
                    .as_any()
                    .downcast_ref::<PrimitiveArray<u8>>()
                    .ok_or_else(|| Error::io("Failed to decode compressed UInt8 dict keys"))?;
                for (i, &k) in arr.values().as_slice().iter().enumerate() {
                    let idx = u64::try_from(i).unwrap_or(u64::MAX);
                    check_dict_key_in_bounds(u64::from(k), idx, dict_len, validity)?;
                }
            }
            IntegerType::UInt16 => {
                let arr = col
                    .as_any()
                    .downcast_ref::<PrimitiveArray<u16>>()
                    .ok_or_else(|| Error::io("Failed to decode compressed UInt16 dict keys"))?;
                for (i, &k) in arr.values().as_slice().iter().enumerate() {
                    let idx = u64::try_from(i).unwrap_or(u64::MAX);
                    check_dict_key_in_bounds(u64::from(k), idx, dict_len, validity)?;
                }
            }
            IntegerType::UInt32 => {
                let arr = col
                    .as_any()
                    .downcast_ref::<PrimitiveArray<u32>>()
                    .ok_or_else(|| Error::io("Failed to decode compressed UInt32 dict keys"))?;
                for (i, &k) in arr.values().as_slice().iter().enumerate() {
                    let idx = u64::try_from(i).unwrap_or(u64::MAX);
                    check_dict_key_in_bounds(u64::from(k), idx, dict_len, validity)?;
                }
            }
            IntegerType::UInt64 => {
                let arr = col
                    .as_any()
                    .downcast_ref::<PrimitiveArray<u64>>()
                    .ok_or_else(|| Error::io("Failed to decode compressed UInt64 dict keys"))?;
                for (i, &k) in arr.values().as_slice().iter().enumerate() {
                    let idx = u64::try_from(i).unwrap_or(u64::MAX);
                    check_dict_key_in_bounds(k, idx, dict_len, validity)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn validate_unsigned_dictionary_keys(
        &mut self,
        key_type: IntegerType,
        validity_buf: ValidatedIpcBuffer,
        keys_buf: ValidatedIpcBuffer,
        node_len: u64,
        null_count: u64,
        dict_len: u64,
    ) -> Result<()> {
        let key_width = match key_type {
            IntegerType::UInt8 => 1u64,
            IntegerType::UInt16 => 2u64,
            IntegerType::UInt32 => 4u64,
            IntegerType::UInt64 => 8u64,
            _ => return Ok(()),
        };
        if node_len == 0 {
            return Ok(());
        }
        // `polars-arrow`'s `check_indexes_unchecked` checks `k > len` instead of `k >= len` for
        // unsigned dictionary keys, allowing `key == dict_len` to reach panics in Polars import.
        let validity = if null_count > 0 {
            let bm = self.read_ipc_bitmap_bytes(validity_buf, node_len)?;
            if !bitmap_has_any_valid(&bm, node_len) {
                return Ok(());
            }
            Some(bm)
        } else {
            None
        };
        if dict_len == 0 {
            return Err(Error::io(
                "Invalid Arrow IPC dictionary column: non-null keys reference an empty dictionary",
            ));
        }
        if self.compression.is_some() && !keys_buf.uncompressed_bytes.is_multiple_of(key_width) {
            return Err(Error::io(
                "Invalid Arrow IPC compressed dictionary keys buffer alignment",
            ));
        }
        let avail_elems = keys_buf.uncompressed_bytes / key_width;
        let elem_count = if keys_buf.declared_uncompressed == Some(-1) && null_count == 0 {
            avail_elems
        } else {
            node_len.min(avail_elems)
        };
        if elem_count == 0 {
            return Ok(());
        }
        if self.compression.is_none() || keys_buf.declared_uncompressed == Some(-1) {
            self.scan_uncompressed_unsigned_dict_keys(
                keys_buf,
                elem_count,
                key_width,
                dict_len,
                validity.as_deref(),
            )
        } else if let Some(codec) = self.compression {
            self.scan_compressed_unsigned_dict_keys(
                keys_buf,
                elem_count,
                key_type,
                codec,
                dict_len,
                validity.as_deref(),
            )
        } else {
            Ok(())
        }
    }

    fn validate_dictionary_column(
        &mut self,
        key_type: IntegerType,
        value_type: &ArrowDataType,
        ipc_field: &IpcField,
        node_len: u64,
        null_count: u64,
        in_list_child: bool,
    ) -> Result<()> {
        let validity_buf = self.validate_validity_buf(node_len, null_count)?;
        let keys_buf = self.validate_next_buffer(ExpectedIpcBuffer {
            allow_zero_len_compressed: node_len == 0,
            min_uncompressed_bytes: 0,
            elem_align: integer_align(key_type),
        })?;
        let effective_len =
            validate_sentinel_elem_count(keys_buf, node_len, integer_byte_width(key_type))?;
        self.check_effective_len(node_len, effective_len, in_list_child)?;
        let dict_id = ipc_field.dictionary_id.ok_or_else(|| {
            Error::io("Invalid Arrow IPC dictionary field: missing dictionary id")
        })?;
        let dict_len = self.dict_lengths.get(&dict_id).copied().ok_or_else(|| {
            Error::io(format!(
                "Invalid Arrow IPC dictionary column: missing DictionaryBatch for id {dict_id}"
            ))
        })?;
        self.validate_unsigned_dictionary_keys(
            key_type,
            validity_buf,
            keys_buf,
            node_len,
            null_count,
            dict_len,
        )?;
        if contains_fixed_size_list(value_type) {
            let per_row_elems = arrow_fsl_element_width_product(value_type).ok_or_else(|| {
                Error::io("Arrow IPC dictionary FixedSizeList element count overflow")
            })?;
            let expanded_elems = effective_len.checked_mul(per_row_elems).ok_or_else(|| {
                Error::io("Arrow IPC expanded dictionary FixedSizeList element count overflow")
            })?;
            if expanded_elems > MAX_ARROW_ROWS {
                return Err(Error::io(format!(
                    "Arrow IPC expanded dictionary FixedSizeList element count ({expanded_elems}) exceeds maximum allowed limit of {MAX_ARROW_ROWS}"
                )));
            }
            self.charge_nested_elements(expanded_elems)?;
        }
        if let Some(&entry_bytes) = self.dict_entry_bytes.get(&dict_id) {
            let expanded = effective_len.saturating_mul(entry_bytes);
            if expanded > *self.remaining_bytes {
                return Err(Error::io(
                    "Arrow IPC expanded dictionary size exceeds maximum allowed memory budget",
                ));
            }
            *self.remaining_bytes = self.remaining_bytes.saturating_sub(expanded);
        }
        Ok(())
    }

    fn sum_uncompressed_binview_logical_bytes(
        &mut self,
        views_buf: ValidatedIpcBuffer,
        effective_view_count: u64,
        max_variadic_buf_len: u64,
        max_allowed_logical: u64,
    ) -> Result<(u64, u64)> {
        let data_start = if views_buf.declared_uncompressed == Some(-1) {
            views_buf
                .abs_start
                .checked_add(8)
                .ok_or_else(|| Error::io("Arrow IPC views buffer offset overflow"))?
        } else {
            views_buf.abs_start
        };
        self.file.seek(SeekFrom::Start(data_start))?;
        let mut remaining_views = effective_view_count;
        let mut chunk_buf = [0u8; 8192];
        let mut logical_bytes = 0u64;
        let mut max_view_len = 0u64;
        while remaining_views > 0 {
            let views_this_chunk = remaining_views.min(512);
            let bytes_this_chunk = usize::try_from(views_this_chunk.saturating_mul(16))
                .map_err(|_err| Error::io("Arrow IPC views chunk length overflow"))?;
            if let Some(slice) = chunk_buf.get_mut(..bytes_this_chunk) {
                self.file.read_exact(slice)?;
                let (views, _) = slice.as_chunks::<16>();
                for view in views {
                    let view_len = read_u32_le([view[0], view[1], view[2], view[3]]);
                    max_view_len = max_view_len.max(u64::from(view_len));
                    accumulate_binview_len(
                        view_len,
                        max_variadic_buf_len,
                        &mut logical_bytes,
                        max_allowed_logical,
                    )?;
                }
            }
            remaining_views -= views_this_chunk;
        }
        Ok((logical_bytes, max_view_len))
    }

    fn sum_compressed_binview_logical_bytes(
        &mut self,
        views_buf: ValidatedIpcBuffer,
        effective_view_count: u64,
        codec: CompressionType,
        max_variadic_buf_len: u64,
        max_allowed_logical: u64,
    ) -> Result<(u64, u64)> {
        let u32_count = effective_view_count
            .checked_mul(4)
            .ok_or_else(|| Error::io("Arrow IPC views u32 count overflow"))?;
        let col = self.decode_compressed_buffer_as_array(
            views_buf,
            u32_count,
            ArrowDataType::UInt32,
            codec,
        )?;
        let arr = col
            .as_any()
            .downcast_ref::<PrimitiveArray<u32>>()
            .ok_or_else(|| Error::io("Failed to decode compressed Arrow IPC views buffer"))?;
        let (view_words, _) = arr.values().as_slice().as_chunks::<4>();
        let mut logical_bytes = 0u64;
        let mut max_view_len = 0u64;
        for &[view_len, _, _, _] in view_words {
            max_view_len = max_view_len.max(u64::from(view_len));
            accumulate_binview_len(
                view_len,
                max_variadic_buf_len,
                &mut logical_bytes,
                max_allowed_logical,
            )?;
        }
        Ok((logical_bytes, max_view_len))
    }

    fn validate_binview_column(
        &mut self,
        node_len: u64,
        null_count: u64,
        in_list_child: bool,
    ) -> Result<()> {
        self.validate_validity(node_len, null_count)?;
        let views_buf = self.validate_next_buffer(ExpectedIpcBuffer {
            allow_zero_len_compressed: node_len == 0,
            min_uncompressed_bytes: 0,
            elem_align: 4,
        })?;
        let effective_len = validate_sentinel_elem_count(views_buf, node_len, 16)?;
        self.check_effective_len(node_len, effective_len, in_list_child)?;
        let n_variadic = self.pop_variadic_count()?;
        let mut total_variadic_bytes = 0u64;
        let mut max_variadic_buf_len = 0u64;
        for _ in 0..n_variadic {
            // `read_binview` calls `read_bytes` with `row_limit: None`, so variadic buffers
            // are always read even when `node_len == 0`.
            let vbuf = self.validate_next_buffer(ExpectedIpcBuffer {
                allow_zero_len_compressed: false,
                min_uncompressed_bytes: 0,
                elem_align: 1,
            })?;
            total_variadic_bytes = total_variadic_bytes.saturating_add(vbuf.uncompressed_bytes);
            max_variadic_buf_len = max_variadic_buf_len.max(vbuf.uncompressed_bytes);
        }

        if node_len == 0 || n_variadic == 0 || max_variadic_buf_len <= 12 {
            if self.track_max_string_len && node_len > 0 {
                self.max_string_entry_len = self.max_string_entry_len.max(12);
            }
            return Ok(());
        }

        let effective_view_count = if views_buf.declared_uncompressed == Some(-1) {
            if !views_buf.uncompressed_bytes.is_multiple_of(16) {
                return Err(Error::io(
                    "Invalid Arrow IPC BinaryView/Utf8View: views buffer length is not a multiple of 16",
                ));
            }
            views_buf.uncompressed_bytes / 16
        } else if self.compression.is_some() {
            if !views_buf.uncompressed_bytes.is_multiple_of(16) {
                return Err(Error::io(
                    "Invalid Arrow IPC BinaryView/Utf8View: views buffer length is not a multiple of 16",
                ));
            }
            node_len.min(views_buf.uncompressed_bytes / 16)
        } else {
            let required_views_bytes = node_len.saturating_mul(16);
            if required_views_bytes > views_buf.buf_len {
                return Err(Error::io(
                    "Invalid Arrow IPC BinaryView/Utf8View: views buffer is smaller than node length",
                ));
            }
            node_len
        };

        // Fast-path: even if every view aliased the largest variadic buffer, total logical bytes
        // could not exceed the already-charged variadic buffer bytes.
        if !self.track_max_string_len
            && effective_view_count.saturating_mul(max_variadic_buf_len) <= total_variadic_bytes
        {
            return Ok(());
        }

        let max_allowed_logical = total_variadic_bytes.saturating_add(*self.remaining_bytes);
        let (logical_bytes, max_view_len) =
            if self.compression.is_none() || views_buf.declared_uncompressed == Some(-1) {
                self.sum_uncompressed_binview_logical_bytes(
                    views_buf,
                    effective_view_count,
                    max_variadic_buf_len,
                    max_allowed_logical,
                )?
            } else if let Some(codec) = self.compression {
                self.sum_compressed_binview_logical_bytes(
                    views_buf,
                    effective_view_count,
                    codec,
                    max_variadic_buf_len,
                    max_allowed_logical,
                )?
            } else {
                (0, 0)
            };

        if self.track_max_string_len {
            self.max_string_entry_len = self.max_string_entry_len.max(max_view_len);
        }
        let extra_aliased = logical_bytes.saturating_sub(total_variadic_bytes);
        *self.remaining_bytes = self.remaining_bytes.saturating_sub(extra_aliased);
        Ok(())
    }

    fn charge_nested_elements(&mut self, count: u64) -> Result<()> {
        *self.total_nested_elements = self.total_nested_elements.saturating_add(count);
        if *self.total_nested_elements > MAX_ARROW_ROWS
            || self.total_nested_elements.saturating_mul(8) > self.max_bytes
        {
            return Err(Error::io(format!(
                "Arrow IPC nested element count ({}) exceeds maximum allowed limit",
                *self.total_nested_elements
            )));
        }
        Ok(())
    }

    fn validate_single_child_container(
        &mut self,
        child: &Field,
        ipc_field: &IpcField,
        ctx: NodeValidationCtx,
        offset_size: Option<u64>,
        expected_child_len: Option<u64>,
    ) -> Result<()> {
        let child_ipc = ipc_field
            .fields
            .first()
            .ok_or_else(|| Error::io("Invalid Arrow nested IPC field metadata"))?;
        if let Some(off_size) = offset_size {
            let _ = self.validate_list_buffers(
                ctx.node_len,
                ctx.null_count,
                off_size,
                ctx.in_list_child,
            )?;
        } else {
            self.validate_validity(ctx.node_len, ctx.null_count)?;
        }
        self.validate_dtype(
            child.dtype(),
            child_ipc,
            ctx.depth + 1,
            true,
            expected_child_len,
        )
    }

    fn validate_fixed_size_list_column(
        &mut self,
        child: &Field,
        ipc_field: &IpcField,
        ctx: NodeValidationCtx,
        width: usize,
    ) -> Result<()> {
        let width_u64 = u64::try_from(width)
            .map_err(|_err| Error::io("Arrow IPC FixedSizeList width overflow"))?;
        if width_u64 == 0 {
            return Err(Error::io(
                "Invalid Arrow IPC FixedSizeList: width must be positive",
            ));
        }
        if width_u64 > MAX_ARROW_ROWS {
            return Err(Error::io(format!(
                "Arrow IPC FixedSizeList width ({width_u64}) exceeds maximum allowed limit of {MAX_ARROW_ROWS}"
            )));
        }
        let expanded = ctx
            .node_len
            .checked_mul(width_u64)
            .ok_or_else(|| Error::io("Arrow IPC FixedSizeList element count overflow"))?;
        if expanded > MAX_ARROW_ROWS || expanded.saturating_mul(8) > self.max_bytes {
            return Err(Error::io(format!(
                "Arrow IPC FixedSizeList expanded element count ({expanded}) exceeds maximum allowed limit"
            )));
        }
        self.validate_single_child_container(child, ipc_field, ctx, None, Some(expanded))
    }

    fn validate_fixed_size_binary_column(
        &mut self,
        elem_size: usize,
        ctx: NodeValidationCtx,
    ) -> Result<()> {
        self.validate_validity(ctx.node_len, ctx.null_count)?;
        let values_buf = self.validate_next_buffer(ExpectedIpcBuffer {
            allow_zero_len_compressed: ctx.node_len == 0 || elem_size == 0,
            min_uncompressed_bytes: 0,
            elem_align: 1,
        })?;
        let elem_width = u64::try_from(elem_size).unwrap_or(u64::MAX);
        let effective_len = validate_sentinel_elem_count(values_buf, ctx.node_len, elem_width)?;
        self.check_effective_len(ctx.node_len, effective_len, ctx.in_list_child)?;
        // Polars materializes FixedSizeBinary as BinaryView (16-byte View header per row).
        self.charge_expansion_bytes(effective_len.saturating_mul(16))
    }

    fn charge_expansion_bytes(&mut self, bytes: u64) -> Result<()> {
        if bytes > *self.remaining_bytes {
            return Err(Error::io(
                "Arrow IPC materialized column size exceeds maximum allowed memory budget",
            ));
        }
        *self.remaining_bytes = self.remaining_bytes.saturating_sub(bytes);
        Ok(())
    }

    fn validate_null_column(&mut self, node_len: u64) -> Result<()> {
        let null_bytes = node_len.saturating_mul(8);
        if null_bytes > *self.remaining_bytes {
            return Err(Error::io(
                "Arrow IPC Null array element count exceeds maximum allowed memory budget",
            ));
        }
        *self.remaining_bytes = self.remaining_bytes.saturating_sub(null_bytes);
        Ok(())
    }

    fn validate_primitive_column(
        &mut self,
        storage: &ArrowDataType,
        primitive: PrimitiveType,
        ctx: NodeValidationCtx,
    ) -> Result<()> {
        self.validate_validity(ctx.node_len, ctx.null_count)?;
        let values_buf = self.validate_next_buffer(ExpectedIpcBuffer {
            allow_zero_len_compressed: ctx.node_len == 0,
            min_uncompressed_bytes: 0,
            elem_align: primitive_align(primitive),
        })?;
        let effective_len = validate_sentinel_elem_count(
            values_buf,
            ctx.node_len,
            primitive_byte_width(primitive),
        )?;
        self.check_effective_len(ctx.node_len, effective_len, ctx.in_list_child)?;
        let extra_per_row = match storage {
            ArrowDataType::Decimal32(_, _) => 12u64,
            ArrowDataType::Decimal64(_, _) => 8u64,
            ArrowDataType::Time32(_) => 4u64,
            _ => 0u64,
        };
        if extra_per_row > 0 {
            self.charge_expansion_bytes(effective_len.saturating_mul(extra_per_row))?;
        }
        Ok(())
    }

    fn validate_dtype(
        &mut self,
        dtype: &ArrowDataType,
        ipc_field: &IpcField,
        depth: usize,
        in_list_child: bool,
        expected_len: Option<u64>,
    ) -> Result<()> {
        if depth > MAX_ARROW_SCHEMA_DEPTH {
            return Err(Error::io(format!(
                "Arrow IPC schema nesting depth exceeds maximum allowed limit of {MAX_ARROW_SCHEMA_DEPTH}"
            )));
        }
        // Reject unsupported/panicking schema types BEFORE `dtype.to_storage()` strips Extension wrappers.
        let _ = validate_arrow_schema_dtype(dtype, depth, self.max_bytes, None)?;
        let storage = dtype.to_storage();
        let (node_len, null_count) = self.pop_node()?;
        if let Some(exp_len) = expected_len
            && node_len != exp_len
        {
            return Err(Error::io(format!(
                "Invalid Arrow IPC field node length ({node_len}): does not match expected length ({exp_len})"
            )));
        }
        if node_len > MAX_ARROW_ROWS {
            return Err(Error::io(format!(
                "Arrow IPC field node length ({node_len}) exceeds maximum allowed limit of {MAX_ARROW_ROWS}"
            )));
        }
        if in_list_child {
            self.charge_nested_elements(node_len)?;
        }
        let ctx = NodeValidationCtx {
            node_len,
            null_count,
            depth,
            in_list_child,
        };
        match storage {
            ArrowDataType::Null => self.validate_null_column(node_len),
            ArrowDataType::Boolean => {
                self.validate_validity(node_len, null_count)?;
                let _ = self.validate_next_buffer(ExpectedIpcBuffer {
                    allow_zero_len_compressed: node_len == 0,
                    min_uncompressed_bytes: 0,
                    elem_align: 1,
                })?;
                Ok(())
            }
            ArrowDataType::Dictionary(key_type, value_type, _) => self.validate_dictionary_column(
                *key_type,
                value_type.as_ref(),
                ipc_field,
                node_len,
                null_count,
                in_list_child,
            ),
            ArrowDataType::FixedSizeBinary(elem_size) => {
                self.validate_fixed_size_binary_column(*elem_size, ctx)
            }
            ArrowDataType::Binary | ArrowDataType::Utf8 => {
                let effective_len =
                    self.validate_offsets_and_values(node_len, null_count, 4, in_list_child)?;
                self.charge_expansion_bytes(effective_len.saturating_mul(12))
            }
            ArrowDataType::LargeBinary | ArrowDataType::LargeUtf8 => {
                let effective_len =
                    self.validate_offsets_and_values(node_len, null_count, 8, in_list_child)?;
                self.charge_expansion_bytes(effective_len.saturating_mul(8))
            }
            ArrowDataType::List(child) | ArrowDataType::Map(child, _) => {
                self.validate_single_child_container(child, ipc_field, ctx, Some(4), None)
            }
            ArrowDataType::LargeList(child) => {
                self.validate_single_child_container(child, ipc_field, ctx, Some(8), None)
            }
            ArrowDataType::FixedSizeList(child, width) => {
                self.validate_fixed_size_list_column(child, ipc_field, ctx, *width)
            }
            ArrowDataType::Struct(fields) => {
                if fields.len() != ipc_field.fields.len() {
                    return Err(Error::io("Invalid Arrow Struct IPC field metadata"));
                }
                self.validate_validity(node_len, null_count)?;
                for (field, child_ipc) in fields.iter().zip(ipc_field.fields.iter()) {
                    self.validate_dtype(
                        field.dtype(),
                        child_ipc,
                        depth + 1,
                        in_list_child,
                        Some(node_len),
                    )?;
                }
                Ok(())
            }
            ArrowDataType::Union(_) => Err(Error::io("Unsupported Arrow IPC Union data type")),
            ArrowDataType::BinaryView | ArrowDataType::Utf8View => {
                self.validate_binview_column(node_len, null_count, in_list_child)
            }
            _ => match storage.to_physical_type() {
                PhysicalType::Primitive(primitive) => {
                    self.validate_primitive_column(storage, primitive, ctx)
                }
                _ => Err(Error::io("Unsupported Arrow IPC data type")),
            },
        }
    }
}

fn find_dict_value_type_in_dtype<'a>(
    id: i64,
    dtype: &'a ArrowDataType,
    ipc_field: &'a IpcField,
) -> Option<(&'a ArrowDataType, &'a IpcField)> {
    match dtype.to_storage() {
        ArrowDataType::Dictionary(_, inner, _) => {
            find_dict_value_type_in_dtype(id, inner.as_ref(), ipc_field)
        }
        ArrowDataType::List(field)
        | ArrowDataType::LargeList(field)
        | ArrowDataType::FixedSizeList(field, ..)
        | ArrowDataType::Map(field, ..) => {
            let child_ipc = ipc_field.fields.first()?;
            find_dict_value_type_in_field(id, field.as_ref(), child_ipc)
        }
        ArrowDataType::Struct(fields) => fields
            .iter()
            .zip(ipc_field.fields.iter())
            .find_map(|(f, child_ipc)| find_dict_value_type_in_field(id, f, child_ipc)),
        ArrowDataType::Union(u) => u
            .fields
            .iter()
            .zip(ipc_field.fields.iter())
            .find_map(|(f, child_ipc)| find_dict_value_type_in_field(id, f, child_ipc)),
        _ => None,
    }
}

fn find_dict_value_type_in_field<'a>(
    id: i64,
    field: &'a Field,
    ipc_field: &'a IpcField,
) -> Option<(&'a ArrowDataType, &'a IpcField)> {
    if ipc_field.dictionary_id == Some(id) {
        if let ArrowDataType::Dictionary(_, value_type, _) = field.dtype.to_storage() {
            return Some((value_type.as_ref(), ipc_field));
        }
        return None;
    }
    find_dict_value_type_in_dtype(id, &field.dtype, ipc_field)
}

fn find_dict_value_type<'a>(
    id: i64,
    schema: &'a ArrowSchema,
    ipc_fields: &'a [IpcField],
) -> Result<(&'a ArrowDataType, &'a IpcField)> {
    schema
        .iter_values()
        .zip(ipc_fields.iter())
        .find_map(|(field, ipc_field)| find_dict_value_type_in_field(id, field, ipc_field))
        .ok_or_else(|| Error::io(format!("Invalid Arrow dictionary batch id ({id})")))
}

struct ArrowPrevalidationCtx<'a> {
    file: &'a mut File,
    file_len: u64,
    max_bytes: u64,
    max_message_meta_bytes: u64,
    metadata: &'a FileMetadata,
    total_rows: u64,
    total_nested_elements: u64,
    remaining_bytes: u64,
    remaining_zstd_work_bytes: u64,
    dict_entry_bytes: HashMap<i64, u64>,
    dict_lengths: HashMap<i64, u64>,
    msg_buf: Vec<u8>,
}

impl ArrowPrevalidationCtx<'_> {
    fn validate_record_batch<'b>(
        &mut self,
        batch: RecordBatchRef<'_>,
        dtypes: impl Iterator<Item = (&'b ArrowDataType, &'b IpcField)>,
        expected_rows: u64,
        body_offset: u64,
        body_len: u64,
        track_max_string_len: bool,
    ) -> Result<u64> {
        let compression = match batch
            .compression()
            .map_err(|error| Error::io(format!("Invalid Arrow compression header: {error}")))?
        {
            Some(comp) => {
                let codec = comp.codec().map_err(|error| {
                    Error::io(format!("Invalid Arrow compression codec: {error}"))
                })?;
                let method = comp.method().map_err(|error| {
                    Error::io(format!("Invalid Arrow compression method: {error}"))
                })?;
                if method != BodyCompressionMethod::Buffer {
                    return Err(Error::io("Unsupported Arrow IPC compression method"));
                }
                Some(codec)
            }
            None => None,
        };
        let nodes: VecDeque<FieldNodeRef<'_>> = batch
            .nodes()
            .map_err(|error| Error::io(format!("Invalid Arrow node metadata: {error}")))?
            .ok_or_else(|| Error::io("Missing Arrow record batch nodes"))?
            .into_iter()
            .collect();
        let buffers: VecDeque<BufferRef<'_>> = batch
            .buffers()
            .map_err(|error| Error::io(format!("Invalid Arrow buffer metadata: {error}")))?
            .ok_or_else(|| Error::io("Missing Arrow record batch buffers"))?
            .into_iter()
            .collect();
        let variadic_buffer_counts: VecDeque<i64> = batch
            .variadic_buffer_counts()
            .map_err(|error| Error::io(format!("Invalid Arrow variadic buffer counts: {error}")))?
            .map_or_default(|counts| counts.into_iter().collect());

        let mut validator = IpcBlockValidator {
            file: self.file,
            file_len: self.file_len,
            max_bytes: self.max_bytes,
            body_offset,
            body_len,
            compression,
            remaining_bytes: &mut self.remaining_bytes,
            remaining_zstd_work_bytes: &mut self.remaining_zstd_work_bytes,
            total_nested_elements: &mut self.total_nested_elements,
            dict_entry_bytes: &self.dict_entry_bytes,
            dict_lengths: &self.dict_lengths,
            track_max_string_len,
            max_string_entry_len: 0,
            nodes,
            buffers,
            variadic_buffer_counts,
        };
        for (dtype, ipc_field) in dtypes {
            validator.validate_dtype(dtype, ipc_field, 0, false, Some(expected_rows))?;
        }
        while !validator.buffers.is_empty() {
            let _ = validator.validate_next_buffer(ExpectedIpcBuffer {
                allow_zero_len_compressed: false,
                min_uncompressed_bytes: 0,
                elem_align: 16,
            })?;
        }
        Ok(validator.max_string_entry_len)
    }

    fn read_ipc_message_bytes(&mut self, offset: u64, meta_data_len: u64) -> Result<Vec<u8>> {
        self.file.seek(SeekFrom::Start(offset))?;
        let mut prefix = [0u8; 4];
        self.file.read_exact(&mut prefix)?;
        let (fb_len_i32, prefix_bytes) = if prefix == [0xFF, 0xFF, 0xFF, 0xFF] {
            let mut len_bytes = [0u8; 4];
            self.file.read_exact(&mut len_bytes)?;
            (read_i32_le(len_bytes), 8u64)
        } else {
            (read_i32_le(prefix), 4u64)
        };
        let fb_len = u64::try_from(fb_len_i32)
            .map_err(|_err| Error::io("Invalid negative Arrow IPC message length"))?;
        if fb_len == 0
            || fb_len > self.max_message_meta_bytes
            || prefix_bytes + fb_len > meta_data_len
        {
            return Err(Error::io("Invalid Arrow IPC message flatbuffer length"));
        }
        let fb_len_usize =
            usize::try_from(fb_len).map_err(|_err| Error::io("Arrow IPC message size overflow"))?;
        let mut msg_bytes = std::mem::take(&mut self.msg_buf);
        msg_bytes.resize(fb_len_usize, 0);
        self.file.read_exact(&mut msg_bytes)?;
        Ok(msg_bytes)
    }

    fn validate_dictionary_batch(
        &mut self,
        dict: polars_arrow_format::ipc::DictionaryBatchRef<'_>,
        body_offset: u64,
        body_len: u64,
    ) -> Result<()> {
        if dict.is_delta().map_err(|error| {
            Error::io(format!("Invalid Arrow dictionary batch is_delta: {error}"))
        })? {
            return Err(Error::io(
                "Delta Arrow dictionary batches are not supported",
            ));
        }
        let id = dict
            .id()
            .map_err(|error| Error::io(format!("Invalid Arrow dictionary batch id: {error}")))?;
        let (value_type, value_ipc_field) =
            find_dict_value_type(id, &self.metadata.schema, &self.metadata.ipc_schema.fields)?;
        let data = dict
            .data()
            .map_err(|error| Error::io(format!("Invalid Arrow dictionary batch: {error}")))?
            .ok_or_else(|| Error::io("Missing Arrow dictionary batch payload"))?;
        let dict_rows = u64::try_from(data.length().map_err(|error| {
            Error::io(format!("Invalid Arrow dictionary batch length: {error}"))
        })?)
        .map_err(|_err| Error::io("Negative Arrow dictionary batch row count"))?;
        let first_node_len = data
            .nodes()
            .map_err(|error| Error::io(format!("Invalid Arrow dictionary batch nodes: {error}")))?
            .ok_or_else(|| Error::io("Missing Arrow dictionary batch nodes"))?
            .get(0)
            .map(|node| {
                u64::try_from(node.length())
                    .map_err(|_err| Error::io("Invalid negative Arrow dictionary node length"))
            })
            .transpose()?
            .ok_or_else(|| Error::io("Empty Arrow dictionary batch nodes"))?;
        if first_node_len != dict_rows {
            return Err(Error::io(format!(
                "Invalid Arrow dictionary batch: field node length ({first_node_len}) does not match batch length ({dict_rows})"
            )));
        }
        self.total_rows = self.total_rows.saturating_add(dict_rows);
        if self.total_rows > MAX_ARROW_ROWS {
            return Err(Error::io(format!(
                "Arrow IPC dictionary batch rows exceed maximum allowed limit of {MAX_ARROW_ROWS}"
            )));
        }
        let bytes_before = self.remaining_bytes;
        let is_string_dict = is_categorical_dict_value_type(value_type);
        let is_binary_dict = matches!(
            value_type,
            ArrowDataType::Binary | ArrowDataType::LargeBinary | ArrowDataType::BinaryView
        );
        let max_var_entry = self.validate_record_batch(
            data,
            std::iter::once((value_type, value_ipc_field)),
            dict_rows,
            body_offset,
            body_len,
            is_string_dict || is_binary_dict,
        )?;
        let dict_uncompressed_bytes = bytes_before.saturating_sub(self.remaining_bytes);
        let entry_bytes = if is_string_dict {
            max_var_entry.max(8)
        } else if is_binary_dict {
            if dict_rows == 0 {
                16
            } else {
                max_var_entry.saturating_add(16)
            }
        } else {
            let min_bytes = min_entry_bytes(value_type).ok_or_else(|| {
                Error::io("Arrow IPC dictionary value type per-row size overflow")
            })?;
            fixed_entry_bytes(value_type).unwrap_or_else(|| dict_uncompressed_bytes.max(min_bytes))
        };
        self.dict_entry_bytes
            .entry(id)
            .and_modify(|existing| *existing = (*existing).max(entry_bytes))
            .or_insert(entry_bytes);
        // Delta dictionaries are rejected above, so each DictionaryBatch replaces the active length.
        let _ = self.dict_lengths.insert(id, dict_rows);
        Ok(())
    }

    fn validate_ipc_block(&mut self, block: &Block) -> Result<()> {
        let offset = u64::try_from(block.offset)
            .map_err(|_err| Error::io("Invalid negative Arrow IPC block offset"))?;
        let meta_data_len = u64::try_from(block.meta_data_length)
            .map_err(|_err| Error::io("Invalid negative Arrow IPC metadata length"))?;
        let body_len = u64::try_from(block.body_length)
            .map_err(|_err| Error::io("Invalid negative Arrow IPC body length"))?;
        let body_offset = offset
            .checked_add(meta_data_len)
            .ok_or_else(|| Error::io("Arrow IPC block offset overflow"))?;
        let block_end = body_offset
            .checked_add(body_len)
            .ok_or_else(|| Error::io("Arrow IPC block end overflow"))?;
        if block_end > self.file_len || meta_data_len > self.max_message_meta_bytes {
            return Err(Error::io(
                "Invalid Arrow IPC block: metadata or body extends past end of file",
            ));
        }

        let msg_bytes = self.read_ipc_message_bytes(offset, meta_data_len)?;
        let result = (|| -> Result<()> {
            let message = MessageRef::read_as_root(&msg_bytes).map_err(|error| {
                Error::io(format!("Invalid Arrow IPC message flatbuffer: {error}"))
            })?;
            let _ = message.version().map_err(|error| {
                Error::io(format!("Invalid Arrow IPC message version: {error}"))
            })?;
            let header = message
                .header()
                .map_err(|error| Error::io(format!("Invalid Arrow IPC message header: {error}")))?
                .ok_or_else(|| Error::io("Missing Arrow IPC message header"))?;

            match header {
                MessageHeaderRef::RecordBatch(batch) => {
                    let rows = u64::try_from(batch.length().map_err(|error| {
                        Error::io(format!("Invalid Arrow batch length: {error}"))
                    })?)
                    .map_err(|_err| Error::io("Negative Arrow record batch row count"))?;
                    self.total_rows = self.total_rows.saturating_add(rows);
                    if self.total_rows > MAX_ARROW_ROWS {
                        return Err(Error::io(format!(
                            "Arrow IPC file exceeds maximum allowed row count of {MAX_ARROW_ROWS}"
                        )));
                    }
                    let schema = &self.metadata.schema;
                    let ipc_fields = &self.metadata.ipc_schema.fields;
                    let _ = self.validate_record_batch(
                        batch,
                        schema
                            .iter_values()
                            .zip(ipc_fields.iter())
                            .map(|(field, ipc_field)| (&field.dtype, ipc_field)),
                        rows,
                        body_offset,
                        body_len,
                        false,
                    )?;
                    Ok(())
                }
                MessageHeaderRef::DictionaryBatch(dict) => {
                    self.validate_dictionary_batch(dict, body_offset, body_len)
                }
                _ => Ok(()),
            }
        })();
        self.msg_buf = msg_bytes;
        result
    }
}

fn read_arrow_footer_bytes(
    file: &mut File,
    file_len: u64,
    max_footer_bytes: u64,
) -> Result<(u64, Vec<u8>)> {
    if file_len < 16 {
        return Err(Error::io("Invalid Arrow IPC file: file is too small"));
    }
    let mut head_magic = [0u8; 6];
    file.read_exact(&mut head_magic)?;
    if &head_magic != ARROW_MAGIC {
        return Err(Error::io(
            "Invalid Arrow IPC file: missing leading 'ARROW1' magic",
        ));
    }
    file.seek(SeekFrom::End(-10))?;
    let mut trailer = [0u8; 10];
    file.read_exact(&mut trailer)?;
    if trailer.get(4..10) != Some(ARROW_MAGIC.as_slice()) {
        return Err(Error::io(
            "Invalid Arrow IPC file: missing trailing 'ARROW1' magic",
        ));
    }
    let footer_len = u64::try_from(read_i32_le([
        trailer[0], trailer[1], trailer[2], trailer[3],
    ]))
    .map_err(|_err| Error::io("Invalid negative Arrow IPC footer length"))?;
    if footer_len == 0 || footer_len > max_footer_bytes || footer_len.saturating_add(16) > file_len
    {
        return Err(Error::io(format!(
            "Invalid Arrow IPC footer length ({footer_len} bytes)"
        )));
    }
    let footer_len_usize = usize::try_from(footer_len)
        .map_err(|_err| Error::io("Arrow IPC footer length overflow"))?;
    let footer_start = file_len
        .checked_sub(footer_len.saturating_add(10))
        .ok_or_else(|| Error::io("Invalid Arrow IPC footer offset"))?;
    file.seek(SeekFrom::Start(footer_start))?;
    let mut footer_bytes = vec![0u8; footer_len_usize];
    file.read_exact(&mut footer_bytes)?;
    Ok((footer_start, footer_bytes))
}

fn prevalidate_arrow_file(file: &mut File, max_bytes: u64) -> Result<()> {
    let file_len = file.metadata()?.len();
    let footer_cap = MAX_ARROW_FOOTER_BYTES.min(max_bytes.max(64 * 1024));
    let max_message_meta_bytes = MAX_ARROW_MESSAGE_META_BYTES.min(max_bytes.max(64 * 1024));
    let max_file_len = max_bytes
        .saturating_add(footer_cap)
        .saturating_add(max_bytes.min(64 * 1024 * 1024));
    if file_len > max_file_len {
        return Err(Error::io(format!(
            "Arrow IPC file size ({file_len} bytes) exceeds maximum allowed limit of {max_file_len} bytes"
        )));
    }
    let (footer_start, footer_bytes) = read_arrow_footer_bytes(file, file_len, footer_cap)?;
    // Inspect the raw FlatBuffers footer before `deserialize_footer` so `RunEndEncoded`,
    // `ListView`, `LargeListView` (`todo!()` panics) and deeply nested / DAG-expanded schemas
    // are rejected safely.
    let total_schema_nodes = prevalidate_arrow_footer(&footer_bytes, footer_cap)?;

    let metadata = deserialize_footer(&footer_bytes, file_len)
        .map_err(|error| Error::io(format!("Invalid Arrow IPC metadata: {error}")))?;
    if metadata.ipc_schema.is_little_endian != cfg!(target_endian = "little") {
        return Err(Error::io(
            "Arrow IPC file endianness does not match host platform endianness",
        ));
    }
    if metadata.schema.len() != metadata.ipc_schema.fields.len() {
        return Err(Error::io(
            "Invalid Arrow IPC metadata: schema field count mismatch",
        ));
    }
    let mut enum_budget = EnumMetadataBudget {
        total_categories: 0,
        total_estimated_bytes: 0,
        max_bytes,
    };
    for field in metadata.schema.iter_values() {
        let _ = validate_arrow_field(field, 0, max_bytes, Some(&mut enum_budget))?;
    }
    let total_blocks = metadata
        .blocks
        .len()
        .saturating_add(metadata.dictionaries.as_ref().map_or(0, Vec::len));
    if total_blocks > MAX_ARROW_BLOCKS {
        return Err(Error::io(format!(
            "Arrow IPC file block count ({total_blocks}) exceeds maximum allowed limit of {MAX_ARROW_BLOCKS}"
        )));
    }
    let block_nodes = total_blocks.saturating_mul(total_schema_nodes);
    if block_nodes > MAX_ARROW_BLOCK_NODES {
        return Err(Error::io(format!(
            "Arrow IPC blocks × schema nodes ({block_nodes}) exceeds maximum allowed limit of {MAX_ARROW_BLOCK_NODES}"
        )));
    }
    let block_overhead = u64::try_from(total_blocks.saturating_mul(total_schema_nodes.max(1)))
        .unwrap_or(u64::MAX)
        .saturating_mul(ARROW_BLOCK_NODE_OVERHEAD_BYTES);
    let total_meta_overhead = block_overhead.saturating_add(enum_budget.total_estimated_bytes);
    if total_meta_overhead > max_bytes {
        return Err(Error::io(format!(
            "Arrow IPC block and enum metadata overhead ({total_meta_overhead} bytes) exceeds maximum allowed memory budget of {max_bytes} bytes"
        )));
    }
    validate_ipc_block_ranges(
        metadata.dictionaries.as_deref(),
        &metadata.blocks,
        footer_start,
        max_message_meta_bytes,
    )?;

    let mut ctx = ArrowPrevalidationCtx {
        file,
        file_len,
        max_bytes,
        max_message_meta_bytes,
        metadata: &metadata,
        total_rows: 0,
        total_nested_elements: 0,
        remaining_bytes: max_bytes.saturating_sub(total_meta_overhead),
        remaining_zstd_work_bytes: max_bytes.saturating_mul(2),
        dict_entry_bytes: HashMap::new(),
        dict_lengths: HashMap::new(),
        msg_buf: Vec::new(),
    };
    if let Some(dicts) = &metadata.dictionaries {
        for block in dicts {
            ctx.validate_ipc_block(block)?;
        }
    }
    for block in &metadata.blocks {
        ctx.validate_ipc_block(block)?;
    }
    ctx.file.seek(SeekFrom::Start(0))?;
    Ok(())
}

fn open_and_scan_arrow(file_name: &str, max_bytes: u64) -> Result<LazyFrame> {
    let mut file = open_regular_file(Path::new(file_name))?;
    prevalidate_arrow_file(&mut file, max_bytes)?;
    // Read directly from the already-validated file handle to prevent open-by-path TOCTOU.
    let df = IpcReader::new(file)
        .set_rechunk(false)
        .finish()
        .map_err(|error| Error::io(error.to_string()))?;
    let max_rows_usize = usize::try_from(MAX_ARROW_ROWS).unwrap_or(usize::MAX);
    if df.height() > max_rows_usize {
        return Err(Error::io(format!(
            "Arrow IPC file exceeds maximum allowed row count of {MAX_ARROW_ROWS}"
        )));
    }
    let max_bytes_usize = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    if df.estimated_size() > max_bytes_usize {
        return Err(Error::io(format!(
            "Arrow IPC in-memory size exceeds maximum allowed limit of {max_bytes} bytes"
        )));
    }
    Ok(df.lazy())
}

rsql_driver::impl_dyn_driver!(Driver);

#[cfg(test)]
mod tests {
    use super::*;
    use polars::io::SerWriter;
    use polars::io::ipc::{IpcCompression, IpcWriter};
    use polars::prelude::{DataFrame, NamedFrom, Series};
    use polars_arrow_format::ipc as ipc_fmt;

    fn push_i64_le(out: &mut Vec<u8>, value: i64) {
        let raw = value.cast_unsigned();
        for shift in (0..64).step_by(8) {
            out.push(((raw >> shift) & 0xff) as u8);
        }
    }

    fn push_i128_le(out: &mut Vec<u8>, value: i128) {
        let raw = value.cast_unsigned();
        for shift in (0..128).step_by(8) {
            out.push(((raw >> shift) & 0xff) as u8);
        }
    }

    fn pad_to_8(buf: &mut Vec<u8>) {
        while !buf.len().is_multiple_of(8) {
            buf.push(0);
        }
    }

    fn write_ipc_message(out: &mut Vec<u8>, message: &ipc_fmt::Message) -> (i64, i32) {
        let offset = i64::try_from(out.len()).expect("offset");
        let mut builder = Builder::new();
        let fb = builder.finish(message, None);
        out.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
        let fb_len_padded = fb.len().div_ceil(8) * 8;
        push_i32_le(out, i32::try_from(fb_len_padded).expect("fb len"));
        out.extend_from_slice(fb);
        pad_to_8(out);
        let meta_len = i32::try_from(out.len()).expect("end") - i32::try_from(offset).expect("off");
        (offset, meta_len)
    }

    fn build_crafted_arrow_file(
        schema: ipc_fmt::Schema,
        batch: ipc_fmt::RecordBatch,
        body: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(ARROW_MAGIC);
        out.extend_from_slice(&[0, 0]);

        let schema_msg = ipc_fmt::Message {
            version: MetadataVersion::V5,
            header: Some(ipc_fmt::MessageHeader::Schema(Box::new(schema.clone()))),
            body_length: 0,
            custom_metadata: None,
        };
        let _ = write_ipc_message(&mut out, &schema_msg);

        let body_len = i64::try_from(body.len()).expect("body len");
        let batch_msg = ipc_fmt::Message {
            version: MetadataVersion::V5,
            header: Some(ipc_fmt::MessageHeader::RecordBatch(Box::new(batch))),
            body_length: body_len,
            custom_metadata: None,
        };
        let (offset, meta_data_length) = write_ipc_message(&mut out, &batch_msg);
        out.extend_from_slice(body);
        pad_to_8(&mut out);

        let footer = ipc_fmt::Footer {
            version: MetadataVersion::V5,
            schema: Some(Box::new(schema)),
            dictionaries: None,
            record_batches: Some(vec![Block {
                offset,
                meta_data_length,
                body_length: body_len,
            }]),
            custom_metadata: None,
        };
        let mut fb_builder = Builder::new();
        let footer_bytes = fb_builder.finish(&footer, None);
        out.extend_from_slice(footer_bytes);
        push_i32_le(&mut out, i32::try_from(footer_bytes.len()).expect("footer"));
        out.extend_from_slice(ARROW_MAGIC);
        out
    }

    const fn zstd_compression() -> ipc_fmt::BodyCompression {
        ipc_fmt::BodyCompression {
            codec: CompressionType::Zstd,
            method: BodyCompressionMethod::Buffer,
        }
    }

    fn simple_field(name: &str, ty: ipc_fmt::Type) -> ipc_fmt::Field {
        ipc_fmt::Field {
            name: Some(name.to_string()),
            nullable: true,
            type_: Some(ty),
            dictionary: None,
            children: None,
            custom_metadata: None,
        }
    }

    const fn native_endian() -> ipc_fmt::Endianness {
        if cfg!(target_endian = "little") {
            ipc_fmt::Endianness::Little
        } else {
            ipc_fmt::Endianness::Big
        }
    }

    fn run_arrow_bytes(name: &str, bytes: &[u8]) -> Result<LazyFrame> {
        let path = std::env::temp_dir().join(format!(
            "rsql_arrow_test_{name}_{}.arrow",
            std::process::id()
        ));
        std::fs::write(&path, bytes)?;
        let res = open_and_scan_arrow(&path.to_string_lossy(), 16 * 1024 * 1024);
        drop(std::fs::remove_file(&path));
        res
    }

    #[test]
    fn test_rejects_zero_len_compressed_variadic_and_offsets_buffers() {
        let endian = native_endian();
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };

        // 1. Compressed Utf8View with 0-byte variadic buffer (even with 0 rows)
        let utf8view_schema = ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![simple_field(
                "s",
                ipc_fmt::Type::Utf8View(Box::new(ipc_fmt::Utf8View {})),
            )]),
            custom_metadata: None,
            features: None,
        };
        let utf8view_batch = ipc_fmt::RecordBatch {
            length: 0,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: 0,
                null_count: 0,
            }]),
            buffers: Some(vec![zero_buf, zero_buf, zero_buf]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: Some(vec![1]),
        };
        let bytes = build_crafted_arrow_file(utf8view_schema, utf8view_batch, &[]);
        assert!(run_arrow_bytes("zero_variadic", &bytes).is_err());

        // 2. Compressed 0-row Utf8 with 0-byte offsets buffer (read_utf8 reads 1 + 0 = 1 offset)
        let utf8_schema = ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![simple_field(
                "s",
                ipc_fmt::Type::Utf8(Box::new(ipc_fmt::Utf8 {})),
            )]),
            custom_metadata: None,
            features: None,
        };
        let utf8_zero_offsets = ipc_fmt::RecordBatch {
            length: 0,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: 0,
                null_count: 0,
            }]),
            buffers: Some(vec![zero_buf, zero_buf, zero_buf]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: None,
        };
        let bytes = build_crafted_arrow_file(utf8_schema, utf8_zero_offsets, &[]);
        assert!(run_arrow_bytes("zero_utf8_offsets", &bytes).is_err());
    }

    #[test]
    fn test_rejects_zero_len_compressed_values_and_validity_buffers() {
        let int64_schema = ipc_fmt::Schema {
            endianness: native_endian(),
            fields: Some(vec![simple_field(
                "x",
                ipc_fmt::Type::Int(Box::new(ipc_fmt::Int {
                    bit_width: 64,
                    is_signed: true,
                })),
            )]),
            custom_metadata: None,
            features: None,
        };
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };

        // 1. Compressed Int64 with length = 1 and 0-byte values buffer
        let int64_zero_vals = ipc_fmt::RecordBatch {
            length: 1,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: 1,
                null_count: 0,
            }]),
            buffers: Some(vec![zero_buf, zero_buf]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: None,
        };
        let bytes = build_crafted_arrow_file(int64_schema.clone(), int64_zero_vals, &[]);
        assert!(run_arrow_bytes("zero_int64_values", &bytes).is_err());

        // 2. Compressed Int64 with null_count = 1 and 0-byte validity buffer
        let mut valid_body = Vec::new();
        push_i64_le(&mut valid_body, -1);
        push_i64_le(&mut valid_body, 42);
        let int64_zero_validity = ipc_fmt::RecordBatch {
            length: 1,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: 1,
                null_count: 1,
            }]),
            buffers: Some(vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 16,
                },
            ]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: None,
        };
        let bytes = build_crafted_arrow_file(int64_schema, int64_zero_validity, &valid_body);
        assert!(run_arrow_bytes("zero_validity", &bytes).is_err());
    }

    #[test]
    fn test_rejects_zero_declared_length_compressed_offsets() {
        let endian = native_endian();
        let utf8_schema = ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![simple_field(
                "s",
                ipc_fmt::Type::Utf8(Box::new(ipc_fmt::Utf8 {})),
            )]),
            custom_metadata: None,
            features: None,
        };
        let mut body = Vec::new();
        push_i64_le(&mut body, 0);
        push_i64_le(&mut body, -1);
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };
        let batch = ipc_fmt::RecordBatch {
            length: 1,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: 1,
                null_count: 0,
            }]),
            buffers: Some(vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 8,
                },
                ipc_fmt::Buffer {
                    offset: 8,
                    length: 8,
                },
            ]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: None,
        };
        let bytes = build_crafted_arrow_file(utf8_schema, batch, &body);
        assert!(run_arrow_bytes("zero_declared_utf8_offsets", &bytes).is_err());

        // List<Int32> with compressed offsets declaring 0 uncompressed bytes
        let list_field = ipc_fmt::Field {
            name: Some("xs".to_string()),
            nullable: true,
            type_: Some(ipc_fmt::Type::List(Box::new(ipc_fmt::List {}))),
            dictionary: None,
            children: Some(vec![simple_field(
                "item",
                ipc_fmt::Type::Int(Box::new(ipc_fmt::Int {
                    bit_width: 32,
                    is_signed: true,
                })),
            )]),
            custom_metadata: None,
        };
        let list_schema = ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![list_field]),
            custom_metadata: None,
            features: None,
        };
        let list_batch = ipc_fmt::RecordBatch {
            length: 1,
            nodes: Some(vec![
                ipc_fmt::FieldNode {
                    length: 1,
                    null_count: 0,
                },
                ipc_fmt::FieldNode {
                    length: 0,
                    null_count: 0,
                },
            ]),
            buffers: Some(vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 8,
                },
                zero_buf,
                zero_buf,
            ]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: None,
        };
        let bytes = build_crafted_arrow_file(list_schema, list_batch, &body);
        assert!(run_arrow_bytes("zero_declared_list_offsets", &bytes).is_err());
    }

    #[test]
    fn test_rejects_non_native_endianness_and_sentinel_16_byte_alignment() {
        let non_native_endian = if cfg!(target_endian = "little") {
            ipc_fmt::Endianness::Big
        } else {
            ipc_fmt::Endianness::Little
        };
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };

        // 1. Non-native endianness with Utf8View (would hit unreachable!() in polars-arrow)
        let big_endian_schema = ipc_fmt::Schema {
            endianness: non_native_endian,
            fields: Some(vec![simple_field(
                "s",
                ipc_fmt::Type::Utf8View(Box::new(ipc_fmt::Utf8View {})),
            )]),
            custom_metadata: None,
            features: None,
        };
        let big_endian_batch = ipc_fmt::RecordBatch {
            length: 0,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: 0,
                null_count: 0,
            }]),
            buffers: Some(vec![zero_buf, zero_buf, zero_buf]),
            compression: None,
            variadic_buffer_counts: Some(vec![1]),
        };
        let bytes = build_crafted_arrow_file(big_endian_schema, big_endian_batch, &[]);
        assert!(run_arrow_bytes("non_native_endian", &bytes).is_err());

        // 2. Compressed Decimal128 with declared == -1 uncompressed sentinel
        let decimal_schema = ipc_fmt::Schema {
            endianness: native_endian(),
            fields: Some(vec![simple_field(
                "d",
                ipc_fmt::Type::Decimal(Box::new(ipc_fmt::Decimal {
                    precision: 38,
                    scale: 2,
                    bit_width: 128,
                })),
            )]),
            custom_metadata: None,
            features: None,
        };
        let mut body = Vec::new();
        push_i64_le(&mut body, -1);
        push_i128_le(&mut body, 12_345);
        let decimal_batch = ipc_fmt::RecordBatch {
            length: 1,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: 1,
                null_count: 0,
            }]),
            buffers: Some(vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 24,
                },
            ]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: None,
        };
        let bytes = build_crafted_arrow_file(decimal_schema, decimal_batch, &body);
        assert!(run_arrow_bytes("decimal128_sentinel", &bytes).is_err());
    }

    #[test]
    fn test_accepts_valid_compressed_arrow_file_with_zero_len_validity() {
        let mut df = DataFrame::new_infer_height(vec![
            Series::new("id".into(), &[1i64, 2, 3]).into(),
            Series::new("name".into(), &["a", "bb", "ccc"]).into(),
        ])
        .expect("df");
        let path = std::env::temp_dir().join(format!(
            "rsql_arrow_test_valid_zstd_{}.arrow",
            std::process::id()
        ));
        let file = File::create(&path).expect("create");
        IpcWriter::new(file)
            .with_compression(Some(IpcCompression::default()))
            .finish(&mut df)
            .expect("write zstd arrow");
        let res = open_and_scan_arrow(&path.to_string_lossy(), 16 * 1024 * 1024);
        drop(std::fs::remove_file(&path));
        let collected = res
            .expect("valid compressed arrow")
            .collect()
            .expect("collect");
        assert_eq!(collected.height(), 3);
    }

    fn build_schema_only_arrow_file(schema: ipc_fmt::Schema) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(ARROW_MAGIC);
        out.extend_from_slice(&[0, 0]);
        let schema_msg = ipc_fmt::Message {
            version: MetadataVersion::V5,
            header: Some(ipc_fmt::MessageHeader::Schema(Box::new(schema.clone()))),
            body_length: 0,
            custom_metadata: None,
        };
        let _ = write_ipc_message(&mut out, &schema_msg);

        let footer = ipc_fmt::Footer {
            version: MetadataVersion::V5,
            schema: Some(Box::new(schema)),
            dictionaries: None,
            record_batches: Some(Vec::new()),
            custom_metadata: None,
        };
        let mut fb_builder = Builder::new();
        let footer_bytes = fb_builder.finish(&footer, None);
        out.extend_from_slice(footer_bytes);
        push_i32_le(&mut out, i32::try_from(footer_bytes.len()).expect("footer"));
        out.extend_from_slice(ARROW_MAGIC);
        out
    }

    #[test]
    fn test_rejects_todo_arrow_types_and_deep_schema_before_metadata_deserialization() {
        let endian = native_endian();

        // 1. RunEndEncoded, ListView, and LargeListView hit `todo!()` in `polars-arrow`.
        let int32_field = || {
            simple_field(
                "item",
                ipc_fmt::Type::Int(Box::new(ipc_fmt::Int {
                    bit_width: 32,
                    is_signed: true,
                })),
            )
        };
        let todo_cases = [
            (
                "run_end_encoded",
                ipc_fmt::Field {
                    name: Some("ree".to_string()),
                    nullable: true,
                    type_: Some(ipc_fmt::Type::RunEndEncoded(Box::new(
                        ipc_fmt::RunEndEncoded {},
                    ))),
                    dictionary: None,
                    children: Some(vec![int32_field(), int32_field()]),
                    custom_metadata: None,
                },
            ),
            (
                "list_view",
                ipc_fmt::Field {
                    name: Some("lv".to_string()),
                    nullable: true,
                    type_: Some(ipc_fmt::Type::ListView(Box::new(ipc_fmt::ListView {}))),
                    dictionary: None,
                    children: Some(vec![int32_field()]),
                    custom_metadata: None,
                },
            ),
            (
                "large_list_view",
                ipc_fmt::Field {
                    name: Some("llv".to_string()),
                    nullable: true,
                    type_: Some(ipc_fmt::Type::LargeListView(Box::new(
                        ipc_fmt::LargeListView {},
                    ))),
                    dictionary: None,
                    children: Some(vec![int32_field()]),
                    custom_metadata: None,
                },
            ),
        ];
        for (name, field) in todo_cases {
            let schema = ipc_fmt::Schema {
                endianness: endian,
                fields: Some(vec![field]),
                custom_metadata: None,
                features: None,
            };
            let bytes = build_schema_only_arrow_file(schema);
            assert!(
                run_arrow_bytes(name, &bytes).is_err(),
                "expected error for {name}"
            );
        }

        // 2. Deeply nested List<List<...>> exceeding MAX_ARROW_SCHEMA_DEPTH.
        let mut field = int32_field();
        for _ in 0..=MAX_ARROW_SCHEMA_DEPTH {
            field = ipc_fmt::Field {
                name: Some("nested".to_string()),
                nullable: true,
                type_: Some(ipc_fmt::Type::List(Box::new(ipc_fmt::List {}))),
                dictionary: None,
                children: Some(vec![field]),
                custom_metadata: None,
            };
        }
        let deep_schema = ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![field]),
            custom_metadata: None,
            features: None,
        };
        let bytes = build_schema_only_arrow_file(deep_schema);
        assert!(run_arrow_bytes("deep_arrow_schema", &bytes).is_err());
    }

    #[test]
    fn test_rejects_panicking_extension_and_int128_dict_schemas() {
        let endian = native_endian();

        // 1. Extension type (nested inside List)
        let ext_int = ipc_fmt::Field {
            name: Some("ext".to_string()),
            nullable: true,
            type_: Some(ipc_fmt::Type::Int(Box::new(ipc_fmt::Int {
                bit_width: 32,
                is_signed: true,
            }))),
            dictionary: None,
            children: None,
            custom_metadata: Some(vec![ipc_fmt::KeyValue {
                key: Some("ARROW:extension:name".to_string()),
                value: Some("custom.ext".to_string()),
            }]),
        };
        let nested_ext = ipc_fmt::Field {
            name: Some("xs".to_string()),
            nullable: true,
            type_: Some(ipc_fmt::Type::List(Box::new(ipc_fmt::List {}))),
            dictionary: None,
            children: Some(vec![ext_int]),
            custom_metadata: None,
        };
        let bytes = build_schema_only_arrow_file(ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![nested_ext]),
            custom_metadata: None,
            features: None,
        });
        assert!(run_arrow_bytes("nested_extension", &bytes).is_err());

        // 2. Nested Dictionary(Int128, Utf8)
        let dict_int128 = ipc_fmt::Field {
            name: Some("d".to_string()),
            nullable: true,
            type_: Some(ipc_fmt::Type::Utf8(Box::new(ipc_fmt::Utf8 {}))),
            dictionary: Some(Box::new(ipc_fmt::DictionaryEncoding {
                id: 0,
                index_type: Some(Box::new(ipc_fmt::Int {
                    bit_width: 128,
                    is_signed: true,
                })),
                is_ordered: false,
                dictionary_kind: ipc_fmt::DictionaryKind::DenseArray,
            })),
            children: None,
            custom_metadata: None,
        };
        let nested_dict = ipc_fmt::Field {
            name: Some("xs".to_string()),
            nullable: true,
            type_: Some(ipc_fmt::Type::List(Box::new(ipc_fmt::List {}))),
            dictionary: None,
            children: Some(vec![dict_int128]),
            custom_metadata: None,
        };
        let bytes = build_schema_only_arrow_file(ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![nested_dict]),
            custom_metadata: None,
            features: None,
        });
        assert!(run_arrow_bytes("nested_dict_i128", &bytes).is_err());
    }

    #[test]
    fn test_rejects_invalid_nested_arrow_decimal_schemas() {
        let endian = native_endian();
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };
        for (name, precision, scale, bit_width) in [
            ("nested_dec_p39", 39, 0, 128),
            ("nested_dec_p0", 0, 0, 128),
            ("nested_dec_s_gt_p", 10, 20, 128),
            ("nested_dec256", 10, 2, 256),
        ] {
            let dec_field = simple_field(
                "item",
                ipc_fmt::Type::Decimal(Box::new(ipc_fmt::Decimal {
                    precision,
                    scale,
                    bit_width,
                })),
            );
            let list_field = ipc_fmt::Field {
                name: Some("xs".to_string()),
                nullable: true,
                type_: Some(ipc_fmt::Type::List(Box::new(ipc_fmt::List {}))),
                dictionary: None,
                children: Some(vec![dec_field]),
                custom_metadata: None,
            };
            let list_batch = ipc_fmt::RecordBatch {
                length: 0,
                nodes: Some(vec![
                    ipc_fmt::FieldNode {
                        length: 0,
                        null_count: 0,
                    },
                    ipc_fmt::FieldNode {
                        length: 0,
                        null_count: 0,
                    },
                ]),
                buffers: Some(vec![zero_buf, zero_buf, zero_buf, zero_buf]),
                compression: None,
                variadic_buffer_counts: None,
            };
            let bytes = build_crafted_arrow_file(
                ipc_fmt::Schema {
                    endianness: endian,
                    fields: Some(vec![list_field]),
                    custom_metadata: None,
                    features: None,
                },
                list_batch,
                &[],
            );
            assert!(
                run_arrow_bytes(name, &bytes).is_err(),
                "expected error for {name}"
            );
        }
    }

    fn zstd_compress_i32_buffer(values: &[i32]) -> Vec<u8> {
        let mut df = DataFrame::new_infer_height(vec![Series::new("o".into(), values).into()])
            .expect("offsets df");
        let mut ipc_bytes = Vec::new();
        IpcWriter::new(&mut ipc_bytes)
            .with_compression(Some(IpcCompression::default()))
            .finish(&mut df)
            .expect("write zstd i32");
        let footer_len = usize::try_from(read_i32_le([
            ipc_bytes[ipc_bytes.len() - 10],
            ipc_bytes[ipc_bytes.len() - 9],
            ipc_bytes[ipc_bytes.len() - 8],
            ipc_bytes[ipc_bytes.len() - 7],
        ]))
        .expect("footer len");
        let footer_start = ipc_bytes.len() - 10 - footer_len;
        let footer = FooterRef::read_as_root(&ipc_bytes[footer_start..ipc_bytes.len() - 10])
            .expect("footer");
        let block = footer
            .record_batches()
            .expect("batches")
            .expect("some")
            .get(0)
            .expect("block");
        let msg_off = usize::try_from(block.offset()).expect("off");
        let meta_len = usize::try_from(block.meta_data_length()).expect("meta");
        let body_off = msg_off + meta_len;
        let fb_len = usize::try_from(read_i32_le([
            ipc_bytes[msg_off + 4],
            ipc_bytes[msg_off + 5],
            ipc_bytes[msg_off + 6],
            ipc_bytes[msg_off + 7],
        ]))
        .expect("fb len");
        let msg =
            MessageRef::read_as_root(&ipc_bytes[msg_off + 8..msg_off + 8 + fb_len]).expect("msg");
        let MessageHeaderRef::RecordBatch(rb) = msg.header().expect("hdr").expect("some") else {
            panic!("expected record batch");
        };
        let val_buf = rb
            .buffers()
            .expect("bufs")
            .expect("some")
            .get(1)
            .expect("val buf");
        let start = body_off + usize::try_from(val_buf.offset()).expect("boff");
        let len = usize::try_from(val_buf.length()).expect("blen");
        ipc_bytes[start..start + len].to_vec()
    }

    #[test]
    fn test_compressed_empty_utf8_values_buffer_accepts_zero_offset_and_rejects_nonzero() {
        let endian = native_endian();
        let utf8_schema = ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![simple_field(
                "s",
                ipc_fmt::Type::Utf8(Box::new(ipc_fmt::Utf8 {})),
            )]),
            custom_metadata: None,
            features: None,
        };
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };

        // 1. Valid Zstd-compressed Arrow IPC file with all-empty Utf8 values (64 empty strings ->
        // 65 zero offsets actually Zstd-compressed, NOT -1 sentinel) + 0-length values buffer.
        let zstd_zero_offsets = zstd_compress_i32_buffer(&vec![0i32; 65]);
        assert_ne!(
            read_i64_le(zstd_zero_offsets[..8].try_into().expect("hdr")),
            -1,
            "expected actual Zstd compression on 65 zero offsets"
        );
        let empty_vals_batch = ipc_fmt::RecordBatch {
            length: 64,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: 64,
                null_count: 0,
            }]),
            buffers: Some(vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: i64::try_from(zstd_zero_offsets.len()).expect("len"),
                },
                zero_buf,
            ]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: None,
        };
        let valid_bytes =
            build_crafted_arrow_file(utf8_schema.clone(), empty_vals_batch, &zstd_zero_offsets);
        let df = run_arrow_bytes("valid_zstd_empty_utf8", &valid_bytes)
            .expect("compressed all-empty Utf8 with 0-len values buffer should succeed")
            .collect()
            .expect("collect");
        assert_eq!(df.height(), 64);

        // 2. Crafted Zstd-compressed Arrow IPC file with non-zero last_offset (5) + 0-length
        // values buffer must fail cleanly with Err instead of panicking in `polars-arrow`.
        let mut nonzero_vals = vec![0i32; 65];
        nonzero_vals[64] = 5;
        let zstd_nonzero_offsets = zstd_compress_i32_buffer(&nonzero_vals);
        let crafted_batch = ipc_fmt::RecordBatch {
            length: 64,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: 64,
                null_count: 0,
            }]),
            buffers: Some(vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: i64::try_from(zstd_nonzero_offsets.len()).expect("len"),
                },
                zero_buf,
            ]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: None,
        };
        let crafted_bytes =
            build_crafted_arrow_file(utf8_schema, crafted_batch, &zstd_nonzero_offsets);
        assert!(run_arrow_bytes("nonzero_zstd_offset_zero_values", &crafted_bytes).is_err());
    }

    fn write_single_entry_binary_dict_block(
        out: &mut Vec<u8>,
        dict_id: i64,
        entry_len: usize,
    ) -> Block {
        let mut dict_body = Vec::with_capacity(8 + entry_len);
        push_i32_le(&mut dict_body, 0);
        push_i32_le(&mut dict_body, i32::try_from(entry_len).expect("len"));
        dict_body.resize(8 + entry_len, b'A');
        let body_length = i64::try_from(dict_body.len()).expect("dict body len");
        let dict_batch = ipc_fmt::DictionaryBatch {
            id: dict_id,
            data: Some(Box::new(ipc_fmt::RecordBatch {
                length: 1,
                nodes: Some(vec![ipc_fmt::FieldNode {
                    length: 1,
                    null_count: 0,
                }]),
                buffers: Some(vec![
                    ipc_fmt::Buffer {
                        offset: 0,
                        length: 0,
                    },
                    ipc_fmt::Buffer {
                        offset: 0,
                        length: 8,
                    },
                    ipc_fmt::Buffer {
                        offset: 8,
                        length: i64::try_from(entry_len).expect("entry len"),
                    },
                ]),
                compression: None,
                variadic_buffer_counts: None,
            })),
            is_delta: false,
        };
        let dict_msg = ipc_fmt::Message {
            version: MetadataVersion::V5,
            header: Some(ipc_fmt::MessageHeader::DictionaryBatch(Box::new(
                dict_batch,
            ))),
            body_length,
            custom_metadata: None,
        };
        let (offset, meta_data_length) = write_ipc_message(out, &dict_msg);
        out.extend_from_slice(&dict_body);
        pad_to_8(out);
        Block {
            offset,
            meta_data_length,
            body_length,
        }
    }

    fn build_binary_dict_arrow_file(entry_len: usize, num_keys: usize) -> Vec<u8> {
        let dict_field = ipc_fmt::Field {
            name: Some("b".to_string()),
            nullable: true,
            type_: Some(ipc_fmt::Type::Binary(Box::new(ipc_fmt::Binary {}))),
            dictionary: Some(Box::new(ipc_fmt::DictionaryEncoding {
                id: 7,
                index_type: Some(Box::new(ipc_fmt::Int {
                    bit_width: 8,
                    is_signed: false,
                })),
                is_ordered: false,
                dictionary_kind: ipc_fmt::DictionaryKind::DenseArray,
            })),
            children: None,
            custom_metadata: None,
        };
        let schema = ipc_fmt::Schema {
            endianness: native_endian(),
            fields: Some(vec![dict_field]),
            custom_metadata: None,
            features: None,
        };

        let mut out = Vec::new();
        out.extend_from_slice(ARROW_MAGIC);
        out.extend_from_slice(&[0, 0]);
        let schema_msg = ipc_fmt::Message {
            version: MetadataVersion::V5,
            header: Some(ipc_fmt::MessageHeader::Schema(Box::new(schema.clone()))),
            body_length: 0,
            custom_metadata: None,
        };
        let _ = write_ipc_message(&mut out, &schema_msg);

        let dict_block = write_single_entry_binary_dict_block(&mut out, 7, entry_len);

        let keys_body = vec![0u8; num_keys];
        let keys_body_len = i64::try_from(keys_body.len()).expect("keys len");
        let rb = ipc_fmt::RecordBatch {
            length: keys_body_len,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: keys_body_len,
                null_count: 0,
            }]),
            buffers: Some(vec![
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 0,
                },
                ipc_fmt::Buffer {
                    offset: 0,
                    length: keys_body_len,
                },
            ]),
            compression: None,
            variadic_buffer_counts: None,
        };
        let rb_msg = ipc_fmt::Message {
            version: MetadataVersion::V5,
            header: Some(ipc_fmt::MessageHeader::RecordBatch(Box::new(rb))),
            body_length: keys_body_len,
            custom_metadata: None,
        };
        let (rb_off, rb_meta_len) = write_ipc_message(&mut out, &rb_msg);
        out.extend_from_slice(&keys_body);
        pad_to_8(&mut out);

        let footer = ipc_fmt::Footer {
            version: MetadataVersion::V5,
            schema: Some(Box::new(schema)),
            dictionaries: Some(vec![dict_block]),
            record_batches: Some(vec![Block {
                offset: rb_off,
                meta_data_length: rb_meta_len,
                body_length: keys_body_len,
            }]),
            custom_metadata: None,
        };
        let mut fb_builder = Builder::new();
        let footer_bytes = fb_builder.finish(&footer, None);
        out.extend_from_slice(footer_bytes);
        push_i32_le(&mut out, i32::try_from(footer_bytes.len()).expect("footer"));
        out.extend_from_slice(ARROW_MAGIC);
        out
    }

    #[test]
    fn test_rejects_non_string_dictionary_expansion_oom() {
        // 1 entry of 100 KiB × 500,000 keys expands to ~50 GiB via `values.take(keys)`.
        let bomb_bytes = build_binary_dict_arrow_file(100_000, 500_000);
        assert!(run_arrow_bytes("non_string_dict_oom", &bomb_bytes).is_err());

        // Small legitimate Binary dictionary (8 bytes × 4 keys) succeeds cleanly.
        let small_bytes = build_binary_dict_arrow_file(8, 4);
        let df = run_arrow_bytes("non_string_dict_small", &small_bytes)
            .expect("small non-string dictionary should succeed")
            .collect()
            .expect("collect");
        assert_eq!(df.height(), 4);
    }

    #[test]
    fn test_rejects_invalid_timestamp_timezones() {
        let endian = native_endian();

        // 1. Top-level invalid timezone (0-batch and 1-row batch)
        let bad_ts_field = simple_field(
            "ts",
            ipc_fmt::Type::Timestamp(Box::new(ipc_fmt::Timestamp {
                unit: ipc_fmt::TimeUnit::Microsecond,
                timezone: Some("INVALID/Zone".to_string()),
            })),
        );
        let bad_ts_schema = ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![bad_ts_field]),
            custom_metadata: None,
            features: None,
        };
        let empty_bytes = build_schema_only_arrow_file(bad_ts_schema.clone());
        assert!(run_arrow_bytes("invalid_tz_empty", &empty_bytes).is_err());

        let mut body = Vec::new();
        push_i64_le(&mut body, 1_700_000_000_000_000);
        let one_row_batch = ipc_fmt::RecordBatch {
            length: 1,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: 1,
                null_count: 0,
            }]),
            buffers: Some(vec![
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 0,
                },
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 8,
                },
            ]),
            compression: None,
            variadic_buffer_counts: None,
        };
        let row_bytes = build_crafted_arrow_file(bad_ts_schema, one_row_batch, &body);
        assert!(run_arrow_bytes("invalid_tz_row", &row_bytes).is_err());

        // 2. Nested invalid timezone inside List and Struct
        let nested_list_ts = ipc_fmt::Field {
            name: Some("xs".to_string()),
            nullable: true,
            type_: Some(ipc_fmt::Type::List(Box::new(ipc_fmt::List {}))),
            dictionary: None,
            children: Some(vec![simple_field(
                "item",
                ipc_fmt::Type::Timestamp(Box::new(ipc_fmt::Timestamp {
                    unit: ipc_fmt::TimeUnit::Millisecond,
                    timezone: Some("Not/A_Zone".to_string()),
                })),
            )]),
            custom_metadata: None,
        };
        let nested_list_bytes = build_schema_only_arrow_file(ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![nested_list_ts]),
            custom_metadata: None,
            features: None,
        });
        assert!(run_arrow_bytes("invalid_tz_nested_list", &nested_list_bytes).is_err());

        let nested_struct_ts = ipc_fmt::Field {
            name: Some("st".to_string()),
            nullable: true,
            type_: Some(ipc_fmt::Type::Struct(Box::new(ipc_fmt::Struct {}))),
            dictionary: None,
            children: Some(vec![simple_field(
                "ts",
                ipc_fmt::Type::Timestamp(Box::new(ipc_fmt::Timestamp {
                    unit: ipc_fmt::TimeUnit::Nanosecond,
                    timezone: Some("+99:00".to_string()),
                })),
            )]),
            custom_metadata: None,
        };
        let nested_struct_bytes = build_schema_only_arrow_file(ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![nested_struct_ts]),
            custom_metadata: None,
            features: None,
        });
        assert!(run_arrow_bytes("invalid_tz_nested_struct", &nested_struct_bytes).is_err());
    }

    #[test]
    fn test_accepts_valid_timestamp_timezones() {
        let endian = native_endian();
        for (name, tz) in [("valid_tz_utc", "UTC"), ("valid_tz_offset", "+02:00")] {
            let valid_schema = ipc_fmt::Schema {
                endianness: endian,
                fields: Some(vec![simple_field(
                    "ts",
                    ipc_fmt::Type::Timestamp(Box::new(ipc_fmt::Timestamp {
                        unit: ipc_fmt::TimeUnit::Microsecond,
                        timezone: Some(tz.to_string()),
                    })),
                )]),
                custom_metadata: None,
                features: None,
            };
            let valid_bytes = build_schema_only_arrow_file(valid_schema);
            let df = run_arrow_bytes(name, &valid_bytes)
                .expect("valid timestamp timezone should succeed")
                .collect()
                .expect("collect");
            assert_eq!(df.width(), 1);
            assert_eq!(df.height(), 0);
        }
    }

    #[test]
    fn test_rejects_malformed_polars_field_metadata_and_object_extension() {
        use polars::prelude::{Categories, DataType, FrozenCategories};

        let endian = native_endian();
        let make_dict_field = |key: &str, value: &str| ipc_fmt::Field {
            name: Some("c".to_string()),
            nullable: true,
            type_: Some(ipc_fmt::Type::Utf8(Box::new(ipc_fmt::Utf8 {}))),
            dictionary: Some(Box::new(ipc_fmt::DictionaryEncoding {
                id: 0,
                index_type: Some(Box::new(ipc_fmt::Int {
                    bit_width: 8,
                    is_signed: false,
                })),
                is_ordered: false,
                dictionary_kind: ipc_fmt::DictionaryKind::DenseArray,
            })),
            children: None,
            custom_metadata: Some(vec![ipc_fmt::KeyValue {
                key: Some(key.to_string()),
                value: Some(value.to_string()),
            }]),
        };

        let bad_cases = [
            ("enum_legacy_bad", DTYPE_ENUM_VALUES_LEGACY, "bad"),
            ("enum_legacy_oob", DTYPE_ENUM_VALUES_LEGACY, "999;a"),
            ("enum_new_utf8_boundary", DTYPE_ENUM_VALUES_NEW, "1;€"),
            ("enum_new_dup", DTYPE_ENUM_VALUES_NEW, "1;a1;a"),
            ("cat2_bad", DTYPE_CATEGORICAL_NEW, "bad"),
            ("cat2_u8_phys", DTYPE_CATEGORICAL_NEW, "0;0;u8;"),
            ("cat2_u16_phys", DTYPE_CATEGORICAL_NEW, "0;0;u16;"),
            ("cat2_bad_phys", DTYPE_CATEGORICAL_NEW, "0;0;u64;"),
            ("cat2_missing_semi", DTYPE_CATEGORICAL_NEW, "0;0;u32"),
            (
                "polars_object_ext",
                ARROW_EXTENSION_NAME_KEY,
                POLARS_OBJECT_EXTENSION_NAME,
            ),
        ];

        for (name, key, val) in bad_cases {
            let bytes = build_schema_only_arrow_file(ipc_fmt::Schema {
                endianness: endian,
                fields: Some(vec![make_dict_field(key, val)]),
                custom_metadata: None,
                features: None,
            });
            assert!(
                run_arrow_bytes(name, &bytes).is_err(),
                "expected error for {name}"
            );
        }

        // Nested malformed metadata inside Struct and List
        let nested_struct = ipc_fmt::Field {
            name: Some("st".to_string()),
            nullable: true,
            type_: Some(ipc_fmt::Type::Struct(Box::new(ipc_fmt::Struct {}))),
            dictionary: None,
            children: Some(vec![make_dict_field(DTYPE_ENUM_VALUES_LEGACY, "bad")]),
            custom_metadata: None,
        };
        let bytes = build_schema_only_arrow_file(ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![nested_struct]),
            custom_metadata: None,
            features: None,
        });
        assert!(run_arrow_bytes("nested_struct_bad_enum_md", &bytes).is_err());

        let nested_list = ipc_fmt::Field {
            name: Some("xs".to_string()),
            nullable: true,
            type_: Some(ipc_fmt::Type::List(Box::new(ipc_fmt::List {}))),
            dictionary: None,
            children: Some(vec![make_dict_field(DTYPE_CATEGORICAL_NEW, "bad")]),
            custom_metadata: None,
        };
        let bytes = build_schema_only_arrow_file(ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![nested_list]),
            custom_metadata: None,
            features: None,
        });
        assert!(run_arrow_bytes("nested_list_bad_cat_md", &bytes).is_err());

        // Valid Polars Enum and Categorical round-trip via IpcWriter must still succeed
        let fcats = FrozenCategories::new(["alpha", "beta"]).expect("fcats");
        let enum_s = Series::new("e".into(), &["alpha", "beta"])
            .cast(&DataType::from_frozen_categories(fcats))
            .expect("cast enum");
        let cat_s = Series::new("cat".into(), &["x", "y"])
            .cast(&DataType::from_categories(Categories::global()))
            .expect("cast cat");
        let mut df = DataFrame::new_infer_height(vec![enum_s.into(), cat_s.into()]).expect("df");
        let mut ipc_bytes = Vec::new();
        IpcWriter::new(&mut ipc_bytes)
            .finish(&mut df)
            .expect("write ipc");
        let collected = run_arrow_bytes("valid_enum_and_cat", &ipc_bytes)
            .expect("valid enum/categorical arrow should succeed")
            .collect()
            .expect("collect");
        assert_eq!(collected.height(), 2);
        assert_eq!(collected.width(), 2);
    }

    #[test]
    fn test_accepts_u8_and_u16_arrow_columns() {
        let mut df = DataFrame::new_infer_height(vec![
            Series::new("u8_col".into(), &[0u8, 42, 255]).into(),
            Series::new("u16_col".into(), &[0u16, 1024, 65_535]).into(),
        ])
        .expect("df");
        let mut ipc_bytes = Vec::new();
        IpcWriter::new(&mut ipc_bytes)
            .finish(&mut df)
            .expect("write u8/u16 ipc");
        let collected = run_arrow_bytes("valid_u8_u16", &ipc_bytes)
            .expect("u8/u16 arrow IPC file should succeed without panicking")
            .collect()
            .expect("collect");
        assert_eq!(collected.height(), 3);
        assert_eq!(collected.width(), 2);
    }

    #[test]
    fn test_rejects_uncompressed_sentinel_offsets_trailing_nonzero_with_zero_len_values() {
        let endian = native_endian();
        let utf8_schema = ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![simple_field(
                "s",
                ipc_fmt::Type::Utf8(Box::new(ipc_fmt::Utf8 {})),
            )]),
            custom_metadata: None,
            features: None,
        };
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };

        // Crafted -1 sentinel offsets buffer: [(-1i64), 0i32, 0i32, 5i32] with node_len = 1.
        // `polars-arrow` returns all 3 offsets and reads `offsets.last() == 5 != 0`, which
        // would panic on the 0-byte compressed `values` buffer if prevalidation only checked
        // offset index `node_len` (1).
        let mut crafted_body = Vec::new();
        push_i64_le(&mut crafted_body, -1);
        push_i32_le(&mut crafted_body, 0);
        push_i32_le(&mut crafted_body, 0);
        push_i32_le(&mut crafted_body, 5);
        let crafted_batch = ipc_fmt::RecordBatch {
            length: 1,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: 1,
                null_count: 0,
            }]),
            buffers: Some(vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: i64::try_from(crafted_body.len()).expect("len"),
                },
                zero_buf,
            ]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: None,
        };
        let crafted_bytes =
            build_crafted_arrow_file(utf8_schema.clone(), crafted_batch, &crafted_body);
        assert!(run_arrow_bytes("sentinel_trailing_nonzero_offset", &crafted_bytes).is_err());

        // Exact-length -1 sentinel offsets [(-1i64), 0i32, 0i32] with 0-byte values succeeds.
        let mut valid_body = Vec::new();
        push_i64_le(&mut valid_body, -1);
        push_i32_le(&mut valid_body, 0);
        push_i32_le(&mut valid_body, 0);
        let valid_batch = ipc_fmt::RecordBatch {
            length: 1,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: 1,
                null_count: 0,
            }]),
            buffers: Some(vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: i64::try_from(valid_body.len()).expect("len"),
                },
                zero_buf,
            ]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: None,
        };
        let valid_bytes = build_crafted_arrow_file(utf8_schema, valid_batch, &valid_body);
        let df = run_arrow_bytes("sentinel_exact_zero_offset", &valid_bytes)
            .expect("exact-length -1 sentinel zero offsets should succeed")
            .collect()
            .expect("collect");
        assert_eq!(df.height(), 1);
    }

    #[test]
    fn test_rejects_oversized_timestamp_timezone_without_hanging() {
        let huge_tz = "A".repeat(200 * 1024);
        let schema = ipc_fmt::Schema {
            endianness: native_endian(),
            fields: Some(vec![simple_field(
                "ts",
                ipc_fmt::Type::Timestamp(Box::new(ipc_fmt::Timestamp {
                    unit: ipc_fmt::TimeUnit::Microsecond,
                    timezone: Some(huge_tz),
                })),
            )]),
            custom_metadata: None,
            features: None,
        };
        let bytes = build_schema_only_arrow_file(schema);
        let start = std::time::Instant::now();
        let err = run_arrow_bytes("huge_tz", &bytes)
            .err()
            .expect("oversized timezone must fail");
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
    fn test_rejects_binview_aliasing_cpu_dos() {
        let endian = native_endian();
        let utf8view_schema = ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![simple_field(
                "s",
                ipc_fmt::Type::Utf8View(Box::new(ipc_fmt::Utf8View {})),
            )]),
            custom_metadata: None,
            features: None,
        };

        // 2,000 views all aliasing a single 16 KiB non-ASCII variadic buffer:
        // raw buffer total = 32 KiB + 16 KiB = 48 KiB (well under 16 MiB budget),
        // logical aliased bytes = 2,000 * 16 KiB = 32 MiB > 16 MiB budget.
        let num_views = 2_000usize;
        let variadic_len = 16_384usize;
        let variadic_buf = "é".repeat(variadic_len / 2).into_bytes();
        assert_eq!(variadic_buf.len(), variadic_len);
        let prefix = read_i32_le([
            variadic_buf[0],
            variadic_buf[1],
            variadic_buf[2],
            variadic_buf[3],
        ]);
        let variadic_len_i32 = i32::try_from(variadic_len).expect("vlen");

        let mut views_buf = Vec::with_capacity(num_views * 16);
        for _ in 0..num_views {
            push_i32_le(&mut views_buf, variadic_len_i32); // length
            push_i32_le(&mut views_buf, prefix); // prefix
            push_i32_le(&mut views_buf, 0); // buffer_idx = 0
            push_i32_le(&mut views_buf, 0); // offset = 0
        }

        let mut body = Vec::new();
        let views_off = 0i64;
        let views_len = i64::try_from(views_buf.len()).expect("views len");
        body.extend_from_slice(&views_buf);
        pad_to_8(&mut body);
        let var_off = i64::try_from(body.len()).expect("var off");
        let var_len = i64::try_from(variadic_buf.len()).expect("var len");
        body.extend_from_slice(&variadic_buf);

        let batch = ipc_fmt::RecordBatch {
            length: i64::try_from(num_views).expect("rows"),
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: i64::try_from(num_views).expect("rows"),
                null_count: 0,
            }]),
            buffers: Some(vec![
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 0,
                },
                ipc_fmt::Buffer {
                    offset: views_off,
                    length: views_len,
                },
                ipc_fmt::Buffer {
                    offset: var_off,
                    length: var_len,
                },
            ]),
            compression: None,
            variadic_buffer_counts: Some(vec![1]),
        };
        let bytes = build_crafted_arrow_file(utf8view_schema, batch, &body);
        let err = run_arrow_bytes("binview_aliasing_dos", &bytes)
            .err()
            .expect("aliased Utf8View exceeding budget must be rejected");
        assert!(
            err.to_string().contains("logical view bytes"),
            "unexpected err: {err}"
        );

        // Positive control: normal Polars Utf8View column with inline and out-of-line strings.
        let long_a = "hello_world_long_string_value_0001".to_string();
        let long_b = "hello_world_long_string_value_0002".to_string();
        let mut df = DataFrame::new_infer_height(vec![
            Series::new("s".into(), &["short", long_a.as_str(), long_b.as_str()]).into(),
        ])
        .expect("df");
        let mut ipc_bytes = Vec::new();
        IpcWriter::new(&mut ipc_bytes)
            .with_compression(Some(IpcCompression::default()))
            .finish(&mut df)
            .expect("write ipc");
        let collected = run_arrow_bytes("valid_utf8view_zstd", &ipc_bytes)
            .expect("valid Utf8View should succeed")
            .collect()
            .expect("collect");
        assert_eq!(collected.height(), 3);
    }

    #[test]
    fn test_rejects_nested_list_utf8_nonzero_interior_offset_with_zero_len_values() {
        let endian = native_endian();
        let list_utf8_schema = ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![ipc_fmt::Field {
                name: Some("xs".to_string()),
                nullable: true,
                type_: Some(ipc_fmt::Type::List(Box::new(ipc_fmt::List {}))),
                dictionary: None,
                children: Some(vec![simple_field(
                    "item",
                    ipc_fmt::Type::Utf8(Box::new(ipc_fmt::Utf8 {})),
                )]),
                custom_metadata: None,
            }]),
            custom_metadata: None,
            features: None,
        };
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };

        // 1. Zstd-compressed child offsets [0, 5, 0] with outer List offsets [0, 1] and 0-byte values.
        // `read_list` passes `limit = Some(1)` to `read_utf8`, which reads only [0, 5] (`last_offset = 5`)
        // and would panic on the 0-byte values buffer if prevalidation only checked `.last() == Some(0)`.
        let mut outer_offs_body = Vec::new();
        push_i64_le(&mut outer_offs_body, -1);
        push_i32_le(&mut outer_offs_body, 0);
        push_i32_le(&mut outer_offs_body, 1);

        let child_zstd_offs = zstd_compress_i32_buffer(&[0i32, 5, 0]);
        let mut zstd_body = outer_offs_body.clone();
        pad_to_8(&mut zstd_body);
        let child_offs_start = i64::try_from(zstd_body.len()).expect("off");
        zstd_body.extend_from_slice(&child_zstd_offs);

        let zstd_batch = ipc_fmt::RecordBatch {
            length: 1,
            nodes: Some(vec![
                ipc_fmt::FieldNode {
                    length: 1,
                    null_count: 0,
                },
                ipc_fmt::FieldNode {
                    length: 2,
                    null_count: 0,
                },
            ]),
            buffers: Some(vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: i64::try_from(outer_offs_body.len()).expect("len"),
                },
                zero_buf,
                ipc_fmt::Buffer {
                    offset: child_offs_start,
                    length: i64::try_from(child_zstd_offs.len()).expect("len"),
                },
                zero_buf,
            ]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: None,
        };
        let zstd_bytes = build_crafted_arrow_file(list_utf8_schema.clone(), zstd_batch, &zstd_body);
        assert!(run_arrow_bytes("list_utf8_interior_nonzero_zstd", &zstd_bytes).is_err());

        // 2. Uncompressed sentinel (-1) child offsets [0, 5, 0] with 0-byte values buffer.
        let mut sentinel_body = outer_offs_body;
        pad_to_8(&mut sentinel_body);
        let child_sentinel_start = i64::try_from(sentinel_body.len()).expect("off");
        push_i64_le(&mut sentinel_body, -1);
        push_i32_le(&mut sentinel_body, 0);
        push_i32_le(&mut sentinel_body, 5);
        push_i32_le(&mut sentinel_body, 0);
        let child_sentinel_len =
            i64::try_from(sentinel_body.len()).expect("end") - child_sentinel_start;

        let sentinel_batch = ipc_fmt::RecordBatch {
            length: 1,
            nodes: Some(vec![
                ipc_fmt::FieldNode {
                    length: 1,
                    null_count: 0,
                },
                ipc_fmt::FieldNode {
                    length: 2,
                    null_count: 0,
                },
            ]),
            buffers: Some(vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 16,
                },
                zero_buf,
                ipc_fmt::Buffer {
                    offset: child_sentinel_start,
                    length: child_sentinel_len,
                },
                zero_buf,
            ]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: None,
        };
        let sentinel_bytes =
            build_crafted_arrow_file(list_utf8_schema, sentinel_batch, &sentinel_body);
        assert!(run_arrow_bytes("list_utf8_interior_nonzero_sentinel", &sentinel_bytes).is_err());
    }

    fn build_utf8_dict_arrow_file(entry_len: usize, num_keys: usize) -> Vec<u8> {
        let dict_field = ipc_fmt::Field {
            name: Some("s".to_string()),
            nullable: true,
            type_: Some(ipc_fmt::Type::Utf8(Box::new(ipc_fmt::Utf8 {}))),
            dictionary: Some(Box::new(ipc_fmt::DictionaryEncoding {
                id: 11,
                index_type: Some(Box::new(ipc_fmt::Int {
                    bit_width: 8,
                    is_signed: false,
                })),
                is_ordered: false,
                dictionary_kind: ipc_fmt::DictionaryKind::DenseArray,
            })),
            children: None,
            custom_metadata: None,
        };
        let schema = ipc_fmt::Schema {
            endianness: native_endian(),
            fields: Some(vec![dict_field]),
            custom_metadata: None,
            features: None,
        };

        let mut out = Vec::new();
        out.extend_from_slice(ARROW_MAGIC);
        out.extend_from_slice(&[0, 0]);
        let schema_msg = ipc_fmt::Message {
            version: MetadataVersion::V5,
            header: Some(ipc_fmt::MessageHeader::Schema(Box::new(schema.clone()))),
            body_length: 0,
            custom_metadata: None,
        };
        let _ = write_ipc_message(&mut out, &schema_msg);

        let dict_block = write_single_entry_binary_dict_block(&mut out, 11, entry_len);

        let keys_body = vec![0u8; num_keys];
        let keys_body_len = i64::try_from(keys_body.len()).expect("keys len");
        let rb = ipc_fmt::RecordBatch {
            length: keys_body_len,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: keys_body_len,
                null_count: 0,
            }]),
            buffers: Some(vec![
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 0,
                },
                ipc_fmt::Buffer {
                    offset: 0,
                    length: keys_body_len,
                },
            ]),
            compression: None,
            variadic_buffer_counts: None,
        };
        let rb_msg = ipc_fmt::Message {
            version: MetadataVersion::V5,
            header: Some(ipc_fmt::MessageHeader::RecordBatch(Box::new(rb))),
            body_length: keys_body_len,
            custom_metadata: None,
        };
        let (rb_off, rb_meta_len) = write_ipc_message(&mut out, &rb_msg);
        out.extend_from_slice(&keys_body);
        pad_to_8(&mut out);

        let footer = ipc_fmt::Footer {
            version: MetadataVersion::V5,
            schema: Some(Box::new(schema)),
            dictionaries: Some(vec![dict_block]),
            record_batches: Some(vec![Block {
                offset: rb_off,
                meta_data_length: rb_meta_len,
                body_length: keys_body_len,
            }]),
            custom_metadata: None,
        };
        let mut fb_builder = Builder::new();
        let footer_bytes = fb_builder.finish(&footer, None);
        out.extend_from_slice(footer_bytes);
        push_i32_le(&mut out, i32::try_from(footer_bytes.len()).expect("footer"));
        out.extend_from_slice(ARROW_MAGIC);
        out
    }

    #[test]
    fn test_rejects_string_dictionary_cpu_dos() {
        // 1 entry of 100 KiB × 500,000 rows = 50 GB logical string hashing work -> rejected instantly.
        let bomb_bytes = build_utf8_dict_arrow_file(100_000, 500_000);
        let start = std::time::Instant::now();
        let err = run_arrow_bytes("string_dict_cpu_dos", &bomb_bytes)
            .err()
            .expect("oversized string dictionary must be rejected");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "string dictionary rejection took too long: {:?}",
            start.elapsed()
        );
        assert!(
            err.to_string().contains("dictionary size"),
            "unexpected err: {err}"
        );

        // Small valid string dictionary (16 bytes × 10 rows) succeeds cleanly.
        let small_bytes = build_utf8_dict_arrow_file(16, 10);
        let df = run_arrow_bytes("string_dict_small", &small_bytes)
            .expect("small string dictionary should succeed")
            .collect()
            .expect("collect");
        assert_eq!(df.height(), 10);
    }

    #[test]
    fn test_rejects_unbounded_nested_null_list_and_fixed_size_list() {
        let endian = native_endian();
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };

        // 1. List<Null> with RecordBatch.length = 1 and child Null length = 2_000_000_000.
        let list_null_schema = ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![ipc_fmt::Field {
                name: Some("xs".to_string()),
                nullable: true,
                type_: Some(ipc_fmt::Type::List(Box::new(ipc_fmt::List {}))),
                dictionary: None,
                children: Some(vec![simple_field(
                    "item",
                    ipc_fmt::Type::Null(Box::new(ipc_fmt::Null {})),
                )]),
                custom_metadata: None,
            }]),
            custom_metadata: None,
            features: None,
        };
        let mut list_offs = Vec::new();
        push_i32_le(&mut list_offs, 0);
        push_i32_le(&mut list_offs, 2_000_000_000);
        let list_null_batch = ipc_fmt::RecordBatch {
            length: 1,
            nodes: Some(vec![
                ipc_fmt::FieldNode {
                    length: 1,
                    null_count: 0,
                },
                ipc_fmt::FieldNode {
                    length: 2_000_000_000,
                    null_count: 2_000_000_000,
                },
            ]),
            buffers: Some(vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 8,
                },
            ]),
            compression: None,
            variadic_buffer_counts: None,
        };
        let bytes = build_crafted_arrow_file(list_null_schema, list_null_batch, &list_offs);
        assert!(run_arrow_bytes("list_null_oom", &bytes).is_err());

        // 2. FixedSizeList<Null, 2_000_000_000> with RecordBatch.length = 1.
        let fsl_null_schema = ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![ipc_fmt::Field {
                name: Some("xs".to_string()),
                nullable: true,
                type_: Some(ipc_fmt::Type::FixedSizeList(Box::new(
                    ipc_fmt::FixedSizeList {
                        list_size: 2_000_000_000,
                    },
                ))),
                dictionary: None,
                children: Some(vec![simple_field(
                    "item",
                    ipc_fmt::Type::Null(Box::new(ipc_fmt::Null {})),
                )]),
                custom_metadata: None,
            }]),
            custom_metadata: None,
            features: None,
        };
        let fsl_null_batch = ipc_fmt::RecordBatch {
            length: 1,
            nodes: Some(vec![
                ipc_fmt::FieldNode {
                    length: 1,
                    null_count: 0,
                },
                ipc_fmt::FieldNode {
                    length: 2_000_000_000,
                    null_count: 2_000_000_000,
                },
            ]),
            buffers: Some(vec![zero_buf]),
            compression: None,
            variadic_buffer_counts: None,
        };
        let bytes = build_crafted_arrow_file(fsl_null_schema, fsl_null_batch, &[]);
        assert!(run_arrow_bytes("fsl_null_oom", &bytes).is_err());
    }

    fn start_ipc_file_with_schema(schema: &ipc_fmt::Schema) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(ARROW_MAGIC);
        out.extend_from_slice(&[0, 0]);
        let schema_msg = ipc_fmt::Message {
            version: MetadataVersion::V5,
            header: Some(ipc_fmt::MessageHeader::Schema(Box::new(schema.clone()))),
            body_length: 0,
            custom_metadata: None,
        };
        let _ = write_ipc_message(&mut out, &schema_msg);
        out
    }

    fn finish_ipc_file_with_footer(
        mut out: Vec<u8>,
        schema: ipc_fmt::Schema,
        dictionaries: Option<Vec<Block>>,
        record_batches: Vec<Block>,
    ) -> Vec<u8> {
        let footer = ipc_fmt::Footer {
            version: MetadataVersion::V5,
            schema: Some(Box::new(schema)),
            dictionaries,
            record_batches: Some(record_batches),
            custom_metadata: None,
        };
        let mut fb_builder = Builder::new();
        let footer_bytes = fb_builder.finish(&footer, None);
        out.extend_from_slice(footer_bytes);
        push_i32_le(&mut out, i32::try_from(footer_bytes.len()).expect("footer"));
        out.extend_from_slice(ARROW_MAGIC);
        out
    }

    fn build_u8_dict_schema(value_type: ipc_fmt::Type) -> ipc_fmt::Schema {
        let dict_field = ipc_fmt::Field {
            name: Some("d".to_string()),
            nullable: true,
            type_: Some(value_type),
            dictionary: Some(Box::new(ipc_fmt::DictionaryEncoding {
                id: 3,
                index_type: Some(Box::new(ipc_fmt::Int {
                    bit_width: 8,
                    is_signed: false,
                })),
                is_ordered: false,
                dictionary_kind: ipc_fmt::DictionaryKind::DenseArray,
            })),
            children: None,
            custom_metadata: None,
        };
        ipc_fmt::Schema {
            endianness: native_endian(),
            fields: Some(vec![dict_field]),
            custom_metadata: None,
            features: None,
        }
    }

    fn build_u8_dict_file_custom(
        value_type: ipc_fmt::Type,
        dict_len: i64,
        dict_buffers: Vec<ipc_fmt::Buffer>,
        dict_body: &[u8],
        keys: &[u8],
        validity: Option<&[u8]>,
        null_count: i64,
    ) -> Vec<u8> {
        let schema = build_u8_dict_schema(value_type);
        let mut out = start_ipc_file_with_schema(&schema);

        let dict_body_len = i64::try_from(dict_body.len()).expect("dict body len");
        let dict_msg = ipc_fmt::Message {
            version: MetadataVersion::V5,
            header: Some(ipc_fmt::MessageHeader::DictionaryBatch(Box::new(
                ipc_fmt::DictionaryBatch {
                    id: 3,
                    data: Some(Box::new(ipc_fmt::RecordBatch {
                        length: dict_len,
                        nodes: Some(vec![ipc_fmt::FieldNode {
                            length: dict_len,
                            null_count: 0,
                        }]),
                        buffers: Some(dict_buffers),
                        compression: None,
                        variadic_buffer_counts: None,
                    })),
                    is_delta: false,
                },
            ))),
            body_length: dict_body_len,
            custom_metadata: None,
        };
        let (dict_off, dict_meta_len) = write_ipc_message(&mut out, &dict_msg);
        out.extend_from_slice(dict_body);
        pad_to_8(&mut out);

        let mut rb_body = Vec::new();
        let val_buf = if let Some(bm) = validity {
            let len = i64::try_from(bm.len()).expect("bm len");
            rb_body.extend_from_slice(bm);
            pad_to_8(&mut rb_body);
            ipc_fmt::Buffer {
                offset: 0,
                length: len,
            }
        } else {
            ipc_fmt::Buffer {
                offset: 0,
                length: 0,
            }
        };
        let keys_off = i64::try_from(rb_body.len()).expect("keys off");
        let keys_len = i64::try_from(keys.len()).expect("keys len");
        rb_body.extend_from_slice(keys);
        pad_to_8(&mut rb_body);
        let rb_body_len = i64::try_from(rb_body.len()).expect("rb body len");
        let rb_msg = ipc_fmt::Message {
            version: MetadataVersion::V5,
            header: Some(ipc_fmt::MessageHeader::RecordBatch(Box::new(
                ipc_fmt::RecordBatch {
                    length: keys_len,
                    nodes: Some(vec![ipc_fmt::FieldNode {
                        length: keys_len,
                        null_count,
                    }]),
                    buffers: Some(vec![
                        val_buf,
                        ipc_fmt::Buffer {
                            offset: keys_off,
                            length: keys_len,
                        },
                    ]),
                    compression: None,
                    variadic_buffer_counts: None,
                },
            ))),
            body_length: rb_body_len,
            custom_metadata: None,
        };
        let (rb_off, rb_meta_len) = write_ipc_message(&mut out, &rb_msg);
        out.extend_from_slice(&rb_body);
        pad_to_8(&mut out);

        finish_ipc_file_with_footer(
            out,
            schema,
            Some(vec![Block {
                offset: dict_off,
                meta_data_length: dict_meta_len,
                body_length: dict_body_len,
            }]),
            vec![Block {
                offset: rb_off,
                meta_data_length: rb_meta_len,
                body_length: rb_body_len,
            }],
        )
    }

    #[test]
    fn test_rejects_unsigned_dictionary_key_equal_to_dict_len() {
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };
        let utf8_ty = ipc_fmt::Type::Utf8(Box::new(ipc_fmt::Utf8 {}));
        let int32_ty = ipc_fmt::Type::Int(Box::new(ipc_fmt::Int {
            bit_width: 32,
            is_signed: true,
        }));

        // 1. Dictionary(UInt8, Utf8) with dict_len == 0 and key == 0
        let mut empty_utf8_body = Vec::new();
        push_i32_le(&mut empty_utf8_body, 0);
        let empty_utf8_bufs = vec![
            zero_buf,
            ipc_fmt::Buffer {
                offset: 0,
                length: 4,
            },
            zero_buf,
        ];
        let bytes = build_u8_dict_file_custom(
            utf8_ty.clone(),
            0,
            empty_utf8_bufs,
            &empty_utf8_body,
            &[0],
            None,
            0,
        );
        assert!(run_arrow_bytes("u8_utf8_dict_len0_key0", &bytes).is_err());

        // 2. Dictionary(UInt8, Utf8) with dict_len == 1 and key == 1 (off-by-one bug)
        let mut one_utf8_body = Vec::new();
        push_i32_le(&mut one_utf8_body, 0);
        push_i32_le(&mut one_utf8_body, 1);
        one_utf8_body.push(b'a');
        let one_utf8_bufs = vec![
            zero_buf,
            ipc_fmt::Buffer {
                offset: 0,
                length: 8,
            },
            ipc_fmt::Buffer {
                offset: 8,
                length: 1,
            },
        ];
        let bytes = build_u8_dict_file_custom(
            utf8_ty.clone(),
            1,
            one_utf8_bufs.clone(),
            &one_utf8_body,
            &[1],
            None,
            0,
        );
        assert!(run_arrow_bytes("u8_utf8_dict_len1_key1", &bytes).is_err());

        // 3. Forged null_count == node_len (1) with validity bit 0 == 1 (valid!) and key == 1
        let bytes = build_u8_dict_file_custom(
            utf8_ty,
            1,
            one_utf8_bufs,
            &one_utf8_body,
            &[1],
            Some(&[0x01]),
            1,
        );
        assert!(run_arrow_bytes("u8_utf8_dict_forged_null_count", &bytes).is_err());

        // 4. Dictionary(UInt8, Int32) with dict_len == 0 and key == 0
        let bytes = build_u8_dict_file_custom(
            int32_ty.clone(),
            0,
            vec![zero_buf, zero_buf],
            &[],
            &[0],
            None,
            0,
        );
        assert!(run_arrow_bytes("u8_i32_dict_len0_key0", &bytes).is_err());

        // 5. Dictionary(UInt8, Int32) with dict_len == 1 and key == 1
        let mut one_i32_body = Vec::new();
        push_i32_le(&mut one_i32_body, 42);
        let one_i32_bufs = vec![
            zero_buf,
            ipc_fmt::Buffer {
                offset: 0,
                length: 4,
            },
        ];
        let bytes =
            build_u8_dict_file_custom(int32_ty, 1, one_i32_bufs, &one_i32_body, &[1], None, 0);
        assert!(run_arrow_bytes("u8_i32_dict_len1_key1", &bytes).is_err());
    }

    #[test]
    fn test_accepts_valid_unsigned_dictionary_arrays() {
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };
        let utf8_ty = ipc_fmt::Type::Utf8(Box::new(ipc_fmt::Utf8 {}));
        let int32_ty = ipc_fmt::Type::Int(Box::new(ipc_fmt::Int {
            bit_width: 32,
            is_signed: true,
        }));

        let mut one_i32_body = Vec::new();
        push_i32_le(&mut one_i32_body, 42);
        let valid_i32 = build_u8_dict_file_custom(
            int32_ty,
            1,
            vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 4,
                },
            ],
            &one_i32_body,
            &[0],
            None,
            0,
        );
        let df_i32 = run_arrow_bytes("u8_i32_dict_valid", &valid_i32)
            .expect("valid Dictionary(UInt8, Int32) should succeed")
            .collect()
            .expect("collect");
        assert_eq!(df_i32.height(), 1);

        let mut one_utf8_body = Vec::new();
        push_i32_le(&mut one_utf8_body, 0);
        push_i32_le(&mut one_utf8_body, 1);
        one_utf8_body.push(b'a');
        let valid_nullable_utf8 = build_u8_dict_file_custom(
            utf8_ty.clone(),
            1,
            vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 8,
                },
                ipc_fmt::Buffer {
                    offset: 8,
                    length: 1,
                },
            ],
            &one_utf8_body,
            &[0, 1],
            Some(&[0x01]),
            1,
        );
        let df_utf8 = run_arrow_bytes("u8_utf8_dict_valid_null_slot", &valid_nullable_utf8)
            .expect("valid nullable Dictionary(UInt8, Utf8) should succeed")
            .collect()
            .expect("collect");
        assert_eq!(df_utf8.height(), 2);

        let mut empty_utf8_body = Vec::new();
        push_i32_le(&mut empty_utf8_body, 0);
        let all_null_empty_dict = build_u8_dict_file_custom(
            utf8_ty,
            0,
            vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 4,
                },
                zero_buf,
            ],
            &empty_utf8_body,
            &[0, 0],
            Some(&[0x00]),
            2,
        );
        let df_all_null = run_arrow_bytes("u8_utf8_dict_all_null_empty", &all_null_empty_dict)
            .expect("all-null Dictionary(UInt8, Utf8) with empty dict should succeed")
            .collect()
            .expect("collect");
        assert_eq!(df_all_null.height(), 2);
    }

    #[test]
    fn test_rejects_aliased_duplicate_blocks_and_excessive_blocks_times_columns() {
        let endian = native_endian();
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };

        // 1. Aliased/duplicate 0-row RecordBatch blocks referencing the same byte range
        let schema = ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![simple_field(
                "x",
                ipc_fmt::Type::Int(Box::new(ipc_fmt::Int {
                    bit_width: 32,
                    is_signed: true,
                })),
            )]),
            custom_metadata: None,
            features: None,
        };
        let mut out = start_ipc_file_with_schema(&schema);
        let rb_msg = ipc_fmt::Message {
            version: MetadataVersion::V5,
            header: Some(ipc_fmt::MessageHeader::RecordBatch(Box::new(
                ipc_fmt::RecordBatch {
                    length: 0,
                    nodes: Some(vec![ipc_fmt::FieldNode {
                        length: 0,
                        null_count: 0,
                    }]),
                    buffers: Some(vec![zero_buf, zero_buf]),
                    compression: None,
                    variadic_buffer_counts: None,
                },
            ))),
            body_length: 0,
            custom_metadata: None,
        };
        let (rb_off, rb_meta_len) = write_ipc_message(&mut out, &rb_msg);
        let dup_block = Block {
            offset: rb_off,
            meta_data_length: rb_meta_len,
            body_length: 0,
        };
        let dup_bytes = finish_ipc_file_with_footer(out, schema, None, vec![dup_block; 100]);
        let err = run_arrow_bytes("aliased_duplicate_blocks", &dup_bytes)
            .err()
            .expect("duplicate aliased blocks must fail");
        assert!(
            err.to_string().contains("overlapping"),
            "unexpected err: {err}"
        );

        // 2. Excessive blocks × columns (500 distinct non-overlapping 0-row blocks × 2048 columns)
        let wide_fields: Vec<ipc_fmt::Field> = (0..2_048usize)
            .map(|i| {
                simple_field(
                    &format!("c{i}"),
                    ipc_fmt::Type::Null(Box::new(ipc_fmt::Null {})),
                )
            })
            .collect();
        let wide_schema = ipc_fmt::Schema {
            endianness: endian,
            fields: Some(wide_fields),
            custom_metadata: None,
            features: None,
        };
        let mut wide_out = start_ipc_file_with_schema(&wide_schema);
        let mut wide_blocks = Vec::with_capacity(500);
        for _ in 0..500 {
            let block_off = i64::try_from(wide_out.len()).expect("off");
            wide_out.extend_from_slice(&[0u8; 8]);
            wide_blocks.push(Block {
                offset: block_off,
                meta_data_length: 8,
                body_length: 0,
            });
        }
        let wide_bytes = finish_ipc_file_with_footer(wide_out, wide_schema, None, wide_blocks);
        let err = run_arrow_bytes("excessive_blocks_x_cols", &wide_bytes)
            .err()
            .expect("excessive blocks × schema nodes must fail");
        assert!(
            err.to_string().contains("schema nodes"),
            "unexpected err: {err}"
        );
    }

    fn run_arrow_bytes_with_limit(name: &str, bytes: &[u8], max_bytes: u64) -> Result<LazyFrame> {
        let path = std::env::temp_dir().join(format!(
            "rsql_arrow_test_{name}_{}.arrow",
            std::process::id()
        ));
        std::fs::write(&path, bytes)?;
        let res = open_and_scan_arrow(&path.to_string_lossy(), max_bytes);
        drop(std::fs::remove_file(&path));
        res
    }

    #[test]
    fn test_rejects_duplicate_struct_field_names() {
        let endian = native_endian();
        let int32_ty = ipc_fmt::Type::Int(Box::new(ipc_fmt::Int {
            bit_width: 32,
            is_signed: true,
        }));
        let dup_struct = ipc_fmt::Field {
            name: Some("s".to_string()),
            nullable: true,
            type_: Some(ipc_fmt::Type::Struct(Box::new(ipc_fmt::Struct {}))),
            dictionary: None,
            children: Some(vec![
                simple_field("a", int32_ty.clone()),
                simple_field("a", int32_ty.clone()),
            ]),
            custom_metadata: None,
        };
        let top_bytes = build_schema_only_arrow_file(ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![dup_struct.clone()]),
            custom_metadata: None,
            features: None,
        });
        let err = run_arrow_bytes("dup_struct_top", &top_bytes)
            .err()
            .expect("duplicate Struct field names must be rejected");
        assert!(
            err.to_string().contains("duplicate field name"),
            "unexpected err: {err}"
        );

        let nested_list = ipc_fmt::Field {
            name: Some("xs".to_string()),
            nullable: true,
            type_: Some(ipc_fmt::Type::List(Box::new(ipc_fmt::List {}))),
            dictionary: None,
            children: Some(vec![dup_struct]),
            custom_metadata: None,
        };
        let nested_bytes = build_schema_only_arrow_file(ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![nested_list]),
            custom_metadata: None,
            features: None,
        });
        assert!(run_arrow_bytes("dup_struct_nested", &nested_bytes).is_err());

        // Positive control: distinct struct field names succeed
        let ok_struct = ipc_fmt::Field {
            name: Some("s".to_string()),
            nullable: true,
            type_: Some(ipc_fmt::Type::Struct(Box::new(ipc_fmt::Struct {}))),
            dictionary: None,
            children: Some(vec![
                simple_field("a", int32_ty.clone()),
                simple_field("b", int32_ty),
            ]),
            custom_metadata: None,
        };
        let ok_bytes = build_schema_only_arrow_file(ipc_fmt::Schema {
            endianness: endian,
            fields: Some(vec![ok_struct]),
            custom_metadata: None,
            features: None,
        });
        let df = run_arrow_bytes("distinct_struct_ok", &ok_bytes)
            .expect("distinct struct field names should succeed")
            .collect()
            .expect("collect");
        assert_eq!(df.width(), 1);
    }

    fn build_single_col_arrow_bytes(
        col_name: &str,
        ty: ipc_fmt::Type,
        rows: i64,
        buffers: Vec<ipc_fmt::Buffer>,
        body: &[u8],
    ) -> Vec<u8> {
        build_crafted_arrow_file(
            ipc_fmt::Schema {
                endianness: native_endian(),
                fields: Some(vec![simple_field(col_name, ty)]),
                custom_metadata: None,
                features: None,
            },
            ipc_fmt::RecordBatch {
                length: rows,
                nodes: Some(vec![ipc_fmt::FieldNode {
                    length: rows,
                    null_count: 0,
                }]),
                buffers: Some(buffers),
                compression: None,
                variadic_buffer_counts: None,
            },
            body,
        )
    }

    #[test]
    fn test_rejects_materialization_expansion_oom_bypass() {
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };
        let limit = 256 * 1024u64;
        let rows = 20_000usize;
        let rows_i64 = i64::try_from(rows).expect("rows");

        // 1. FixedSizeBinary(1) x 20,000 rows: 20 KiB wire expands to ~320 KiB BinaryView > 256 KiB
        let fsb_body = vec![0x42u8; rows];
        let fsb_file = build_single_col_arrow_bytes(
            "b",
            ipc_fmt::Type::FixedSizeBinary(Box::new(ipc_fmt::FixedSizeBinary { byte_width: 1 })),
            rows_i64,
            vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: rows_i64,
                },
            ],
            &fsb_body,
        );
        let err = run_arrow_bytes_with_limit("fsb1_oom", &fsb_file, limit)
            .err()
            .expect("FixedSizeBinary(1) 16x OOM bypass must fail");
        assert!(err.to_string().contains("budget"), "unexpected err: {err}");

        // 2. Decimal32(9, 2) x 20,000 rows: 80 KiB wire expands to 320 KiB i128 > 256 KiB
        let dec32_body = vec![0u8; rows * 4];
        let dec32_file = build_single_col_arrow_bytes(
            "d",
            ipc_fmt::Type::Decimal(Box::new(ipc_fmt::Decimal {
                precision: 9,
                scale: 2,
                bit_width: 32,
            })),
            rows_i64,
            vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: i64::try_from(dec32_body.len()).expect("len"),
                },
            ],
            &dec32_body,
        );
        let err = run_arrow_bytes_with_limit("dec32_oom", &dec32_file, limit)
            .err()
            .expect("Decimal32 4x OOM bypass must fail");
        assert!(err.to_string().contains("budget"), "unexpected err: {err}");

        // 3. Utf8 x 20,000 empty strings: 80 KiB offsets expand to 320 KiB Utf8View > 256 KiB
        let utf8_body = vec![0u8; (rows + 1) * 4];
        let utf8_file = build_single_col_arrow_bytes(
            "s",
            ipc_fmt::Type::Utf8(Box::new(ipc_fmt::Utf8 {})),
            rows_i64,
            vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: i64::try_from(utf8_body.len()).expect("len"),
                },
                zero_buf,
            ],
            &utf8_body,
        );
        let err = run_arrow_bytes_with_limit("utf8_oom", &utf8_file, limit)
            .err()
            .expect("Utf8 4x OOM bypass must fail");
        assert!(err.to_string().contains("budget"), "unexpected err: {err}");

        // Positive control: small FixedSizeBinary(1) within budget succeeds
        let small_fsb = build_single_col_arrow_bytes(
            "b",
            ipc_fmt::Type::FixedSizeBinary(Box::new(ipc_fmt::FixedSizeBinary { byte_width: 1 })),
            4,
            vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 4,
                },
            ],
            b"abcd",
        );
        let df = run_arrow_bytes_with_limit("fsb1_small_ok", &small_fsb, limit)
            .expect("small FixedSizeBinary(1) within budget should succeed")
            .collect()
            .expect("collect");
        assert_eq!(df.height(), 4);
    }

    #[test]
    fn test_rejects_oversized_compressed_buf_len_and_file_len() {
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };
        let schema = ipc_fmt::Schema {
            endianness: native_endian(),
            fields: Some(vec![simple_field(
                "x",
                ipc_fmt::Type::Int(Box::new(ipc_fmt::Int {
                    bit_width: 32,
                    is_signed: true,
                })),
            )]),
            custom_metadata: None,
            features: None,
        };

        // 1. Single compressed buffer whose buf_len (80 KiB) exceeds max_bytes (64 KiB) while
        //    declared uncompressed length is tiny (4 bytes), with file_len within max_file_len.
        let limit = 64 * 1024u64;
        let big_buf_len = 80 * 1024usize;
        let mut big_comp_body = Vec::with_capacity(big_buf_len);
        push_i64_le(&mut big_comp_body, 4); // tiny declared uncompressed length
        big_comp_body.resize(big_buf_len, 0);
        let batch = ipc_fmt::RecordBatch {
            length: 1,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: 1,
                null_count: 0,
            }]),
            buffers: Some(vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: i64::try_from(big_comp_body.len()).expect("len"),
                },
            ]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: None,
        };
        let bytes = build_crafted_arrow_file(schema.clone(), batch, &big_comp_body);
        let err = run_arrow_bytes_with_limit("oversized_comp_buf_len", &bytes, limit)
            .err()
            .expect("oversized compressed buf_len must be rejected");
        assert!(err.to_string().contains("budget"), "unexpected err: {err}");

        // 2. Oversized file_len (> max_file_len) rejected upfront before reading footer.
        let huge_body = vec![0u8; 256 * 1024];
        let huge_batch = ipc_fmt::RecordBatch {
            length: 1,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: 1,
                null_count: 0,
            }]),
            buffers: Some(vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 4,
                },
            ]),
            compression: None,
            variadic_buffer_counts: None,
        };
        let huge_file = build_crafted_arrow_file(schema, huge_batch, &huge_body);
        let err = run_arrow_bytes_with_limit("oversized_arrow_file_len", &huge_file, limit)
            .err()
            .expect("oversized Arrow file_len must be rejected");
        assert!(
            err.to_string().contains("file size"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn test_rejects_zstd_window_log_27_amplification_and_accepts_valid_zstd() {
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };
        let schema = ipc_fmt::Schema {
            endianness: native_endian(),
            fields: Some(vec![simple_field(
                "x",
                ipc_fmt::Type::Int(Box::new(ipc_fmt::Int {
                    bit_width: 32,
                    is_signed: true,
                })),
            )]),
            custom_metadata: None,
            features: None,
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

        // 1. Standalone windowLog=27 frame rejected cleanly
        let mut body1 = Vec::new();
        push_i64_le(&mut body1, 4);
        body1.extend_from_slice(&zstd_win27_frame);
        let batch1 = ipc_fmt::RecordBatch {
            length: 1,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: 1,
                null_count: 0,
            }]),
            buffers: Some(vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: i64::try_from(body1.len()).expect("len"),
                },
            ]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: None,
        };
        let bytes1 = build_crafted_arrow_file(schema.clone(), batch1, &body1);
        let err = run_arrow_bytes("zstd_win27_arrow", &bytes1)
            .err()
            .expect("ZSTD windowLog=27 frame must be rejected");
        assert!(err.to_string().contains("ZSTD"), "unexpected err: {err}");

        // 2. Skippable frame followed by windowLog=27 frame also rejected cleanly
        let mut body2 = Vec::new();
        push_i64_le(&mut body2, 4);
        body2.extend_from_slice(&[0x50, 0x2A, 0x4D, 0x18]); // skippable magic 0x184D2A50
        body2.extend_from_slice(&[0x04, 0x00, 0x00, 0x00]); // skip length = 4
        body2.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]); // 4 skipped bytes
        body2.extend_from_slice(&zstd_win27_frame);
        let batch2 = ipc_fmt::RecordBatch {
            length: 1,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: 1,
                null_count: 0,
            }]),
            buffers: Some(vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: i64::try_from(body2.len()).expect("len"),
                },
            ]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: None,
        };
        let bytes2 = build_crafted_arrow_file(schema, batch2, &body2);
        let err = run_arrow_bytes("zstd_skippable_then_win27_arrow", &bytes2)
            .err()
            .expect("skippable + ZSTD windowLog=27 must be rejected");
        assert!(err.to_string().contains("ZSTD"), "unexpected err: {err}");

        // 3. Positive control: valid ZSTD-compressed Arrow IPC file still passes
        let mut valid_buf = Vec::new();
        let mut df =
            DataFrame::new(3, vec![Series::new("x".into(), &[10i32, 20, 30]).into()]).expect("df");
        let zstd_ipc = IpcCompression::default();
        assert!(matches!(zstd_ipc, IpcCompression::ZSTD(_)));
        IpcWriter::new(&mut valid_buf)
            .with_compression(Some(zstd_ipc))
            .finish(&mut df)
            .expect("write zstd arrow");
        let collected = run_arrow_bytes("valid_zstd_arrow_positive", &valid_buf)
            .expect("valid ZSTD Arrow IPC file should succeed")
            .collect()
            .expect("collect");
        assert_eq!(collected.height(), 3);
    }

    fn build_single_segment_zstd_zeros_frame(uncomp_len: usize) -> Vec<u8> {
        let raw_block_len = 100_000usize.min(uncomp_len);
        let mut frame = Vec::with_capacity(9 + 3 + raw_block_len + 1024);
        frame.extend_from_slice(&[0x28, 0xB5, 0x2F, 0xFD]); // ZSTD magic
        // FHD: fcs_flag = 2 (4-byte FCS), single_segment = 1, checksum = 0, dict_id = 0
        frame.push(0xA0);
        let uncomp_u32 = u32::try_from(uncomp_len).expect("u32");
        frame.extend_from_slice(&[
            (uncomp_u32 & 0xff) as u8,
            ((uncomp_u32 >> 8) & 0xff) as u8,
            ((uncomp_u32 >> 16) & 0xff) as u8,
            ((uncomp_u32 >> 24) & 0xff) as u8,
        ]);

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
            frame.push(0); // repeated byte value = 0
        }
        frame
    }

    #[test]
    fn test_rejects_sentinel_top_level_node_len_mismatch() {
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };
        // Top-level node_len (1) != batch.length (100_000) with -1 sentinel UInt8 buffer
        let u8_schema = ipc_fmt::Schema {
            endianness: native_endian(),
            fields: Some(vec![simple_field(
                "k",
                ipc_fmt::Type::Int(Box::new(ipc_fmt::Int {
                    bit_width: 8,
                    is_signed: false,
                })),
            )]),
            custom_metadata: None,
            features: None,
        };
        let mut sentinel_keys = Vec::with_capacity(8 + 100_000);
        push_i64_le(&mut sentinel_keys, -1);
        sentinel_keys.resize(8 + 100_000, 0);
        let bad_top_rb = ipc_fmt::RecordBatch {
            length: 100_000,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: 1,
                null_count: 0,
            }]),
            buffers: Some(vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: i64::try_from(sentinel_keys.len()).expect("len"),
                },
            ]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: None,
        };
        let bytes1 = build_crafted_arrow_file(u8_schema, bad_top_rb, &sentinel_keys);
        let err = run_arrow_bytes("sentinel_top_level_node_len_mismatch", &bytes1)
            .err()
            .expect("mismatched top-level node_len must be rejected");
        assert!(
            err.to_string().contains("field node length"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn test_rejects_sentinel_nested_list_child_inflation() {
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };
        // Nested List<Int8> with child node_len = 1 and -1 sentinel values containing 10,000 bytes
        let list_schema = ipc_fmt::Schema {
            endianness: native_endian(),
            fields: Some(vec![ipc_fmt::Field {
                name: Some("xs".to_string()),
                nullable: true,
                type_: Some(ipc_fmt::Type::List(Box::new(ipc_fmt::List {}))),
                dictionary: None,
                children: Some(vec![simple_field(
                    "item",
                    ipc_fmt::Type::Int(Box::new(ipc_fmt::Int {
                        bit_width: 8,
                        is_signed: true,
                    })),
                )]),
                custom_metadata: None,
            }]),
            custom_metadata: None,
            features: None,
        };
        let mut list_body = Vec::new();
        push_i64_le(&mut list_body, -1);
        push_i32_le(&mut list_body, 0);
        push_i32_le(&mut list_body, 1);
        let child_off = i64::try_from(list_body.len()).expect("off");
        push_i64_le(&mut list_body, -1);
        list_body.resize(list_body.len() + 10_000, 0);
        let child_len = i64::try_from(list_body.len()).expect("len") - child_off;
        let list_batch = ipc_fmt::RecordBatch {
            length: 1,
            nodes: Some(vec![
                ipc_fmt::FieldNode {
                    length: 1,
                    null_count: 0,
                },
                ipc_fmt::FieldNode {
                    length: 1,
                    null_count: 0,
                },
            ]),
            buffers: Some(vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 16,
                },
                zero_buf,
                ipc_fmt::Buffer {
                    offset: child_off,
                    length: child_len,
                },
            ]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: None,
        };
        let bytes2 = build_crafted_arrow_file(list_schema, list_batch, &list_body);
        let err = run_arrow_bytes("sentinel_nested_list_child_inflation", &bytes2)
            .err()
            .expect("oversized -1 sentinel child buffer must be rejected");
        assert!(
            err.to_string().contains("-1 sentinel"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn test_rejects_fsl_child_node_len_mismatch_and_binary_dict_amplification() {
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };
        // 1. FixedSizeList(Int32, 4) with child node_len = 2 != parent_len * 4 (4)
        let fsl_schema = ipc_fmt::Schema {
            endianness: native_endian(),
            fields: Some(vec![ipc_fmt::Field {
                name: Some("arr".to_string()),
                nullable: true,
                type_: Some(ipc_fmt::Type::FixedSizeList(Box::new(
                    ipc_fmt::FixedSizeList { list_size: 4 },
                ))),
                dictionary: None,
                children: Some(vec![simple_field(
                    "item",
                    ipc_fmt::Type::Int(Box::new(ipc_fmt::Int {
                        bit_width: 32,
                        is_signed: true,
                    })),
                )]),
                custom_metadata: None,
            }]),
            custom_metadata: None,
            features: None,
        };
        let fsl_batch = ipc_fmt::RecordBatch {
            length: 1,
            nodes: Some(vec![
                ipc_fmt::FieldNode {
                    length: 1,
                    null_count: 0,
                },
                ipc_fmt::FieldNode {
                    length: 2,
                    null_count: 0,
                },
            ]),
            buffers: Some(vec![
                zero_buf,
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: 8,
                },
            ]),
            compression: None,
            variadic_buffer_counts: None,
        };
        let bytes3 = build_crafted_arrow_file(fsl_schema, fsl_batch, &[0u8; 8]);
        let err = run_arrow_bytes("fsl_child_node_len_mismatch", &bytes3)
            .err()
            .expect("FixedSizeList child node_len mismatch must be rejected");
        assert!(
            err.to_string().contains("field node length"),
            "unexpected err: {err}"
        );

        // 2. Dictionary(UInt8, Binary) amplification (1 × 1 MiB entry × 100,000 keys > 16 MiB)
        let bin_dict_bomb = build_binary_dict_arrow_file(1024 * 1024, 100_000);
        let err = run_arrow_bytes("binary_dict_amplification", &bin_dict_bomb)
            .err()
            .expect("Binary dictionary amplification must be rejected");
        assert!(
            err.to_string().contains("expanded dictionary"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn test_rejects_footer_dag_shared_strings() {
        let big = "A".repeat(100 * 1024);
        let int_type = ipc_fmt::Type::Int(Box::new(ipc_fmt::Int {
            bit_width: 32,
            is_signed: true,
        }));

        // 1. FlatBuffers DAG string sharing in Footer.custom_metadata: one 100 KiB string
        //    referenced by 200 KeyValue entries -> 40 MiB expanded (> 16 MiB footer cap).
        let mut out = Vec::new();
        out.extend_from_slice(ARROW_MAGIC);
        out.extend_from_slice(&[0, 0]);
        let mut fb = Builder::new();
        let shared = fb.create_string(&big);
        let kv = ipc_fmt::KeyValue::create(&mut fb, Some(shared), Some(shared));
        let kvs = fb.create_vector(vec![kv; 200]);
        let col_name = fb.create_string("x");
        let single_field = ipc_fmt::Field::create(
            &mut fb,
            Some(col_name),
            true,
            Some(int_type.clone()),
            (),
            (),
            (),
        );
        let field_vec = fb.create_vector([single_field]);
        let schema = ipc_fmt::Schema::create(&mut fb, native_endian(), Some(field_vec), (), ());
        let empty_blocks: &[Block] = &[];
        let blocks = fb.create_vector(empty_blocks);
        let footer = ipc_fmt::Footer::create(
            &mut fb,
            MetadataVersion::V5,
            Some(schema),
            (),
            Some(blocks),
            Some(kvs),
        );
        let footer_bytes = fb.finish(footer, None);
        assert!(footer_bytes.len() < 256 * 1024);
        out.extend_from_slice(footer_bytes);
        push_i32_le(&mut out, i32::try_from(footer_bytes.len()).expect("len"));
        out.extend_from_slice(ARROW_MAGIC);
        let err = run_arrow_bytes("footer_dag_shared_kv_string", &out)
            .err()
            .expect("FlatBuffers DAG shared KV string must be rejected");
        assert!(
            err.to_string().contains("expanded string size"),
            "unexpected err: {err}"
        );

        // 2. FlatBuffers DAG string sharing in Field.name: one 100 KiB string referenced by 200 fields.
        let mut out2 = Vec::new();
        out2.extend_from_slice(ARROW_MAGIC);
        out2.extend_from_slice(&[0, 0]);
        let mut fb2 = Builder::new();
        let shared_name = fb2.create_string(&big);
        let shared_col = ipc_fmt::Field::create(
            &mut fb2,
            Some(shared_name),
            true,
            Some(int_type),
            (),
            (),
            (),
        );
        let shared_cols = fb2.create_vector(vec![shared_col; 200]);
        let schema2 = ipc_fmt::Schema::create(&mut fb2, native_endian(), Some(shared_cols), (), ());
        let blocks2 = fb2.create_vector(empty_blocks);
        let footer2 = ipc_fmt::Footer::create(
            &mut fb2,
            MetadataVersion::V5,
            Some(schema2),
            (),
            Some(blocks2),
            (),
        );
        let footer_bytes2 = fb2.finish(footer2, None);
        assert!(footer_bytes2.len() < 256 * 1024);
        out2.extend_from_slice(footer_bytes2);
        push_i32_le(&mut out2, i32::try_from(footer_bytes2.len()).expect("len"));
        out2.extend_from_slice(ARROW_MAGIC);
        let err = run_arrow_bytes("footer_dag_shared_field_name", &out2)
            .err()
            .expect("FlatBuffers DAG shared Field.name must be rejected");
        assert!(
            err.to_string().contains("expanded string size"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn test_rejects_cumulative_enum_metadata_amplification() {
        use std::fmt::Write as _;

        // 300 Dictionary(UInt8, Utf8) columns each with 1,000 categories -> 300,000 cumulative
        // categories (~20 MiB > 16 MiB limit), while each single field is well under the cap.
        let mut enum_str = String::new();
        for i in 0..1_000usize {
            write!(enum_str, "4;c{i:03}").expect("write");
        }
        let mut enum_fields = Vec::with_capacity(300);
        for col_idx in 0..300usize {
            enum_fields.push(ipc_fmt::Field {
                name: Some(format!("e{col_idx}")),
                nullable: true,
                type_: Some(ipc_fmt::Type::Utf8(Box::new(ipc_fmt::Utf8 {}))),
                dictionary: Some(Box::new(ipc_fmt::DictionaryEncoding {
                    id: i64::try_from(col_idx).expect("id"),
                    index_type: Some(Box::new(ipc_fmt::Int {
                        bit_width: 8,
                        is_signed: false,
                    })),
                    is_ordered: false,
                    dictionary_kind: ipc_fmt::DictionaryKind::DenseArray,
                })),
                children: None,
                custom_metadata: Some(vec![ipc_fmt::KeyValue {
                    key: Some(DTYPE_ENUM_VALUES_NEW.to_string()),
                    value: Some(enum_str.clone()),
                }]),
            });
        }
        let enum_schema = ipc_fmt::Schema {
            endianness: native_endian(),
            fields: Some(enum_fields),
            custom_metadata: None,
            features: None,
        };
        let mut out3 = Vec::new();
        out3.extend_from_slice(ARROW_MAGIC);
        out3.extend_from_slice(&[0, 0]);
        let footer3 = ipc_fmt::Footer {
            version: MetadataVersion::V5,
            schema: Some(Box::new(enum_schema)),
            dictionaries: None,
            record_batches: Some(Vec::new()),
            custom_metadata: None,
        };
        let mut fb3 = Builder::new();
        let footer_bytes3 = fb3.finish(&footer3, None);
        out3.extend_from_slice(footer_bytes3);
        push_i32_le(&mut out3, i32::try_from(footer_bytes3.len()).expect("len"));
        out3.extend_from_slice(ARROW_MAGIC);
        let err = run_arrow_bytes("cumulative_enum_metadata_amplification", &out3)
            .err()
            .expect("cumulative _PL_ENUM_VALUES2 amplification must be rejected");
        assert!(
            err.to_string().contains("enum metadata"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn test_accepts_single_segment_zstd_over_16_mib_under_default_budget() {
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };
        let uncomp_len = 17 * 1024 * 1024usize;
        let rows = i64::try_from(uncomp_len / 8).expect("rows");
        let zstd_frame = build_single_segment_zstd_zeros_frame(uncomp_len);
        let mut body = Vec::with_capacity(8 + zstd_frame.len());
        push_i64_le(&mut body, i64::try_from(uncomp_len).expect("len"));
        body.extend_from_slice(&zstd_frame);

        let schema = ipc_fmt::Schema {
            endianness: native_endian(),
            fields: Some(vec![simple_field(
                "x",
                ipc_fmt::Type::Int(Box::new(ipc_fmt::Int {
                    bit_width: 64,
                    is_signed: true,
                })),
            )]),
            custom_metadata: None,
            features: None,
        };
        let batch = ipc_fmt::RecordBatch {
            length: rows,
            nodes: Some(vec![ipc_fmt::FieldNode {
                length: rows,
                null_count: 0,
            }]),
            buffers: Some(vec![
                zero_buf,
                ipc_fmt::Buffer {
                    offset: 0,
                    length: i64::try_from(body.len()).expect("len"),
                },
            ]),
            compression: Some(Box::new(zstd_compression())),
            variadic_buffer_counts: None,
        };
        let bytes = build_crafted_arrow_file(schema, batch, &body);
        let df = run_arrow_bytes_with_limit(
            "single_segment_zstd_17mib",
            &bytes,
            DEFAULT_MAX_ARROW_BYTES,
        )
        .expect("valid single-segment 17 MiB ZSTD buffer must succeed under 512 MiB budget")
        .collect()
        .expect("collect");
        assert_eq!(df.height(), uncomp_len / 8);
    }

    struct NestedDictBatch<'a> {
        len: i64,
        nodes: Vec<ipc_fmt::FieldNode>,
        buffers: Vec<ipc_fmt::Buffer>,
        body: &'a [u8],
    }

    fn build_u8_dict_nested_file(
        dict_field: ipc_fmt::Field,
        dict: NestedDictBatch<'_>,
        keys: &[u8],
        validity: Option<&[u8]>,
        null_count: i64,
    ) -> Vec<u8> {
        let schema = ipc_fmt::Schema {
            endianness: native_endian(),
            fields: Some(vec![dict_field]),
            custom_metadata: None,
            features: None,
        };
        let mut out = start_ipc_file_with_schema(&schema);

        let dict_body_len = i64::try_from(dict.body.len()).expect("dict body len");
        let dict_msg = ipc_fmt::Message {
            version: MetadataVersion::V5,
            header: Some(ipc_fmt::MessageHeader::DictionaryBatch(Box::new(
                ipc_fmt::DictionaryBatch {
                    id: 7,
                    data: Some(Box::new(ipc_fmt::RecordBatch {
                        length: dict.len,
                        nodes: Some(dict.nodes),
                        buffers: Some(dict.buffers),
                        compression: None,
                        variadic_buffer_counts: None,
                    })),
                    is_delta: false,
                },
            ))),
            body_length: dict_body_len,
            custom_metadata: None,
        };
        let (dict_off, dict_meta_len) = write_ipc_message(&mut out, &dict_msg);
        out.extend_from_slice(dict.body);
        pad_to_8(&mut out);

        let mut rb_body = Vec::new();
        let val_buf = if let Some(bm) = validity {
            let len = i64::try_from(bm.len()).expect("bm len");
            rb_body.extend_from_slice(bm);
            pad_to_8(&mut rb_body);
            ipc_fmt::Buffer {
                offset: 0,
                length: len,
            }
        } else {
            ipc_fmt::Buffer {
                offset: 0,
                length: 0,
            }
        };
        let keys_off = i64::try_from(rb_body.len()).expect("keys off");
        let keys_len = i64::try_from(keys.len()).expect("keys len");
        rb_body.extend_from_slice(keys);
        pad_to_8(&mut rb_body);
        let rb_body_len = i64::try_from(rb_body.len()).expect("rb body len");
        let rb_msg = ipc_fmt::Message {
            version: MetadataVersion::V5,
            header: Some(ipc_fmt::MessageHeader::RecordBatch(Box::new(
                ipc_fmt::RecordBatch {
                    length: keys_len,
                    nodes: Some(vec![ipc_fmt::FieldNode {
                        length: keys_len,
                        null_count,
                    }]),
                    buffers: Some(vec![
                        val_buf,
                        ipc_fmt::Buffer {
                            offset: keys_off,
                            length: keys_len,
                        },
                    ]),
                    compression: None,
                    variadic_buffer_counts: None,
                },
            ))),
            body_length: rb_body_len,
            custom_metadata: None,
        };
        let (rb_off, rb_meta_len) = write_ipc_message(&mut out, &rb_msg);
        out.extend_from_slice(&rb_body);
        pad_to_8(&mut out);

        finish_ipc_file_with_footer(
            out,
            schema,
            Some(vec![Block {
                offset: dict_off,
                meta_data_length: dict_meta_len,
                body_length: dict_body_len,
            }]),
            vec![Block {
                offset: rb_off,
                meta_data_length: rb_meta_len,
                body_length: rb_body_len,
            }],
        )
    }

    fn u8_dict_encoding() -> ipc_fmt::DictionaryEncoding {
        ipc_fmt::DictionaryEncoding {
            id: 7,
            index_type: Some(Box::new(ipc_fmt::Int {
                bit_width: 8,
                is_signed: false,
            })),
            is_ordered: false,
            dictionary_kind: ipc_fmt::DictionaryKind::DenseArray,
        }
    }

    fn fsl_field(
        name: &str,
        list_size: i32,
        child: ipc_fmt::Field,
        dict: Option<ipc_fmt::DictionaryEncoding>,
    ) -> ipc_fmt::Field {
        ipc_fmt::Field {
            name: Some(name.to_string()),
            nullable: true,
            type_: Some(ipc_fmt::Type::FixedSizeList(Box::new(
                ipc_fmt::FixedSizeList { list_size },
            ))),
            dictionary: dict.map(Box::new),
            children: Some(vec![child]),
            custom_metadata: None,
        }
    }

    #[test]
    fn test_rejects_oversized_fixed_size_list_dictionary_oom() {
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };
        let zero_node = ipc_fmt::FieldNode {
            length: 0,
            null_count: 0,
        };

        // 1. Dictionary(UInt8, FixedSizeList(Utf8, 2_000_000_000)): 0-row dict + 1-row all-null batch
        let fsl_utf8_dict = fsl_field(
            "d",
            2_000_000_000,
            simple_field("item", ipc_fmt::Type::Utf8(Box::new(ipc_fmt::Utf8 {}))),
            Some(u8_dict_encoding()),
        );
        let mut dict_utf8_offsets = Vec::new();
        push_i32_le(&mut dict_utf8_offsets, 0);
        let bytes1 = build_u8_dict_nested_file(
            fsl_utf8_dict,
            NestedDictBatch {
                len: 0,
                nodes: vec![zero_node; 2],
                buffers: vec![
                    zero_buf,
                    zero_buf,
                    ipc_fmt::Buffer {
                        offset: 0,
                        length: 4,
                    },
                    zero_buf,
                ],
                body: &dict_utf8_offsets,
            },
            &[0u8],
            Some(&[0u8]),
            1,
        );
        let err1 =
            run_arrow_bytes_with_limit("dict_fsl_utf8_2b_oom", &bytes1, DEFAULT_MAX_ARROW_BYTES)
                .err()
                .expect("Dictionary(UInt8, FixedSizeList(Utf8, 2B)) must be rejected");
        assert!(
            err1.to_string().contains("FixedSizeList"),
            "unexpected err: {err1}"
        );

        // 2. Dictionary(UInt8, FixedSizeList(FixedSizeList(FixedSizeList(Null, 100_000), 100_000), 100_000))
        let null_item = simple_field("item", ipc_fmt::Type::Null(Box::new(ipc_fmt::Null {})));
        let fsl_3x_null = fsl_field(
            "d",
            100_000,
            fsl_field("a", 100_000, fsl_field("b", 100_000, null_item, None), None),
            Some(u8_dict_encoding()),
        );
        let bytes2 = build_u8_dict_nested_file(
            fsl_3x_null,
            NestedDictBatch {
                len: 0,
                nodes: vec![zero_node; 4],
                buffers: vec![zero_buf; 3],
                body: &[],
            },
            &[0u8],
            Some(&[0u8]),
            1,
        );
        let err2 = run_arrow_bytes_with_limit(
            "dict_fsl_3x_null_100k_oom",
            &bytes2,
            DEFAULT_MAX_ARROW_BYTES,
        )
        .err()
        .expect("3x nested FixedSizeList(Null, 100k) dictionary must be rejected");
        assert!(
            err2.to_string().contains("FixedSizeList"),
            "unexpected err: {err2}"
        );
    }

    #[test]
    fn test_rejects_nested_null_and_empty_struct_fsl_dictionary_expansion() {
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };

        // 1. Dictionary(UInt8, FixedSizeList(FixedSizeList(Null, 2_000), 2_000)) with 4,999,999 non-null keys
        //    (dict_rows = 1 + rb_rows = 4,999,999 == 5,000,000 == MAX_ARROW_ROWS so row cap doesn't mask it)
        let null_item = simple_field("item", ipc_fmt::Type::Null(Box::new(ipc_fmt::Null {})));
        let fsl_2x_null = fsl_field(
            "d",
            2_000,
            fsl_field("a", 2_000, null_item, None),
            Some(u8_dict_encoding()),
        );
        let keys_5m = vec![0u8; 4_999_999];
        let bytes1 = build_u8_dict_nested_file(
            fsl_2x_null,
            NestedDictBatch {
                len: 1,
                nodes: vec![
                    ipc_fmt::FieldNode {
                        length: 1,
                        null_count: 0,
                    },
                    ipc_fmt::FieldNode {
                        length: 2_000,
                        null_count: 0,
                    },
                    ipc_fmt::FieldNode {
                        length: 4_000_000,
                        null_count: 4_000_000,
                    },
                ],
                buffers: vec![zero_buf; 2],
                body: &[],
            },
            &keys_5m,
            None,
            0,
        );
        let err1 = run_arrow_bytes_with_limit(
            "dict_fsl_2x_null_2k_5m_keys",
            &bytes1,
            DEFAULT_MAX_ARROW_BYTES,
        )
        .err()
        .expect("Dictionary(UInt8, FSL(FSL(Null, 2k), 2k)) with 5M keys must be rejected");
        assert!(
            err1.to_string().contains("FixedSizeList") || err1.to_string().contains("dictionary"),
            "unexpected err: {err1}"
        );

        // 2. Dictionary(UInt8, FixedSizeList(Struct([]), 2_000_000)) with 3 non-null keys
        let empty_struct = ipc_fmt::Field {
            name: Some("item".to_string()),
            nullable: true,
            type_: Some(ipc_fmt::Type::Struct(Box::new(ipc_fmt::Struct {}))),
            dictionary: None,
            children: Some(Vec::new()),
            custom_metadata: None,
        };
        let fsl_empty_struct = fsl_field("d", 2_000_000, empty_struct, Some(u8_dict_encoding()));
        let bytes2 = build_u8_dict_nested_file(
            fsl_empty_struct,
            NestedDictBatch {
                len: 1,
                nodes: vec![
                    ipc_fmt::FieldNode {
                        length: 1,
                        null_count: 0,
                    },
                    ipc_fmt::FieldNode {
                        length: 2_000_000,
                        null_count: 0,
                    },
                ],
                buffers: vec![zero_buf; 2],
                body: &[],
            },
            &[0u8, 0, 0],
            None,
            0,
        );
        let err2 = run_arrow_bytes_with_limit(
            "dict_fsl_empty_struct_2m",
            &bytes2,
            DEFAULT_MAX_ARROW_BYTES,
        )
        .err()
        .expect("Dictionary(UInt8, FSL(Struct([]), 2M)) with 3 keys must be rejected");
        assert!(
            err2.to_string().contains("FixedSizeList")
                || err2.to_string().contains("nested element"),
            "unexpected err: {err2}"
        );
    }

    #[test]
    fn test_accepts_valid_small_fixed_size_list_and_dictionary_fsl() {
        let zero_buf = ipc_fmt::Buffer {
            offset: 0,
            length: 0,
        };
        let i32_item = simple_field(
            "item",
            ipc_fmt::Type::Int(Box::new(ipc_fmt::Int {
                bit_width: 32,
                is_signed: true,
            })),
        );
        let mut vals = Vec::new();
        for v in [1i32, 2, 3, 4] {
            push_i32_le(&mut vals, v);
        }
        let val_buf = ipc_fmt::Buffer {
            offset: 0,
            length: i64::try_from(vals.len()).expect("len"),
        };
        let nodes = vec![
            ipc_fmt::FieldNode {
                length: 2,
                null_count: 0,
            },
            ipc_fmt::FieldNode {
                length: 4,
                null_count: 0,
            },
        ];

        // 1. Valid small FixedSizeList(Int32, 2) with 2 rows: [[1, 2], [3, 4]]
        let fsl_schema = ipc_fmt::Schema {
            endianness: native_endian(),
            fields: Some(vec![fsl_field("arr", 2, i32_item.clone(), None)]),
            custom_metadata: None,
            features: None,
        };
        let fsl_batch = ipc_fmt::RecordBatch {
            length: 2,
            nodes: Some(nodes.clone()),
            buffers: Some(vec![zero_buf, zero_buf, val_buf]),
            compression: None,
            variadic_buffer_counts: None,
        };
        let bytes1 = build_crafted_arrow_file(fsl_schema, fsl_batch, &vals);
        let df1 = run_arrow_bytes("valid_small_fsl_i32", &bytes1)
            .expect("valid small FixedSizeList(Int32, 2) must succeed")
            .collect()
            .expect("collect");
        assert_eq!(df1.height(), 2);

        // 2. Valid Dictionary(UInt8, FixedSizeList(Int32, 2)) with 2 dict entries and 3 keys
        let dict_fsl_field = fsl_field("d", 2, i32_item, Some(u8_dict_encoding()));
        let bytes2 = build_u8_dict_nested_file(
            dict_fsl_field,
            NestedDictBatch {
                len: 2,
                nodes,
                buffers: vec![zero_buf, zero_buf, val_buf],
                body: &vals,
            },
            &[0u8, 1, 0],
            None,
            0,
        );
        let df2 = run_arrow_bytes("valid_small_dict_fsl_i32", &bytes2)
            .expect("valid Dictionary(UInt8, FixedSizeList(Int32, 2)) must succeed")
            .collect()
            .expect("collect");
        assert_eq!(df2.height(), 3);
    }
}
