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
// row.rs
//
// Defines the structure containing row data.
//-----------------------------------------------------------------------------

use std::fmt;
use std::sync::Arc;

use crate::client::ClientRef;
use crate::column_index::ColumnIndex;
use crate::db_value::DbValue;
use crate::db_value::FromDbValue;
use crate::db_value::PendingDbValue;
use crate::error::Error;
use crate::metadata::Metadata;

#[derive(Debug)]
pub struct DbRow {
    column_values: Vec<Option<DbValue>>,
}

impl DbRow {
    /// Clones a column in the row. Objects, collections, cursors and LOBs
    /// become null in the cloned row because they may not be cloned.
    fn clone_value(value: &Option<DbValue>) -> Option<DbValue> {
        match value {
            Some(DbValue::Array(v)) => Some(DbValue::Array(v.clone())),
            Some(DbValue::BinaryDouble(v)) => Some(DbValue::BinaryDouble(*v)),
            Some(DbValue::BinaryFloat(v)) => Some(DbValue::BinaryFloat(*v)),
            Some(DbValue::Boolean(v)) => Some(DbValue::Boolean(*v)),
            Some(DbValue::Bytes(v)) => Some(DbValue::Bytes(v.clone())),
            Some(DbValue::IntervalDS(v)) => Some(DbValue::IntervalDS(*v)),
            Some(DbValue::IntervalYM(v)) => Some(DbValue::IntervalYM(*v)),
            Some(DbValue::Json(v)) => Some(DbValue::Json(v.clone())),
            Some(DbValue::Number(v)) => Some(DbValue::Number(*v)),
            Some(DbValue::Rowid(v)) => Some(DbValue::Rowid(v.clone())),
            Some(DbValue::String(v)) => Some(DbValue::String(v.clone())),
            Some(DbValue::Timestamp(v)) => Some(DbValue::Timestamp(*v)),
            Some(DbValue::Vector(v)) => Some(DbValue::Vector(v.clone())),
            _ => None,
        }
    }

    /// Returns the element at the given index, or an error. The value is
    /// removed from the row and a null is substituted.
    fn take(&mut self, index: usize) -> Result<Option<DbValue>, Error> {
        let column_value = self
            .column_values
            .get_mut(index)
            .ok_or_else(|| Error::invalid_column_index(index))?;
        Ok(column_value.take())
    }

    /// Clones the value at the specified index.
    pub(crate) fn clone_column(&self, index: usize) -> Option<DbValue> {
        Self::clone_value(&self.column_values[index])
    }

    /// Finalizes the value at the specified index by transforming a pending
    /// database value into the actual database value presented to callers.
    pub(crate) fn finalize_column(
        &mut self,
        index: usize,
        client_ref: &ClientRef,
        value: PendingDbValue,
        metadata: &Metadata,
    ) -> Result<(), Error> {
        self.column_values[index] =
            Some(value.try_into_db_value(client_ref, metadata)?);
        Ok(())
    }

    /// Returns the element at the given index, or an error.
    pub(crate) fn get(&self, index: usize) -> Result<&Option<DbValue>, Error> {
        self.column_values
            .get(index)
            .ok_or_else(|| Error::invalid_column_index(index))
    }

    /// Inserts a value at a position, shifting subsequent values.
    pub(crate) fn insert(&mut self, index: usize, value: Option<DbValue>) {
        self.column_values.insert(index, value);
    }

    /// Iterates over the stored values in column order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &Option<DbValue>> {
        self.column_values.iter()
    }

    /// Returns the number of values in the row.
    pub(crate) fn len(&self) -> usize {
        self.column_values.len()
    }

    /// Creates a new database value row from a set of column values
    pub(crate) fn new(column_values: Vec<Option<DbValue>>) -> Self {
        Self { column_values }
    }

    /// Appends a value, or NULL, to the end of the row.
    pub(crate) fn push(&mut self, value: Option<DbValue>) {
        self.column_values.push(value);
    }

    /// Removes the value at an existing position.
    pub(crate) fn remove(&mut self, index: usize) {
        self.column_values.remove(index);
    }

    /// Sets the value at the given index.
    pub(crate) fn set(
        &mut self,
        index: usize,
        value: Option<DbValue>,
    ) -> Result<(), Error> {
        let column_value = self
            .column_values
            .get_mut(index)
            .ok_or_else(|| Error::invalid_column_index(index))?;
        *column_value = value;
        Ok(())
    }

    /// Tranforms all the elements in the row into the requested type using
    /// owned values.
    pub(crate) fn transform_owned<'a, T>(self) -> Result<Vec<T>, Error>
    where
        T: FromDbValue<'a>,
    {
        let mut array = Vec::<T>::with_capacity(self.column_values.len());
        for value in self.column_values {
            array.push(<T>::from_db_value(ColumnData::Owned(value))?);
        }
        Ok(array)
    }

    /// Tranforms all the elements in the row into the requested type using
    /// references.
    pub(crate) fn transform_ref<'a, T>(&'a self) -> Result<Vec<T>, Error>
    where
        T: FromDbValue<'a>,
    {
        let mut array = Vec::<T>::with_capacity(self.column_values.len());
        for value in &self.column_values {
            array.push(<T>::from_db_value(ColumnData::Borrowed(value))?);
        }
        Ok(array)
    }
}

impl Clone for DbRow {
    fn clone(&self) -> Self {
        DbRow::new(self.column_values.iter().map(Self::clone_value).collect())
    }
}

pub enum ColumnData<'a> {
    Borrowed(&'a Option<DbValue>),
    Owned(Option<DbValue>),
}

pub struct Row {
    column_info: Arc<Vec<Metadata>>,
    column_values: DbRow,
}

impl Row {
    /// Creates a new row from the set of column values.
    pub(crate) fn new(
        column_info: &Arc<Vec<Metadata>>,
        column_values: DbRow,
    ) -> Self {
        Self { column_info: Arc::clone(column_info), column_values }
    }

    /// Creates a new empty row with no column values or data.
    pub(crate) fn new_empty() -> Self {
        Self {
            column_info: Arc::new(vec![]),
            column_values: DbRow::new(vec![]),
        }
    }

    /// Sets the value at the given index.
    pub(crate) fn set(
        &mut self,
        index: usize,
        value: Option<DbValue>,
    ) -> Result<(), Error> {
        self.column_values.set(index, value)
    }

    /// Returns the stored values in column order.
    pub(crate) fn values(&self) -> &DbRow {
        &self.column_values
    }

    /// Returns column information for the row.
    pub fn columns(&self) -> &[Metadata] {
        &self.column_info
    }

    /// Returns the value at the given column index, converted to the requested
    /// type. If a reference type is supplied, a reference is provided to the
    /// internal data, if possible. If an owned type is supplied, a copy of
    /// the internal data is made.
    pub fn get<'a, T>(
        &'a self,
        col_index: impl ColumnIndex,
    ) -> Result<T, Error>
    where
        T: FromDbValue<'a>,
    {
        let index = col_index.resolve(&self.column_info)?;
        let value_opt = self.column_values.get(index)?;
        <T>::from_db_value(ColumnData::Borrowed(value_opt))
    }

    /// Returns the array at the given column index as a vector.
    pub fn get_array<'a, T>(
        &'a self,
        col_index: impl ColumnIndex,
    ) -> Result<Vec<T>, Error>
    where
        T: FromDbValue<'a>,
    {
        let index = col_index.resolve(&self.column_info)?;
        let value_opt = self.column_values.get(index)?;
        <T>::from_db_value_array(ColumnData::Borrowed(value_opt))
    }

    /// Returns the value at the given column index, converted to the requested
    /// type. Ownership of the data that was stored in the row at the given
    /// column index is transferred to the caller. If this is attempted with a
    /// reference type, an error will take place.
    pub fn take<'a, T>(
        &'a mut self,
        col_index: impl ColumnIndex,
    ) -> Result<T, Error>
    where
        T: FromDbValue<'a>,
    {
        let index = col_index.resolve(&self.column_info)?;
        let value_opt = self.column_values.take(index)?;
        <T>::from_db_value(ColumnData::Owned(value_opt))
    }

    /// Returns the array at the given column index as a vector.
    pub fn take_array<'a, T>(
        &'a mut self,
        col_index: impl ColumnIndex,
    ) -> Result<Vec<T>, Error>
    where
        T: FromDbValue<'a>,
    {
        let index = col_index.resolve(&self.column_info)?;
        let value_opt = self.column_values.take(index)?;
        <T>::from_db_value_array(ColumnData::Owned(value_opt))
    }

    /// Transpose the row where each column is an array of values into a vector
    /// of rows. The original row is no longer usable after this process is
    /// complete.
    pub(crate) fn transpose_arrays(self) -> Vec<Self> {
        // extract the column values from the DbValue::Array enum
        let mut columns_iter = self
            .column_values
            .column_values
            .into_iter()
            .map(|val| match val {
                Some(DbValue::Array(array)) => array.column_values,
                _ => unreachable!("returned data is always found in arrays"),
            });

        // create row accumulators based on the first column
        let first_column = match columns_iter.next() {
            Some(col) => col,
            None => return Vec::new(),
        };
        let mut row_accumulators: Vec<Vec<Option<DbValue>>> =
            first_column.into_iter().map(|v| vec![v]).collect();
        for next_column in columns_iter {
            row_accumulators = row_accumulators
                .into_iter()
                .zip(next_column)
                .map(|(mut current_row, next_val)| {
                    current_row.push(next_val);
                    current_row
                })
                .collect();
        }

        // transform the accumulated values into DbRows
        row_accumulators
            .into_iter()
            .map(|v| Self::new(&self.column_info, DbRow::new(v)))
            .collect()
    }
}

// helper struct used strictly for clean debug formatting
struct DebugColumn<'a> {
    metadata: &'a Metadata,
    value: &'a Option<DbValue>,
}

impl<'a> fmt::Debug for DebugColumn<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "type: {}, val: {:?}", self.metadata.data_type(), self.value)
    }
}

impl fmt::Debug for Row {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("Row");
        for (metadata, value) in self
            .column_info
            .iter()
            .zip(self.column_values.column_values.iter())
        {
            s.field(metadata.name(), &DebugColumn { metadata, value });
        }
        s.finish()
    }
}
