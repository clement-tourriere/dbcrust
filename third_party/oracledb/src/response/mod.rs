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
// response.rs
//
// Defines the structures used for handling the response to a request sent by
// the client to the server.
//-----------------------------------------------------------------------------

mod error_info;
mod session_info;

use crate::client::Client;
use crate::constants;
use crate::db_value::PendingDbValue;
use crate::error::Error;
use crate::packet::Packet;
use crate::read_buffer::ReadBuffer;
use crate::row::DbRow;
use crate::row_sink::RowSink;
use crate::statement::CachedStatement;
use crate::wire_value::WireValue;

pub use error_info::DbError;
use error_info::ErrorInfo;
use session_info::SessionInfo;

pub(crate) struct Response {
    packet_type: u8,
    packet_flags: u8,
    packet_lengths: Vec<usize>,
    saved_buf_pos: usize,
    error_info: Option<ErrorInfo>,
    edition: Option<String>,
    current_schema: Option<String>,
    warning: Option<String>,
    rows: Option<Vec<DbRow>>,
    pending_values: Vec<Option<PendingDbValue>>,
    bit_vector: Option<Vec<u8>>,
    num_columns: usize,
    call_status: u32,
    end_of_fetch: bool,
    flush_out_binds: bool,
    session_info: Option<SessionInfo>,
}

impl Response {
    /// Takes database error information associated with the response and
    /// transfers ownership of it to the caller.
    fn take_db_error(&mut self) -> Option<DbError> {
        self.error_info.as_mut().and_then(|i| i.take_db_error())
    }

    /// Adds a packet to the response. The packet lengths are retained solely
    /// for determining the location of a deserialization failure.
    pub(crate) fn add_packet(&mut self, packet: &Packet) {
        if self.packet_lengths.is_empty() {
            self.packet_type = packet.packet_type();
            self.packet_flags = packet.packet_flags();
        }
        self.packet_lengths.push(packet.data().len());
    }

    /// Returns the call status of the response.
    pub(crate) fn call_status(&self) -> u32 {
        self.call_status
    }

    /// Checks to see if any error has taken place and, if so, returns it.
    pub(crate) fn check_for_error(
        &mut self,
        client: &mut Client,
    ) -> Result<(), Error> {
        self.take_db_error()
            .map_or(Ok(()), |e| Err(client.check_for_dead_connection(e)))
    }

    /// Checks to see if any error has taken place after executing a statement
    /// or fetching rows from a cursor, and if so, returns it. The error "no
    /// data found" when found for a query is ignored and the end of fetch
    /// marker is set instead.
    pub(crate) fn check_for_statement_error(
        &mut self,
        client: &mut Client,
        statement: &mut CachedStatement,
    ) -> Result<(), Error> {
        if let Some(db_error) = self.take_db_error() {
            if statement.is_query()
                && db_error.code() == constants::DB_ERR_NUM_NO_DATA_FOUND
            {
                self.end_of_fetch = true;
                Ok(())
            } else {
                if db_error.should_close_cursor() {
                    client.close_cursor(statement);
                }
                Err(client.check_for_dead_connection(db_error))
            }
        } else {
            Ok(())
        }
    }

    /// Returns the current location in the response.
    pub(crate) fn current_location(
        &self,
        buf: &ReadBuffer,
    ) -> ResponseLocation {
        let mut packet_num = 0;
        let mut offset = buf.get_pos();
        for packet_length in &self.packet_lengths {
            packet_num += 1;
            if offset <= *packet_length {
                offset += Packet::header_size(self.packet_type);
                break;
            }
            offset -= *packet_length;
        }
        ResponseLocation { packet_num, offset }
    }

    pub(crate) fn deserialize_bit_vector(
        &mut self,
        buf: &mut ReadBuffer,
    ) -> Result<(), Error> {
        let num_columns = buf.read_ub2()? as usize;
        if self.num_columns == 0 {
            self.num_columns = num_columns;
        }
        let mut num_bytes = self.num_columns / 8;
        if !self.num_columns.is_multiple_of(8) {
            num_bytes += 1;
        }
        self.bit_vector = Some(buf.read_bytes(num_bytes)?.into_vec());
        Ok(())
    }

    pub(crate) fn deserialize_row_data(
        &mut self,
        buf: &mut ReadBuffer,
        client: &Client,
        statement: &CachedStatement,
        row_sink: &mut impl RowSink,
        in_fetch: bool,
    ) -> Result<(), Error> {
        let mut row_values = row_sink.take_row_data_buffer();
        for (i, metadata) in statement.out_metadata().iter().enumerate() {
            let value = if in_fetch && metadata.is_null_by_describe() {
                WireValue::Null
            } else if self.is_duplicate_data(i) {
                WireValue::Duplicated
            } else if metadata.is_array() {
                WireValue::array_from_response(
                    buf,
                    client,
                    metadata.db_type(),
                    statement.options(),
                    row_sink,
                    in_fetch,
                )?
            } else {
                WireValue::scalar_from_response(
                    buf,
                    client,
                    metadata.db_type(),
                    statement.options(),
                    row_sink,
                    in_fetch,
                )?
            };
            row_values.push(value);
        }
        row_sink.process_row(client, &mut row_values)?;
        row_sink.put_row_data_buffer(row_values);
        Ok(())
    }

    /// Deserializes a server side piggyback. These contain data from the
    /// server on which the client may need to operate.
    pub(crate) fn deserialize_server_side_piggyback(
        &mut self,
        buf: &mut ReadBuffer,
    ) -> Result<(), Error> {
        let opcode = buf.read_u8()?;
        match opcode {
            constants::TTC_SERVER_PIGGYBACK_LTXID => {
                let _ltxid = buf.read_bytes_with_double_length()?;
            }
            constants::TTC_SERVER_PIGGYBACK_QUERY_CACHE_INVALIDATION
            | constants::TTC_SERVER_PIGGYBACK_TRACE_EVENT => {}
            constants::TTC_SERVER_PIGGYBACK_OS_PID_MTS => {
                let _ = buf.read_ub2()?;
                let _ = buf.read_bytes_with_length()?;
            }
            constants::TTC_SERVER_PIGGYBACK_SYNC => {
                let _num_dtys = buf.read_ub2()?;
                let _dty_length = buf.read_u8()?;
                let num_elements = buf.read_ub2()?;
                let _len = buf.read_u8()?;
                self.process_keyword_value_pairs(buf, num_elements)?;
                let _overall_flags = buf.read_ub4()?;
            }
            constants::TTC_SERVER_PIGGYBACK_EXT_SYNC => {
                let _num_dtys = buf.read_ub2()?;
                let _dty_length = buf.read_u8()?;
            }
            constants::TTC_SERVER_PIGGYBACK_AC_REPLAY_CONTEXT => {
                let _num_dtys = buf.read_ub2()?;
                let _dty_length = buf.read_u8()?;
                let _flags = buf.read_ub4()?;
                let _error_code = buf.read_ub4()?;
                let _queue = buf.read_u8()?;
                let _replay_context = buf.read_bytes_with_double_length()?;
            }
            constants::TTC_SERVER_PIGGYBACK_SESS_RET => {
                let session_info = SessionInfo::deserialize(buf)?;
                self.session_info = Some(session_info);
            }
            constants::TTC_SERVER_PIGGYBACK_SESS_SIGNATURE => {
                let _num_dtys = buf.read_ub2()?;
                let _dty_length = buf.read_u8()?;
                let _signature_flags = buf.read_ub8()?;
                let _client_signature = buf.read_ub8()?;
                let _server_signature = buf.read_ub8()?;
            }
            _ => {
                return Err(Error::unknown_server_side_piggyback(opcode));
            }
        }
        Ok(())
    }

    /// Deserializes call status from the buffer.
    pub(crate) fn deserialize_status(
        &mut self,
        buf: &mut ReadBuffer,
    ) -> Result<(), Error> {
        self.call_status = buf.read_ub4()?;
        let _seq_num = buf.read_ub2()?;
        Ok(())
    }

    pub(crate) fn deserialize_warning(
        &mut self,
        buf: &mut ReadBuffer,
    ) -> Result<(), Error> {
        let error_num = buf.read_ub2()?;
        let num_bytes = buf.read_ub2()?;
        let _flags = buf.read_ub2()?;
        if error_num != 0 && num_bytes > 0 {
            let message = buf.read_bytes_with_length()?.into_string()?;
            self.warning = Some(message.trim_end().to_string());
        }
        Ok(())
    }

    /// Returns the cursor id returned by the error response.
    pub(crate) fn get_cursor_id(&self) -> u16 {
        self.error_info.as_ref().map(|i| i.cursor_id()).unwrap_or(0)
    }

    /// Returns whether or not the response requires out binds to be flushed.
    pub(crate) fn get_flush_out_binds(&self) -> bool {
        self.flush_out_binds
    }

    /// Returns the packet flags of the first packet of the response.
    pub(crate) fn get_packet_flags(&self) -> u8 {
        self.packet_flags
    }

    /// Returns the packet type of the first packet of the response.
    pub(crate) fn get_packet_type(&self) -> u8 {
        self.packet_type
    }

    /// Returns the rowcount returned by the database.
    pub(crate) fn get_rowcount(&self, statement: &CachedStatement) -> u64 {
        if statement.is_plsql() {
            0
        } else {
            self.error_info.as_ref().map(|i| i.rowcount()).unwrap_or(0)
        }
    }

    pub(crate) fn is_duplicate_data(&self, column_num: usize) -> bool {
        if let Some(bit_vector) = self.bit_vector.as_ref() {
            let byte_num = column_num / 8;
            let bit_num = column_num % 8;
            bit_vector[byte_num] & (1 << bit_num) == 0
        } else {
            false
        }
    }

    pub(crate) fn is_end_of_fetch(&self) -> bool {
        self.end_of_fetch
    }

    pub(crate) fn new() -> Self {
        Self {
            packet_type: 0,
            packet_flags: 0,
            packet_lengths: Vec::new(),
            saved_buf_pos: 0,
            error_info: None,
            edition: None,
            current_schema: None,
            warning: None,
            rows: None,
            pending_values: Vec::new(),
            bit_vector: None,
            num_columns: 0,
            call_status: 0,
            end_of_fetch: false,
            flush_out_binds: false,
            session_info: None,
        }
    }

    pub(crate) fn process_keyword_value_pairs(
        &mut self,
        buf: &mut ReadBuffer,
        num_pairs: u16,
    ) -> Result<(), Error> {
        for _ in 0..num_pairs {
            let text_value = buf.read_bytes_with_double_length()?;
            let _binary_value = buf.read_bytes_with_double_length()?;
            let keyword_num = buf.read_ub2()?;
            match keyword_num {
                constants::TTC_KEYWORD_NUM_CURRENT_SCHEMA => {
                    self.current_schema = Some(text_value.into_string()?);
                }
                constants::TTC_KEYWORD_NUM_EDITION => {
                    self.edition = Some(text_value.into_string()?);
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(crate) fn read_bit_vector(
        &mut self,
        buf: &mut ReadBuffer,
    ) -> Result<(), Error> {
        let num_bytes = buf.read_ub4()?;
        if num_bytes == 0 {
            self.bit_vector = None;
        } else {
            let bit_vector = buf.read_bytes_with_length()?;
            self.bit_vector = Some(bit_vector.into_vec());
        }
        Ok(())
    }

    pub(crate) fn read_error_info(
        &mut self,
        buf: &mut ReadBuffer,
        client: &Client,
    ) -> Result<(), Error> {
        let error_info = ErrorInfo::deserialize(self, buf, client)?;
        if error_info.is_compilation_warning() {
            self.warning =
                Some("creation succeeded with compilation errors".to_string());
        }
        self.error_info = Some(error_info);
        Ok(())
    }

    /// Resets the response for beginning a new deserialization.
    pub(crate) fn reset(&mut self) {
        self.packet_lengths.clear();
        self.saved_buf_pos = 0;
    }

    /// Restores the location in the buffer after needing to restart the
    /// deserialization process.
    pub(crate) fn restore_buf_pos(&self, buf: &mut ReadBuffer) {
        buf.set_pos(self.saved_buf_pos);
    }

    /// Saves the location in the buffer at a point that is known to be
    /// restartable if an OutOfData error is returned.
    pub(crate) fn save_buf_pos(&mut self, buf: &ReadBuffer) {
        self.saved_buf_pos = buf.get_pos();
    }

    /// Specifies that the response requires out binds to be flushed. The
    /// packet data is cleared as well since the real response comes after the
    /// flush out binds packet is sent!
    pub(crate) fn set_flush_out_binds(&mut self) {
        self.flush_out_binds = true;
    }

    pub(crate) fn set_num_columns(&mut self, num_columns: usize) {
        self.num_columns = num_columns;
    }

    /// Takes the rows from the response and returns them.
    pub(crate) fn take_rows(&mut self) -> Option<Vec<DbRow>> {
        self.rows.take()
    }

    /// Takes the session info from the response and returns it.
    pub(crate) fn take_session_info(&mut self) -> Option<SessionInfo> {
        self.session_info.take()
    }

    /// Takes the warning from the response and returns them.
    pub(crate) fn take_warning(&mut self) -> Option<String> {
        self.warning.take()
    }

    /// Transfers information from another response that was received earlier.
    /// Preserves row and pending-value order when combining executions or
    /// fetches.
    pub(crate) fn transfer_info(&mut self, other_resp: &mut Response) {
        if self.rows.is_none() {
            self.rows = other_resp.take_rows();
        } else if let Some(mut other_rows) = other_resp.take_rows() {
            let mut final_rows = self.rows.take().unwrap();
            other_rows.append(&mut final_rows);
            self.rows = Some(other_rows);
        }
        let mut pending_values =
            std::mem::take(&mut other_resp.pending_values);
        pending_values.append(&mut self.pending_values);
        self.pending_values = pending_values;
        if let Some(error_info) = self.error_info.as_mut()
            && let Some(other_error_info) = other_resp.error_info.as_mut()
        {
            error_info.transfer_into(other_error_info);
        }
    }

    /// Returns an error indicating that an unknown TTC message type was
    /// encountered. It first calculates the packet number and offset into the
    /// packet to aid in debugging.
    pub(crate) fn unknown_ttc_message_type(
        &self,
        buf: &ReadBuffer,
        message_type: u8,
    ) -> Error {
        Error::unknown_ttc_message_type(
            message_type,
            self.current_location(buf),
        )
    }
}

#[derive(Debug, PartialEq)]
pub struct ResponseLocation {
    packet_num: usize,
    offset: usize,
}

impl std::fmt::Display for ResponseLocation {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(fmt, "packet {}, offset {}", self.packet_num, self.offset)
    }
}
