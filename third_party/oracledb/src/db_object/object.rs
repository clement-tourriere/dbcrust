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
// object.rs
//
// Implements database objects, collections and their image encoding.
//-----------------------------------------------------------------------------

use std::sync::Arc;

use super::DbObjectType;
use crate::ColumnIndex;
use crate::ToDbValue;
use crate::client::ClientRef;
use crate::constants;
use crate::db_value::DbValue;
use crate::db_value::FromDbValue;
use crate::error::Error;
use crate::lob::Lob;
use crate::lob::PendingLobData;
use crate::metadata::Metadata;
use crate::read_buffer::FromBuf;
use crate::read_buffer::ReadBuffer;
use crate::read_buffer::WireBytes;
use crate::row::ColumnData;
use crate::row::DbRow;
use crate::row::Row;
use crate::write_buffer::ToBuf;
use crate::write_buffer::WriteBuffer;

const TTC_OBJ_ATOMIC_NULL: u8 = 253;
const TTC_OBJ_HAS_INDEXES: u8 = 0x10;
const TTC_OBJ_IMAGE_VERSION: u8 = 1;
const TTC_OBJ_IS_COLLECTION: u8 = 0x08;
const TTC_OBJ_IS_DEGENERATE: u8 = 0x10;
const TTC_OBJ_IS_VERSION_81: u8 = 0x80;
const TTC_OBJ_MAX_SHORT_LENGTH: usize = 245;
const TTC_OBJ_NO_PREFIX_SEG: u8 = 0x04;

/// A PL/SQL associative array indexed by signed 32-bit integer keys.
#[derive(Debug)]
pub struct AssociativeArray {
    db_object_type: Arc<DbObjectType>,
    data: DbRow,
    indices: Vec<i32>,
}

/// A database object whose attributes can be read or set.
#[derive(Debug)]
pub struct DbObject {
    db_object_type: Arc<DbObjectType>,
    data: Row,
}

/// A database nested table.
#[derive(Debug)]
pub struct NestedTable {
    db_object_type: Arc<DbObjectType>,
    data: DbRow,
}

/// A variable-size array with a declared maximum size.
#[derive(Debug)]
pub struct Varray {
    db_object_type: Arc<DbObjectType>,
    data: DbRow,
}

impl AssociativeArray {
    /// Inserts a key and value in sorted order or replaces an existing value.
    fn insert_value(
        &mut self,
        key: i32,
        value: Option<DbValue>,
    ) -> Result<(), Error> {
        match self.indices.binary_search(&key) {
            Ok(position) => self.data.set(position, value),
            Err(position) => {
                self.indices.insert(position, key);
                self.data.insert(position, value);
                Ok(())
            }
        }
    }

    /// Creates a new associative array of the specified type.
    fn new(
        db_object_type: &Arc<DbObjectType>,
        data: DbRow,
        indices: Vec<i32>,
    ) -> Self {
        Self { db_object_type: Arc::clone(db_object_type), data, indices }
    }

    /// Resolves an existing key to its position in storage.
    fn position(&self, key: i32) -> Result<usize, Error> {
        self.indices.binary_search(&key).map_err(|_| {
            Error::out_of_range(format!(
                "associative-array key {key} does not exist"
            ))
        })
    }

    /// Creates an empty collection of the specified type.
    pub(super) fn new_empty(db_object_type: &Arc<DbObjectType>) -> Self {
        Self::new(db_object_type, DbRow::new(Vec::new()), Vec::new())
    }

    /// Returns the type describing this collection.
    pub fn db_object_type(&self) -> &Arc<DbObjectType> {
        &self.db_object_type
    }

    /// Returns the value at the specified key.
    pub fn get<'a, T: FromDbValue<'a>>(
        &'a self,
        key: i32,
    ) -> Result<T, Error> {
        T::from_db_value(ColumnData::Borrowed(
            self.data.get(self.position(key)?)?,
        ))
    }

    /// Returns the keys in ascending order.
    pub fn indices(&self) -> &[i32] {
        &self.indices
    }

    /// Inserts or replaces a value at the specified key.
    pub fn insert(
        &mut self,
        key: i32,
        value: impl ToDbValue,
    ) -> Result<(), Error> {
        let checked = checked_element_value(&self.db_object_type, value)?;
        self.insert_value(key, checked)
    }

    /// Inserts or replaces a NULL at the specified key.
    pub fn insert_null(&mut self, key: i32) -> Result<(), Error> {
        self.insert_value(key, None)
    }

    /// Removes an existing key and its value.
    pub fn remove(&mut self, key: i32) -> Result<(), Error> {
        let position = self.position(key)?;
        self.indices.remove(position);
        self.data.remove(position);
        Ok(())
    }
}

impl<'a> FromDbValue<'a> for AssociativeArray {
    fn from_db_value(data: ColumnData<'a>) -> Result<Self, Error> {
        match data {
            ColumnData::Owned(Some(DbValue::AssociativeArray(obj))) => Ok(obj),
            _ => Err(Self::unsupported_conversion(data)),
        }
    }
}

impl ToBuf for AssociativeArray {
    fn to_buf(
        &self,
        buf: &mut WriteBuffer,
        _db_type: &'static crate::DbType,
        _write_length: bool,
    ) -> Result<(), Error> {
        let mut writer = DbObjectWriteBuffer::new();
        writer.encode_image(
            &self.db_object_type,
            &self.data,
            &self.indices,
        )?;
        buf.write_dbobject(&self.db_object_type, writer.buf.get_buf());
        Ok(())
    }
}

impl ToDbValue for AssociativeArray {
    fn db_object_type(&self) -> Option<&Arc<DbObjectType>> {
        Some(&self.db_object_type)
    }

    fn db_type(&self) -> &'static crate::DbType {
        crate::DB_TYPE_OBJECT
    }

    fn into_db_value(self) -> Option<DbValue> {
        Some(DbValue::AssociativeArray(self))
    }
}

impl<T> TryFrom<AssociativeArray> for Vec<T>
where
    for<'a> T: FromDbValue<'a>,
{
    type Error = Error;

    fn try_from(source: AssociativeArray) -> Result<Self, Self::Error> {
        source.data.transform_owned()
    }
}

impl DbObject {
    /// Creates a new database object.
    fn new(db_object_type: &Arc<DbObjectType>, data: Row) -> Self {
        Self { db_object_type: Arc::clone(db_object_type), data }
    }

    /// Returns the type describing this value.
    pub fn db_object_type(&self) -> &Arc<DbObjectType> {
        &self.db_object_type
    }

    /// Encodes an object after bind validation has succeeded.
    pub(crate) fn encode(&self) -> Result<WriteBuffer, Error> {
        let mut writer = DbObjectWriteBuffer::new();
        writer.encode_image(&self.db_object_type, self.data.values(), &[])?;
        Ok(writer.buf)
    }

    /// Creates an object with one NULL value per attribute.
    pub(super) fn new_empty(db_object_type: &Arc<DbObjectType>) -> Self {
        let metadata = db_object_type.shared_attributes();
        let values = (0..metadata.len()).map(|_| None).collect();
        let row = Row::new(metadata, DbRow::new(values));
        Self::new(db_object_type, row)
    }

    /// Returns an object attribute by name.
    pub fn get<'a, T: FromDbValue<'a>>(
        &'a self,
        name: &str,
    ) -> Result<T, Error> {
        self.data.get(name)
    }

    /// Sets an attribute by name.
    ///
    /// Use [`Self::set_null()`] to set NULL.
    /// Borrowed strings and byte slices are copied; owned values are moved.
    /// If validation fails, the previous attribute value is retained.
    pub fn set(
        &mut self,
        name: &str,
        value: impl ToDbValue,
    ) -> Result<(), Error> {
        let attributes = self.db_object_type.attributes();
        let index = name.resolve(attributes)?;
        let metadata = &attributes[index];
        metadata.check_full_compatibility_and_encoding(&value)?;
        self.data.set(index, value.into_db_value())
    }

    /// Sets an attribute to NULL by name.
    pub fn set_null(&mut self, name: &str) -> Result<(), Error> {
        let index = name.resolve(self.db_object_type.attributes())?;
        self.data.set(index, None)
    }

    /// Transfers an attribute by name to the caller, replacing it with NULL.
    pub fn take<'a, T: FromDbValue<'a>>(
        &'a mut self,
        name: &str,
    ) -> Result<T, Error> {
        self.data.take(name)
    }
}

impl<'a> FromDbValue<'a> for DbObject {
    fn from_db_value(data: ColumnData<'a>) -> Result<Self, Error> {
        match data {
            ColumnData::Owned(Some(DbValue::DbObject(obj))) => Ok(obj),
            _ => Err(Self::unsupported_conversion(data)),
        }
    }
}

impl ToBuf for DbObject {
    fn to_buf(
        &self,
        buf: &mut WriteBuffer,
        _db_type: &'static crate::DbType,
        _write_length: bool,
    ) -> Result<(), Error> {
        buf.write_dbobject(&self.db_object_type, self.encode()?.get_buf());
        Ok(())
    }
}

impl ToDbValue for DbObject {
    fn db_object_type(&self) -> Option<&Arc<DbObjectType>> {
        Some(&self.db_object_type)
    }

    fn db_type(&self) -> &'static crate::DbType {
        crate::DB_TYPE_OBJECT
    }

    fn into_db_value(self) -> Option<DbValue> {
        Some(DbValue::DbObject(self))
    }
}

impl NestedTable {
    /// Creates a new nested table of the specified type.
    fn new(db_object_type: &Arc<DbObjectType>, data: DbRow) -> Self {
        Self { db_object_type: Arc::clone(db_object_type), data }
    }

    /// Creates an empty nested table of the specified type.
    pub(super) fn new_empty(db_object_type: &Arc<DbObjectType>) -> Self {
        Self::new(db_object_type, DbRow::new(Vec::new()))
    }

    /// Returns the type describing this collection.
    pub fn db_object_type(&self) -> &Arc<DbObjectType> {
        &self.db_object_type
    }

    /// Returns an element by zero-based position.
    pub fn get<'a, T: FromDbValue<'a>>(
        &'a self,
        index: usize,
    ) -> Result<T, Error> {
        T::from_db_value(ColumnData::Borrowed(self.data.get(index)?))
    }

    /// Appends a value, copying borrowed strings and byte slices.
    pub fn push(&mut self, value: impl ToDbValue) -> Result<(), Error> {
        let checked = checked_element_value(&self.db_object_type, value)?;
        self.data.push(checked);
        Ok(())
    }

    /// Appends a NULL element.
    pub fn push_null(&mut self) {
        self.data.push(None);
    }

    /// Replaces an existing element at a zero-based position.
    pub fn set(
        &mut self,
        index: usize,
        value: impl ToDbValue,
    ) -> Result<(), Error> {
        let checked = checked_element_value(&self.db_object_type, value)?;
        self.data.set(index, checked)
    }

    /// Replaces an existing element with NULL.
    pub fn set_null(&mut self, index: usize) -> Result<(), Error> {
        self.data.set(index, None)
    }
}

impl<'a> FromDbValue<'a> for NestedTable {
    fn from_db_value(data: ColumnData<'a>) -> Result<Self, Error> {
        match data {
            ColumnData::Owned(Some(DbValue::NestedTable(obj))) => Ok(obj),
            _ => Err(Self::unsupported_conversion(data)),
        }
    }
}

impl ToBuf for NestedTable {
    fn to_buf(
        &self,
        buf: &mut WriteBuffer,
        _db_type: &'static crate::DbType,
        _write_length: bool,
    ) -> Result<(), Error> {
        let mut writer = DbObjectWriteBuffer::new();
        writer.encode_image(&self.db_object_type, &self.data, &[])?;
        buf.write_dbobject(&self.db_object_type, writer.buf.get_buf());
        Ok(())
    }
}

impl ToDbValue for NestedTable {
    fn db_object_type(&self) -> Option<&Arc<DbObjectType>> {
        Some(&self.db_object_type)
    }

    fn db_type(&self) -> &'static crate::DbType {
        crate::DB_TYPE_OBJECT
    }

    fn into_db_value(self) -> Option<DbValue> {
        Some(DbValue::NestedTable(self))
    }
}

impl<T> TryFrom<NestedTable> for Vec<T>
where
    for<'a> T: FromDbValue<'a>,
{
    type Error = Error;

    fn try_from(source: NestedTable) -> Result<Self, Self::Error> {
        source.data.transform_owned()
    }
}

impl Varray {
    /// Creates a new varray of the specified type.
    fn new(db_object_type: &Arc<DbObjectType>, data: DbRow) -> Self {
        Self { db_object_type: Arc::clone(db_object_type), data }
    }

    /// Appends a value after checking the declared size limit.
    fn push_value(&mut self, value: Option<DbValue>) -> Result<(), Error> {
        if self.data.len() < self.db_object_type.max_elements() as usize {
            self.data.push(value);
            Ok(())
        } else {
            Err(Error::out_of_range("VARRAY maximum element count exceeded"))
        }
    }

    /// Creates an empty collection of the specified type.
    pub(super) fn new_empty(db_object_type: &Arc<DbObjectType>) -> Self {
        Self::new(db_object_type, DbRow::new(Vec::new()))
    }

    /// Returns the type describing this collection.
    pub fn db_object_type(&self) -> &Arc<DbObjectType> {
        &self.db_object_type
    }

    /// Returns an element by zero-based position.
    pub fn get<'a, T: FromDbValue<'a>>(
        &'a self,
        index: usize,
    ) -> Result<T, Error> {
        T::from_db_value(ColumnData::Borrowed(self.data.get(index)?))
    }

    /// Appends a value, copying borrowed strings and byte slices.
    pub fn push(&mut self, value: impl ToDbValue) -> Result<(), Error> {
        let checked = checked_element_value(&self.db_object_type, value)?;
        self.push_value(checked)
    }

    /// Appends a NULL element.
    pub fn push_null(&mut self) -> Result<(), Error> {
        self.push_value(None)
    }

    /// Replaces an existing element at a zero-based position.
    pub fn set(
        &mut self,
        index: usize,
        value: impl ToDbValue,
    ) -> Result<(), Error> {
        let checked = checked_element_value(&self.db_object_type, value)?;
        self.data.set(index, checked)
    }

    /// Replaces an existing element with NULL.
    pub fn set_null(&mut self, index: usize) -> Result<(), Error> {
        self.data.set(index, None)
    }
}

impl<'a> FromDbValue<'a> for Varray {
    fn from_db_value(data: ColumnData<'a>) -> Result<Self, Error> {
        match data {
            ColumnData::Owned(Some(DbValue::Varray(obj))) => Ok(obj),
            _ => Err(Self::unsupported_conversion(data)),
        }
    }
}

impl ToBuf for Varray {
    fn to_buf(
        &self,
        buf: &mut WriteBuffer,
        _db_type: &'static crate::DbType,
        _write_length: bool,
    ) -> Result<(), Error> {
        let mut writer = DbObjectWriteBuffer::new();
        writer.encode_image(&self.db_object_type, &self.data, &[])?;
        buf.write_dbobject(&self.db_object_type, writer.buf.get_buf());
        Ok(())
    }
}

impl ToDbValue for Varray {
    fn db_object_type(&self) -> Option<&Arc<DbObjectType>> {
        Some(&self.db_object_type)
    }

    fn db_type(&self) -> &'static crate::DbType {
        crate::DB_TYPE_OBJECT
    }

    fn into_db_value(self) -> Option<DbValue> {
        Some(DbValue::Varray(self))
    }
}

impl<T> TryFrom<Varray> for Vec<T>
where
    for<'a> T: FromDbValue<'a>,
{
    type Error = Error;

    fn try_from(source: Varray) -> Result<Self, Self::Error> {
        source.data.transform_owned()
    }
}

/// Returns a value implementing the ToDbValue trait as a DbValue value, after
/// first checking the element metadata.
fn checked_element_value(
    db_object_type: &Arc<DbObjectType>,
    value: impl ToDbValue,
) -> Result<Option<DbValue>, Error> {
    db_object_type
        .element_metadata()
        .unwrap()
        .check_full_compatibility_and_encoding(&value)?;
    Ok(value.into_db_value())
}

/// Holds an object or collection image until its type has been resolved.
pub(crate) struct PendingDbObject {
    bytes: Vec<u8>,
}

impl PendingDbObject {
    /// Reads the TTC envelope and retains the packed image.
    pub(crate) fn from_buf(
        buf: &mut ReadBuffer,
    ) -> Result<Option<Self>, Error> {
        let _type_oid = buf.read_bytes_with_double_length()?;
        let _instance_oid = buf.read_bytes_with_double_length()?;
        let _snapshot = buf.read_bytes_with_double_length()?;
        let _version = buf.read_ub2()?;
        let size = buf.read_ub4()?;
        let _flags = buf.read_ub2()?;
        if size == 0 {
            Ok(None)
        } else {
            Ok(Some(Self { bytes: buf.read_bytes_with_length()?.into_vec() }))
        }
    }

    /// Attempt to decode a database object and return it upon success.
    pub(crate) fn try_into_db_value(
        self,
        db_object_type: &Arc<DbObjectType>,
        client_ref: &ClientRef,
    ) -> Result<DbValue, Error> {
        let mut buf = DbObjectReadBuffer::new(&self.bytes);
        buf.decode_image(db_object_type, client_ref)
    }
}

struct DbObjectWriteBuffer {
    buf: WriteBuffer,
}

impl DbObjectWriteBuffer {
    /// Encodes attributes inline, or the collection count and elements.
    fn encode_body(
        &mut self,
        db_object_type: &DbObjectType,
        values: &DbRow,
        indices: &[i32],
    ) -> Result<(), Error> {
        if let Some(metadata) = db_object_type.element_metadata() {
            let has_indices = db_object_type.is_associative_array();
            self.buf.write_u8(if has_indices {
                TTC_OBJ_HAS_INDEXES
            } else {
                0
            });
            self.write_length(values.len());
            for (position, value) in values.iter().enumerate() {
                if has_indices {
                    self.buf.write_u32be(indices[position] as u32);
                }
                self.encode_value(value, metadata, true)?;
            }
        } else {
            for (value, metadata) in
                values.iter().zip(db_object_type.attributes())
            {
                self.encode_value(value, metadata, false)?;
            }
        }
        Ok(())
    }

    /// Encodes a complete image and fills in its total size.
    fn encode_image(
        &mut self,
        db_object_type: &DbObjectType,
        values: &DbRow,
        indices: &[i32],
    ) -> Result<(), Error> {
        let start = self.buf.len();
        let is_collection = db_object_type.is_collection();
        // Write the image header: flags, version, and a placeholder for its
        // size.
        self.buf.write_u8(
            TTC_OBJ_IS_VERSION_81
                | if is_collection {
                    TTC_OBJ_IS_COLLECTION
                } else {
                    TTC_OBJ_NO_PREFIX_SEG
                },
        );
        self.buf.write_u8(TTC_OBJ_IMAGE_VERSION);
        self.buf.write_u8(constants::TTC_LONG_LENGTH_INDICATOR);
        let size_offset = self.buf.reserve_bytes(4);
        if is_collection {
            self.buf.write_bytes(&[1, 1]);
        }
        self.encode_body(db_object_type, values, indices)?;
        let size = (self.buf.len() - start).try_into().unwrap();
        self.buf.write_u32be_at(size, size_offset);
        Ok(())
    }

    /// Encodes a single attribute or collection element.
    fn encode_value(
        &mut self,
        value: &Option<DbValue>,
        metadata: &Metadata,
        in_collection: bool,
    ) -> Result<(), Error> {
        let db_type = metadata.db_type();
        let Some(input) = value else {
            let marker = if metadata
                .db_object_type()
                .is_some_and(|typ| !typ.is_collection())
                && !in_collection
            {
                TTC_OBJ_ATOMIC_NULL
            } else {
                constants::TTC_NULL_LENGTH_INDICATOR
            };
            self.buf.write_u8(marker);
            return Ok(());
        };
        match input {
            DbValue::String(value) => {
                let charset = metadata.charset_id();
                match charset {
                    constants::CHARSET_ID_UTF8 => {
                        self.write_bytes_with_length(value.as_bytes());
                        Ok(())
                    }
                    constants::CHARSET_ID_UTF16 => {
                        self.write_bytes_with_length(
                            &crate::utils::string_to_utf16be_bytes(value),
                        );
                        Ok(())
                    }
                    _ => unreachable!(
                        "bind validation checks object character sets"
                    ),
                }
            }
            DbValue::Bytes(value) => {
                self.write_bytes_with_length(value);
                Ok(())
            }
            DbValue::Number(number_value) => {
                if db_type == crate::DB_TYPE_BINARY_INTEGER {
                    let number = i32::from_db_value(ColumnData::Borrowed(
                        value,
                    ))
                    .expect("BINARY_INTEGER values are checked when stored");
                    self.buf.write_u8(
                        constants::ORA_TYPE_SIZE_BINARY_INTEGER
                            .try_into()
                            .unwrap(),
                    );
                    self.buf.write_u32be(number as u32);
                    Ok(())
                } else {
                    number_value.to_buf(&mut self.buf, db_type, true)
                }
            }
            DbValue::BinaryFloat(value) => {
                value.to_buf(&mut self.buf, db_type, true)
            }
            DbValue::BinaryDouble(value) => {
                value.to_buf(&mut self.buf, db_type, true)
            }
            DbValue::Boolean(value) => {
                self.buf.write_u8(
                    constants::ORA_TYPE_SIZE_BOOLEAN.try_into().unwrap(),
                );
                self.buf.write_u32be(u32::from(*value));
                Ok(())
            }
            DbValue::Timestamp(value) => {
                value.to_buf(&mut self.buf, db_type, true)
            }
            DbValue::IntervalDS(value) => {
                value.to_buf(&mut self.buf, db_type, true)
            }
            DbValue::IntervalYM(value) => {
                value.to_buf(&mut self.buf, db_type, true)
            }
            DbValue::Lob(value) => {
                self.write_bytes_with_length(value.locator());
                Ok(())
            }
            DbValue::DbObject(value) => {
                if in_collection {
                    self.write_nested_image(
                        &value.db_object_type,
                        value.data.values(),
                        &[],
                    )
                } else {
                    self.encode_body(
                        &value.db_object_type,
                        value.data.values(),
                        &[],
                    )
                }
            }
            DbValue::AssociativeArray(value) => self.write_nested_image(
                &value.db_object_type,
                &value.data,
                &value.indices,
            ),
            DbValue::NestedTable(value) => self.write_nested_image(
                &value.db_object_type,
                &value.data,
                &[],
            ),
            DbValue::Varray(value) => self.write_nested_image(
                &value.db_object_type,
                &value.data,
                &[],
            ),
            _ => unreachable!("object values are checked when stored"),
        }
    }

    /// Creates a buffer for encoding database objects and collections.
    fn new() -> Self {
        Self { buf: WriteBuffer::new() }
    }

    /// Writes bytes with the length format used inside object images.
    fn write_bytes_with_length(&mut self, bytes: &[u8]) {
        self.write_length(bytes.len());
        self.buf.write_bytes(bytes);
    }

    /// Writes a short or extended object-image length.
    fn write_length(&mut self, length: usize) {
        if length <= TTC_OBJ_MAX_SHORT_LENGTH {
            self.buf.write_u8(length.try_into().unwrap());
        } else {
            self.buf.write_u8(constants::TTC_LONG_LENGTH_INDICATOR);
            self.buf.write_u32be(length.try_into().unwrap());
        }
    }

    /// Writes a nested image preceded by its length.
    fn write_nested_image(
        &mut self,
        db_object_type: &DbObjectType,
        values: &DbRow,
        indices: &[i32],
    ) -> Result<(), Error> {
        let mut child = Self::new();
        child.encode_image(db_object_type, values, indices)?;
        self.write_bytes_with_length(child.buf.get_buf());
        Ok(())
    }
}

struct DbObjectReadBuffer<'buf> {
    buf: ReadBuffer<'buf>,
}

impl<'buf> DbObjectReadBuffer<'buf> {
    /// Decodes object attributes or collection values and associative-array
    /// indices.
    fn decode_body(
        &mut self,
        db_object_type: &Arc<DbObjectType>,
        client_ref: &ClientRef,
    ) -> Result<DbValue, Error> {
        let mut values = Vec::new();
        if db_object_type.is_collection() {
            let mut indices = Vec::new();
            let metadata = db_object_type.element_metadata().unwrap();
            let _collection_flags = self.buf.read_u8()?;
            let num_elements = self.read_length()?;
            for _ in 0..num_elements {
                if db_object_type.is_associative_array() {
                    indices.push(self.buf.read_u32be()? as i32);
                }
                values.push(self.decode_value(
                    db_object_type,
                    metadata,
                    client_ref,
                )?);
            }
            if db_object_type.is_associative_array() {
                Ok(DbValue::AssociativeArray(AssociativeArray::new(
                    db_object_type,
                    DbRow::new(values),
                    indices,
                )))
            } else if db_object_type.is_nested_table() {
                Ok(DbValue::NestedTable(NestedTable::new(
                    db_object_type,
                    DbRow::new(values),
                )))
            } else {
                Ok(DbValue::Varray(Varray::new(
                    db_object_type,
                    DbRow::new(values),
                )))
            }
        } else {
            for metadata in db_object_type.attributes() {
                values.push(self.decode_value(
                    db_object_type,
                    metadata,
                    client_ref,
                )?);
            }
            let row = Row::new(
                db_object_type.shared_attributes(),
                DbRow::new(values),
            );
            Ok(DbValue::DbObject(DbObject::new(db_object_type, row)))
        }
    }

    /// Decodes a database object or collection image and returns a vector of
    /// database values and a vector of indices (for collections).
    fn decode_image(
        &mut self,
        db_object_type: &Arc<DbObjectType>,
        client_ref: &ClientRef,
    ) -> Result<DbValue, Error> {
        let flags = self.buf.read_u8()?;
        let _image_version = self.buf.read_u8()?;
        let _image_size = self.read_length()?;
        if flags & TTC_OBJ_IS_DEGENERATE != 0 {
            return Err(Error::not_implemented(
                "database object stored in a LOB",
            ));
        }
        if flags & TTC_OBJ_NO_PREFIX_SEG == 0 {
            let length = self.read_length()?;
            let _prefix_seg = self.buf.read_bytes(length)?;
        }
        self.decode_body(db_object_type, client_ref)
    }

    /// Decodes a single value from the image.
    fn decode_value(
        &mut self,
        db_object_type: &Arc<DbObjectType>,
        metadata: &Metadata,
        client_ref: &ClientRef,
    ) -> Result<Option<DbValue>, Error> {
        let marker = self.peek_u8()?;
        let typ = metadata.db_type();
        if let Some(child_db_object_type) = metadata.db_object_type() {
            let has_image = db_object_type.is_collection()
                || child_db_object_type.is_collection();
            if marker == TTC_OBJ_ATOMIC_NULL
                || (has_image
                    && marker == constants::TTC_NULL_LENGTH_INDICATOR)
            {
                self.buf.read_u8()?;
                return Ok(None);
            }
            if has_image {
                let child_bytes = self.read_bytes_with_length()?;
                let mut child_buf = DbObjectReadBuffer::new(&child_bytes);
                return Ok(Some(
                    child_buf
                        .decode_image(child_db_object_type, client_ref)?,
                ));
            } else {
                return Ok(Some(
                    self.decode_body(child_db_object_type, client_ref)?,
                ));
            }
        }
        if marker == 0 || marker == constants::TTC_NULL_LENGTH_INDICATOR {
            self.buf.read_u8()?;
            return Ok(None);
        }
        let bytes = self.read_bytes_with_length()?;
        validate_scalar_length(typ, bytes.len())?;
        let scalar = match typ {
            crate::DB_TYPE_CHAR
            | crate::DB_TYPE_VARCHAR
            | crate::DB_TYPE_NCHAR
            | crate::DB_TYPE_NVARCHAR => {
                let charset = metadata.charset_id();
                let value = match charset {
                    crate::constants::CHARSET_ID_UTF8 => {
                        bytes.into_string()?
                    }
                    crate::constants::CHARSET_ID_UTF16 => {
                        crate::utils::utf16be_bytes_to_string(&bytes)?
                    }
                    _ => {
                        return Err(Error::not_implemented(format!(
                            "object character set {charset}"
                        )));
                    }
                };
                DbValue::String(value)
            }
            crate::DB_TYPE_RAW => DbValue::Bytes(bytes.to_vec()),
            crate::DB_TYPE_NUMBER => {
                DbValue::Number(crate::OracleNumber::from_buf(&bytes))
            }
            crate::DB_TYPE_BINARY_INTEGER => {
                let value =
                    i32::from_be_bytes(bytes.to_vec().try_into().unwrap());
                DbValue::Number(value.to_string().parse()?)
            }
            crate::DB_TYPE_BINARY_FLOAT => {
                DbValue::BinaryFloat(f32::from_buf(&bytes))
            }
            crate::DB_TYPE_BINARY_DOUBLE => {
                DbValue::BinaryDouble(f64::from_buf(&bytes))
            }
            crate::DB_TYPE_BOOLEAN => DbValue::Boolean(bool::from_buf(&bytes)),
            crate::DB_TYPE_INTERVAL_DS => {
                DbValue::IntervalDS(crate::OracleIntervalDS::from_buf(&bytes))
            }
            crate::DB_TYPE_INTERVAL_YM => {
                DbValue::IntervalYM(crate::OracleIntervalYM::from_buf(&bytes))
            }
            value if value.is_date_type() => {
                if bytes.len() == 13 && bytes[11] & 0x80 != 0 {
                    return Err(Error::not_implemented(
                        "object timestamp with a time zone region",
                    ));
                }
                DbValue::Timestamp(crate::OracleTimestamp::from_buf(&bytes))
            }
            crate::DB_TYPE_CLOB
            | crate::DB_TYPE_NCLOB
            | crate::DB_TYPE_BLOB
            | crate::DB_TYPE_BFILE => DbValue::Lob(Lob::new(
                client_ref.clone(),
                typ,
                PendingLobData::from_locator(bytes.into_vec()),
            )),
            _ => return Err(Error::unsupported_db_type(typ)),
        };
        Ok(Some(scalar))
    }

    /// Creates a new buffer for reading database object and collections.
    fn new(data: &'buf [u8]) -> Self {
        Self { buf: ReadBuffer::new(data) }
    }

    /// Peeks at the next byte without advancing the reader.
    fn peek_u8(&mut self) -> Result<u8, Error> {
        let pos = self.buf.get_pos();
        let value = self.buf.read_u8()?;
        self.buf.set_pos(pos);
        Ok(value)
    }

    /// Reads bytes prefixed by an object-image length.
    fn read_bytes_with_length(&mut self) -> Result<WireBytes<'buf>, Error> {
        let length = self.read_length()?;
        self.buf.read_bytes(length)
    }

    /// Reads a short or extended object-image length.
    fn read_length(&mut self) -> Result<usize, Error> {
        let length = self.buf.read_u8()?;
        if length == crate::constants::TTC_LONG_LENGTH_INDICATOR {
            Ok(self.buf.read_u32be()? as usize)
        } else {
            Ok(length as usize)
        }
    }
}

/// Validates the encoded length of a scalar object value.
fn validate_scalar_length(
    typ: &'static crate::DbType,
    length: usize,
) -> Result<(), Error> {
    use crate::constants;

    let expected = match typ {
        crate::DB_TYPE_BINARY_FLOAT => {
            Some(constants::ORA_TYPE_SIZE_BINARY_FLOAT)
        }
        crate::DB_TYPE_BINARY_INTEGER => {
            Some(constants::ORA_TYPE_SIZE_BINARY_INTEGER)
        }
        crate::DB_TYPE_BOOLEAN => Some(constants::ORA_TYPE_SIZE_BOOLEAN),
        crate::DB_TYPE_BINARY_DOUBLE => {
            Some(constants::ORA_TYPE_SIZE_BINARY_DOUBLE)
        }
        crate::DB_TYPE_INTERVAL_DS => {
            Some(constants::ORA_TYPE_SIZE_INTERVAL_DS)
        }
        crate::DB_TYPE_INTERVAL_YM => {
            Some(constants::ORA_TYPE_SIZE_INTERVAL_YM)
        }
        _ => None,
    };
    let valid_date_length = matches!(
        length,
        constants::ORA_TYPE_SIZE_DATE
            | constants::ORA_TYPE_SIZE_TIMESTAMP
            | constants::ORA_TYPE_SIZE_TIMESTAMP_TZ
    );
    if expected.is_some_and(|size| length != size)
        || (typ == crate::DB_TYPE_NUMBER && length == 0)
        || (typ.is_date_type() && !valid_date_length)
    {
        return Err(Error::unexpected_result());
    }
    Ok(())
}
