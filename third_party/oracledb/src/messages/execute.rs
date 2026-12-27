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
// execute.rs
//
// Defines the structure used for sending and receiving the execute message.
// -----------------------------------------------------------------------------

use crate::bind_params::BindParameters;
use crate::client::Client;
use crate::constants;
use crate::error::Error;
use crate::messages::DataTypesMessage;
use crate::messages::Message;
use crate::messages::ProtocolMessage;
use crate::read_buffer::ReadBuffer;
use crate::response::Response;
use crate::row_sink::NoOpRowSink;
use crate::row_sink::RowSink;
use crate::rowid::Rowid;
use crate::statement::CachedStatement;
use crate::write_buffer::WriteBuffer;

pub struct ExecuteMessage<'statement, 'params> {
    scroll_operation: bool,
    parse_only: bool,
    batch_errors: bool,
    array_dml_row_counts: bool,
    data_types_message: Option<DataTypesMessage>,
    num_execs: u32,
    autocommit: bool,
    fetch_orientation: u32,
    fetch_pos: u32,
    statement: &'statement mut CachedStatement,
    params: BindParameters<'params>,
}

impl<'statement, 'params> ExecuteMessage<'statement, 'params> {
    /// Writes bind metadata to the buffer.
    fn write_bind_metadata(&self, client: &Client, buf: &mut WriteBuffer) {
        for bind_info in self.statement.binds() {
            let metadata = bind_info.metadata.as_ref().unwrap();
            metadata.write_to_buf(buf, client);
        }
    }

    /// Writes bind parameter data to the buffer.
    fn write_bind_params(
        &self,
        buf: &mut WriteBuffer,
        bind_indexes: Vec<usize>,
    ) -> Result<(), Error> {
        let binds = self.statement.binds();
        for row_index in 0..self.params.num_rows() {
            buf.write_u8(constants::TTC_MSG_TYPE_ROW_DATA);
            for column_index in bind_indexes.iter() {
                self.params.write_to_buf(
                    row_index,
                    *column_index,
                    &binds[*column_index],
                    buf,
                )?;
            }
        }
        Ok(())
    }

    fn write_define_metadata(&self, client: &Client, buf: &mut WriteBuffer) {
        for metadata in self.statement.out_metadata() {
            metadata.write_to_buf(buf, client);
        }
    }

    fn write_full_execute(
        &self,
        client: &Client,
        buf: &mut WriteBuffer,
    ) -> Result<(), Error> {
        // determine options and flags to use
        let mut options: u32 = 0;
        let mut exec_flags: u32 = 0;
        let mut num_iters: u32 = 0;
        let statement = &self.statement;
        let has_binds = statement.has_binds()
            && !statement.requires_define()
            && !self.parse_only;
        if statement.requires_define() {
            options |= constants::TTC_EXEC_OPTION_DEFINE;
        } else if !self.parse_only && !statement.sql().is_empty() {
            exec_flags |= constants::TTC_EXEC_FLAGS_IMPLICIT_RESULTSET;
            if !self.scroll_operation {
                options |= constants::TTC_EXEC_OPTION_EXECUTE;
            }
        }
        if !statement.has_cursor() || statement.is_ddl() {
            options |= constants::TTC_EXEC_OPTION_PARSE;
        }
        if statement.is_query() {
            if self.parse_only {
                options |= constants::TTC_EXEC_OPTION_DESCRIBE;
            } else {
                if !statement.has_cursor() || statement.requires_define() {
                    num_iters = self.statement.options().prefetch_rows();
                } else {
                    num_iters = self.statement.options().fetch_array_size();
                }
                if num_iters > 0 && !statement.no_prefetch() {
                    options |= constants::TTC_EXEC_OPTION_FETCH;
                }
            }
        }
        if !statement.is_plsql() && !self.parse_only {
            options |= constants::TTC_EXEC_OPTION_NOT_PLSQL;
        } else if statement.is_plsql() && has_binds {
            options |= constants::TTC_EXEC_OPTION_PLSQL_BIND;
        }
        if has_binds {
            options |= constants::TTC_EXEC_OPTION_BIND;
        }
        if self.batch_errors {
            options |= constants::TTC_EXEC_OPTION_BATCH_ERRORS;
        }
        if self.array_dml_row_counts {
            options |= constants::TTC_EXEC_FLAGS_DML_ROWCOUNTS;
        }
        if self.autocommit && !self.parse_only {
            options |= constants::TTC_EXEC_OPTION_COMMIT;
        }

        // write message
        buf.write_function_header(client, constants::TTC_RPC_EXECUTE);
        buf.write_ub4(options);
        buf.write_ub2(statement.cursor_id());
        if !statement.has_cursor() || statement.is_ddl() {
            buf.write_u8(1); // pointer (cursor id)
            buf.write_ub4(statement.sql_len());
        } else {
            buf.write_u8(0); // pointer (cursor id)
            buf.write_ub4(0); // SQL length
        }
        buf.write_u8(1); // pointer (vector)
        buf.write_ub4(13); // al8i4 array length
        buf.write_u8(0); // pointer (al8o4)
        buf.write_u8(0); // pointer (al8o4l)
        buf.write_ub4(0); // prefetch buffer size
        buf.write_ub4(num_iters); // number of rows to fetch
        buf.write_ub4(0x7fffffff); // maximum long size
        if has_binds {
            let num_binds: u32 = statement.binds().len().try_into().unwrap();
            buf.write_u8(1); // pointer (binds)
            buf.write_ub4(num_binds);
        } else {
            buf.write_u8(0); // pointer (binds)
            buf.write_ub4(0); // number of binds
        }
        buf.write_u8(0); // pointer (al8app)
        buf.write_u8(0); // pointer (al8txn)
        buf.write_u8(0); // pointer (al8txl)
        buf.write_u8(0); // pointer (al8kv)
        buf.write_u8(0); // pointer (al8kvl)
        if statement.requires_define() {
            buf.write_u8(1); // pointer (al8doac)
            buf.write_ub4(statement.out_metadata().len().try_into()?);
        } else {
            buf.write_u8(0); // pointer (al8doac)
            buf.write_u8(0); // number of defines
        }
        buf.write_ub4(0); // registration id
        buf.write_u8(0); // pointer (al8objlist)
        buf.write_u8(1); // pointer (al8objlen)
        buf.write_u8(0); // pointer (al8blv)
        buf.write_ub4(0); // al8blvl
        buf.write_u8(0); // pointer (al8dnam)
        buf.write_ub4(0); // al8dnaml
        buf.write_ub4(0); // al8regid_msb
        if self.array_dml_row_counts {
            buf.write_u8(1); // pointer (al8pidmlrc)
            buf.write_ub4(self.num_execs);
            buf.write_u8(1); // pointer (al8pidmlrcl)
        } else {
            buf.write_u8(0); // pointer (al8pidmlrc)
            buf.write_ub4(0); // al8pidmlrcbl
            buf.write_u8(0); // pointer (al8pidmlrcl)
        }
        if client.supports_ttc_field_version(constants::TTC_FIELD_VERSION_12_2)
        {
            buf.write_u8(0); // pointer (al8sqlsig)
            buf.write_ub4(0); // SQL signature length
            buf.write_u8(0); // pointer (SQL ID)
            buf.write_ub4(0); // allocated size of SQL ID
            buf.write_u8(0); // pointer (length of SQL ID)
        }
        if client
            .supports_ttc_field_version(constants::TTC_FIELD_VERSION_12_2_EXT1)
        {
            buf.write_u8(0); // pointer (chunk ids)
            buf.write_ub4(0); // number of chunk ids
        }
        if !statement.has_cursor() || statement.is_ddl() {
            if statement.sql().is_empty() {
                return Err(Error::empty_statement());
            }
            let sql_bytes = statement.sql().as_bytes();
            buf.write_bytes_with_length(sql_bytes);
            buf.write_ub4(1); // al8i4[0] parse
        } else {
            buf.write_ub4(0); // al8i4[0] parse
        }
        if statement.is_query() {
            if statement.has_cursor() {
                buf.write_ub4(num_iters);
            } else {
                buf.write_ub4(0); // al8i4[1] execution count
            }
        } else {
            buf.write_ub4(self.num_execs);
        }
        buf.write_ub4(0); // al8i4[2]
        buf.write_ub4(0); // al8i4[3]
        buf.write_ub4(0); // al8i4[4]
        buf.write_ub4(0); // al8i4[5] SCN (part 1)
        buf.write_ub4(0); // al8i4[6] SCN (part 2)
        buf.write_ub4(statement.is_query() as u32);
        buf.write_ub4(0); // al8i4[8]
        buf.write_ub4(exec_flags);
        buf.write_ub4(self.fetch_orientation);
        buf.write_ub4(self.fetch_pos);
        buf.write_ub4(0); // al8i4[12]
        if statement.requires_define() {
            self.write_define_metadata(client, buf);
        } else if has_binds {
            self.write_bind_metadata(client, buf);
            let bind_indexes = self
                .statement
                .bind_indexes_for_execute(client.max_string_size(), false);
            if !bind_indexes.is_empty() {
                self.write_bind_params(buf, bind_indexes)?;
            }
        }
        Ok(())
    }

    /// Writes the re-execute message to the buffer.
    fn write_reexecute(
        &self,
        client: &Client,
        buf: &mut WriteBuffer,
    ) -> Result<(), Error> {
        // determine options and flags to use
        let fn_type: u8;
        let mut options_1: u32 = 0;
        let options_2: u32 = 0;
        let num_iters: u32;
        if self.statement.is_query()
            && self.statement.options().prefetch_rows() > 0
        {
            fn_type = constants::TTC_RPC_REEXECUTE_AND_FETCH;
            num_iters = self.statement.options().prefetch_rows();
            options_1 |= constants::TTC_EXEC_OPTION_EXECUTE;
        } else {
            fn_type = constants::TTC_RPC_REEXECUTE;
            num_iters = self.num_execs;
        }

        // write message
        buf.write_function_header(client, fn_type);
        buf.write_ub2(self.statement.cursor_id());
        buf.write_ub4(num_iters);
        buf.write_ub4(options_1);
        buf.write_ub4(options_2);
        let bind_indexes = self
            .statement
            .bind_indexes_for_execute(client.max_string_size(), true);
        if !bind_indexes.is_empty() {
            self.write_bind_params(buf, bind_indexes)?;
        }
        Ok(())
    }

    /// Creates a new execute message.
    pub(crate) fn new(
        statement: &'statement mut CachedStatement,
        params: BindParameters<'params>,
        parse_only: bool,
    ) -> Self {
        Self {
            parse_only,
            scroll_operation: false,
            batch_errors: false,
            array_dml_row_counts: false,
            data_types_message: None,
            num_execs: params.num_rows().try_into().unwrap(),
            autocommit: false,
            fetch_orientation: 0,
            fetch_pos: 0,
            statement,
            params,
        }
    }
}

impl Message for ExecuteMessage<'_, '_> {
    fn deserialize_describe_info(
        &mut self,
        client: &Client,
        resp: &mut Response,
        buf: &mut ReadBuffer,
        row_sink: &mut impl RowSink,
    ) -> Result<(), Error> {
        buf.read_bytes_with_length()?;
        self.statement.populate_from_describe_info(client, buf, row_sink)?;
        resp.set_num_columns(self.statement.out_metadata().len());
        row_sink.set_metadata(self.statement.out_metadata())?;
        Ok(())
    }

    fn deserialize_io_vector(
        &mut self,
        _client: &Client,
        resp: &mut Response,
        buf: &mut ReadBuffer,
    ) -> Result<(), Error> {
        let _flags = buf.read_u8()?;
        let _num_requests = buf.read_ub2()? as u32;
        let _num_iters = buf.read_ub4()?;
        let _num_binds = _num_iters * 256 + _num_requests;
        let _num_iters_this_time = buf.read_ub4()?;
        let _uac_buffer_length = buf.read_ub2()?;
        resp.read_bit_vector(buf)?;
        let _rowid: Option<Rowid> = {
            let num_bytes = buf.read_ub2()?;
            if num_bytes == 0 { None } else { Some(Rowid::deserialize(buf)?) }
        };
        self.statement.set_bind_directions(buf)
    }

    /// Deserialize the renegotiation that takes place when an ALTER SESSION
    /// SET CONTAINER statement is executed and the new PDB has different
    /// characteristics requiring renegotiation.
    fn deserialize_renegotiate(
        &mut self,
        client: &Client,
        resp: &mut Response,
        buf: &mut ReadBuffer,
    ) -> Result<(), Error> {
        self.data_types_message = Some(DataTypesMessage::new());
        ProtocolMessage::new().deserialize(client, resp, buf, &mut NoOpRowSink)
    }

    fn deserialize_return_parameters(
        &mut self,
        _client: &Client,
        resp: &mut Response,
        buf: &mut ReadBuffer,
    ) -> Result<(), Error> {
        for _ in 0..buf.read_ub2()? {
            buf.read_ub4()?; // al804l
        }
        let mut num_bytes = buf.read_ub2()?;
        if num_bytes > 0 {
            let _al8txl = buf.read_bytes(num_bytes.into())?;
        }
        let num_pairs = buf.read_ub2()?;
        resp.process_keyword_value_pairs(buf, num_pairs)?;
        num_bytes = buf.read_ub2()?;
        if num_bytes > 0 {
            let _registration = buf.read_bytes(num_bytes.into())?;
        }
        if self.array_dml_row_counts {
            todo!();
        }
        Ok(())
    }

    /// Deserializes a TTC row data message.
    fn deserialize_row_data(
        &mut self,
        client: &Client,
        resp: &mut Response,
        buf: &mut ReadBuffer,
        row_sink: &mut impl RowSink,
    ) -> Result<(), Error> {
        if row_sink.requires_metadata() {
            row_sink.set_metadata(self.statement.out_metadata())?;
        }
        resp.deserialize_row_data(
            buf,
            client,
            self.statement,
            row_sink,
            self.statement.is_query(),
        )
    }

    /// Deserializes one TTC message.
    fn deserialize_ttc_message(
        &mut self,
        client: &Client,
        resp: &mut Response,
        buf: &mut ReadBuffer,
        row_sink: &mut impl RowSink,
        message_type: u8,
    ) -> Result<(), Error> {
        if let Some(mut data_types_message) = self.data_types_message.take() {
            data_types_message.deserialize_ttc_message(
                client,
                resp,
                buf,
                row_sink,
                message_type,
            )
        } else {
            self.deserialize_ttc_message_common(
                client,
                resp,
                buf,
                row_sink,
                message_type,
            )
        }
    }

    /// Called after deserialization has taken place and performs bookkeeping
    /// on the statement. It also determines if an error took place or not. If
    /// a statement is executed and rows are fetched (or the end of fetch has
    /// been detected) then a define is not required, even if normally such a
    /// define would be required.
    fn post_deserialize(
        &mut self,
        client: &mut Client,
        resp: &mut Response,
        row_sink: &mut impl RowSink,
    ) -> Result<(), Error> {
        if row_sink.requires_metadata() {
            row_sink.set_metadata(self.statement.out_metadata())?;
        }
        self.statement.set_cursor_id(resp.get_cursor_id());
        self.statement.set_binds_not_changed();
        let result = resp.check_for_statement_error(client, self.statement);
        if self.statement.requires_define()
            && (resp.is_end_of_fetch()
                || resp.get_rowcount(self.statement) > 0)
        {
            self.statement.clear_requires_define();
        }
        result
    }

    /// Runs before deserialization takes place. Ensures that the size of the
    /// bit vector used for repeated values is correct, even when no describe
    /// info is returned (which is true for statements that have already been
    /// parsed before).
    fn pre_deserialize(&mut self, _client: &mut Client, resp: &mut Response) {
        resp.set_num_columns(self.statement.out_metadata().len());
    }

    /// Returns whether the message needs to be sent a second time in order to
    /// complete the execution. Currently this occurs when a define is required
    /// (LOB columns detected) or when renegotiation is required.
    fn resend_needed(&self) -> bool {
        self.data_types_message.is_some() || self.statement.requires_define()
    }

    fn serialize(
        &self,
        client: &Client,
        buf: &mut WriteBuffer,
    ) -> Result<(), Error> {
        if let Some(ref data_types_message) = self.data_types_message {
            data_types_message.serialize(client, buf)
        } else if !self.statement.has_cursor()
            || self.statement.sql().is_empty()
            || self.statement.no_prefetch()
            || self.statement.binds_changed()
            || self.parse_only
            || self.statement.requires_define()
            || self.statement.is_ddl()
        {
            self.write_full_execute(client, buf)
        } else {
            self.write_reexecute(client, buf)
        }
    }
}
