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
// db_value.rs
//
// Defines the structures and enumeration containing database values.
//-----------------------------------------------------------------------------

use std::fmt;
use std::sync::Arc;

use crate::client::Client;
use crate::client::ClientRef;
use crate::cursor::Cursor;
use crate::db_object::AssociativeArray;
use crate::db_object::DbObject;
use crate::db_object::DbObjectType;
use crate::db_object::NestedTable;
use crate::db_object::PendingDbObject;
use crate::db_object::Varray;
use crate::db_type::DbType;
use crate::error::Error;
use crate::json::JsonValue;
use crate::lob::Lob;
use crate::lob::PendingLobData;
use crate::metadata::Metadata;
use crate::ora_type::OracleIntervalDS;
use crate::ora_type::OracleIntervalYM;
use crate::ora_type::OracleNumber;
use crate::ora_type::OracleTimestamp;
use crate::read_buffer::FromBuf;
use crate::read_buffer::FromBufFallible;
use crate::read_buffer::ReadBuffer;
use crate::row::ColumnData;
use crate::row::DbRow;
use crate::rowid::Rowid;
use crate::rowid::convert_logical_rowid;
use crate::statement::CachedStatement;
use crate::statement::Statement;
use crate::vector::Vector;
use crate::wire_value::WireValue;
use crate::write_buffer::ToBuf;
use crate::write_buffer::WriteBuffer;

pub enum DbValue {
    Array(DbRow),
    AssociativeArray(AssociativeArray),
    BinaryDouble(f64),
    BinaryFloat(f32),
    Boolean(bool),
    Bytes(Vec<u8>),
    Cursor(Box<Cursor>),
    DbObject(DbObject),
    IntervalDS(OracleIntervalDS),
    IntervalYM(OracleIntervalYM),
    Json(JsonValue),
    NestedTable(NestedTable),
    Number(OracleNumber),
    Rowid(Rowid),
    String(String),
    Timestamp(OracleTimestamp),
    Varray(Varray),
    Vector(Vector),
    Lob(Lob),
}

/// Contains object, LOB and cursor data until finalization.
pub(crate) enum PendingDbValue {
    DbObject(PendingDbObject),
    Cursor(CachedStatement),
    Lob(PendingLobData),
}

impl PendingDbValue {
    /// Cleans up the pending database value. This is called when the pending
    /// value will not be transformed into a public value.
    pub(crate) fn cleanup(self, client: &mut Client) {
        match self {
            Self::DbObject(_) => {}
            Self::Cursor(statement) => client.return_statement(&statement),
            Self::Lob(mut data) => {
                client.add_lob_to_close(data.take_locator())
            }
        }
    }

    /// Converts pending data into a public value with a client reference.
    pub(crate) fn try_into_db_value(
        self,
        client_ref: &ClientRef,
        metadata: &Metadata,
    ) -> Result<DbValue, Error> {
        match self {
            Self::DbObject(pending_obj) => {
                if let Some(db_object_type) = metadata.db_object_type() {
                    pending_obj.try_into_db_value(db_object_type, client_ref)
                } else {
                    Err(Error::unsupported_db_type(metadata.db_type()))
                }
            }
            Self::Cursor(statement) => {
                let cursor = Cursor::new(Statement::new(
                    client_ref.clone(),
                    statement,
                ))?;
                Ok(DbValue::Cursor(Box::new(cursor)))
            }
            Self::Lob(data) => Ok(DbValue::Lob(Lob::new(
                client_ref.clone(),
                metadata.db_type(),
                data,
            ))),
        }
    }
}

impl DbValue {
    /// Transforms a wire value into an owned value suitable for further
    /// transformation or direct use by applications.
    pub(crate) fn from_wire_value(
        wire_value: WireValue,
        client: &Client,
        metadata: &Metadata,
    ) -> Result<Self, Error> {
        match wire_value {
            WireValue::Array(array) => {
                let values: Vec<Option<Self>> = array
                    .into_iter()
                    .map(|v| Self::from_wire_value_opt(v, client, metadata))
                    .collect::<Result<_, _>>()?;
                Ok(Self::Array(DbRow::new(values)))
            }
            WireValue::BinaryDouble(v) => Ok(Self::BinaryDouble(v)),
            WireValue::BinaryFloat(v) => Ok(Self::BinaryFloat(v)),
            WireValue::Boolean(v) => Ok(Self::Boolean(v)),
            WireValue::Bytes(v) => Ok(Self::Bytes(v.to_vec())),
            WireValue::IntervalDS(v) => {
                Ok(Self::IntervalDS(OracleIntervalDS::from_buf(&v)))
            }
            WireValue::IntervalYM(v) => {
                Ok(Self::IntervalYM(OracleIntervalYM::from_buf(&v)))
            }
            WireValue::Json(v) => {
                let mut buf = ReadBuffer::new(&v);
                Ok(Self::Json(JsonValue::from_buf_fallible(&mut buf)?))
            }
            WireValue::NationalText(v) => {
                Ok(Self::String(v.to_string_from_utf16()?))
            }
            WireValue::Number(v) => {
                Ok(Self::Number(OracleNumber::from_buf(&v)))
            }
            WireValue::Rowid(v) => Ok(Self::String(v.to_string())),
            WireValue::Text(v) => {
                Ok(Self::String(String::from_utf8(v.into_vec())?))
            }
            WireValue::Timestamp(v) => {
                let mut value = OracleTimestamp::from_buf(&v);
                if metadata.db_type() == crate::DB_TYPE_TIMESTAMP_LTZ {
                    value = value.adjust_timestamp_ltz_to_utc(
                        client.db_timezone_offset()?,
                    )?;
                }
                Ok(Self::Timestamp(value))
            }
            WireValue::Urowid(v) => {
                let mut buf = ReadBuffer::new(&v);
                if buf.read_u8()? == 1 {
                    Ok(Self::String(Rowid::from_buf(&mut buf)?.to_string()))
                } else {
                    Ok(Self::String(convert_logical_rowid(&v[1..])))
                }
            }
            WireValue::Vector(v) => {
                let mut buf = ReadBuffer::new(&v);
                Ok(Self::Vector(Vector::from_buf_fallible(&mut buf)?))
            }
            value => {
                let message = format!(
                    "transformation from wire value {}",
                    value.type_name()
                );
                Err(Error::internal_error(message))
            }
        }
    }

    /// Transforms a wire value into an owned value (or None for null) suitable
    /// for further transformation or direct use by applications.
    pub(crate) fn from_wire_value_opt(
        wire_value: WireValue,
        client: &Client,
        metadata: &Metadata,
    ) -> Result<Option<Self>, Error> {
        match wire_value {
            WireValue::Null => Ok(None),
            _ => {
                Ok(Some(Self::from_wire_value(wire_value, client, metadata)?))
            }
        }
    }

    /// Returns the type of the stored value.
    pub(crate) fn type_name(&self) -> &str {
        match self {
            Self::Array(_) => "array",
            Self::AssociativeArray(_) => "PL/SQL associative array",
            Self::BinaryDouble(_) => "binary_double",
            Self::BinaryFloat(_) => "binary_float",
            Self::Boolean(_) => "boolean",
            Self::Bytes(_) => "raw",
            Self::Cursor(_) => "cursor",
            Self::DbObject(_) => "database object",
            Self::IntervalDS(_) => "interval day to second",
            Self::IntervalYM(_) => "interval year to month",
            Self::Json(_) => "json",
            Self::NestedTable(_) => "nested table",
            Self::Number(_) => "number",
            Self::Rowid(_) => "rowid",
            Self::String(_) => "string",
            Self::Timestamp(_) => "timestamp",
            Self::Varray(_) => "varray",
            Self::Vector(_) => "vector",
            Self::Lob(_) => "lob",
        }
    }
}

impl fmt::Debug for DbValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Array(v) => f.debug_tuple("Array").field(v).finish(),
            Self::AssociativeArray(v) => {
                f.debug_tuple("AssociativeArray").field(v).finish()
            }
            Self::BinaryDouble(v) => {
                f.debug_tuple("BinaryDouble").field(v).finish()
            }
            Self::BinaryFloat(v) => {
                f.debug_tuple("BinaryFloat").field(v).finish()
            }
            Self::Boolean(v) => f.debug_tuple("Boolean").field(v).finish(),
            Self::Bytes(v) => crate::utils::bytes_debug_fmt(f, "Bytes", v),
            Self::Cursor(v) => write!(f, "{:#?}", v),
            Self::DbObject(v) => f.debug_tuple("DbObject").field(v).finish(),
            Self::IntervalDS(v) => {
                f.debug_tuple("IntervalDS").field(&v.to_string()).finish()
            }
            Self::IntervalYM(v) => {
                f.debug_tuple("IntervalYM").field(&v.to_string()).finish()
            }
            Self::Json(v) => f.debug_tuple("Json").field(v).finish(),
            Self::NestedTable(v) => {
                f.debug_tuple("NestedTable").field(v).finish()
            }
            Self::Number(v) => f.debug_tuple("Number").field(v).finish(),
            Self::Rowid(v) => {
                f.debug_tuple("Rowid").field(&v.to_string()).finish()
            }
            Self::String(v) => crate::utils::string_debug_fmt(f, "String", v),
            Self::Timestamp(v) => {
                f.debug_tuple("Timestamp").field(&v.to_string()).finish()
            }
            Self::Varray(v) => f.debug_tuple("Varray").field(v).finish(),
            Self::Vector(_) => write!(f, "vector"),
            Self::Lob(_) => write!(f, "lob"),
        }
    }
}

/// Trait which transforms database values from the format required by the
/// database to ones usable by applications.
pub trait FromDbValue<'a> {
    /// Converts the data from the internal database format to the desired
    /// type, if possible.
    fn from_db_value(column_data: ColumnData<'a>) -> Result<Self, Error>
    where
        Self: Sized;

    /// Converts the data from an internal database array format to a vector
    /// of the desired type, if possible.
    fn from_db_value_array(
        column_data: ColumnData<'a>,
    ) -> Result<Vec<Self>, Error>
    where
        Self: Sized,
    {
        match column_data {
            ColumnData::Borrowed(Some(DbValue::Array(db_array))) => {
                db_array.transform_ref::<Self>()
            }
            ColumnData::Owned(Some(DbValue::Array(db_array))) => {
                db_array.transform_owned::<Self>()
            }
            _ => Err(Self::unsupported_conversion(column_data)),
        }
    }

    /// Helper function that returns an unsupported conversion error.
    fn unsupported_conversion(column_data: ColumnData<'a>) -> Error {
        let to_type_name =
            std::any::type_name::<Self>().split("::").last().unwrap();
        match column_data {
            ColumnData::Borrowed(None) | ColumnData::Owned(None) => {
                Error::value_was_null()
            }
            ColumnData::Borrowed(Some(db_value)) => {
                Error::unsupported_conversion(
                    db_value.type_name(),
                    to_type_name,
                )
            }
            ColumnData::Owned(Some(db_value)) => {
                Error::unsupported_conversion(
                    db_value.type_name(),
                    to_type_name,
                )
            }
        }
    }
}

impl<'a> FromDbValue<'a> for bool {
    fn from_db_value(column_data: ColumnData<'a>) -> Result<Self, Error> {
        match column_data {
            ColumnData::Borrowed(Some(DbValue::Boolean(v))) => Ok(*v),
            ColumnData::Owned(Some(DbValue::Boolean(v))) => Ok(v),
            _ => Err(Self::unsupported_conversion(column_data)),
        }
    }
}

impl<'a> FromDbValue<'a> for f32 {
    fn from_db_value(column_data: ColumnData<'a>) -> Result<Self, Error> {
        match column_data {
            ColumnData::Borrowed(Some(DbValue::BinaryFloat(v))) => Ok(*v),
            ColumnData::Owned(Some(DbValue::BinaryFloat(v))) => Ok(v),
            ColumnData::Borrowed(Some(DbValue::Number(v))) => v
                .to_string()
                .parse::<Self>()
                .map_err(|e| Error::unexpected_error(Box::new(e))),
            ColumnData::Owned(Some(DbValue::Number(v))) => v
                .to_string()
                .parse::<Self>()
                .map_err(|e| Error::unexpected_error(Box::new(e))),
            _ => Err(Self::unsupported_conversion(column_data)),
        }
    }
}

impl<'a> FromDbValue<'a> for f64 {
    fn from_db_value(column_data: ColumnData<'a>) -> Result<Self, Error> {
        match column_data {
            ColumnData::Borrowed(Some(DbValue::BinaryDouble(v))) => Ok(*v),
            ColumnData::Owned(Some(DbValue::BinaryDouble(v))) => Ok(v),
            ColumnData::Borrowed(Some(DbValue::Number(v))) => v
                .to_string()
                .parse::<Self>()
                .map_err(|e| Error::unexpected_error(Box::new(e))),
            ColumnData::Owned(Some(DbValue::Number(v))) => v
                .to_string()
                .parse::<Self>()
                .map_err(|e| Error::unexpected_error(Box::new(e))),
            _ => Err(Self::unsupported_conversion(column_data)),
        }
    }
}

impl<'a> FromDbValue<'a> for Cursor {
    fn from_db_value(column_data: ColumnData<'a>) -> Result<Self, Error> {
        match column_data {
            ColumnData::Owned(Some(DbValue::Cursor(c))) => Ok(*c),
            _ => Err(Self::unsupported_conversion(column_data)),
        }
    }
}

impl<'a> FromDbValue<'a> for JsonValue {
    fn from_db_value(column_data: ColumnData<'a>) -> Result<Self, Error> {
        match column_data {
            ColumnData::Borrowed(Some(DbValue::Json(v))) => Ok(v.clone()),
            ColumnData::Owned(Some(DbValue::Json(v))) => Ok(v),
            _ => Err(Self::unsupported_conversion(column_data)),
        }
    }
}

impl<'a> FromDbValue<'a> for OracleIntervalDS {
    fn from_db_value(column_data: ColumnData<'a>) -> Result<Self, Error> {
        match column_data {
            ColumnData::Borrowed(Some(DbValue::IntervalDS(v))) => Ok(*v),
            ColumnData::Owned(Some(DbValue::IntervalDS(v))) => Ok(v),
            _ => Err(Self::unsupported_conversion(column_data)),
        }
    }
}

impl<'a> FromDbValue<'a> for OracleIntervalYM {
    fn from_db_value(column_data: ColumnData<'a>) -> Result<Self, Error> {
        match column_data {
            ColumnData::Borrowed(Some(DbValue::IntervalYM(v))) => Ok(*v),
            ColumnData::Owned(Some(DbValue::IntervalYM(v))) => Ok(v),
            _ => Err(Self::unsupported_conversion(column_data)),
        }
    }
}

impl<'a> FromDbValue<'a> for OracleNumber {
    fn from_db_value(column_data: ColumnData<'a>) -> Result<Self, Error> {
        match column_data {
            ColumnData::Borrowed(Some(DbValue::Number(v))) => Ok(*v),
            ColumnData::Owned(Some(DbValue::Number(v))) => Ok(v),
            _ => Err(Self::unsupported_conversion(column_data)),
        }
    }
}

impl<'a> FromDbValue<'a> for OracleTimestamp {
    fn from_db_value(column_data: ColumnData<'a>) -> Result<Self, Error> {
        match column_data {
            ColumnData::Borrowed(Some(DbValue::Timestamp(v))) => Ok(*v),
            ColumnData::Owned(Some(DbValue::Timestamp(v))) => Ok(v),
            _ => Err(Self::unsupported_conversion(column_data)),
        }
    }
}

impl<'a> FromDbValue<'a> for String {
    fn from_db_value(column_data: ColumnData<'a>) -> Result<Self, Error> {
        match column_data {
            ColumnData::Borrowed(Some(DbValue::String(v))) => Ok(v.into()),
            ColumnData::Owned(Some(DbValue::String(v))) => Ok(v),
            ColumnData::Borrowed(Some(DbValue::Rowid(v))) => Ok(v.to_string()),
            ColumnData::Owned(Some(DbValue::Rowid(v))) => Ok(v.to_string()),
            ColumnData::Borrowed(Some(DbValue::Number(v))) => {
                Ok(v.to_string())
            }
            ColumnData::Owned(Some(DbValue::Number(v))) => Ok(v.to_string()),
            _ => Err(Self::unsupported_conversion(column_data)),
        }
    }
}

impl<'a> FromDbValue<'a> for &'a str {
    fn from_db_value(column_data: ColumnData<'a>) -> Result<Self, Error> {
        match column_data {
            ColumnData::Borrowed(Some(DbValue::String(v))) => Ok(v),
            _ => Err(Self::unsupported_conversion(column_data)),
        }
    }
}

impl<'a> FromDbValue<'a> for Vec<u8> {
    fn from_db_value(column_data: ColumnData<'a>) -> Result<Self, Error> {
        match column_data {
            ColumnData::Borrowed(Some(DbValue::Bytes(v))) => Ok(v.to_vec()),
            ColumnData::Owned(Some(DbValue::Bytes(v))) => Ok(v),
            _ => Err(Self::unsupported_conversion(column_data)),
        }
    }
}

impl<'a> FromDbValue<'a> for &'a [u8] {
    fn from_db_value(column_data: ColumnData<'a>) -> Result<Self, Error> {
        match column_data {
            ColumnData::Borrowed(Some(DbValue::Bytes(v))) => Ok(v),
            _ => Err(Self::unsupported_conversion(column_data)),
        }
    }
}

impl<'a> FromDbValue<'a> for Lob {
    fn from_db_value(column_data: ColumnData<'a>) -> Result<Self, Error> {
        match column_data {
            ColumnData::Owned(Some(DbValue::Lob(v))) => Ok(v),
            _ => Err(Self::unsupported_conversion(column_data)),
        }
    }
}

impl<'a> FromDbValue<'a> for Vector {
    fn from_db_value(column_data: ColumnData<'a>) -> Result<Self, Error> {
        match column_data {
            ColumnData::Borrowed(Some(DbValue::Vector(v))) => Ok(v.clone()),
            ColumnData::Owned(Some(DbValue::Vector(v))) => Ok(v),
            _ => Err(Self::unsupported_conversion(column_data)),
        }
    }
}

impl<'a, T> FromDbValue<'a> for Option<T>
where
    T: FromDbValue<'a>,
{
    fn from_db_value(column_data: ColumnData<'a>) -> Result<Self, Error> {
        match column_data {
            ColumnData::Borrowed(None) | ColumnData::Owned(None) => Ok(None),
            _ => {
                let result = <T>::from_db_value(column_data)?;
                Ok(Some(result))
            }
        }
    }
}

/// Trait which transforms values used by applications into the format required
/// by the database.
pub trait ToDbValue: ToBuf + Send + Sync {
    /// Returns the database object type to use for binding the value, or None
    /// if no database object type should be used.
    fn db_object_type(&self) -> Option<&Arc<DbObjectType>> {
        None
    }

    /// Returns the database type to use for binding the value.
    fn db_type(&self) -> &'static DbType;

    /// Converts the value into a DbValue used for storage in database objects.
    fn into_db_value(self) -> Option<DbValue>
    where
        Self: Sized;

    /// Returns the max size to use when binding the value.
    fn max_size(&self) -> usize {
        0
    }
}

impl ToDbValue for String {
    fn db_type(&self) -> &'static DbType {
        crate::DB_TYPE_VARCHAR
    }

    fn into_db_value(self) -> Option<DbValue> {
        Some(DbValue::String(self))
    }

    fn max_size(&self) -> usize {
        self.len()
    }
}

impl ToDbValue for &str {
    fn db_type(&self) -> &'static DbType {
        crate::DB_TYPE_VARCHAR
    }

    fn into_db_value(self) -> Option<DbValue> {
        Some(DbValue::String(self.into()))
    }

    fn max_size(&self) -> usize {
        self.len()
    }
}

impl ToDbValue for Vec<u8> {
    fn db_type(&self) -> &'static DbType {
        crate::DB_TYPE_RAW
    }

    fn into_db_value(self) -> Option<DbValue> {
        Some(DbValue::Bytes(self))
    }

    fn max_size(&self) -> usize {
        self.len()
    }
}

impl ToDbValue for &[u8] {
    fn db_type(&self) -> &'static DbType {
        crate::DB_TYPE_RAW
    }

    fn into_db_value(self) -> Option<DbValue> {
        Some(DbValue::Bytes(self.into()))
    }

    fn max_size(&self) -> usize {
        self.len()
    }
}

impl ToDbValue for bool {
    fn db_type(&self) -> &'static DbType {
        crate::DB_TYPE_BOOLEAN
    }

    fn into_db_value(self) -> Option<DbValue> {
        Some(DbValue::Boolean(self))
    }
}

impl ToDbValue for f32 {
    fn db_type(&self) -> &'static DbType {
        crate::DB_TYPE_BINARY_FLOAT
    }

    fn into_db_value(self) -> Option<DbValue> {
        Some(DbValue::BinaryFloat(self))
    }
}

impl ToDbValue for f64 {
    fn db_type(&self) -> &'static DbType {
        crate::DB_TYPE_BINARY_DOUBLE
    }

    fn into_db_value(self) -> Option<DbValue> {
        Some(DbValue::BinaryDouble(self))
    }
}

macro_rules! impl_traits_for_integers {
    ($($t:ty), *) => {
        $(
            impl From<$t> for OracleNumber {
                fn from(value: $t) -> Self {
                    value.to_string().parse().unwrap()
                }
            }
            impl<'a> FromDbValue<'a> for $t {
                fn from_db_value(
                    column_data: ColumnData<'a>
                ) -> Result<Self, Error> {
                    match column_data {
                        ColumnData::Borrowed(Some(DbValue::Number(v))) => {
                            let str_val = v.to_string();
                            match str_val.parse::<$t>() {
                                Ok(num) => Ok(num),
                                Err(_) => Err(
                                    Self::unsupported_conversion(column_data)
                                ),
                            }
                        }
                        ColumnData::Owned(Some(DbValue::Number(v))) => {
                            let str_val = v.to_string();
                            match str_val.parse::<$t>() {
                                Ok(num) => Ok(num),
                                Err(_) => Err(
                                    Self::unsupported_conversion(column_data)
                                ),
                            }
                        }
                        _ => Err(Self::unsupported_conversion(column_data)),
                    }
                }
            }
            impl ToBuf for $t {
                fn to_buf(
                    &self,
                    buf: &mut WriteBuffer,
                    db_type: &'static DbType,
                    write_length: bool,
                ) -> Result<(), Error> {
                    OracleNumber::from(*self).to_buf(buf, db_type, write_length)
                }
            }
            impl ToDbValue for $t {
                fn db_type(&self) -> &'static DbType {
                    crate::DB_TYPE_NUMBER
                }

                fn into_db_value(self) -> Option<DbValue> {
                    Some(DbValue::Number(OracleNumber::from(self)))
                }
            }
        )*
    };
}

impl_traits_for_integers!(
    i8, i16, i32, i64, i128, isize, u8, u16, u32, u64, u128, usize
);

impl ToDbValue for JsonValue {
    fn db_type(&self) -> &'static DbType {
        crate::DB_TYPE_JSON
    }

    fn into_db_value(self) -> Option<DbValue> {
        Some(DbValue::Json(self))
    }
}

impl ToDbValue for OracleIntervalDS {
    fn db_type(&self) -> &'static DbType {
        crate::DB_TYPE_INTERVAL_DS
    }

    fn into_db_value(self) -> Option<DbValue> {
        Some(DbValue::IntervalDS(self))
    }
}

impl ToDbValue for OracleIntervalYM {
    fn db_type(&self) -> &'static DbType {
        crate::DB_TYPE_INTERVAL_YM
    }

    fn into_db_value(self) -> Option<DbValue> {
        Some(DbValue::IntervalYM(self))
    }
}

impl ToDbValue for OracleNumber {
    fn db_type(&self) -> &'static DbType {
        crate::DB_TYPE_NUMBER
    }

    fn into_db_value(self) -> Option<DbValue> {
        Some(DbValue::Number(self))
    }
}

impl ToDbValue for OracleTimestamp {
    fn db_type(&self) -> &'static DbType {
        if self.is_utc() {
            crate::DB_TYPE_TIMESTAMP_TZ
        } else {
            crate::DB_TYPE_TIMESTAMP
        }
    }

    fn into_db_value(self) -> Option<DbValue> {
        Some(DbValue::Timestamp(self))
    }
}

impl ToDbValue for Vector {
    fn db_type(&self) -> &'static DbType {
        crate::DB_TYPE_VECTOR
    }

    fn into_db_value(self) -> Option<DbValue> {
        Some(DbValue::Vector(self))
    }
}

impl<T> ToDbValue for Option<T>
where
    T: ToDbValue + Default,
{
    fn db_type(&self) -> &'static DbType {
        if let Some(value) = self {
            value.db_type()
        } else {
            <T>::default().db_type()
        }
    }

    fn into_db_value(self) -> Option<DbValue> {
        if let Some(value) = self { <T>::into_db_value(value) } else { None }
    }

    fn max_size(&self) -> usize {
        if let Some(value) = self { <T>::max_size(value) } else { 0 }
    }
}

impl ToDbValue for &'static DbType {
    fn db_type(&self) -> &'static DbType {
        self
    }

    fn into_db_value(self) -> Option<DbValue> {
        None
    }

    fn max_size(&self) -> usize {
        self.default_size as usize
    }
}
