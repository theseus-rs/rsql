//! Cell value truncation helpers for protecting output and context budgets.

use indexmap::IndexMap;
use rsql_drivers::Value;
use std::borrow::Cow;

/// Truncates `value` to at most `max_bytes` UTF-8 bytes (aligned on a character boundary) and
/// appends a `... [truncated N bytes]` marker when truncation occurs.
///
/// A `max_bytes` value of `0` disables truncation.
#[must_use]
pub(crate) fn truncate_str(value: &str, max_bytes: usize) -> Cow<'_, str> {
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

/// Returns a [`Value`] with string, byte, array, and map cell contents bounded by `max_bytes`.
///
/// Binary values (`Value::Bytes`) are encoded as strings (matching JSON/YAML rendering) before
/// applying byte-length truncation. A `max_bytes` value of `0` disables truncation.
#[must_use]
pub(crate) fn truncate_value(value: &Value, max_bytes: usize) -> Value {
    match value {
        Value::Bytes(_) => {
            let encoded = value.to_string();
            Value::String(truncate_str(&encoded, max_bytes).into_owned())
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
            let truncated: IndexMap<Value, Value> = entries
                .iter()
                .map(|(k, v)| (truncate_value(k, max_bytes), truncate_value(v, max_bytes)))
                .collect();
            Value::Map(truncated)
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
        // 'é' is 2 bytes; max_bytes=2 keeps 'é', max_bytes=1 backs up to 0
        assert_eq!(truncate_str("éé", 2), "é... [truncated 2 bytes]");
        assert_eq!(truncate_str("éé", 1), "... [truncated 4 bytes]");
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

        let num = Value::I64(42);
        assert_eq!(truncate_value(&num, 2), Value::I64(42));
    }
}
