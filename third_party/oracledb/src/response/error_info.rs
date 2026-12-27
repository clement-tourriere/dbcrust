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
// error_info.rs
//
// Defines the structure representing error information returned by the server.
//-----------------------------------------------------------------------------

use crate::client::Client;
use crate::constants;
use crate::error::Error;
use crate::read_buffer::ReadBuffer;
use crate::response::Response;
use crate::rowid::Rowid;

pub(crate) struct ErrorInfo {
    db_error: Option<DbError>,
    cursor_id: u16,
    flags: u8,
    rowcount: u64,
}

impl ErrorInfo {
    /// Deserializes the error information from the database response.
    pub fn deserialize(
        resp: &mut Response,
        buf: &mut ReadBuffer,
        client: &Client,
    ) -> Result<ErrorInfo, Error> {
        resp.deserialize_status(buf)?;
        let _current_row_num = buf.read_ub4()?;
        let _error_num_short = buf.read_ub2()?;
        let _array_elem_error_1 = buf.read_ub2()?;
        let _array_elem_error_2 = buf.read_ub2()?;
        let cursor_id = buf.read_ub2()?;
        let error_pos = buf.read_ub2()?;
        let _old_sql_type = buf.read_u8()?;
        let _fatal = buf.read_u8()?;
        let _flags_1 = buf.read_u8()?;
        let _user_cursor_options = buf.read_u8()?;
        let _upi_parameter = buf.read_u8()?;
        let flags = buf.read_u8()?;
        let _rowid = Rowid::deserialize(buf)?;
        let _os_error = buf.read_ub4()?;
        let _statement_num = buf.read_u8()?;
        let _call_num = buf.read_u8()?;
        let _padding = buf.read_ub2()?;
        let _success_iters = buf.read_ub4()?;
        if buf.read_ub4()? > 0 {
            let _logical_rowid = buf.read_bytes_with_length()?;
        }
        if buf.read_ub2()? > 0 {
            // batch errors
            todo!();
        }
        if buf.read_ub4()? > 0 {
            // batch error offsets
            todo!();
        }
        if buf.read_ub2()? > 0 {
            // batch error messages
            todo!();
        }
        let error_num = buf.read_ub4()?;
        let rowcount = buf.read_ub8()?;
        if client.supports_ttc_field_version(constants::TTC_FIELD_VERSION_20_1)
        {
            let _sql_type = buf.read_ub4()?;
            let _server_checksum = buf.read_ub4()?;
        }
        let db_error = if error_num == 0 {
            None
        } else {
            let message = buf.read_bytes_with_length()?.into_string()?;
            Some(DbError {
                code: error_num as usize,
                offset: error_pos as usize,
                message: message.trim_end().to_string(),
            })
        };

        Ok(ErrorInfo { cursor_id, flags, rowcount, db_error })
    }

    /// Returns the cursor id.
    pub(crate) fn cursor_id(&self) -> u16 {
        self.cursor_id
    }

    /// Returns whether or not a compilation warning was returned.
    pub(crate) fn is_compilation_warning(&self) -> bool {
        self.flags & 0x20 != 0
    }

    /// Returns the row count.
    pub(crate) fn rowcount(&self) -> u64 {
        self.rowcount
    }

    /// Takes the error message from the response and returns it.
    pub(crate) fn take_db_error(&mut self) -> Option<DbError> {
        self.db_error.take()
    }

    /// Transfers information from another error info structure that was
    /// received earlier. This is intended for us when a batch of statements is
    /// being executed and a single response is being returned.
    pub(crate) fn transfer_into(&mut self, other_info: &mut ErrorInfo) {
        self.rowcount += other_info.rowcount;
    }
}

/// Represents errors returned by the database.
#[derive(Clone, PartialEq)]
pub struct DbError {
    code: usize,
    offset: usize,
    message: String,
}

impl std::fmt::Debug for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let mut s = f.debug_struct("DbDerror");
        s.field("code", &self.code);
        s.field("offset", &self.offset);
        s.field("message", &self.message);
        if let Some(help_url) = self.help_url() {
            s.field("help_url", &help_url);
        }
        s.finish()
    }
}

impl std::fmt::Display for DbError {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(help_url) = self.help_url() {
            write!(fmt, "{}\nHelp: {}", self.message, help_url)
        } else {
            write!(fmt, "{}", self.message)
        }
    }
}

impl DbError {
    /// Returns whether the database error returned results in a dead
    /// connection. This allows the driver to return a dead connection error
    /// consistently.
    pub(crate) fn is_dead_connection(&self) -> bool {
        matches!(
            self.code,
            constants::DB_ERR_NUM_EXCEEDED_IDLE_TIME
                | constants::DB_ERR_NUM_SESSION_KILLED
                | constants::DB_ERR_NUM_SESSION_TERMINATED
        )
    }

    /// Returns whether or not a database error should result in the statement
    /// that executed it being closed (and therefore reparsed when another
    /// attempt to execute it takes place). Data integrity errors are known to
    /// be acceptable. All other errors will result in the cursor being closed.
    pub(crate) fn should_close_cursor(&self) -> bool {
        !matches!(
            self.code,
            constants::DB_ERR_NUM_CANNOT_INSERT_NULL
                | constants::DB_ERR_NUM_CHECK_CONSTRAINT_VIOLATED
                | constants::DB_ERR_NUM_CHILD_RECORD_FOUND
                | constants::DB_ERR_NUM_DBOBJECT_CONSTRAINT_VIOLATED
                | constants::DB_ERR_NUM_JSON_SERIALIZER_ERROR
                | constants::DB_ERR_NUM_PARENT_KEY_NOT_FOUND
                | constants::DB_ERR_NUM_VALUE_LARGER_THAN_PRECISION
                | constants::DB_ERR_NUM_UNIQUE_CONSTRAINT_VIOLATED
        )
    }

    /// Returns the error code associated with the database error.
    pub fn code(&self) -> usize {
        self.code
    }

    /// Returns the help URL for the database error, if one is available.
    pub fn help_url(&self) -> Option<String> {
        if self.code < 20_000 || self.code >= 21_000 {
            Some(format!(
                "https://docs.oracle.com/error-help/db/ora-{:05}",
                self.code
            ))
        } else {
            None
        }
    }

    /// Returns the error message associated with the database error.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the offset associated with the database error.
    pub fn offset(&self) -> usize {
        self.offset
    }
}
