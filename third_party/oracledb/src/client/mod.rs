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
// mod.rs (client module)
//
// Defines the structures used for handling the requests to and the responses
// from the server.
//-----------------------------------------------------------------------------

mod capabilities;

use std::mem;
use std::net::SocketAddr;
use std::net::TcpStream;
use std::sync::Arc;

use crate::bind_params::BindParameters;
use crate::break_handle::BreakHandle;
use crate::config::Address;
use crate::config::Config;
use crate::config::Description;
use crate::config::parse_redirect_data;
use crate::constants;
use crate::db_info::DbInfo;
use crate::db_object::DbObjectType;
use crate::db_object::DbObjectTypeCache;
use crate::end_user_security_context::EndUserSecurityContext;
use crate::error::Error;
use crate::exec_result::ExecResult;
use crate::messages::AuthMessage;
use crate::messages::CommitMessage;
use crate::messages::ConnectMessage;
use crate::messages::DataTypesMessage;
use crate::messages::EofMessage;
use crate::messages::ExecuteMessage;
use crate::messages::FastAuthMessage;
use crate::messages::FetchMessage;
use crate::messages::FlushOutBindsMessage;
use crate::messages::LobOpMessage;
use crate::messages::LogoffMessage;
use crate::messages::MarkerMessage;
use crate::messages::Message;
use crate::messages::PingMessage;
use crate::messages::ProtocolMessage;
use crate::messages::RollbackMessage;
use crate::messages::SessionReleaseMessage;
use crate::ora_type::OracleIntervalDS;
use crate::read_buffer::ReadBuffer;
use crate::response::DbError;
use crate::response::Response;
use crate::row::Row;
use crate::row_sink::DefaultRowSink;
use crate::row_sink::NoOpRowSink;
use crate::row_sink::RowSink;
use crate::statement::CachedStatement;
use crate::statement::StatementCache;
use crate::statement::StatementOptions;
use crate::transport::Transport;
use crate::write_buffer::WriteBuffer;

use capabilities::Capabilities;

const TTC_SECURITY_CONTEXT_ATTACH_FLAG: u32 = 0x01;
const TTC_END_USER_SECURITY_CONTEXT_KEY: &str = "ORCL_XS_AUTHZ_CONTEXT";
const TTC_END_USER_SECURITY_CONTEXT_HASH_KEY: &str = "ORCL_XS_AUTH_HASH";

const BUF_BASE_CAPACITY: usize = 8 * 1024;
const BUF_MAX_CAPACITY: usize = 64 * 1024;

pub struct Client {
    transport: Transport,
    caps: capabilities::Capabilities,
    config: Config,
    read_buf: Vec<u8>,
    write_buf: Vec<u8>,
    combo_key: Option<Vec<u8>>,
    db_object_type_cache: DbObjectTypeCache,
    charset_id: u16,
    ncharset_id: u16,
    statement_cache: StatementCache,
    drcp_enabled: bool,
    drcp_establish_session: bool,
    in_request: bool,
    override_ttc_field_version: u8,
    pending_error_num: usize,
    pending_action: Option<Vec<u8>>,
    pending_client_identifier: Option<Vec<u8>>,
    pending_client_info: Option<Vec<u8>>,
    pending_db_op: Option<Vec<u8>>,
    pending_module: Option<Vec<u8>>,
    pending_ha_readiness: bool,
    pending_session_state: u8,
    transaction_in_progress: bool,
    pool_id: String,
    last_warning: Option<String>,
    security_context: Option<EndUserSecurityContext>,
    send_full_security_context: bool,
    temp_lobs_to_close: Vec<Vec<u8>>,
    db_timezone_offset: OracleIntervalDS,
    session_id: usize,
    serial_num: usize,
}

pub(crate) type ClientRef = std::sync::Arc<std::sync::Mutex<Client>>;

impl Client {
    /// Performs a round trip to the database by sending the message and
    /// receiving back the database response.
    fn perform_round_trip(
        &mut self,
        message: &mut impl Message,
        row_sink: &mut impl RowSink,
    ) -> Result<Response, Error> {
        message.pre_process(self);
        self.send_message(message)?;
        self.receive_response(message, row_sink)
    }

    /// Process a control packet received from the database.
    fn process_control_packet(
        &mut self,
        buf: &mut ReadBuffer,
    ) -> Result<(), Error> {
        let control_type = buf.read_u16be()?;
        if control_type == constants::TTC_CONTROL_TYPE_INBAND_NOTIF {
            buf.read_bytes(4)?;
            self.pending_error_num = buf.read_u32be()? as usize;
        }
        Ok(())
    }

    /// Processes the call status flags returned by the server.
    fn process_call_status(&mut self, call_status: u32) {
        self.transaction_in_progress = call_status & 0x00000002 != 0
    }

    /// Processes a single message and receives back the response. If the
    /// message requires resending, that is done and only the second response
    /// is returned.
    fn process_message(
        &mut self,
        message: &mut impl Message,
    ) -> Result<Response, Error> {
        self.process_message_with_row_sink(message, &mut NoOpRowSink)
    }

    /// Processes a single message and receives back the response. If the
    /// message requires resending, that is done and only the second response
    /// is returned.
    fn process_message_with_row_sink(
        &mut self,
        message: &mut impl Message,
        row_sink: &mut impl RowSink,
    ) -> Result<Response, Error> {
        let mut response = self.perform_round_trip(message, row_sink)?;
        if message.resend_needed() {
            response = self.perform_round_trip(message, row_sink)?;
        }
        Ok(response)
    }

    /// Receives packet(s) making up the response from the server. If the
    /// database is capable of indicating the end of its response, it will
    /// continue receiving packets until the end of the response has been
    /// received; otherwise, it will return immediately after a single data
    /// packet has been received (which may or may not be the entire response).
    fn receive_packets(
        &mut self,
        buf: &mut Vec<u8>,
        resp: &mut Response,
    ) -> Result<(), Error> {
        let supports_end_of_response = self.supports_end_of_response();
        loop {
            match self.transport.receive_packet() {
                Ok(packet) => match packet.packet_type() {
                    constants::PACKET_TYPE_CONTROL => {
                        let data = packet.data().to_vec();
                        let mut buf = ReadBuffer::new(&data);
                        self.process_control_packet(&mut buf)?;
                        continue;
                    }
                    constants::PACKET_TYPE_MARKER => {
                        let has_reset_marker = packet.has_reset_marker();
                        self.transport.begin_recovery();
                        let result = self.reset(has_reset_marker, buf, resp);
                        self.transport.end_recovery();
                        result.map_err(|_| self.unrecoverable_error())?;
                        break;
                    }
                    _ => {
                        buf.extend_from_slice(packet.data());
                        resp.add_packet(&packet);
                        if !supports_end_of_response
                            || packet.has_end_of_response()
                        {
                            break;
                        }
                    }
                },
                Err(err) => {
                    return if err.is_call_timeout_exceeded()
                        || err.is_call_interrupted()
                    {
                        self.recover_from_error(err, buf, resp)
                    } else {
                        Err(err)
                    };
                }
            }
        }
        Ok(())
    }

    /// Returns the response of the database to the message sent by the client.
    fn receive_response(
        &mut self,
        message: &mut impl Message,
        row_sink: &mut impl RowSink,
    ) -> Result<Response, Error> {
        let mut buf = std::mem::take(&mut self.read_buf);
        let result = self.receive_response_helper(message, &mut buf, row_sink);
        self.return_read_buf(buf);
        result.inspect_err(|_| row_sink.cleanup(self))
    }

    /// Helper function that receives the response of the database to the
    /// message sent by the client. Prior to Oracle AI Database 26ai, the
    /// database does not give any indication of when the end of a response has
    /// been reached. The only way to know is by attempting to deserialize the
    /// response, and if during that attempt, the end of data is reached, more
    /// packets are clearly required for that response.
    fn receive_response_helper(
        &mut self,
        message: &mut impl Message,
        buf: &mut Vec<u8>,
        row_sink: &mut impl RowSink,
    ) -> Result<Response, Error> {
        let mut resp = Response::new();
        self.receive_packets(buf, &mut resp)?;
        message.pre_deserialize(self, &mut resp);
        let mut reader = ReadBuffer::new(buf);
        while let Err(e) =
            message.deserialize(self, &mut resp, &mut reader, row_sink)
        {
            if e.is_out_of_data() {
                self.receive_packets(buf, &mut resp)?;
                reader = ReadBuffer::new(buf);
                resp.restore_buf_pos(&mut reader);
                continue;
            }
            return Err(e);
        }
        if resp.get_flush_out_binds() {
            buf.clear();
            resp.reset();
            self.send_message(&mut FlushOutBindsMessage)?;
            self.receive_packets(buf, &mut resp)?;
            let mut reader = ReadBuffer::new(buf);
            message.deserialize(self, &mut resp, &mut reader, row_sink)?;
        }
        if let Some(session_info) = resp.take_session_info() {
            self.session_id = session_info.session_id as usize;
            self.serial_num = session_info.serial_num as usize;
            if self.drcp_establish_session && session_info.changed {
                self.statement_cache.clear_open_cursors();
            }
            self.drcp_establish_session = false;
        }
        message.post_deserialize(self, &mut resp, row_sink)?;
        self.process_call_status(resp.call_status());
        if let Some(warning) = resp.take_warning() {
            self.last_warning = Some(warning);
        }
        Ok(resp)
    }

    /// Called when a timeout occurs and attempts to recover from it by sending
    /// an interrupt to the server and waiting for its response. If any error
    /// occurs during the recovery process, the connection is deemed unusable
    /// and the connection closed and an error returned.
    fn recover_from_error(
        &mut self,
        err: Error,
        buf: &mut Vec<u8>,
        resp: &mut Response,
    ) -> Result<(), Error> {
        self.transport.begin_recovery();
        let result = self
            .send_marker(constants::MARKER_TYPE_INTERRUPT)
            .and_then(|_| self.reset(false, buf, resp));
        self.transport.end_recovery();
        result.map_err(|_| self.unrecoverable_error()).and_then(|_| Err(err))
    }

    /// Recycle the buffer used for the last request or response. The buffer is
    /// cleared and, if the buffer exceeds the maximum capacity, is simply
    /// dropped and a new one created with the baseline capacity instead.
    fn recycle_buf(mut buf: Vec<u8>) -> Vec<u8> {
        buf.clear();
        if buf.capacity() <= BUF_MAX_CAPACITY {
            buf
        } else {
            drop(buf);
            Vec::with_capacity(BUF_BASE_CAPACITY)
        }
    }

    /// Resets the transport after an error has taken place. All packets
    /// received prior to a reset marker packet being received are discarded.
    /// The packet received after the reset has completed is returned to the
    /// caller. Note that some databases return multiple reset markers so
    /// these are also accommodated.
    fn reset(
        &mut self,
        reset_received: bool,
        buf: &mut Vec<u8>,
        resp: &mut Response,
    ) -> Result<(), Error> {
        self.send_marker(constants::MARKER_TYPE_RESET)?;
        let mut reset_received = reset_received;
        buf.clear();
        resp.reset();
        loop {
            let packet = self.transport.receive_packet()?;
            if packet.has_reset_marker() {
                reset_received = true;
            } else if reset_received {
                buf.extend_from_slice(packet.data());
                resp.add_packet(&packet);
                break;
            }
        }
        Ok(())
    }

    /// Returns the read buffer back to the client in order to reuse its heap
    /// allocation.
    fn return_read_buf(&mut self, buf: Vec<u8>) {
        self.read_buf = Self::recycle_buf(buf)
    }

    /// Returns the write buffer back to the client in order to reuse its heap
    /// allocation.
    fn return_write_buf(&mut self, buf: Vec<u8>) {
        self.write_buf = Self::recycle_buf(buf)
    }

    /// Sends a marker packet of the specified type to the database.
    fn send_marker(&mut self, marker_type: u8) -> Result<(), Error> {
        let mut message = MarkerMessage::new(marker_type);
        self.send_message(&mut message)
    }

    /// Sends a message to the database.
    fn send_message(
        &mut self,
        message: &mut impl Message,
    ) -> Result<(), Error> {
        let mut buf = self.take_write_buf();
        let result = self.send_message_helper(message, &mut buf);
        self.return_write_buf(buf.take_buf());
        result
    }

    // Helper function that sends the message to the database.
    fn send_message_helper(
        &mut self,
        message: &mut impl Message,
        buf: &mut WriteBuffer,
    ) -> Result<(), Error> {
        if message.get_packet_type() == constants::PACKET_TYPE_DATA {
            self.write_piggybacks(buf);
        }
        message.serialize(self, buf)?;
        self.transport.send_packets(
            message.get_packet_type(),
            message.get_packet_flags(),
            message.get_data_flags(),
            buf.get_buf(),
        )?;
        if message.extended_data_needed() {
            buf.clear();
            message.serialize_extended_data(self, buf)?;
            self.transport.send_packets(
                constants::PACKET_TYPE_DATA,
                0,
                0,
                buf.get_buf(),
            )?;
        }
        Ok(())
    }

    /// Returns the write buffer back to the client in order to reuse its heap
    /// allocation.
    fn take_write_buf(&mut self) -> WriteBuffer {
        WriteBuffer::from_owned_bytes(std::mem::take(&mut self.write_buf))
    }

    /// Called when an unrecoverable error has taken place and the connection
    /// is no longer deemed usable. The connection is closed and an error is
    /// returned.
    fn unrecoverable_error(&mut self) -> Error {
        let _ = self.transport.close();
        Error::unable_to_recover()
    }

    /// Writes the close cursors piggyback.
    fn write_piggyback_close_cursors(&mut self, buf: &mut WriteBuffer) {
        buf.write_piggyback_header(self, constants::TTC_RPC_CLOSE_CURSORS);
        buf.write_u8(1); // pointer
        let cursors = self.statement_cache.take_cursors_to_close();
        let num_cursors: u32 = cursors.len().try_into().unwrap();
        buf.write_ub4(num_cursors);
        for cursor_id in cursors {
            buf.write_ub2(cursor_id);
        }
    }

    /// Writes the temporary LOB locators that can be freed by the server.
    fn write_piggyback_close_temp_lobs(&mut self, buf: &mut WriteBuffer) {
        let temp_lobs_to_close = mem::take(&mut self.temp_lobs_to_close);
        let total_size: usize = temp_lobs_to_close.iter().map(Vec::len).sum();
        buf.write_piggyback_header(self, constants::TTC_RPC_LOB_OP);
        buf.write_u8(1); // pointer (temporary LOB array)
        buf.write_ub4(total_size.try_into().unwrap());
        buf.write_u8(0); // destination locator pointer
        buf.write_ub4(0);
        buf.write_ub4(0); // source locator offset
        buf.write_ub4(0);
        buf.write_u8(0); // source offset pointer
        buf.write_u8(0); // destination offset pointer
        buf.write_u8(0); // character set pointer
        buf.write_ub4(
            constants::TTC_LOB_OP_FREE_TEMP | constants::TTC_LOB_OP_ARRAY,
        );
        buf.write_u8(0); // SCN pointer
        buf.write_ub4(0);
        buf.write_ub8(0);
        buf.write_ub8(0);
        buf.write_u8(0); // amount pointer
        buf.write_u8(0); // array destination locator pointer
        buf.write_ub4(0);
        buf.write_u8(0); // array source locator pointer
        buf.write_ub4(0);
        buf.write_u8(0); // array source offset pointer
        buf.write_ub4(0);
        for locator in temp_lobs_to_close {
            buf.write_bytes(&locator);
        }
    }

    /// Writes the end-to-end attributes piggyback.
    fn write_piggyback_end_to_end(&mut self, buf: &mut WriteBuffer) {
        // determine which flags to send
        let mut flags = 0;
        if self.pending_action.is_some() {
            flags |= constants::TTC_END_TO_END_FLAGS_ACTION;
        }
        if self.pending_client_identifier.is_some() {
            flags |= constants::TTC_END_TO_END_FLAGS_CLIENT_IDENTIFIER;
        }
        if self.pending_client_info.is_some() {
            flags |= constants::TTC_END_TO_END_FLAGS_CLIENT_INFO;
        }
        if self.pending_db_op.is_some() {
            flags |= constants::TTC_END_TO_END_FLAGS_DB_OP;
        }
        if self.pending_module.is_some() {
            // setting the flags for module by itself results in an error so
            // always set the flag for action as well
            flags |= constants::TTC_END_TO_END_FLAGS_MODULE
                | constants::TTC_END_TO_END_FLAGS_ACTION;
        }

        // write initial packet data
        buf.write_piggyback_header(
            self,
            constants::TTC_RPC_SET_END_TO_END_ATTR,
        );
        buf.write_u8(0); // pointer (cidnam)
        buf.write_u8(0); // pointer (cidser)
        buf.write_ub4(flags);

        // write client identifier header info
        if let Some(value) = &self.pending_client_identifier {
            buf.write_u8(1); // pointer (client identifier)
            buf.write_ub4(value.len().try_into().unwrap());
        } else {
            buf.write_u8(0);
            buf.write_ub4(0);
        }

        // write module header info
        if let Some(value) = &self.pending_module {
            buf.write_u8(1); // pointer (module)
            buf.write_ub4(value.len().try_into().unwrap());
        } else {
            buf.write_u8(0);
            buf.write_ub4(0);
        }

        // write action header info
        if let Some(value) = &self.pending_action {
            buf.write_u8(1); // pointer (action)
            buf.write_ub4(value.len().try_into().unwrap());
        } else {
            buf.write_u8(0);
            buf.write_ub4(0);
        }

        // write unsupported bits
        buf.write_u8(0); // pointer (cideci)
        buf.write_ub4(0); // length (cideci)
        buf.write_u8(0); // cidcct
        buf.write_ub4(0); // cidecs

        // write client info header info
        if let Some(value) = &self.pending_client_info {
            buf.write_u8(1); // pointer (client info)
            buf.write_ub4(value.len().try_into().unwrap());
        } else {
            buf.write_u8(0);
            buf.write_ub4(0);
        }

        // write more unsupported bits
        buf.write_u8(0); // pointer (cidkstk)
        buf.write_ub4(0); // length (cidkstk)
        buf.write_u8(0); // pointer (cidktgt)
        buf.write_ub4(0); // length (cidktgt)

        // write database operation header info
        if let Some(value) = &self.pending_db_op {
            buf.write_u8(1); // pointer (database operation)
            buf.write_ub4(value.len().try_into().unwrap());
        } else {
            buf.write_u8(0);
            buf.write_ub4(0);
        }

        // write strings (and reset pending status)
        for pending_value in [
            self.pending_client_identifier.take(),
            self.pending_module.take(),
            self.pending_action.take(),
            self.pending_client_info.take(),
            self.pending_db_op.take(),
        ] {
            if let Some(value) = pending_value
                && !value.is_empty()
            {
                buf.write_bytes_with_length(&value);
            }
        }
    }

    /// Writes the HA readiness piggyback.
    fn write_piggyback_ha_readiness(&mut self, buf: &mut WriteBuffer) {
        const NAMESPACE: &[u8] = b"ORA$HA";
        let num_pairs: u32 = if self.pool_id.is_empty() { 1 } else { 3 };
        buf.write_piggyback_header(self, constants::TTC_RPC_SET_KEY_VALUE);
        buf.write_u8(1); // pointer (namespace)
        buf.write_ub4(NAMESPACE.len().try_into().unwrap());
        buf.write_u8(1); // pointer (num key/value pairs)a
        buf.write_ub4(num_pairs);
        buf.write_ub2(0x21); // flag (set HA values)
        buf.write_u8(0); // pointer (unused)
        buf.write_bytes_with_length(NAMESPACE);
        if !self.pool_id.is_empty() {
            // key/value pair 1
            buf.write_bytes_with_double_length(Some(b"CONNECTION_POOL"));
            buf.write_bytes_with_double_length(Some(b"RUST"));
            buf.write_ub4(0);

            // key/value pair 2
            buf.write_bytes_with_double_length(Some(b"CONNECTION_POOL_ID"));
            buf.write_bytes_with_double_length(Some(self.pool_id.as_bytes()));
            buf.write_ub4(0);
        }

        // key/value pair 3
        buf.write_bytes_with_double_length(Some(b"INBAND_NOTIFICATION"));
        buf.write_bytes_with_double_length(Some(b"1"));
        buf.write_ub4(0);

        self.pending_ha_readiness = false;
    }

    /// Writes the Deep Data Security context piggyback expected by the TTC
    /// protocol.
    fn write_piggyback_end_user_security_context(
        &mut self,
        buf: &mut WriteBuffer,
    ) {
        let Some(context) = self.security_context.as_ref() else {
            return;
        };
        let hash_supported =
            self.caps.supports_end_user_security_context_hash();
        let (oson_bytes, hash) = context
            .request_payload(hash_supported, self.send_full_security_context);
        buf.write_piggyback_header(
            self,
            constants::TTC_RPC_END_USER_SECURITY_CONTEXT,
        );
        buf.write_ub4(TTC_SECURITY_CONTEXT_ATTACH_FLAG);
        buf.write_u8(1); // pointer
        buf.write_ub4(
            u32::from(oson_bytes.is_some()) + u32::from(hash.is_some()),
        );

        if let Some(oson_bytes) = oson_bytes {
            buf.write_ub4(0); // flags
            buf.write_bytes_with_double_length(Some(
                TTC_END_USER_SECURITY_CONTEXT_KEY.as_bytes(),
            ));
            buf.write_bytes_with_double_length(None); // text
            buf.write_bytes_with_double_length(Some(&oson_bytes));
        }
        if let Some(hash) = hash {
            buf.write_ub4(0); // flags
            buf.write_bytes_with_double_length(Some(
                TTC_END_USER_SECURITY_CONTEXT_HASH_KEY.as_bytes(),
            ));
            buf.write_bytes_with_double_length(Some(&hash)); // text
            buf.write_bytes_with_double_length(None); // binary
            self.send_full_security_context = false;
        }
    }

    /// Writes the session state piggyback. This is used to let the database
    /// know when the client is beginning and ending a request. The database
    /// uses this information to optimise its resources.
    fn write_piggyback_session_state(&mut self, buf: &mut WriteBuffer) {
        let state = self.pending_session_state
            | constants::TTC_SESSION_STATE_EXPLICIT_BOUNDARY;
        buf.write_piggyback_header(self, constants::TTC_RPC_SESSION_STATE);
        buf.write_ub8(state as u64);
        self.pending_session_state = 0;
    }

    /// Writes all of the piggybacks for the given round trip.
    fn write_piggybacks(&mut self, buf: &mut WriteBuffer) {
        self.write_piggyback_end_user_security_context(buf);
        if self.statement_cache.has_cursors_to_close()
            && !self.drcp_establish_session
        {
            self.write_piggyback_close_cursors(buf);
        }
        if self.pending_action.is_some()
            || self.pending_client_identifier.is_some()
            || self.pending_client_info.is_some()
            || self.pending_db_op.is_some()
            || self.pending_module.is_some()
        {
            self.write_piggyback_end_to_end(buf);
        }
        if self.pending_session_state != 0 {
            self.write_piggyback_session_state(buf);
        }
        if !self.temp_lobs_to_close.is_empty() {
            self.write_piggyback_close_temp_lobs(buf);
        }
        if self.pending_ha_readiness {
            self.write_piggyback_ha_readiness(buf);
        }
    }

    /// Adds a temporary LOB locator to the list of locators that will be
    /// freed by the server on the next round trip.
    pub(crate) fn add_lob_to_close(&mut self, locator: Vec<u8>) {
        let flags1 = locator[constants::TTC_LOB_LOC_OFFSET_FLAG_1];
        let flags4 = locator[constants::TTC_LOB_LOC_OFFSET_FLAG_4];

        if flags1 & constants::TTC_LOB_LOC_FLAGS_ABSTRACT != 0
            || flags4 & constants::TTC_LOB_LOC_FLAGS_TEMP != 0
        {
            self.temp_lobs_to_close.push(locator);
        }
    }

    /// Makes any necessary adjustment to the compile time capabilities based
    /// on the server's compile time capabilities.
    pub(crate) fn adjust_for_server_compile_caps(&mut self, caps: &[u8]) {
        self.caps.adjust_for_server_compile_caps(caps);
    }

    /// Makes any necessary adjustment to the runtime capabilities based on the
    /// server's runtime capabilities.
    pub(crate) fn adjust_for_server_runtime_caps(&mut self, caps: &[u8]) {
        self.caps.adjust_for_server_runtime_caps(caps);
    }

    /// Returns the handle that interrupts the running call.
    pub(crate) fn break_handle(&mut self) -> BreakHandle {
        self.transport.break_handle()
    }

    /// Changes the password of the currently logged on user.
    pub(crate) fn change_password(
        &mut self,
        old_password: &str,
        new_password: &str,
    ) -> Result<(), Error> {
        if let Some(user) = self.config.user() {
            let mut temp_config = self.config.clone().set_new_credentials(
                user,
                old_password,
                new_password,
            );
            mem::swap(&mut temp_config, &mut self.config);
            let mut auth_message = AuthMessage::new();
            auth_message.set_combo_key(self.combo_key.as_ref().unwrap());
            let result = self.process_message(&mut auth_message);
            mem::swap(&mut temp_config, &mut self.config);
            result.map(|_| ())
        } else {
            Err(Error::no_credentials())
        }
    }

    /// Checks whether the database error resulted in a dead connection, and if
    /// so, closes the transport and returns a dead connection error;
    /// otherwise, it returns the database error.
    pub(crate) fn check_for_dead_connection(
        &mut self,
        db_error: DbError,
    ) -> Error {
        let is_dead_connection = db_error.is_dead_connection();
        let err = Error::db_error(db_error);
        if is_dead_connection {
            let _ = self.transport.close();
            Error::dead_connection_from_db_error(err)
        } else {
            err
        }
    }

    /// Removes any Deep Data Security context stored on this client/session.
    pub(crate) fn clear_end_user_security_context(&mut self) {
        self.security_context = None;
        self.send_full_security_context = true;
    }

    /// Closes the connection to the database.
    pub(crate) fn close(&mut self) -> Result<(), Error> {
        self.db_object_type_cache.clear();
        self.end_request()?;
        if !self.drcp_enabled {
            self.process_message(&mut LogoffMessage::new())?;
        }
        self.send_message(&mut EofMessage::new())?;
        self.transport.close()
    }

    /// Ensures that a statement is closed and the cursor number cleared for
    /// errors that require it.
    pub(crate) fn close_cursor(&mut self, statement: &mut CachedStatement) {
        self.statement_cache.close_cursor(statement);
        statement.clear_cursor();
    }

    /// Commits any pending transaction.
    pub(crate) fn commit(&mut self) -> Result<(), Error> {
        self.process_message(&mut CommitMessage::new())?;
        Ok(())
    }

    /// Returns the configuration associated with the client.
    pub(crate) fn config(&self) -> &Config {
        &self.config
    }

    /// Establishes a connection to the database and returns the client object
    /// as well as database info.
    pub(crate) fn connect(&mut self) -> Result<DbInfo, Error> {
        let mut result = Err(Error::unexpected_result());
        let options = self.config.get_options()?;
        for option in options.iter() {
            match option.connect(self) {
                Ok(_) => {
                    return self.connect_phase_two(option.description());
                }
                Err(err) => {
                    result = Err(err);
                }
            }
        }
        result
    }

    /// Method for performing the required steps for establishing a connection
    /// within the scope of a retry. Once the accept packet has been received,
    /// no further retries are attempted.
    pub(crate) fn connect_phase_one(
        &mut self,
        sock_addr: SocketAddr,
        connect_data: &str,
        address: &Address,
        description: &Description,
    ) -> Result<(), Error> {
        let stream =
            if let Some(timeout) = self.config.transport_connect_timeout() {
                TcpStream::connect_timeout(&sock_addr, timeout)?
            } else {
                TcpStream::connect(sock_addr)?
            };
        self.transport.connect(stream, address, &self.config)?;
        self.transport.set_max_packet_size(description.sdu() as usize);
        let mut address = address.clone();
        let mut connect_data = connect_data.to_string();
        let mut connect_message =
            ConnectMessage::new(&connect_data, &address, description);
        while !connect_message.accepted {
            self.process_message(&mut connect_message)?;
            if connect_message.redirect_data_len > 0 {
                self.receive_response(&mut connect_message, &mut NoOpRowSink)?;
                let redirect_data =
                    connect_message.redirect_data.take().unwrap();
                if let Some((before, after)) =
                    redirect_data.split_once('\u{0}')
                {
                    let next = parse_redirect_data(before)?;
                    // never from TLS to plain text
                    if address.protocol() == "tcps"
                        && next.protocol() != "tcps"
                    {
                        return Err(Error::invalid_redirect(
                            "a TCPS connection is redirected to plain TCP",
                        ));
                    }
                    address = next;
                    connect_data = after.to_string();
                    let new_stream =
                        TcpStream::connect((address.host(), address.port()))?;
                    self.transport.connect(
                        new_stream,
                        &address,
                        &self.config,
                    )?;
                    connect_message = ConnectMessage::new(
                        &connect_data,
                        &address,
                        description,
                    );
                    connect_message.packet_flags =
                        constants::PACKET_FLAGS_REDIRECT;
                } else {
                    return Err(Error::invalid_redirect(&redirect_data));
                }
            }
            if connect_message.tls_renegotiation_needed {
                self.transport.negotiate_tls(address.host(), &self.config)?;
            }
        }
        self.caps.adjust_for_protocol(
            connect_message.protocol_version,
            connect_message.protocol_flags,
        );
        self.transport.set_full_packet_size();
        self.drcp_enabled = description.uses_drcp();
        Ok(())
    }

    /// Performs the second phase of connecting to the database. Any errors
    /// that take place during this phase are returned directly to the caller.
    pub(crate) fn connect_phase_two(
        &mut self,
        description: &Description,
    ) -> Result<DbInfo, Error> {
        // if fast authentication is possible, use it
        if self.caps.supports_fast_auth() {
            let mut fast_auth_message = FastAuthMessage::new();
            fast_auth_message.auth_message().prepare_for_logon(
                &self.transport,
                &self.config,
                description,
            )?;
            self.override_ttc_field_version =
                constants::FAST_AUTH_TTC_FIELD_VERSION;
            self.process_message(&mut fast_auth_message)?;
            let auth_message = fast_auth_message.auth_message();
            if auth_message.resend_needed() {
                self.process_message(auth_message)?;
            }
            self.post_connect(auth_message)

        // otherwise, do the normal authentication; disable end of response
        // for the first two messages as the server does not send an end of
        // response for those messages
        } else {
            let orig_value = self.caps.set_supports_end_of_response(false);
            let mut protocol_message = ProtocolMessage::new();
            let mut data_types_message = DataTypesMessage::new();
            let mut auth_message = AuthMessage::new();
            auth_message.prepare_for_logon(
                &self.transport,
                &self.config,
                description,
            )?;
            self.process_message(&mut protocol_message)?;
            self.process_message(&mut data_types_message)?;
            self.caps.set_supports_end_of_response(orig_value);
            self.process_message(&mut auth_message)?;
            self.post_connect(&mut auth_message)
        }
    }

    /// Returns the database time zone offset.
    pub(crate) fn db_timezone_offset(
        &self,
    ) -> Result<jiff::SignedDuration, Error> {
        if self.db_timezone_offset.days() != 0 {
            Err(Error::not_implemented("named database time zone"))
        } else {
            let offset = self.db_timezone_offset;
            Ok(jiff::SignedDuration::from_hours(offset.hours().into())
                + jiff::SignedDuration::from_mins(offset.minutes().into()))
        }
    }

    /// Ends the current request against the database.This clears any end user
    /// security context and warnings, rolls back any open transactions and
    /// releases any session to the DRCP pool, if applicable.
    pub(crate) fn end_request(&mut self) -> Result<(), Error> {
        self.clear_end_user_security_context();
        self.last_warning = None;
        self.transport.set_timeout(None)?;
        if self.in_request && self.pending_session_state != 0 {
            self.in_request = false;
        }
        if self.in_request || self.transaction_in_progress {
            if self.in_request {
                self.pending_session_state =
                    constants::TTC_SESSION_STATE_REQUEST_END;
                self.in_request = false;
            }
            self.process_message(&mut RollbackMessage::new())?;
        }
        if self.drcp_enabled && !self.drcp_establish_session {
            let deauthenticate = self.pool_id.is_empty();
            let mut message = SessionReleaseMessage::new(deauthenticate);
            self.send_message(&mut message)?;
            self.drcp_establish_session = true;
        }
        Ok(())
    }

    /// Executes the given statement and returns a response. At this point
    /// binds have been checked and transformed (if needed) into the sequence
    /// required by the server. Statements that require single execution are
    /// performed once first before subsequent iterations are performed as a
    /// batch.
    pub(crate) fn execute(
        &mut self,
        statement: &mut CachedStatement,
        client_ref: &ClientRef,
        params: BindParameters,
        row_sink: &mut impl RowSink,
        parse_only: bool,
    ) -> Result<Response, Error> {
        if params.num_rows() > 1 && statement.requires_single_execute() {
            let mut initial_resp = self.execute(
                statement,
                client_ref,
                params.slice(0, 1),
                row_sink,
                false,
            )?;
            let mut final_resp = self.execute(
                statement,
                client_ref,
                params.slice(1, params.num_rows() - 1),
                row_sink,
                false,
            )?;
            final_resp.transfer_info(&mut initial_resp);
            Ok(final_resp)
        } else {
            let mut message =
                ExecuteMessage::new(statement, params, parse_only);
            let response =
                self.process_message_with_row_sink(&mut message, row_sink)?;
            row_sink.populate_pending_db_object_types(self, client_ref)?;
            Ok(response)
        }
    }

    /// Executes the given SQL with the given parameters and returns the Row
    /// containing out bind data. This is used for internal PL/SQL executed by
    /// the driver.
    pub(crate) fn execute_internal(
        &mut self,
        sql: &str,
        params: BindParameters,
        client_ref: &ClientRef,
    ) -> Result<Row, Error> {
        let mut statement =
            self.get_statement(sql, true, StatementOptions::new())?;
        let mut row_sink = DefaultRowSink::new();
        let response = statement.check_binds(&params).and_then(|_| {
            self.execute(
                &mut statement,
                client_ref,
                params,
                &mut row_sink,
                false,
            )
        });
        self.return_statement(&statement);
        let mut result = ExecResult::new(
            client_ref,
            &statement,
            &mut response?,
            &mut row_sink,
        )?;
        Ok(result.out_bind_data())
    }

    /// Performs a fetch and returns the database response. Note that for REF
    /// cursors (which do not have any SQL), a full execute (with fetch) is
    /// required instead of a plain fetch.
    pub(crate) fn fetch(
        &mut self,
        statement: &mut CachedStatement,
        client_ref: &ClientRef,
        row_sink: &mut impl RowSink,
    ) -> Result<Response, Error> {
        if statement.sql().is_empty() {
            self.execute(
                statement,
                client_ref,
                BindParameters::default(),
                row_sink,
                false,
            )
        } else {
            let mut message = FetchMessage::new(statement);
            Ok(self.process_message_with_row_sink(&mut message, row_sink)?)
        }
    }

    /// Fetches all rows from the database given a statement.
    pub(crate) fn fetch_all_rows(
        &mut self,
        client_ref: &ClientRef,
        statement: &mut CachedStatement,
        params: BindParameters,
        row_sink: &mut impl RowSink,
    ) -> Result<Vec<Row>, Error> {
        statement.check_binds(&params)?;
        let mut response =
            self.execute(statement, client_ref, params, row_sink, false)?;
        while !response.is_end_of_fetch() {
            response = self.fetch(statement, client_ref, row_sink)?;
        }
        row_sink.take_rows(client_ref, true)
    }

    /// Fetches all rows from the database given a SQL statement.
    pub(crate) fn fetch_all_rows_internal(
        &mut self,
        client_ref: &ClientRef,
        sql: &str,
        params: BindParameters,
    ) -> Result<Vec<Row>, Error> {
        let mut statement =
            self.get_statement(sql, true, StatementOptions::new())?;
        let mut row_sink = DefaultRowSink::new();
        let result = self.fetch_all_rows(
            client_ref,
            &mut statement,
            params,
            &mut row_sink,
        );
        self.return_statement(&statement);
        result
    }

    /// Returns the call timeout set on the connection or an error if the
    /// connection is not currently established.
    pub(crate) fn get_call_timeout(
        &self,
    ) -> Result<Option<std::time::Duration>, Error> {
        self.transport.get_read_timeout()
    }

    /// Returns the compile time capabilities.
    pub(crate) fn get_compile_caps(&self) -> &[u8] {
        self.caps.compile_caps()
    }

    /// Returns the last warning that was generated by the client.
    pub(crate) fn get_last_warning(&self) -> Option<String> {
        self.last_warning.clone()
    }

    /// Returns the database character set id used for NCHAR data.
    pub(crate) fn get_ncharset_id(&self) -> u16 {
        self.ncharset_id
    }

    /// Returns the database character set used by object images.
    pub(crate) fn get_charset_id(&self) -> u16 {
        self.charset_id
    }

    /// Returns the runtime capabilities.
    pub(crate) fn get_runtime_caps(&self) -> &[u8] {
        self.caps.runtime_caps()
    }

    /// Returns the serial number of the connection to the database.
    pub(crate) fn get_serial_num(&self) -> usize {
        self.serial_num
    }

    /// Returns the session id of the connection to the database.
    pub(crate) fn get_session_id(&self) -> usize {
        self.session_id
    }

    /// Gets a statement from the cache or creates (and possibly caches) a new
    /// one and returns it.
    pub(crate) fn get_statement(
        &mut self,
        sql: &str,
        cache_statement: bool,
        options: StatementOptions,
    ) -> Result<CachedStatement, Error> {
        let mut info = self.statement_cache.get_statement(
            sql,
            cache_statement,
            options,
        )?;
        if self.drcp_establish_session {
            info.clear_cursor();
        }
        Ok(info)
    }

    /// Discovers a named object type. If the name is not found in the cache,
    /// but the fully qualified name is found in the cache, the newly looked up
    /// object is discarded and the original saved under the new name.
    pub(crate) fn get_type(
        &mut self,
        client_ref: &ClientRef,
        name: &str,
    ) -> Result<Arc<DbObjectType>, Error> {
        if let Some(db_object_type) =
            self.db_object_type_cache.lookup_type(name)
        {
            Ok(db_object_type)
        } else {
            let fetched_db_object_type =
                DbObjectType::lookup_by_name(self, client_ref, name)?;
            let fqn = fetched_db_object_type.fqn();
            let cached_db_object_type =
                self.db_object_type_cache.lookup_type(&fqn);
            let is_cached = cached_db_object_type.is_some();
            let db_object_type =
                cached_db_object_type.unwrap_or(fetched_db_object_type);
            self.db_object_type_cache
                .insert_type(name.to_string(), db_object_type.clone());
            if !is_cached {
                self.db_object_type_cache
                    .insert_type(fqn, db_object_type.clone());
            }
            Ok(db_object_type)
        }
    }

    /// Looks up a DbObjectType in the cache and returns it, if one is found,
    /// or None if it is not.
    pub(crate) fn lookup_db_object_type(
        &self,
        name: &str,
    ) -> Option<Arc<DbObjectType>> {
        self.db_object_type_cache.lookup_type(name)
    }

    /// Returns the maximum string size for the database.
    pub(crate) fn max_string_size(&self) -> u32 {
        self.caps.max_string_size()
    }

    /// Creates a new client and returns it.
    pub(crate) fn new(config: Config, pool_id: String) -> Self {
        let cache_size = config.stmtcachesize();
        Self {
            transport: Transport::new(),
            caps: Capabilities::new(),
            config,
            read_buf: Vec::with_capacity(BUF_BASE_CAPACITY),
            write_buf: Vec::with_capacity(BUF_BASE_CAPACITY),
            combo_key: None,
            db_object_type_cache: DbObjectTypeCache::default(),
            charset_id: 0,
            ncharset_id: 0,
            statement_cache: StatementCache::new(cache_size),
            drcp_enabled: false,
            drcp_establish_session: false,
            in_request: false,
            override_ttc_field_version: 0,
            pending_error_num: 0,
            pending_action: None,
            pending_client_identifier: None,
            pending_client_info: None,
            pending_db_op: None,
            pending_module: None,
            pending_ha_readiness: false,
            pending_session_state: 0,
            last_warning: None,
            security_context: None,
            send_full_security_context: true,
            transaction_in_progress: false,
            pool_id,
            temp_lobs_to_close: Vec::new(),
            db_timezone_offset: OracleIntervalDS::default(),
            session_id: 0,
            serial_num: 0,
        }
    }

    /// Commits any pending transaction.
    pub(crate) fn ping(&mut self) -> Result<(), Error> {
        self.process_message(&mut PingMessage::new())?;
        Ok(())
    }

    /// Populate a pending database object type.
    pub(crate) fn populate_db_object_type(
        &mut self,
        client_ref: &ClientRef,
        db_object_type: Arc<DbObjectType>,
    ) -> Result<(), Error> {
        db_object_type.populate(self, client_ref)?;
        self.db_object_type_cache
            .insert_type(db_object_type.fqn(), db_object_type);
        Ok(())
    }

    /// Runs activities after the auth message has been processed. The auth
    /// message contains information about the database which is retained.
    pub(crate) fn post_connect(
        &mut self,
        auth_message: &mut AuthMessage,
    ) -> Result<DbInfo, Error> {
        let db_info = DbInfo::new(self, auth_message);
        self.combo_key = auth_message.take_combo_key();
        let eusc_flags = auth_message
            .session_data
            .get("AUTH_CLIENT_EUSC_FLAG")
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(0);
        self.caps.set_end_user_security_context_flags(eusc_flags);
        let max_open_cursors = db_info.get_max_open_cursors();
        if max_open_cursors < self.statement_cache.max_size() {
            self.statement_cache.resize(max_open_cursors);
        }
        if self.caps.supports_ha_readiness() {
            self.pending_ha_readiness = true;
        }
        if !self.pool_id.is_empty() && self.caps.supports_request_boundaries()
        {
            self.pending_session_state =
                constants::TTC_SESSION_STATE_REQUEST_BEGIN;
            self.in_request = true;
        }
        self.session_id = auth_message.get_session_id();
        self.serial_num = auth_message.get_serial_num();
        Ok(db_info)
    }

    /// Processes a LOB operation.
    pub(crate) fn process_lob_op(
        &mut self,
        message: &mut LobOpMessage,
    ) -> Result<(), Error> {
        self.process_message(message)?;
        Ok(())
    }

    /// Returns whether the client should be closed based on the pending error
    /// number returned by the latest control packet.
    pub(crate) fn requires_close(&self) -> bool {
        self.pending_error_num == constants::DB_ERR_NUM_SESSION_SHUTDOWN
    }

    /// Resets the TTC field version back to the default value. The necessity
    /// of a reset value is due to the intricacies surrounding fast
    /// authentication.
    pub(crate) fn reset_ttc_field_version(&mut self) {
        self.override_ttc_field_version = 0;
    }

    /// Rolls back any pending transaction.
    pub(crate) fn rollback(&mut self) -> Result<(), Error> {
        self.process_message(&mut RollbackMessage::new())?;
        Ok(())
    }

    /// Returns a statement to the statement cache for subsequent use, or
    /// adds it to the list of cursors to close.
    pub(crate) fn return_statement(&mut self, statement: &CachedStatement) {
        self.statement_cache.return_statement(statement);
    }

    /// Sets the call timeout to use on the connection or an error if the
    /// connection is not currently established.
    pub(crate) fn set_call_timeout(
        &self,
        duration: Option<std::time::Duration>,
    ) -> Result<(), Error> {
        self.transport.set_timeout(duration)
    }

    /// Sets the database time zone offset.
    pub(crate) fn set_db_timezone_offset(&mut self, value: OracleIntervalDS) {
        self.db_timezone_offset = value;
    }

    /// Sets the ids of the character sets in use by the database. The first
    /// one is the character set used for CHAR data and the second one is the
    /// character set used for NCHAR data.
    pub(crate) fn set_charset_ids(
        &mut self,
        charset_id: u16,
        ncharset_id: u16,
    ) {
        self.charset_id = charset_id;
        self.ncharset_id = ncharset_id;
    }

    /// Stores a Deep Data Security context after validating connection and
    /// server support.
    pub(crate) fn set_end_user_security_context(
        &mut self,
        context: EndUserSecurityContext,
    ) -> Result<(), Error> {
        if !self.transport.uses_tls() {
            return Err(Error::end_user_security_context_requires_tcps());
        }
        if !self.caps.supports_end_user_security_context() {
            return Err(Error::unsupported_deep_data_security_feature());
        }
        self.security_context = Some(context);
        self.send_full_security_context = true;
        Ok(())
    }

    /// Sets the pending end-to-end attribute (action) which will be sent on
    /// the next round trip to the database.
    pub(crate) fn set_pending_action(&mut self, value: &str) {
        self.pending_action = Some(value.as_bytes().to_vec());
    }

    /// Sets the pending end-to-end attribute (client_identifier) which will be
    /// sent on the next round trip to the database.
    pub(crate) fn set_pending_client_identifier(&mut self, value: &str) {
        self.pending_client_identifier = Some(value.as_bytes().to_vec());
    }

    /// Sets the pending end-to-end attribute (client_info) which will be sent
    /// on the next round trip to the database.
    pub(crate) fn set_pending_client_info(&mut self, value: &str) {
        self.pending_client_info = Some(value.as_bytes().to_vec());
    }

    /// Sets the pending end-to-end attribute (db_op) which will be sent on
    /// the next round trip to the database.
    pub(crate) fn set_pending_db_op(&mut self, value: &str) {
        self.pending_db_op = Some(value.as_bytes().to_vec());
    }

    /// Sets the pending end-to-end attribute (module) which will be sent on
    /// the next round trip to the database.
    pub(crate) fn set_pending_module(&mut self, value: &str) {
        self.pending_module = Some(value.as_bytes().to_vec());
    }

    /// Returns whether the database supports the "end of response" flag.
    pub(crate) fn supports_end_of_response(&self) -> bool {
        self.caps.supports_end_of_response()
    }

    /// Returns whether the client supports a particular TTC field version.
    pub(crate) fn supports_ttc_field_version(&self, version: u8) -> bool {
        if self.override_ttc_field_version != 0 {
            self.override_ttc_field_version >= version
        } else {
            self.caps.supports_ttc_field_version(version)
        }
    }
}
