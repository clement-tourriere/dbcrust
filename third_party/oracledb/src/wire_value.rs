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
// wire_value.rs
//
// Defines the enumeration which defines the database value as found on the
// wire.
// -----------------------------------------------------------------------------

use crate::client::Client;
use crate::db_object::PendingDbObject;
use crate::db_type::DbType;
use crate::db_value::PendingDbValue;
use crate::error::Error;
use crate::lob::PendingLobData;
use crate::read_buffer::FromBuf;
use crate::read_buffer::ReadBuffer;
use crate::read_buffer::WireBytes;
use crate::row_sink::RowSink;
use crate::rowid::Rowid;
use crate::statement::CachedStatement;
use crate::statement::StatementOptions;

pub(crate) enum WireValue<'buf> {
    Null,
    Duplicated,
    Array(Box<[WireValue<'buf>]>),
    BinaryDouble(f64),
    BinaryFloat(f32),
    Boolean(bool),
    Bytes(WireBytes<'buf>),
    IntervalDS(WireBytes<'buf>),
    IntervalYM(WireBytes<'buf>),
    Json(WireBytes<'buf>),
    NationalText(WireBytes<'buf>),
    Number(WireBytes<'buf>),
    Pending(Box<PendingDbValue>),
    Rowid(Rowid),
    Urowid(WireBytes<'buf>),
    Text(WireBytes<'buf>),
    Timestamp(WireBytes<'buf>),
    Vector(WireBytes<'buf>),
}

impl<'buf> WireValue<'buf> {
    /// Returns an array of wire values from the database response.
    pub(crate) fn array_from_response(
        buf: &mut ReadBuffer<'buf>,
        client: &Client,
        db_type: &'static DbType,
        options: &StatementOptions,
        row_sink: &mut impl RowSink,
        in_fetch: bool,
    ) -> Result<Self, Error> {
        let num_elements = buf.read_ub4()? as usize;
        let mut array: Vec<Self> = Vec::with_capacity(num_elements);
        for _ in 0..num_elements {
            array.push(Self::scalar_from_response(
                buf, client, db_type, options, row_sink, in_fetch,
            )?);
        }
        Ok(Self::Array(array.into_boxed_slice()))
    }

    /// Returns whether the wire value is duplicated from the previous row.
    pub(crate) fn is_duplicated(&self) -> bool {
        matches!(self, Self::Duplicated)
    }

    /// Returns whether the wire value is null.
    pub(crate) fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Returns a scalar wire value from the database response.
    pub(crate) fn scalar_from_response(
        buf: &mut ReadBuffer<'buf>,
        client: &Client,
        db_type: &'static DbType,
        options: &StatementOptions,
        row_sink: &mut impl RowSink,
        in_fetch: bool,
    ) -> Result<Self, Error> {
        let value = match db_type {
            crate::DB_TYPE_BFILE
            | crate::DB_TYPE_BLOB
            | crate::DB_TYPE_CLOB
            | crate::DB_TYPE_NCLOB => {
                match PendingLobData::from_buf(buf, db_type)? {
                    Some(data) => {
                        Self::Pending(Box::new(PendingDbValue::Lob(data)))
                    }
                    None => Self::Null,
                }
            }
            crate::DB_TYPE_CURSOR => {
                let statement = CachedStatement::from_cursor_response(
                    buf, client, in_fetch, options, row_sink,
                )?;
                if !statement.has_cursor() {
                    Self::Null
                } else {
                    Self::Pending(Box::new(PendingDbValue::Cursor(statement)))
                }
            }
            crate::DB_TYPE_JSON => {
                let bytes = buf.read_value_lob_bytes()?;
                if bytes.is_empty() { Self::Null } else { Self::Json(bytes) }
            }
            crate::DB_TYPE_OBJECT => match PendingDbObject::from_buf(buf)? {
                Some(obj) => {
                    Self::Pending(Box::new(PendingDbValue::DbObject(obj)))
                }
                None => Self::Null,
            },
            crate::DB_TYPE_ROWID => match buf.read_short_length()? {
                0 => Self::Null,
                _ => Self::Rowid(Rowid::deserialize(buf)?),
            },
            crate::DB_TYPE_UROWID => {
                if in_fetch {
                    if buf.read_bytes_with_length()?.is_empty() {
                        Self::Null
                    } else {
                        Self::Urowid(buf.read_bytes_with_length()?)
                    }
                } else {
                    Self::Text(buf.read_bytes_with_length()?)
                }
            }
            crate::DB_TYPE_VECTOR => {
                let bytes = buf.read_value_lob_bytes()?;
                if bytes.is_empty() { Self::Null } else { Self::Vector(bytes) }
            }
            _ => Self::simple_scalar_from_response(buf, db_type)?,
        };
        if !in_fetch {
            let max_num_bytes = buf.read_sb4()? as isize;
            if max_num_bytes < 0 && db_type == crate::DB_TYPE_BOOLEAN {
                Ok(Self::Null)
            } else if max_num_bytes != 0 && !matches!(value, Self::Null) {
                let actual_num_bytes = match value {
                    Self::Bytes(v) => v.len(),
                    Self::NationalText(v) => v.len(),
                    Self::Text(v) => v.len(),
                    _ => 0,
                };
                Err(Error::column_truncated(
                    actual_num_bytes,
                    max_num_bytes as usize,
                ))
            } else {
                Ok(value)
            }
        } else {
            if db_type == crate::DB_TYPE_LONG
                || db_type == crate::DB_TYPE_LONG_RAW
                || db_type == crate::DB_TYPE_LONG_NVARCHAR
            {
                let _null_indicator = buf.read_sb4()?;
                let _return_code = buf.read_ub4()?;
            }
            Ok(value)
        }
    }

    /// Returns a simple scalar value from the database response. These all
    /// are represented as a length followed by encoded bytes.
    pub(crate) fn simple_scalar_from_response(
        buf: &mut ReadBuffer<'buf>,
        db_type: &'static DbType,
    ) -> Result<Self, Error> {
        let bytes = buf.read_bytes_with_length()?;
        let value = if bytes.is_empty() {
            Self::Null
        } else {
            match db_type {
                crate::DB_TYPE_BINARY_DOUBLE => {
                    Self::BinaryDouble(f64::from_buf(&bytes))
                }
                crate::DB_TYPE_BINARY_FLOAT => {
                    Self::BinaryFloat(f32::from_buf(&bytes))
                }
                crate::DB_TYPE_BINARY_INTEGER | crate::DB_TYPE_NUMBER => {
                    Self::Number(bytes)
                }
                crate::DB_TYPE_BOOLEAN => {
                    Self::Boolean(bool::from_buf(&bytes))
                }
                crate::DB_TYPE_CHAR
                | crate::DB_TYPE_LONG
                | crate::DB_TYPE_VARCHAR => Self::Text(bytes),
                crate::DB_TYPE_DATE
                | crate::DB_TYPE_TIMESTAMP
                | crate::DB_TYPE_TIMESTAMP_LTZ
                | crate::DB_TYPE_TIMESTAMP_TZ => Self::Timestamp(bytes),
                crate::DB_TYPE_INTERVAL_DS => Self::IntervalDS(bytes),
                crate::DB_TYPE_INTERVAL_YM => Self::IntervalYM(bytes),
                crate::DB_TYPE_NCHAR
                | crate::DB_TYPE_LONG_NVARCHAR
                | crate::DB_TYPE_NVARCHAR => Self::NationalText(bytes),
                crate::DB_TYPE_RAW | crate::DB_TYPE_LONG_RAW => {
                    Self::Bytes(bytes)
                }
                _ => {
                    return Err(Error::unsupported_db_type(db_type));
                }
            }
        };
        Ok(value)
    }

    /// Returns the name of the type for error messages.
    pub(crate) fn type_name(&self) -> &str {
        match self {
            Self::Null => "null",
            Self::Duplicated => "duplicated",
            Self::Array(_) => "array",
            Self::BinaryDouble(_) => "binary_double",
            Self::BinaryFloat(_) => "binary_float",
            Self::Boolean(_) => "boolean",
            Self::Bytes(_) => "bytes",
            Self::IntervalDS(_) => "interval days to seconds",
            Self::IntervalYM(_) => "interval years to months",
            Self::Json(_) => "json",
            Self::NationalText(_) => "national text",
            Self::Number(_) => "number",
            Self::Pending(_) => "pending",
            Self::Rowid(_) => "rowid",
            Self::Urowid(_) => "urowid",
            Self::Text(_) => "text",
            Self::Timestamp(_) => "timestamp",
            Self::Vector(_) => "vector",
        }
    }
}
