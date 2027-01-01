use arrow_array::{
    Array, BinaryArray, BooleanArray, Float32Array, Float64Array, Int8Array, Int16Array,
    Int32Array, Int64Array, LargeStringArray, RecordBatch, StringArray, UInt8Array, UInt16Array,
    UInt32Array, UInt64Array,
};
use file_type::FileType;
use orc_rust::ArrowReaderBuilder;
use polars::datatypes::{
    Float32Type, Float64Type, Int8Type, Int16Type, Int32Type, Int64Type, PlSmallStr,
    PolarsNumericType, UInt32Type, UInt64Type,
};
use polars::frame::DataFrame;
use polars::prelude::{
    BinaryChunkedBuilder, BooleanChunkedBuilder, ChunkedBuilder, Column, IntoLazy, IntoSeries,
    NamedFrom, PrimitiveChunkedBuilder, StringChunkedBuilder,
};
use polars::series::Series;
use polars_sql::SQLContext;
use rsql_driver::{Error, Result, TypedDriver, UrlExtension};
use rsql_driver_polars::Connection;
use std::fs::File;
use url::Url;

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

        #[cfg(not(target_family = "wasm"))]
        let data_frame = tokio::task::spawn_blocking(move || read_orc(&file_name))
            .await
            .map_err(Error::io_from)??;
        #[cfg(target_family = "wasm")]
        let data_frame = read_orc(&file_name)?;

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

fn read_orc(file_name: &str) -> Result<DataFrame> {
    let file = File::open(file_name)?;
    let reader = ArrowReaderBuilder::try_new(file)
        .map_err(|error| Error::io(format!("{error:?}")))?
        .build();

    combine_batches(reader.map(|batch| batch.map_err(|error| Error::io(format!("{error:?}")))))
}

fn combine_batches(batches: impl IntoIterator<Item = Result<RecordBatch>>) -> Result<DataFrame> {
    let mut combined: Option<DataFrame> = None;
    for batch in batches {
        let batch_df = record_batch_to_dataframe(&batch?)?;
        match &mut combined {
            Some(df) => {
                df.vstack_mut_owned(batch_df).map_err(Error::io_from)?;
            }
            None => {
                combined = Some(batch_df);
            }
        }
    }

    Ok(combined.unwrap_or_else(DataFrame::empty))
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

fn arrow_column_to_series(name: PlSmallStr, column: &dyn Array) -> Result<Series> {
    let any_column = column.as_any();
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
    Err(Error::io(format!("Unsupported data type {column:?}")))
}

fn record_batch_to_dataframe(batch: &RecordBatch) -> Result<DataFrame> {
    let schema = batch.schema();
    let fields = schema.fields();
    let mut columns = Vec::with_capacity(fields.len());

    for (field, column) in fields.iter().zip(batch.columns()) {
        let name = PlSmallStr::from(field.name().as_str());
        let series = arrow_column_to_series(name, column.as_ref())?;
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
        assert!(arrow_column_to_series("d".into(), &date_arr).is_err());

        let large_bin = LargeBinaryArray::from_opt_vec(vec![Some(b"xyz".as_slice()), None]);
        assert!(arrow_column_to_series("lb".into(), &large_bin).is_err());

        let null_arr = NullArray::new(2);
        assert!(arrow_column_to_series("n".into(), &null_arr).is_err());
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
        ];
        let batch = RecordBatch::try_from_iter(cols).expect("batch");
        let combined = combine_batches([Ok(batch.clone()), Ok(batch.clone())]).unwrap();
        assert_eq!(combined.height(), 4);
        assert_eq!(combined.column("s").unwrap().null_count(), 2);
        let df = record_batch_to_dataframe(&batch).expect("df");
        assert_eq!(df.height(), 2);
        assert_eq!(df.width(), 5);

        let bad_cols: Vec<(&str, ArrayRef)> = vec![("d", Arc::new(Date32Array::from(vec![1])))];
        let bad_batch = RecordBatch::try_from_iter(bad_cols).expect("bad batch");
        assert!(record_batch_to_dataframe(&bad_batch).is_err());
    }
}
