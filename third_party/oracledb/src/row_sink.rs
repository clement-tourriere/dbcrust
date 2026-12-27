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
// row_sink.rs
//
// Defines the enumeration used for processing row data from the database.
//-----------------------------------------------------------------------------

use std::sync::Arc;

use crate::client::Client;
use crate::client::ClientRef;
use crate::db_object::DbObjectType;
use crate::db_object::DbObjectTypeIdentity;
use crate::db_value::DbValue;
use crate::db_value::PendingDbValue;
use crate::error::Error;
use crate::metadata::Metadata;
use crate::row::DbRow;
use crate::row::Row;
use crate::wire_value::WireValue;

/// Defines core data and functions for row sinks.
pub(crate) struct RowSinkCore {
    metadata: Option<Arc<Vec<Metadata>>>,
    row_data_buffer: Vec<WireValue<'static>>,
    pending_db_object_types: Vec<Arc<DbObjectType>>,
}

impl RowSinkCore {
    /// Returns the metadata about the columns being fetched.
    pub(crate) fn get_metadata(&self) -> &[Metadata] {
        self.metadata.as_deref().map_or(&[], Vec::as_slice)
    }

    /// Lookup a database object type by name and return it. If is not found in
    /// the cache, it is adding to the list of pending database object types
    /// which will be populated after the current request has completed.
    pub(crate) fn lookup_db_object_type(
        &mut self,
        client: &Client,
        identity: DbObjectTypeIdentity,
    ) -> Arc<DbObjectType> {
        let fqn = identity.fqn();
        if let Some(db_object_type) = client.lookup_db_object_type(&fqn) {
            db_object_type
        } else if let Some(db_object_type) =
            self.pending_db_object_types.iter().find(|typ| typ.fqn() == fqn)
        {
            Arc::clone(db_object_type)
        } else {
            let db_object_type = Arc::new(DbObjectType::new_pending(identity));
            self.pending_db_object_types.push(Arc::clone(&db_object_type));
            db_object_type
        }
    }

    /// Creates a new core row sink object.
    pub(crate) fn new() -> Self {
        Self {
            metadata: None,
            row_data_buffer: Vec::new(),
            pending_db_object_types: Vec::new(),
        }
    }

    /// Populate pending database object types.
    pub(crate) fn populate_pending_db_object_types(
        &mut self,
        client: &mut Client,
        client_ref: &ClientRef,
    ) -> Result<(), Error> {
        for db_object_type in self.pending_db_object_types.drain(..) {
            if db_object_type.is_fully_populated() {
                continue;
            }
            client.populate_db_object_type(client_ref, db_object_type)?;
        }
        Ok(())
    }

    /// Put the row data buffer back for later use. This uses a trick since
    /// Rust optimizes for collect() on an empty vector and simply changes the
    /// lifetime of the input (a zero-cost operation).
    pub(crate) fn put_row_data_buffer(
        &mut self,
        mut data: Vec<WireValue<'_>>,
    ) {
        data.clear();
        self.row_data_buffer =
            data.into_iter().map(|_| unreachable!()).collect();
    }

    /// Returns whether the row sink requires metadata yet.
    pub(crate) fn requires_metadata(&self) -> bool {
        self.metadata.is_none()
    }

    /// Sets the metadata for the columns being fetched.
    pub(crate) fn set_metadata(&mut self, metadata: &[Metadata]) {
        self.metadata = Some(Arc::new(metadata.to_vec()));
        self.row_data_buffer = Vec::with_capacity(metadata.len());
    }

    /// Take the row data buffer
    pub(crate) fn take_row_data_buffer(&mut self) -> Vec<WireValue<'static>> {
        std::mem::take(&mut self.row_data_buffer)
    }
}

/// Trait that allows general processing of row data.
pub(crate) trait RowSink {
    /// Performs any necessary cleanup.
    fn cleanup(&mut self, _client: &mut Client) {}

    /// Lookup a database object type by name and return it.
    fn lookup_db_object_type(
        &mut self,
        client: &Client,
        identity: DbObjectTypeIdentity,
    ) -> Arc<DbObjectType>;

    /// Populate pending database object types.
    fn populate_pending_db_object_types(
        &mut self,
        client: &mut Client,
        client_ref: &ClientRef,
    ) -> Result<(), Error>;

    /// Processes rows that are fetched from the database.
    fn process_row(
        &mut self,
        client: &Client,
        data: &mut Vec<WireValue<'_>>,
    ) -> Result<(), Error>;

    /// Put the row data buffer back for later use.
    fn put_row_data_buffer(&mut self, data: Vec<WireValue<'_>>);

    /// Returns whether the row sink requires metadata yet.
    fn requires_metadata(&self) -> bool;

    /// Called before any rows are fetched and sets the metadata for the
    /// columns being fetched.
    fn set_metadata(&mut self, metadata: &[Metadata]) -> Result<(), Error>;

    /// Take the row data buffer for use during deserialization.
    fn take_row_data_buffer(&mut self) -> Vec<WireValue<'static>>;

    /// Takes the rows from the sink.
    fn take_rows(
        &mut self,
        client_ref: &ClientRef,
        end_of_fetch: bool,
    ) -> Result<Vec<Row>, Error>;
}

/// Default row sink used for producing data in a format suitable for general
/// applications.
pub(crate) struct DefaultRowSink {
    core: RowSinkCore,
    rows: Vec<DbRow>,
    last_row: Option<DbRow>,
    pending_values: Vec<Option<PendingDbValue>>,
}

impl DefaultRowSink {
    /// Returns the metadata for the columns being fetched.
    pub(crate) fn get_metadata(&self) -> &[Metadata] {
        self.core.get_metadata()
    }

    /// Creates a new cursor row sink.
    pub(crate) fn new() -> Self {
        Self {
            core: RowSinkCore::new(),
            rows: Vec::new(),
            last_row: None,
            pending_values: Vec::new(),
        }
    }

    /// Takes the rows from the sink but keeps a copy of the last row fetched,
    /// but only if more rows need to be fetched.
    pub(crate) fn take_rows(
        &mut self,
        client_ref: &ClientRef,
        end_of_fetch: bool,
    ) -> Result<Vec<Row>, Error> {
        if end_of_fetch {
            self.last_row = None;
        } else {
            self.last_row = self.rows.last().cloned();
        }
        let metadata = self.core.metadata.as_ref().unwrap();
        if !self.pending_values.is_empty() {
            let pending_columns: Vec<(usize, &Metadata)> = metadata
                .iter()
                .enumerate()
                .filter(|(_, m)| m.requires_pending_processing())
                .collect();
            let mut pending_values = self.pending_values.drain(..);
            for row in self.rows.iter_mut() {
                for (column_index, column_metadata) in &pending_columns {
                    if let Some(Some(value)) = pending_values.next() {
                        row.finalize_column(
                            *column_index,
                            client_ref,
                            value,
                            column_metadata,
                        )?;
                    }
                }
            }
        }
        Ok(self.rows.drain(..).map(|r| Row::new(metadata, r)).collect())
    }
}

impl RowSink for DefaultRowSink {
    fn cleanup(&mut self, client: &mut Client) {
        for value in self.pending_values.drain(..).flatten() {
            value.cleanup(client);
        }
    }

    fn lookup_db_object_type(
        &mut self,
        client: &Client,
        identity: DbObjectTypeIdentity,
    ) -> Arc<DbObjectType> {
        self.core.lookup_db_object_type(client, identity)
    }

    fn populate_pending_db_object_types(
        &mut self,
        client: &mut Client,
        client_ref: &ClientRef,
    ) -> Result<(), Error> {
        self.core.populate_pending_db_object_types(client, client_ref)
    }

    fn process_row(
        &mut self,
        client: &Client,
        data: &mut Vec<WireValue<'_>>,
    ) -> Result<(), Error> {
        let mut row: Vec<Option<DbValue>> = Vec::with_capacity(data.len());
        let all_metadata = self.core.metadata.as_ref().unwrap();
        for (column_num, (column_data, metadata)) in
            data.drain(..).zip(all_metadata.iter()).enumerate()
        {
            if metadata.requires_pending_processing() {
                if let WireValue::Pending(pending) = column_data {
                    self.pending_values.push(Some(*pending));
                } else {
                    self.pending_values.push(None);
                }
                row.push(None);
            } else if column_data.is_null() {
                row.push(None)
            } else if column_data.is_duplicated() {
                let last_row =
                    self.rows.last().or(self.last_row.as_ref()).unwrap();
                row.push(last_row.clone_column(column_num));
            } else {
                row.push(Some(DbValue::from_wire_value(
                    column_data,
                    client,
                    metadata,
                )?));
            }
        }
        self.rows.push(DbRow::new(row));
        Ok(())
    }

    fn put_row_data_buffer(&mut self, data: Vec<WireValue<'_>>) {
        self.core.put_row_data_buffer(data);
    }

    fn requires_metadata(&self) -> bool {
        self.core.requires_metadata()
    }

    fn set_metadata(&mut self, metadata: &[Metadata]) -> Result<(), Error> {
        self.core.set_metadata(metadata);
        Ok(())
    }

    fn take_row_data_buffer(&mut self) -> Vec<WireValue<'static>> {
        self.core.take_row_data_buffer()
    }

    fn take_rows(
        &mut self,
        client_ref: &ClientRef,
        end_of_fetch: bool,
    ) -> Result<Vec<Row>, Error> {
        self.take_rows(client_ref, end_of_fetch)
    }
}

/// Row sink that doesn't actually do anything. This is required for messages
/// that don't actually produce rows. This could be avoided by using dyn
/// dispatch, but doing so would also diminish performance of the key data
/// processing functions.
pub(crate) struct NoOpRowSink;

impl RowSink for NoOpRowSink {
    fn lookup_db_object_type(
        &mut self,
        _client: &Client,
        _identity: DbObjectTypeIdentity,
    ) -> Arc<DbObjectType> {
        unreachable!("only happens during executes");
    }

    fn populate_pending_db_object_types(
        &mut self,
        _client: &mut Client,
        _client_ref: &ClientRef,
    ) -> Result<(), Error> {
        unreachable!("only happens during executes");
    }

    fn process_row(
        &mut self,
        _client: &Client,
        _data: &mut Vec<WireValue<'_>>,
    ) -> Result<(), Error> {
        Ok(())
    }

    fn put_row_data_buffer(&mut self, _data: Vec<WireValue<'_>>) {}

    fn requires_metadata(&self) -> bool {
        false
    }

    fn set_metadata(&mut self, _metadata: &[Metadata]) -> Result<(), Error> {
        Ok(())
    }

    fn take_row_data_buffer(&mut self) -> Vec<WireValue<'static>> {
        Vec::new()
    }

    fn take_rows(
        &mut self,
        _client_ref: &ClientRef,
        _end_of_fetch: bool,
    ) -> Result<Vec<Row>, Error> {
        unreachable!("only happens during executes");
    }
}
