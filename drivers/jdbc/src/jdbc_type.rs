use rsql_driver::{Error, Result};

/// Type identifiers defined by `java.sql.Types`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i32)]
pub(crate) enum JdbcType {
    LongNVarchar = -16,
    NChar = -15,
    NVarchar = -9,
    RowId = -8,
    Bit = -7,
    TinyInt = -6,
    BigInt = -5,
    LongVarBinary = -4,
    VarBinary = -3,
    Binary = -2,
    LongVarchar = -1,
    Null = 0,
    Char = 1,
    Numeric = 2,
    Decimal = 3,
    Integer = 4,
    SmallInt = 5,
    Float = 6,
    Real = 7,
    Double = 8,
    Varchar = 12,
    Boolean = 16,
    DataLink = 70,
    Date = 91,
    Time = 92,
    Timestamp = 93,
    Other = 1111,
    JavaObject = 2000,
    Distinct = 2001,
    Struct = 2002,
    Array = 2003,
    Blob = 2004,
    Clob = 2005,
    Ref = 2006,
    SqlXml = 2009,
    NClob = 2011,
    RefCursor = 2012,
    TimeWithTimezone = 2013,
    TimestampWithTimezone = 2014,
}

impl TryFrom<i32> for JdbcType {
    type Error = Error;

    fn try_from(code: i32) -> Result<Self> {
        match code {
            -16 => Ok(Self::LongNVarchar),
            -15 => Ok(Self::NChar),
            -9 => Ok(Self::NVarchar),
            -8 => Ok(Self::RowId),
            -7 => Ok(Self::Bit),
            -6 => Ok(Self::TinyInt),
            -5 => Ok(Self::BigInt),
            -4 => Ok(Self::LongVarBinary),
            -3 => Ok(Self::VarBinary),
            -2 => Ok(Self::Binary),
            -1 => Ok(Self::LongVarchar),
            0 => Ok(Self::Null),
            1 => Ok(Self::Char),
            2 => Ok(Self::Numeric),
            3 => Ok(Self::Decimal),
            4 => Ok(Self::Integer),
            5 => Ok(Self::SmallInt),
            6 => Ok(Self::Float),
            7 => Ok(Self::Real),
            8 => Ok(Self::Double),
            12 => Ok(Self::Varchar),
            16 => Ok(Self::Boolean),
            70 => Ok(Self::DataLink),
            91 => Ok(Self::Date),
            92 => Ok(Self::Time),
            93 => Ok(Self::Timestamp),
            1111 => Ok(Self::Other),
            2000 => Ok(Self::JavaObject),
            2001 => Ok(Self::Distinct),
            2002 => Ok(Self::Struct),
            2003 => Ok(Self::Array),
            2004 => Ok(Self::Blob),
            2005 => Ok(Self::Clob),
            2006 => Ok(Self::Ref),
            2009 => Ok(Self::SqlXml),
            2011 => Ok(Self::NClob),
            2012 => Ok(Self::RefCursor),
            2013 => Ok(Self::TimeWithTimezone),
            2014 => Ok(Self::TimestampWithTimezone),
            _ => Err(Error::ConversionError(format!(
                "Unknown JDBC type code: {code}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_known_and_rejects_unknown_codes() -> Result<()> {
        let cases = [
            (-16, JdbcType::LongNVarchar),
            (-15, JdbcType::NChar),
            (-9, JdbcType::NVarchar),
            (-8, JdbcType::RowId),
            (-7, JdbcType::Bit),
            (-6, JdbcType::TinyInt),
            (-5, JdbcType::BigInt),
            (-4, JdbcType::LongVarBinary),
            (-3, JdbcType::VarBinary),
            (-2, JdbcType::Binary),
            (-1, JdbcType::LongVarchar),
            (0, JdbcType::Null),
            (1, JdbcType::Char),
            (2, JdbcType::Numeric),
            (3, JdbcType::Decimal),
            (4, JdbcType::Integer),
            (5, JdbcType::SmallInt),
            (6, JdbcType::Float),
            (7, JdbcType::Real),
            (8, JdbcType::Double),
            (12, JdbcType::Varchar),
            (16, JdbcType::Boolean),
            (70, JdbcType::DataLink),
            (91, JdbcType::Date),
            (92, JdbcType::Time),
            (93, JdbcType::Timestamp),
            (1111, JdbcType::Other),
            (2000, JdbcType::JavaObject),
            (2001, JdbcType::Distinct),
            (2002, JdbcType::Struct),
            (2003, JdbcType::Array),
            (2004, JdbcType::Blob),
            (2005, JdbcType::Clob),
            (2006, JdbcType::Ref),
            (2009, JdbcType::SqlXml),
            (2011, JdbcType::NClob),
            (2012, JdbcType::RefCursor),
            (2013, JdbcType::TimeWithTimezone),
            (2014, JdbcType::TimestampWithTimezone),
        ];
        for (code, expected) in cases {
            assert_eq!(JdbcType::try_from(code)?, expected);
        }

        let error = JdbcType::try_from(9999).expect_err("unknown type code should fail");
        assert!(error.to_string().contains("9999"));
        Ok(())
    }
}
