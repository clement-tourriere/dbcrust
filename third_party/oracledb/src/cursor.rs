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
// cursor.rs
//
// Defines the structure representing cursors.
//-----------------------------------------------------------------------------

use std::collections::VecDeque;
use std::fmt;

use crate::bind_params::BindParameters;
use crate::client::Client;
use crate::error::Error;
use crate::metadata::Metadata;
use crate::response::Response;
use crate::row::Row;
use crate::row_sink::DefaultRowSink;
use crate::row_sink::RowSink;
use crate::statement::Statement;

/// Represents a set of rows retrieved from the database by calling
/// [Connection::query()](`crate::Connection::query`) or
/// [Connection::query_named()](`crate::Connection::query_named`). This struct
/// implements the Iterator trait.
pub struct Cursor {
    statement: Statement,
    row_sink: DefaultRowSink,
    rows: VecDeque<Row>,
    end_of_fetch: bool,
}

impl Cursor {
    /// Fetches more rows from the database. If a row processor was not set
    /// previously, that implies this is a REF cursor and must first be
    /// executed. That initial execute may or may not produce rows.
    fn get_more_rows(&mut self) -> Result<(), Error> {
        let response = self.statement.fetch(&mut self.row_sink)?;
        self.set_from_response(response)
    }

    /// Sets the state of the cursor from the database response.
    fn set_from_response(&mut self, response: Response) -> Result<(), Error> {
        self.end_of_fetch = response.is_end_of_fetch();
        self.rows = self
            .row_sink
            .take_rows(self.statement.client_ref(), self.end_of_fetch)?
            .into();
        Ok(())
    }

    /// Executes the statement associated with the cursor and processes the
    /// rows returned in the prefetch.
    pub(crate) fn execute(
        &mut self,
        params: BindParameters,
    ) -> Result<(), Error> {
        let response = self.statement.get_execute_response(
            params,
            &mut self.row_sink,
            false,
        )?;
        self.set_from_response(response)
    }

    /// Fetches all rows from the cursor and returns them. This is only used
    /// internally.
    pub(crate) fn fetch_all_rows(
        &mut self,
        client: &mut Client,
    ) -> Result<Vec<Row>, Error> {
        self.statement.fetch_all_rows(client, &mut self.row_sink)
    }

    /// Creates a new cursor.
    pub(crate) fn new(statement: Statement) -> Result<Self, Error> {
        let mut row_sink = DefaultRowSink::new();
        if statement.sql().is_empty() {
            row_sink.set_metadata(statement.out_metadata())?;
        }
        Ok(Self {
            statement,
            row_sink,
            rows: VecDeque::new(),
            end_of_fetch: false,
        })
    }

    /// Returns the metadata of the columns associated with the cursor.
    pub fn columns(&self) -> &[Metadata] {
        self.row_sink.get_metadata()
    }

    /// Returns the sql associated with the cursor.
    pub fn sql(&self) -> &str {
        self.statement.sql()
    }
}

impl Iterator for Cursor {
    type Item = Result<Row, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rows.is_empty()
            && !self.end_of_fetch
            && let Err(e) = self.get_more_rows()
        {
            Some(Err(e))
        } else {
            self.rows.pop_front().map(Ok)
        }
    }
}

impl fmt::Debug for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Cursor")
            .field("statement", &self.statement)
            .field("cached_rows", &self.rows.len())
            .field("end_of_fetch", &self.end_of_fetch)
            .finish()
    }
}
