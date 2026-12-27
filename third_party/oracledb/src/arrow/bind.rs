//-----------------------------------------------------------------------------
// Copyright (c) 2026, Oracle and/or its affiliates.
//
// This software is dual-licensed to you under the Universal Permissive License
// (UPL) 1.0 as shown at https://oss.oracle.com/licenses/upl and Apache License
// 2.0 as shown at http://www.apache.org/licenses/LICENSE-2.0. You may choose
// either license.
//
// If you elect to accept the software under the Apache License, Version 2.0,
// the following applies:
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//-----------------------------------------------------------------------------

//-----------------------------------------------------------------------------
// bind.rs
//
// Defines support for binding Arrow record batches to SQL statements.
//-----------------------------------------------------------------------------

use arrow_array::Array;
use arrow_array::cast::AsArray;
use arrow_array::types::Date32Type;
use arrow_array::types::Date64Type;
use arrow_array::types::Decimal128Type;
use arrow_array::types::Decimal256Type;
use arrow_array::types::Float16Type;
use arrow_array::types::Float32Type;
use arrow_array::types::Float64Type;
use arrow_array::types::Int8Type;
use arrow_array::types::Int16Type;
use arrow_array::types::Int32Type;
use arrow_array::types::Int64Type;
use arrow_array::types::TimestampMicrosecondType;
use arrow_array::types::TimestampMillisecondType;
use arrow_array::types::TimestampNanosecondType;
use arrow_array::types::TimestampSecondType;
use arrow_array::types::UInt8Type;
use arrow_array::types::UInt16Type;
use arrow_array::types::UInt32Type;
use arrow_array::types::UInt64Type;
use arrow_schema::DataType;
use arrow_schema::TimeUnit;

use crate::db_type::DbType;
use crate::db_value::ToDbValue;
use crate::error::Error;
use crate::metadata::Metadata;
use crate::ora_type::OracleNumber;
use crate::ora_type::OracleTimestamp;
use crate::write_buffer::WriteBuffer;

/// Utility function that returns the database data type to use for the given
/// Arrow column.
pub(crate) fn column_db_type(
    column: &std::sync::Arc<dyn arrow_array::Array>,
) -> Result<&'static DbType, Error> {
    match column.data_type() {
        DataType::Boolean => Ok(crate::DB_TYPE_BOOLEAN),
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::UInt8
        | DataType::UInt16
        | DataType::UInt32
        | DataType::UInt64
        | DataType::Decimal128(_, _)
        | DataType::Decimal256(_, _) => Ok(crate::DB_TYPE_NUMBER),
        DataType::Float16 | DataType::Float32 => {
            Ok(crate::DB_TYPE_BINARY_FLOAT)
        }
        DataType::Float64 => Ok(crate::DB_TYPE_BINARY_DOUBLE),
        DataType::Date32 | DataType::Date64 => Ok(crate::DB_TYPE_TIMESTAMP),
        DataType::Timestamp(_, timezone) => {
            if timezone.as_ref().is_some_and(|timezone| !timezone.is_empty()) {
                Ok(crate::DB_TYPE_TIMESTAMP_TZ)
            } else {
                Ok(crate::DB_TYPE_TIMESTAMP)
            }
        }
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => {
            Ok(crate::DB_TYPE_VARCHAR)
        }
        DataType::Binary
        | DataType::LargeBinary
        | DataType::FixedSizeBinary(_)
        | DataType::BinaryView => Ok(crate::DB_TYPE_RAW),
        DataType::Null => Ok(crate::DB_TYPE_NUMBER),
        _ => {
            Err(Error::unsupported_arrow_type(column.data_type().to_string()))
        }
    }
}

/// Utility function that returns the maximum size of the data found within the
/// Arrow column.
pub(crate) fn column_max_size(
    column: &std::sync::Arc<dyn arrow_array::Array>,
) -> usize {
    macro_rules! max_size {
        ($e:expr) => {
            $e.iter().flatten().map(|item| item.len()).max().unwrap_or(0)
        };
    }
    match column.data_type() {
        DataType::Utf8 => max_size!(column.as_string::<i32>()),
        DataType::LargeUtf8 => max_size!(column.as_string::<i64>()),
        DataType::Utf8View => max_size!(column.as_string_view()),
        DataType::Binary => max_size!(column.as_binary::<i32>()),
        DataType::LargeBinary => max_size!(column.as_binary::<i64>()),
        DataType::BinaryView => max_size!(column.as_binary_view()),
        DataType::FixedSizeBinary(_) => {
            column.as_fixed_size_binary().value_length() as usize
        }
        _ => 0,
    }
}

/// Utility function that writes the value found at the specified row index in
/// the Arrow array to the write buffer
pub(crate) fn write_to_buf(
    column: &std::sync::Arc<dyn arrow_array::Array>,
    row_index: usize,
    metadata: &Metadata,
    buf: &mut WriteBuffer,
) -> Result<(), Error> {
    let value: &dyn ToDbValue = if column.is_null(row_index) {
        &metadata.db_type()
    } else {
        match column.data_type() {
            DataType::Boolean => &column.as_boolean().value(row_index),
            DataType::Int8 => {
                &column.as_primitive::<Int8Type>().value(row_index)
            }
            DataType::Int16 => {
                &column.as_primitive::<Int16Type>().value(row_index)
            }
            DataType::Int32 => {
                &column.as_primitive::<Int32Type>().value(row_index)
            }
            DataType::Int64 => {
                &column.as_primitive::<Int64Type>().value(row_index)
            }
            DataType::UInt8 => {
                &column.as_primitive::<UInt8Type>().value(row_index)
            }
            DataType::UInt16 => {
                &column.as_primitive::<UInt16Type>().value(row_index)
            }
            DataType::UInt32 => {
                &column.as_primitive::<UInt32Type>().value(row_index)
            }
            DataType::UInt64 => {
                &column.as_primitive::<UInt64Type>().value(row_index)
            }
            DataType::Float16 => {
                &column.as_primitive::<Float16Type>().value(row_index).to_f32()
            }
            DataType::Float32 => {
                &column.as_primitive::<Float32Type>().value(row_index)
            }
            DataType::Float64 => {
                &column.as_primitive::<Float64Type>().value(row_index)
            }
            DataType::Decimal128(..) => &column
                .as_primitive::<Decimal128Type>()
                .value_as_string(row_index)
                .parse::<OracleNumber>()?,
            DataType::Decimal256(precision, scale) => {
                &OracleNumber::from_decimal256(
                    column.as_primitive::<Decimal256Type>().value(row_index),
                    *precision,
                    *scale,
                )?
            }
            DataType::Date32 => {
                let days =
                    column.as_primitive::<Date32Type>().value(row_index);
                let seconds = days * 86_400;
                &OracleTimestamp::from_arrow_timestamp(
                    seconds.into(),
                    TimeUnit::Second,
                )?
            }
            DataType::Date64 => &OracleTimestamp::from_arrow_timestamp(
                column.as_primitive::<Date64Type>().value(row_index),
                TimeUnit::Second,
            )?,
            DataType::Timestamp(time_unit, _) => match time_unit {
                TimeUnit::Second => &OracleTimestamp::from_arrow_timestamp(
                    column
                        .as_primitive::<TimestampSecondType>()
                        .value(row_index),
                    *time_unit,
                )?,
                TimeUnit::Millisecond => {
                    &OracleTimestamp::from_arrow_timestamp(
                        column
                            .as_primitive::<TimestampMillisecondType>()
                            .value(row_index),
                        *time_unit,
                    )?
                }
                TimeUnit::Microsecond => {
                    &OracleTimestamp::from_arrow_timestamp(
                        column
                            .as_primitive::<TimestampMicrosecondType>()
                            .value(row_index),
                        *time_unit,
                    )?
                }
                TimeUnit::Nanosecond => {
                    &OracleTimestamp::from_arrow_timestamp(
                        column
                            .as_primitive::<TimestampNanosecondType>()
                            .value(row_index),
                        *time_unit,
                    )?
                }
            },
            DataType::Utf8 => &column.as_string::<i32>().value(row_index),
            DataType::Utf8View => &column.as_string_view().value(row_index),
            DataType::LargeUtf8 => &column.as_string::<i64>().value(row_index),
            DataType::Binary => &column.as_binary::<i32>().value(row_index),
            DataType::FixedSizeBinary(_) => {
                &column.as_fixed_size_binary().value(row_index)
            }
            DataType::BinaryView => &column.as_binary_view().value(row_index),
            DataType::LargeBinary => {
                &column.as_binary::<i64>().value(row_index)
            }
            DataType::Null => &None::<OracleNumber>,
            _ => unreachable!("should be handled in column_db_type()"),
        }
    };
    value.to_buf(buf, metadata.db_type(), true)
}
