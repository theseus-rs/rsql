use crate::connection::{MethodCache, invoke_cached, java_string, jdbc_error};
use ristretto_vm::{Reference, VM, Value as JavaValue};
use rsql_driver::{Result, Value, ValueRef};

pub(crate) async fn bind_array(
    vm: &VM,
    method_cache: &MethodCache,
    connection: &JavaValue,
    statement: &JavaValue,
    index: i32,
    values: &[Value],
) -> Result<()> {
    let metadata = invoke_cached(
        vm,
        method_cache,
        statement,
        "getParameterMetaData()Ljava/sql/ParameterMetaData;",
        &[],
    )
    .await?;
    let name = invoke_cached(
        vm,
        method_cache,
        &metadata,
        "getParameterTypeName(I)Ljava/lang/String;",
        &[JavaValue::Int(index)],
    )
    .await?
    .as_string()
    .map_err(jdbc_error)?;
    let base = array_element_type(&name);
    let name = java_string(vm, base).await?;
    let objects = object_array(vm, values).await?;
    let array = invoke_cached(
        vm,
        method_cache,
        connection,
        "createArrayOf(Ljava/lang/String;[Ljava/lang/Object;)Ljava/sql/Array;",
        &[name, objects],
    )
    .await?;
    invoke_cached(
        vm,
        method_cache,
        statement,
        "setArray(ILjava/sql/Array;)V",
        &[JavaValue::Int(index), array],
    )
    .await?;
    Ok(())
}

async fn object_array(vm: &VM, values: &[Value]) -> Result<JavaValue> {
    let mut objects = Vec::with_capacity(values.len());
    let mut component = None;
    for value in values {
        let object = Box::pin(boxed_value_ref(vm, &value.as_ref())).await?;
        if !matches!(object, JavaValue::Object(None)) {
            let name = object
                .as_reference()
                .map_err(jdbc_error)?
                .class_name()
                .map_err(jdbc_error)?;
            component = Some(match component {
                None => name,
                Some(previous) if previous == name => previous,
                Some(_) => "java/lang/Object".to_owned(),
            });
        }
        objects.push(object);
    }
    // Preserve homogeneous element types, including byte[][] for SQL binary arrays.
    let component = component.as_deref().unwrap_or("java/lang/Object");
    let name = if component.starts_with('[') {
        format!("[{component}")
    } else {
        format!("[L{component};")
    };
    let class = vm.class(&name).await.map_err(jdbc_error)?;
    let reference = Reference::try_from((class, objects)).map_err(jdbc_error)?;
    Ok(JavaValue::new_object(vm.garbage_collector(), reference))
}

pub(crate) async fn boxed_value_ref(vm: &VM, value: &ValueRef<'_>) -> Result<JavaValue> {
    let (class, descriptor, argument) = match value {
        ValueRef::Null => return Ok(JavaValue::Object(None)),
        ValueRef::Bool(v) => ("java.lang.Boolean", "Z", JavaValue::Int(i32::from(*v))),
        ValueRef::I8(v) => ("java.lang.Byte", "B", JavaValue::Int(i32::from(*v))),
        ValueRef::I16(v) => ("java.lang.Short", "S", JavaValue::Int(i32::from(*v))),
        ValueRef::I32(v) => ("java.lang.Integer", "I", JavaValue::Int(*v)),
        ValueRef::I64(v) => ("java.lang.Long", "J", JavaValue::Long(*v)),
        ValueRef::U8(v) => ("java.lang.Short", "S", JavaValue::Int(i32::from(*v))),
        ValueRef::U16(v) => ("java.lang.Integer", "I", JavaValue::Int(i32::from(*v))),
        ValueRef::U32(v) => ("java.lang.Long", "J", JavaValue::Long(i64::from(*v))),
        ValueRef::F32(v) => ("java.lang.Float", "F", JavaValue::Float(*v)),
        ValueRef::F64(v) => ("java.lang.Double", "D", JavaValue::Double(*v)),
        ValueRef::Bytes(bytes) => {
            return Ok(JavaValue::new_object(
                vm.garbage_collector(),
                Reference::from(bytes.to_vec()),
            ));
        }
        ValueRef::Array(values) => return Box::pin(object_array(vm, values)).await,
        ValueRef::Str(text) | ValueRef::Json(text) => return java_string(vm, text).await,
        ValueRef::Map(_) => {
            return java_string(vm, &serde_json::to_string(value).map_err(jdbc_error)?).await;
        }
        ValueRef::Uuid(uuid) => {
            return vm
                .try_invoke(
                    "java.util.UUID",
                    "fromString(Ljava/lang/String;)Ljava/util/UUID;",
                    &[uuid.to_string()],
                )
                .await
                .map_err(jdbc_error);
        }
        ValueRef::Date(_) | ValueRef::Time(_) | ValueRef::DateTime(_) | ValueRef::Timestamp(_) => {
            let (class, method, formatted) = match value {
                ValueRef::Date(_) => (
                    "java.sql.Date",
                    "valueOf(Ljava/lang/String;)Ljava/sql/Date;",
                    value.to_string(),
                ),
                ValueRef::Time(_) => (
                    "java.time.LocalTime",
                    "parse(Ljava/lang/CharSequence;)Ljava/time/LocalTime;",
                    value.to_string(),
                ),
                ValueRef::Timestamp(_) => (
                    "java.sql.Timestamp",
                    "valueOf(Ljava/lang/String;)Ljava/sql/Timestamp;",
                    value.to_string().trim_end_matches('Z').replace('T', " "),
                ),
                _ => (
                    "java.sql.Timestamp",
                    "valueOf(Ljava/lang/String;)Ljava/sql/Timestamp;",
                    value.to_string().replace('T', " "),
                ),
            };
            return vm
                .try_invoke(class, method, &[formatted])
                .await
                .map_err(jdbc_error);
        }
        ValueRef::Decimal(_) | ValueRef::I128(_) | ValueRef::U64(_) | ValueRef::U128(_) => (
            "java.math.BigDecimal",
            "Ljava/lang/String;",
            java_string(vm, &value.to_string()).await?,
        ),
    };
    vm.object(class, descriptor, &[argument])
        .await
        .map_err(jdbc_error)
}

// PostgreSQL reports _int4; other drivers report INTEGER ARRAY or INTEGER[].
fn array_element_type(name: &str) -> &str {
    name.strip_prefix('_')
        .or_else(|| name.strip_suffix(" ARRAY"))
        .or_else(|| name.strip_suffix("[]"))
        .unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ristretto_vm::ConfigurationBuilder;

    #[test]
    fn array_element_type_strips_driver_conventions() {
        assert_eq!(array_element_type("_int4"), "int4");
        assert_eq!(array_element_type("INTEGER ARRAY"), "INTEGER");
        assert_eq!(array_element_type("INTEGER[]"), "INTEGER");
        assert_eq!(array_element_type("TEXT"), "TEXT");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn boxed_values_and_object_arrays() -> Result<()> {
        let vm = VM::new(ConfigurationBuilder::new().build().map_err(jdbc_error)?)
            .await
            .map_err(jdbc_error)?;

        let values = vec![
            Value::Null,
            Value::Bool(true),
            Value::I8(-8),
            Value::I16(-16),
            Value::I32(-32),
            Value::I64(-64),
            Value::I128(128),
            Value::U8(8),
            Value::U16(16),
            Value::U32(32),
            Value::U64(64),
            Value::U128(128),
            Value::F32(1.5),
            Value::F64(2.5),
            Value::Bytes(vec![1, 2, 3]),
            Value::String("hello".into()),
            Value::map(std::iter::once((Value::String("k".into()), Value::I32(1))).collect()),
            Value::Uuid(
                "123e4567-e89b-12d3-a456-426614174000"
                    .parse()
                    .expect("uuid"),
            ),
            Value::Date("2024-02-29".parse()?),
            Value::Time("12:34:56".parse()?),
            Value::DateTime("2024-02-29T12:34:56".parse()?),
            Value::Timestamp("2024-02-29T12:34:56Z".parse()?),
            Value::Decimal("12.34".parse().expect("decimal")),
        ];
        for value in &values {
            let boxed = boxed_value_ref(&vm, &value.as_ref()).await?;
            assert_eq!(boxed.is_null(), value.is_null());
        }

        let mixed = object_array(&vm, &[Value::I32(1), Value::String("two".into())]).await?;
        assert_eq!(
            mixed
                .as_reference()
                .map_err(jdbc_error)?
                .class_name()
                .map_err(jdbc_error)?,
            "[Ljava/lang/Object;"
        );

        let bytes_array = boxed_value_ref(
            &vm,
            &Value::Array(vec![Value::Bytes(vec![1, 2]), Value::Null]).as_ref(),
        )
        .await?;
        assert_eq!(
            bytes_array
                .as_reference()
                .map_err(jdbc_error)?
                .class_name()
                .map_err(jdbc_error)?,
            "[[B"
        );

        let empty = object_array(&vm, &[]).await?;
        assert_eq!(
            empty
                .as_reference()
                .map_err(jdbc_error)?
                .class_name()
                .map_err(jdbc_error)?,
            "[Ljava/lang/Object;"
        );
        Ok(())
    }
}
