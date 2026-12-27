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
// bind_params.rs
//
// Defines the structure representing bind parameters.
//-----------------------------------------------------------------------------

use std::collections::HashMap;
use std::collections::HashSet;

#[cfg(feature = "arrow")]
use crate::arrow;

use crate::ToDbValue;
use crate::error::Error;
use crate::statement::BindInfo;
use crate::write_buffer::WriteBuffer;

/// Values passed as bind parameters to the database.
pub enum BindParameters<'a> {
    /// A 2D slice of objects that implement the ToDbValue trait.
    Slice(&'a [&'a [&'a dyn ToDbValue]]),
    /// A slice of objects that implement the ToDbValue trait.
    SingleRow(&'a [&'a dyn ToDbValue]),
    /// A named slice of objects that implement the ToDbValue trait.
    SingleRowNamed(&'a [(&'a str, &'a dyn ToDbValue)]),
    /// An Arrow RecordBatch containing column arrays.
    #[cfg(feature = "arrow")]
    Arrow(arrow_array::RecordBatch),
}

impl<'a> Default for BindParameters<'a> {
    fn default() -> Self {
        Self::SingleRow(&[])
    }
}

impl<'a> From<&'a [&'a [&'a dyn ToDbValue]]> for BindParameters<'a> {
    fn from(params: &'a [&'a [&'a dyn ToDbValue]]) -> Self {
        Self::Slice(params)
    }
}

impl<'a> From<&'a [&'a dyn ToDbValue]> for BindParameters<'a> {
    fn from(params: &'a [&'a dyn ToDbValue]) -> Self {
        Self::SingleRow(params)
    }
}

impl<'a> From<&'a [(&'a str, &'a dyn ToDbValue)]> for BindParameters<'a> {
    fn from(params: &'a [(&'a str, &'a dyn ToDbValue)]) -> Self {
        Self::SingleRowNamed(params)
    }
}

#[cfg(feature = "arrow")]
impl<'a> From<arrow_array::RecordBatch> for BindParameters<'a> {
    fn from(batch: arrow_array::RecordBatch) -> Self {
        Self::Arrow(batch)
    }
}

impl BindParameters<'_> {
    /// Returns the number of rows of data the bind parameters contain.
    pub(crate) fn num_rows(&self) -> usize {
        match self {
            Self::Slice(params) => params.len(),
            Self::SingleRow(_) | Self::SingleRowNamed(_) => 1,
            #[cfg(feature = "arrow")]
            Self::Arrow(batch) => batch.num_rows(),
        }
    }

    /// Returns a slice of the bind parameters at the given offset and for the
    /// specified length.
    pub(crate) fn slice(&self, offset: usize, length: usize) -> Self {
        match self {
            Self::Slice(params) => {
                Self::Slice(&params[offset..offset + length])
            }
            Self::SingleRow(params) => {
                assert!(offset == 0 && length == 1);
                Self::SingleRow(params)
            }
            Self::SingleRowNamed(params) => {
                assert!(offset == 0 && length == 1);
                Self::SingleRowNamed(params)
            }
            #[cfg(feature = "arrow")]
            Self::Arrow(batch) => Self::Arrow(batch.slice(offset, length)),
        }
    }

    /// Validates the bind parameters and updates the metadata associated with
    /// the bind variables for the statement.
    pub(crate) fn validate(
        &self,
        binds: &mut [BindInfo],
        bind_names: &HashSet<String>,
        binds_changed: &mut bool,
    ) -> Result<(), Error> {
        match self {
            Self::Slice(params) => {
                let mut replace = true;
                for row in *params {
                    validate_positional_binds(
                        binds,
                        row,
                        replace,
                        binds_changed,
                    )?;
                    replace = false;
                }
            }
            Self::SingleRow(params) => {
                validate_positional_binds(binds, params, true, binds_changed)?;
            }
            Self::SingleRowNamed(params) => {
                validate_named_binds(
                    binds,
                    bind_names,
                    params,
                    binds_changed,
                )?;
            }
            #[cfg(feature = "arrow")]
            Self::Arrow(batch) => {
                if batch.num_columns() != binds.len() {
                    return Err(Error::wrong_num_positional_binds(
                        binds.len(),
                        batch.num_columns(),
                    ));
                }
                for (param_index, (column, bind_info)) in
                    batch.columns().iter().zip(binds.iter_mut()).enumerate()
                {
                    let db_type = arrow::column_db_type(column)?;
                    let max_size = arrow::column_max_size(column);
                    bind_info.set_metadata(
                        db_type,
                        max_size,
                        None,
                        param_index,
                        binds_changed,
                    );
                }
            }
        }
        Ok(())
    }

    /// Writes the value at the given row and column index to the buffer.
    pub(crate) fn write_to_buf(
        &self,
        row_index: usize,
        column_index: usize,
        bind_info: &BindInfo,
        buf: &mut WriteBuffer,
    ) -> Result<(), Error> {
        let metadata = bind_info.metadata.as_ref().unwrap();
        match self {
            Self::Slice(params) => params[row_index][column_index].to_buf(
                buf,
                metadata.db_type(),
                true,
            ),
            Self::SingleRow(params) => {
                params[column_index].to_buf(buf, metadata.db_type(), true)
            }
            Self::SingleRowNamed(params) => {
                params[column_index].1.to_buf(buf, metadata.db_type(), true)
            }
            #[cfg(feature = "arrow")]
            Self::Arrow(batch) => {
                let column = batch.column(column_index);
                arrow::write_to_buf(column, row_index, metadata, buf)
            }
        }
    }
}

/// Validates named binds.
fn validate_named_binds(
    binds: &mut [BindInfo],
    bind_names: &HashSet<String>,
    params: &[(&str, &dyn ToDbValue)],
    binds_changed: &mut bool,
) -> Result<(), Error> {
    // first, build a hash map containing the binds and their indices since
    // the order in which they are supplied may differ from the order in
    // which they are supplied in the statement; in addition, PL/SQL
    // statements only allow one bind per name whereas SQL statements allow
    // multiple binds per name and the bind must be repeated when being
    // sent to the server
    let mut bind_map: HashMap<String, usize> = HashMap::new();
    for (param_index, (name, _)) in params.iter().enumerate() {
        let normalized_name = if name.starts_with('"')
            && name.ends_with('"')
            && name.len() > 2
        {
            name[1..name.len() - 1].to_string()
        } else {
            name.to_uppercase()
        };
        bind_map.insert(normalized_name, param_index);
    }

    // second, check that the number of binds matches, and if not, raise an
    // exception
    if bind_map.len() != bind_names.len() {
        for name in bind_map.keys() {
            if !bind_names.contains(name) {
                return Err(Error::invalid_bind_name(name));
            }
        }
    }

    // finally, scan the binds and ensure that a named bind has been
    // supplied for each of them
    for bind_info in binds.iter_mut() {
        let param_index = bind_map
            .get(&bind_info.name)
            .ok_or_else(|| Error::missing_bind_value(&bind_info.name))?;
        bind_info.check_and_set_metadata(
            true,
            params[*param_index].1,
            *param_index,
            binds_changed,
        )?;
    }
    Ok(())
}

/// Validates positional binds for a single row.
fn validate_positional_binds(
    binds: &mut [BindInfo],
    params: &[&dyn ToDbValue],
    replace: bool,
    binds_changed: &mut bool,
) -> Result<(), Error> {
    if params.len() != binds.len() {
        Err(Error::wrong_num_positional_binds(binds.len(), params.len()))
    } else {
        for (param_index, (value, bind_info)) in
            params.iter().zip(binds.iter_mut()).enumerate()
        {
            bind_info.check_and_set_metadata(
                replace,
                *value,
                param_index,
                binds_changed,
            )?;
        }
        Ok(())
    }
}
