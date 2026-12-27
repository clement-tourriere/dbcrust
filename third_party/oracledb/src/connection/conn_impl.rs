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
// conn_impl.rs
//
// Defines the structure that implements connections. This is independent of
// the connection structure in order to allow for connections that are closed
// and for pooling connections.
//-----------------------------------------------------------------------------

use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use crate::bind_params::BindParameters;
use crate::break_handle::BreakHandle;
use crate::client::Client;
use crate::client::ClientRef;
use crate::config::Config;
use crate::cursor::Cursor;
use crate::db_info::DbInfo;
use crate::db_object::DbObjectType;
use crate::db_type::DbType;
use crate::db_value::ToDbValue;
use crate::end_user_security_context::EndUserSecurityContext;
use crate::error::Error;
use crate::exec_result::ExecBatchResult;
use crate::exec_result::ExecResult;
use crate::lob::Lob;
use crate::ora_version::OracleVersion;
use crate::row::Row;
use crate::statement::StatementBuilder;

pub(crate) struct ConnImpl {
    client_ref: ClientRef,
    db_info: DbInfo,
    returned_to_pool: Instant,
}

pub(crate) enum ConnImplStatus {
    Healthy,
    RequiresPing,
    RequiresClose,
}

impl ConnImpl {
    /// Returns the handle that interrupts the running call.
    pub(crate) fn break_handle(&self) -> Result<BreakHandle, Error> {
        Ok(self.client_ref.lock()?.break_handle())
    }

    /// Changes the password of the logged on user.
    pub(crate) fn change_password(
        &self,
        old_password: &str,
        new_password: &str,
    ) -> Result<(), Error> {
        self.client_ref.lock()?.change_password(old_password, new_password)
    }

    /// Clears Deep Data Security state from the underlying client/session.
    pub(crate) fn clear_end_user_security_context(&self) -> Result<(), Error> {
        self.client_ref.lock()?.clear_end_user_security_context();
        Ok(())
    }

    /// Closes the connection and makes it unsable now instead of when the
    /// connection is dropped.
    pub(crate) fn close(&mut self) -> Result<(), Error> {
        self.client_ref.lock()?.close()
    }

    /// Establishes a connection to the database and returns it.
    pub(crate) fn connect(
        config: Config,
        pool_id: String,
    ) -> Result<ConnImpl, Error> {
        config.validate()?;
        let mut client = Client::new(config, pool_id);
        let db_info = client.connect()?;
        let client_ref = std::sync::Arc::new(std::sync::Mutex::new(client));
        Ok(ConnImpl { client_ref, db_info, returned_to_pool: Instant::now() })
    }

    /// Creates an empty temporary BLOB, CLOB, or NCLOB.
    pub(crate) fn create_lob(
        &self,
        db_type: &'static DbType,
    ) -> Result<Lob, Error> {
        Lob::create_temp(self.client_ref.clone(), db_type)
    }

    /// Returns the current status of the connection.
    pub(crate) fn get_status(
        &self,
        ping_interval_opt: Option<Duration>,
    ) -> ConnImplStatus {
        if let Ok(client) = self.client_ref.lock()
            && client.requires_close()
        {
            ConnImplStatus::RequiresClose
        } else if let Some(ping_interval) = ping_interval_opt
            && self.returned_to_pool.elapsed() >= ping_interval
        {
            ConnImplStatus::RequiresPing
        } else {
            ConnImplStatus::Healthy
        }
    }

    /// Returns the named database object type.
    pub(crate) fn get_type(
        &self,
        name: &str,
    ) -> Result<Arc<DbObjectType>, Error> {
        self.client_ref.lock()?.get_type(&self.client_ref, name)
    }

    /// Sets Deep Data Security state on the underlying client/session.
    pub(crate) fn set_end_user_security_context(
        &self,
        context: EndUserSecurityContext,
    ) -> Result<(), Error> {
        self.client_ref.lock()?.set_end_user_security_context(context)
    }

    /// Sets the returned to pool instant which is used in pool management.
    pub(crate) fn set_returned_to_pool(&mut self) -> Result<(), Error> {
        self.client_ref.lock()?.end_request()?;
        self.returned_to_pool = Instant::now();
        Ok(())
    }

    /// Commits any pending transactions.
    pub fn commit(&self) -> Result<(), Error> {
        self.client_ref.lock()?.commit()
    }

    /// Executes a SQL statement against the database.
    pub fn execute(
        &self,
        sql: &str,
        params: &[&dyn ToDbValue],
    ) -> Result<ExecResult, Error> {
        self.statement(sql).build()?.execute(params)
    }

    /// Executes a SQL statement against the database multiple times in one
    /// round trip.
    pub fn execute_batch(
        &self,
        sql: &str,
        params: BindParameters,
    ) -> Result<ExecBatchResult, Error> {
        self.statement(sql).build()?.execute_batch(params)
    }

    /// Executes a SQL statement against the database using named parameters.
    pub fn execute_named(
        &self,
        sql: &str,
        params: &[(&str, &dyn ToDbValue)],
    ) -> Result<ExecResult, Error> {
        self.statement(sql).build()?.execute_named(params)
    }

    /// Returns the call timeout configured on the connection.
    pub fn get_call_timeout(&self) -> Result<Option<Duration>, Error> {
        self.client_ref.lock()?.get_call_timeout()
    }

    /// Returns the domain of the database.
    pub fn get_db_domain(&self) -> &str {
        self.db_info.get_db_domain()
    }

    /// Returns the name of the database.
    pub fn get_db_name(&self) -> &str {
        self.db_info.get_db_name()
    }

    /// Returns the instance ID used to connect to the database.
    pub fn get_instance_id(&self) -> usize {
        self.db_info.get_instance_id()
    }

    /// Returns the instance name used to connect to the database.
    pub fn get_instance_name(&self) -> &str {
        self.db_info.get_instance_name()
    }

    /// Returns the last warning returned by the database.
    pub fn get_last_warning(&self) -> Option<String> {
        if let Ok(client) = self.client_ref.lock() {
            client.get_last_warning()
        } else {
            None
        }
    }

    /// Returns the maximum number of bytes allowed to be used in identifiers.
    pub fn get_max_identifier_length(&self) -> usize {
        self.db_info.get_max_identifier_length()
    }

    /// Returns the maximum number of open cursors allowed by the database.
    pub fn get_max_open_cursors(&self) -> usize {
        self.db_info.get_max_open_cursors()
    }

    /// Returns the serial number of the connection to the database.
    pub fn get_serial_num(&self) -> Result<usize, Error> {
        Ok(self.client_ref.lock()?.get_serial_num())
    }

    /// Returns the version of the database.
    pub fn get_server_version(&self) -> OracleVersion {
        self.db_info.get_server_version()
    }

    /// Returns the service name used to connect to the database.
    pub fn get_service_name(&self) -> &str {
        self.db_info.get_service_name()
    }

    /// Returns the session id of the connection to the database.
    pub fn get_session_id(&self) -> Result<usize, Error> {
        Ok(self.client_ref.lock()?.get_session_id())
    }

    /// Pings the database.
    pub fn ping(&self) -> Result<(), Error> {
        self.client_ref.lock()?.ping()
    }

    /// Executes a query against the database.
    pub fn query(
        &self,
        sql: &str,
        params: &[&dyn ToDbValue],
    ) -> Result<Cursor, Error> {
        self.statement(sql).build()?.query(params)
    }

    #[cfg(feature = "arrow")]
    /// Performs a query against the database and returns an Arrow RecordBatch
    /// structure containing the data.
    pub fn query_arrow(
        &self,
        sql: &str,
        params: BindParameters,
    ) -> Result<arrow_array::RecordBatch, Error> {
        self.statement(sql).build()?.query_arrow(params)
    }

    #[cfg(feature = "arrow")]
    /// Executes a query and returns an Arrow record batch reader.
    pub fn query_arrow_batches<'params>(
        &self,
        sql: &str,
        params: BindParameters<'params>,
    ) -> Result<crate::ArrowBatchReader<'params>, Error> {
        self.statement(sql).build()?.query_arrow_batches(params)
    }

    /// Executes a query against the database using named parameters.
    pub fn query_named(
        &self,
        sql: &str,
        params: &[(&str, &dyn ToDbValue)],
    ) -> Result<Cursor, Error> {
        self.statement(sql).build()?.query_named(params)
    }

    /// Executes a query against the database.
    pub fn query_row(
        &self,
        sql: &str,
        params: &[&dyn ToDbValue],
    ) -> Result<Row, Error> {
        self.statement(sql)
            .prefetch_rows(1)
            .fetch_array_size(1)
            .build()?
            .query_row(params)
    }

    /// Executes a query against the database using named parameters.
    pub fn query_row_named(
        &self,
        sql: &str,
        params: &[(&str, &dyn ToDbValue)],
    ) -> Result<Row, Error> {
        self.statement(sql)
            .prefetch_rows(1)
            .fetch_array_size(1)
            .build()?
            .query_row_named(params)
    }

    /// Rolls back any pending transactions.
    pub fn rollback(&self) -> Result<(), Error> {
        self.client_ref.lock()?.rollback()
    }

    /// Sets the call timeout configured on the connection.
    pub fn set_call_timeout(
        &self,
        duration: Option<Duration>,
    ) -> Result<(), Error> {
        self.client_ref.lock()?.set_call_timeout(duration)
    }

    /// Sets the action associated with the connection. This is the same as
    /// calling dbms_application_info.set_action() but without executing a
    /// statement. The value is piggybacked to the database with the next
    /// network round trip.
    pub fn set_pending_action(&self, action: &str) -> Result<(), Error> {
        self.client_ref.lock()?.set_pending_action(action);
        Ok(())
    }

    /// Sets the client identifier associated with the connection. This is the
    /// same as calling dbms_application_info.set_client_identifier() but
    /// without executing a statement. The value is piggybacked to the database
    /// with the next network round trip.
    pub fn set_pending_client_identifier(
        &self,
        client_identifier: &str,
    ) -> Result<(), Error> {
        self.client_ref
            .lock()?
            .set_pending_client_identifier(client_identifier);
        Ok(())
    }

    /// Sets the client info associated with the connection. This is the same
    /// as calling dbms_application_info.set_client_info() but without
    /// executing a statement. The value is piggybacked to the database with
    /// the next network round trip.
    pub fn set_pending_client_info(
        &self,
        client_info: &str,
    ) -> Result<(), Error> {
        self.client_ref.lock()?.set_pending_client_info(client_info);
        Ok(())
    }

    /// Sets the database operation to be monitored in the database. This is
    /// the same as calling dbms_sql_monitor.begin_operation() but without
    /// executing a statement. The value is piggybacked to the database with
    /// the next network round trip.
    pub fn set_pending_db_op(&self, db_op: &str) -> Result<(), Error> {
        self.client_ref.lock()?.set_pending_db_op(db_op);
        Ok(())
    }

    /// Sets the module associated with the connection. This is the same as
    /// calling dbms_application_info.set_module() but without executing a
    /// statement. The value is piggybacked to the database with the next
    /// network round trip.
    pub fn set_pending_module(&self, db_op: &str) -> Result<(), Error> {
        self.client_ref.lock()?.set_pending_module(db_op);
        Ok(())
    }

    /// Creates a StatementBuilder structure which can be used to specify
    /// various statement options before a Statement is created.
    pub fn statement<'sql>(&self, sql: &'sql str) -> StatementBuilder<'sql> {
        StatementBuilder::new(&self.client_ref, sql)
    }
}

impl Drop for ConnImpl {
    fn drop(&mut self) {
        let _ = self.close();
    }
}
