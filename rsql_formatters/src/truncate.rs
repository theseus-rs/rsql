//! Cell value truncation helpers for protecting output and context budgets.

#[cfg(test)]
use rsql_drivers::Value;
#[cfg(any(
    feature = "json",
    feature = "jsonl",
    feature = "columnar",
    feature = "yaml"
))]
use rsql_drivers::ValueRef;
#[cfg(any(
    feature = "json",
    feature = "jsonl",
    feature = "columnar",
    feature = "yaml",
    test
))]
use rsql_drivers::write_base64;
use std::borrow::Cow;
#[cfg(any(feature = "json", feature = "jsonl", feature = "yaml"))]
use std::collections::HashSet;
use std::fmt::Write as _;

/// Deduplicates SQL column names deterministically so JSON/YAML objects never emit duplicate keys.
///
/// Unique names are kept unchanged. Subsequent duplicate occurrences receive a `_2`, `_3`, ...
/// suffix that avoids colliding with any existing original or already-assigned name.
#[cfg(any(feature = "json", feature = "jsonl", feature = "yaml"))]
#[must_use]
pub(crate) fn deduplicate_column_names<'a>(
    names: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let raw: Vec<&'a str> = names.into_iter().collect();
    let original_set: HashSet<&str> = raw.iter().copied().collect();
    let mut used: HashSet<String> = HashSet::with_capacity(raw.len());
    let mut result = Vec::with_capacity(raw.len());

    for name in raw {
        if used.insert(name.to_string()) {
            result.push(name.to_string());
        } else {
            let mut suffix = 2usize;
            loop {
                let candidate = format!("{name}_{suffix}");
                if !original_set.contains(candidate.as_str()) && used.insert(candidate.clone()) {
                    result.push(candidate);
                    break;
                }
                suffix += 1;
            }
        }
    }
    result
}

/// Sanitizes C0/C1 control characters and ANSI escape bytes so untrusted database values cannot
/// inject terminal CSI/OSC/DCS escape sequences into `table` or `expanded` output.
///
/// When `preserve_newlines` is `true`, `\r\n` and `\n` are preserved (for multi-line table cells
/// or downstream Markdown `<br>` escaping); bare `\r`, `\x1b` (ESC), DEL (`\x7f`), other C0
/// controls, and C1 controls (`U+0080..=U+009F`) are rendered as visible escape sequences.
#[cfg(any(
    feature = "ascii",
    feature = "expanded",
    feature = "markdown",
    feature = "plain",
    feature = "psql",
    feature = "unicode"
))]
#[must_use]
pub(crate) fn sanitize_terminal_text(text: &str, preserve_newlines: bool) -> Cow<'_, str> {
    let needs_sanitize = if text.is_ascii() {
        text.bytes().any(|b| {
            b == 0x7F
                || (b < 0x20 && b != b'\t' && !(preserve_newlines && (b == b'\n' || b == b'\r')))
                || (preserve_newlines && b == b'\r')
        })
    } else {
        text.chars().any(|ch| {
            let code = u32::from(ch);
            code == 0x7F
                || (0x80..=0x9F).contains(&code)
                || (code < 0x20 && ch != '\t' && !(preserve_newlines && ch == '\n'))
        })
    };
    if !needs_sanitize {
        return Cow::Borrowed(text);
    }

    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\n' if preserve_newlines => out.push('\n'),
            '\r' if preserve_newlines && chars.peek() == Some(&'\n') => {
                let _ = chars.next();
                out.push('\n');
            }
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push('\t'),
            '\x00'..='\x1f' | '\x7f' => {
                write!(&mut out, "\\x{:02x}", u32::from(ch)).unwrap_or_default();
            }
            '\u{0080}'..='\u{009f}' => {
                write!(&mut out, "\\u{{{:04x}}}", u32::from(ch)).unwrap_or_default();
            }
            other => out.push(other),
        }
    }
    Cow::Owned(out)
}

#[cfg(any(
    feature = "json",
    feature = "jsonl",
    feature = "columnar",
    feature = "yaml"
))]
use serde::ser::{SerializeMap, SerializeSeq};
#[cfg(any(
    feature = "json",
    feature = "jsonl",
    feature = "columnar",
    feature = "yaml"
))]
use serde::{Serialize, Serializer};

/// Truncates `value` to at most `max_bytes` UTF-8 bytes (aligned on a character boundary) and
/// appends a `... [truncated N bytes]` marker when truncation occurs.
///
/// A `max_bytes` value of `0` disables truncation.
#[must_use]
pub fn truncate_str(value: &str, max_bytes: usize) -> Cow<'_, str> {
    if max_bytes == 0 || value.len() <= max_bytes {
        return Cow::Borrowed(value);
    }

    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }

    let prefix = value.get(..end).unwrap_or("");
    let omitted = value.len() - end;
    Cow::Owned(format!("{prefix}... [truncated {omitted} bytes]"))
}

/// Truncates an owned `String` in place without cloning when it already fits within `max_bytes`.
#[must_use]
pub(crate) fn truncate_string_owned(mut value: String, max_bytes: usize) -> String {
    if max_bytes == 0 || value.len() <= max_bytes {
        return value;
    }

    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    let omitted = value.len() - end;
    value.truncate(end);
    write!(&mut value, "... [truncated {omitted} bytes]").unwrap_or_default();
    value
}

/// Zero-copy serializable view over a [`ValueRef`] that applies `max_cell_bytes` truncation and
/// base64-encodes binary values on the fly without allocating intermediate `Value` or DOM copies.
#[cfg(any(
    feature = "json",
    feature = "jsonl",
    feature = "columnar",
    feature = "yaml"
))]
pub(crate) struct TruncatedValueRef<'a> {
    value: ValueRef<'a>,
    max_bytes: usize,
}

#[cfg(any(
    feature = "json",
    feature = "jsonl",
    feature = "columnar",
    feature = "yaml"
))]
impl<'a> TruncatedValueRef<'a> {
    #[must_use]
    pub(crate) const fn new(value: ValueRef<'a>, max_bytes: usize) -> Self {
        Self { value, max_bytes }
    }
}

#[cfg(any(
    feature = "json",
    feature = "jsonl",
    feature = "columnar",
    feature = "yaml"
))]
struct TruncatedMapKey<'a> {
    value: ValueRef<'a>,
    max_bytes: usize,
}

#[cfg(any(
    feature = "json",
    feature = "jsonl",
    feature = "columnar",
    feature = "yaml"
))]
impl Serialize for TruncatedMapKey<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match &self.value {
            ValueRef::Str(text) => {
                let truncated = truncate_str(text, self.max_bytes);
                serializer.serialize_str(truncated.as_ref())
            }
            ValueRef::Bytes(bytes) => {
                let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
                write_base64(bytes, &mut encoded).unwrap_or_default();
                let truncated = truncate_str(&encoded, self.max_bytes);
                serializer.serialize_str(truncated.as_ref())
            }
            // Stringify non-string / non-finite / composite map keys so `serde_json`'s
            // `MapKeySerializer` never errors mid-stream.
            ValueRef::Null => serializer.serialize_str("null"),
            ValueRef::Bool(v) => serializer.serialize_str(if *v { "true" } else { "false" }),
            ValueRef::F32(v) => serializer.serialize_str(&v.to_string()),
            ValueRef::F64(v) => serializer.serialize_str(&v.to_string()),
            ValueRef::Json(raw) => {
                let truncated = truncate_str(raw.trim(), self.max_bytes);
                serializer.serialize_str(truncated.as_ref())
            }
            ValueRef::Array(_) | ValueRef::Map(_) => {
                let mut text = String::new();
                self.value.write_display(&mut text).unwrap_or_default();
                let truncated = truncate_str(&text, self.max_bytes);
                serializer.serialize_str(truncated.as_ref())
            }
            other => other.serialize(serializer),
        }
    }
}

#[cfg(any(
    feature = "json",
    feature = "jsonl",
    feature = "columnar",
    feature = "yaml"
))]
impl Serialize for TruncatedValueRef<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match &self.value {
            ValueRef::Bytes(bytes) => {
                let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
                write_base64(bytes, &mut encoded).unwrap_or_default();
                let truncated = truncate_str(&encoded, self.max_bytes);
                serializer.serialize_str(truncated.as_ref())
            }
            ValueRef::Str(text) => {
                let truncated = truncate_str(text, self.max_bytes);
                serializer.serialize_str(truncated.as_ref())
            }
            ValueRef::Json(raw) => {
                let trimmed = raw.trim();
                if self.max_bytes > 0 && trimmed.len() > self.max_bytes {
                    let truncated = truncate_str(trimmed, self.max_bytes);
                    serializer.serialize_str(truncated.as_ref())
                } else if self.max_bytes == 0 {
                    ValueRef::Json(raw).serialize(serializer)
                } else {
                    let owned = ValueRef::Json(raw).into_owned();
                    TruncatedValueRef::new(owned.as_ref(), self.max_bytes).serialize(serializer)
                }
            }
            ValueRef::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in *items {
                    seq.serialize_element(&TruncatedValueRef::new(item.as_ref(), self.max_bytes))?;
                }
                seq.end()
            }
            ValueRef::Map(entries) => {
                let mut map = serializer.serialize_map(Some(entries.len()))?;
                for (key, val) in *entries {
                    map.serialize_entry(
                        &TruncatedMapKey {
                            value: key.as_ref(),
                            max_bytes: self.max_bytes,
                        },
                        &TruncatedValueRef::new(val.as_ref(), self.max_bytes),
                    )?;
                }
                map.end()
            }
            other => other.serialize(serializer),
        }
    }
}

/// Owned value truncation helper preserved for unit tests and YAML fallback.
#[cfg(test)]
#[must_use]
pub(crate) fn truncate_value(value: &Value, max_bytes: usize) -> Value {
    match value {
        Value::Bytes(bytes) => {
            let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
            write_base64(bytes, &mut encoded).unwrap_or_default();
            Value::String(truncate_string_owned(encoded, max_bytes))
        }
        Value::String(text) if max_bytes > 0 && text.len() > max_bytes => {
            Value::String(truncate_str(text, max_bytes).into_owned())
        }
        Value::Array(items) if max_bytes > 0 => Value::Array(
            items
                .iter()
                .map(|item| truncate_value(item, max_bytes))
                .collect(),
        ),
        Value::Map(entries) if max_bytes > 0 => {
            let truncated = entries
                .iter()
                .map(|(k, v)| (truncate_value(k, max_bytes), truncate_value(v, max_bytes)))
                .collect();
            Value::map(truncated)
        }
        _ => value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_truncate_str_disabled_or_within_limit() {
        assert_eq!(truncate_str("hello world", 0), "hello world");
        assert_eq!(truncate_str("hello", 5), "hello");
        assert_eq!(truncate_str("hello", 10), "hello");
    }

    #[test]
    fn test_truncate_str_ascii_and_multibyte() {
        assert_eq!(truncate_str("abcdefghij", 4), "abcd... [truncated 6 bytes]");
        assert_eq!(truncate_str("éé", 2), "é... [truncated 2 bytes]");
        assert_eq!(truncate_str("éé", 1), "... [truncated 4 bytes]");
    }

    #[test]
    fn test_truncate_string_owned() {
        assert_eq!(truncate_string_owned("hello".to_string(), 0), "hello");
        assert_eq!(truncate_string_owned("hello".to_string(), 5), "hello");
        assert_eq!(
            truncate_string_owned("abcdefghij".to_string(), 4),
            "abcd... [truncated 6 bytes]"
        );
        assert_eq!(
            truncate_string_owned("éé".to_string(), 1),
            "... [truncated 4 bytes]"
        );
    }

    #[test]
    fn test_truncate_value() {
        let long = Value::String("0123456789".to_string());
        assert_eq!(
            truncate_value(&long, 4),
            Value::String("0123... [truncated 6 bytes]".to_string())
        );

        let bytes = Value::Bytes(b"abcdefghij".to_vec());
        assert_eq!(
            truncate_value(&bytes, 4),
            Value::String("YWJj... [truncated 12 bytes]".to_string())
        );

        let arr = Value::Array(vec![long, Value::I64(7)]);
        assert_eq!(
            truncate_value(&arr, 4),
            Value::Array(vec![
                Value::String("0123... [truncated 6 bytes]".to_string()),
                Value::I64(7)
            ])
        );

        let num = Value::I64(42);
        assert_eq!(truncate_value(&num, 2), Value::I64(42));

        let arr = Value::Array(vec![Value::String("0123456789".to_string()), Value::I64(1)]);
        assert_eq!(
            truncate_value(&arr, 4),
            Value::Array(vec![
                Value::String("0123... [truncated 6 bytes]".to_string()),
                Value::I64(1),
            ])
        );
    }

    #[cfg(feature = "json")]
    #[test]
    fn test_truncate_value_map() {
        let map = Value::from(serde_json::json!({"longkey": "longvalue"}));
        let truncated_map = truncate_value(&map, 4);
        let expected_map = Value::from(serde_json::json!({
            "long... [truncated 3 bytes]": "long... [truncated 5 bytes]"
        }));
        assert_eq!(truncated_map, expected_map);
    }

    #[cfg(feature = "json")]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic on mismatch"
    )]
    #[test]
    fn test_truncated_value_ref_serialize() -> crate::Result<()> {
        let bytes_json =
            serde_json::to_string(&TruncatedValueRef::new(ValueRef::Bytes(b"abcdefghij"), 4))?;
        assert_eq!(bytes_json, "\"YWJj... [truncated 12 bytes]\"");

        let str_json =
            serde_json::to_string(&TruncatedValueRef::new(ValueRef::Str("0123456789"), 4))?;
        assert_eq!(str_json, "\"0123... [truncated 6 bytes]\"");

        let arr = Value::Array(vec![Value::String("0123456789".to_string()), Value::I64(9)]);
        let arr_json = serde_json::to_string(&TruncatedValueRef::new(arr.as_ref(), 4))?;
        assert_eq!(arr_json, "[\"0123... [truncated 6 bytes]\",9]");

        let map = Value::from(serde_json::json!({"k": "0123456789"}));
        let truncated_map = truncate_value(&map, 4);
        assert!(matches!(truncated_map, Value::Map(_)));
        let map_json = serde_json::to_string(&TruncatedValueRef::new(map.as_ref(), 4))?;
        assert_eq!(map_json, "{\"k\":\"0123... [truncated 6 bytes]\"}");

        let raw = ValueRef::Json(r#"{"k": "0123456789"}"#);
        assert_eq!(
            serde_json::to_string(&TruncatedValueRef::new(raw, 4))?,
            "\"{\\\"k\\\"... [truncated 15 bytes]\""
        );
        assert_eq!(
            serde_json::to_string(&TruncatedValueRef::new(raw, 32))?,
            r#"{"k":"0123456789"}"#
        );
        assert_eq!(
            serde_json::to_string(&TruncatedValueRef::new(raw, 0))?,
            r#"{"k":"0123456789"}"#
        );

        let num_json = serde_json::to_string(&TruncatedValueRef::new(ValueRef::I64(42), 2))?;
        assert_eq!(num_json, "42");
        Ok(())
    }

    #[cfg(all(feature = "json", feature = "jsonl", feature = "columnar"))]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic on mismatch"
    )]
    #[tokio::test]
    async fn test_boolean_map_keys_in_json_jsonl_and_columnar() -> crate::Result<()> {
        use crate::Formatter as _;
        use crate::Results::Query;
        use crate::formatter::FormatterOptions;
        use crate::writers::Output;
        use rsql_drivers::MemoryQueryResult;

        let bool_map = Value::map(
            [
                (Value::Bool(true), Value::String("yes".to_string())),
                (Value::Bool(false), Value::String("no".to_string())),
            ]
            .into_iter()
            .collect(),
        );

        let direct = serde_json::to_string(&TruncatedValueRef::new(bool_map.as_ref(), 0))?;
        let direct_val: serde_json::Value = serde_json::from_str(&direct)?;
        assert_eq!(
            direct_val,
            serde_json::json!({"true": "yes", "false": "no"})
        );

        let options = FormatterOptions {
            color: false,
            footer: false,
            timer: false,
            ..Default::default()
        };

        // JSON formatter
        let mut results = Query(Box::pin(MemoryQueryResult::new(
            vec!["flags".to_string()],
            vec![vec![bool_map.clone()]],
        )));
        let mut out = Output::default();
        crate::json::Formatter
            .format(&options, &mut results, &mut out)
            .await?;
        let pretty_parsed: serde_json::Value = serde_json::from_str(&out.to_string())?;
        assert_eq!(
            pretty_parsed,
            serde_json::json!([{"flags": {"true": "yes", "false": "no"}}])
        );

        // JSONL formatter
        let mut results = Query(Box::pin(MemoryQueryResult::new(
            vec!["flags".to_string()],
            vec![vec![bool_map.clone()]],
        )));
        let mut out = Output::default();
        crate::jsonl::Formatter
            .format(&options, &mut results, &mut out)
            .await?;
        let line_parsed: serde_json::Value = serde_json::from_str(out.to_string().trim())?;
        assert_eq!(
            line_parsed,
            serde_json::json!({"flags": {"true": "yes", "false": "no"}})
        );

        // Columnar formatter
        let mut results = Query(Box::pin(MemoryQueryResult::new(
            vec!["flags".to_string()],
            vec![vec![bool_map]],
        )));
        let mut out = Output::default();
        crate::columnar::Formatter
            .format(&options, &mut results, &mut out)
            .await?;
        let columnar_parsed: serde_json::Value = serde_json::from_str(&out.to_string())?;
        assert_eq!(
            columnar_parsed,
            serde_json::json!({
                "columns": ["flags"],
                "rows": [[{"true": "yes", "false": "no"}]],
                "row_count": 1,
                "truncated": false
            })
        );
        Ok(())
    }
}
