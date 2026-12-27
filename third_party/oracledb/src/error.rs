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
// error.rs
//
// Defines the errors used by the driver.
//-----------------------------------------------------------------------------

use std::error;
use std::fmt;
use std::io;
use std::str;

use crate::db_type::DbType;
use crate::response::DbError;
use crate::response::ResponseLocation;

/// Types of errors returned by the library.
#[derive(Debug, PartialEq)]
#[non_exhaustive]
pub enum ErrorKind {
    ArrowOperation,
    AuthRequiresTcps,
    CallInterrupted,
    CallTimeoutExceeded,
    CannotConvertToArrowDecimal(String, u8, i8),
    ColumnTruncated(usize, usize),
    DbError(DbError),
    DeadConnection,
    EmptyStatement,
    EndUserSecurityContextRequiresTcps,
    IfileCycleDetected(String, String),
    IntegerTooLarge(usize, usize),
    InternalError(String),
    InvalidBindName(String),
    InvalidColumnIndex(usize),
    InvalidColumnName(String),
    InvalidConnectString(String, String),
    InvalidDbObjectTypeName(String),
    InvalidDescriptorNode(String, String),
    InvalidEncodedString,
    InvalidEncodedVector,
    InvalidEndUserSecurityContext(String),
    InvalidEndUserSecurityContextLength(usize),
    InvalidNetworkName(String),
    InvalidOracleNumber(String),
    InvalidOsonEncodedBytes,
    InvalidRedirect(String),
    InvalidServiceName(String, String, String, u16),
    InvalidSid(String, String, String, u16),
    ListenerRefusedConnection(String, String, u16, usize),
    LockPoisoned,
    MissingBindValue(String),
    NameHasEmbeddedQuotes,
    NoConfigDir,
    NoConnectString,
    NoCredentials,
    NoDataFound,
    NotConnected,
    NotImplemented(String),
    NumericConversion,
    OperationNotSupportedOnBfile,
    OperationOnlySupportedOnBfile,
    OutOfData,
    OutOfRange(String),
    ParseError(String, usize),
    PemFileOperation,
    PoolHasBusyConnections,
    PoolIncrementZero,
    PoolMaxInvalid,
    PoolNotOpen,
    PrivateKeyInvalid(String),
    ServerVersionNotSupported,
    StreamOperation,
    TlsOperation,
    TnsAliasNotFound(String, String),
    UnableToRecover,
    UnexpectedError,
    UnexpectedNegativeInteger,
    UnexpectedRefuse(String),
    UnexpectedResult,
    UnknownPacketType(u8),
    UnknownServerSidePiggyback(u8),
    UnknownTtcMessageType(u8, ResponseLocation),
    UnsupportedArrowType(String),
    UnsupportedConversion(String, String),
    UnsupportedDbType(&'static DbType),
    UnsupportedDeepDataSecurityFeature,
    UnsupportedObjectMetadataType(String),
    UnsupportedOsonNodeType(u8),
    UnsupportedOsonVersion(u8),
    UnsupportedTdsType(u8),
    UnsupportedVectorFormat(u8),
    UnsupportedVectorVersion(u8),
    ValueWasNull,
    WalletPasswordMissingOrInvalid(String, String),
    WalletPrivateKeyInvalid(String),
    WalletUnreadable(String),
    WrongArrowSchemaLength(usize, usize),
    WrongNumPositionalBinds(usize, usize),
}

struct ErrorInner {
    kind: ErrorKind,
    cause: Option<Box<dyn error::Error + Sync + Send>>,
    backtrace: std::backtrace::Backtrace,
}

/// Represents errors returned by the library.
pub struct Error(Box<ErrorInner>);

impl fmt::Debug for Error {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_struct("Error")
            .field("kind", &self.0.kind)
            .field("cause", &self.0.cause)
            .finish()?;
        if self.0.backtrace.status()
            == std::backtrace::BacktraceStatus::Captured
        {
            write!(fmt, "\n\nStack Backtrace:\n{}", self.0.backtrace)?;
        }
        Ok(())
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        if e.kind() == std::io::ErrorKind::WouldBlock
            || e.kind() == std::io::ErrorKind::TimedOut
        {
            Error::new(ErrorKind::CallTimeoutExceeded, None)
        } else if matches!(
            e.kind(),
            std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::NotConnected
                | std::io::ErrorKind::UnexpectedEof
        ) {
            Error::new(ErrorKind::DeadConnection, Some(Box::new(e)))
        } else {
            Error::new(ErrorKind::StreamOperation, Some(Box::new(e)))
        }
    }
}

impl From<std::str::Utf8Error> for Error {
    fn from(e: std::str::Utf8Error) -> Error {
        Self::new(ErrorKind::InvalidEncodedString, Some(Box::new(e)))
    }
}

impl From<std::num::TryFromIntError> for Error {
    fn from(e: std::num::TryFromIntError) -> Error {
        Self::new(ErrorKind::NumericConversion, Some(Box::new(e)))
    }
}

impl From<std::num::ParseFloatError> for Error {
    fn from(e: std::num::ParseFloatError) -> Error {
        Self::new(ErrorKind::NumericConversion, Some(Box::new(e)))
    }
}

impl From<std::num::ParseIntError> for Error {
    fn from(e: std::num::ParseIntError) -> Error {
        Self::new(ErrorKind::NumericConversion, Some(Box::new(e)))
    }
}

impl From<std::string::FromUtf8Error> for Error {
    fn from(e: std::string::FromUtf8Error) -> Error {
        Self::new(ErrorKind::InvalidEncodedString, Some(Box::new(e)))
    }
}

impl From<std::string::FromUtf16Error> for Error {
    fn from(e: std::string::FromUtf16Error) -> Error {
        Self::new(ErrorKind::InvalidEncodedString, Some(Box::new(e)))
    }
}

impl<T> From<std::sync::PoisonError<T>> for Error {
    fn from(_: std::sync::PoisonError<T>) -> Self {
        Self::new(ErrorKind::LockPoisoned, None)
    }
}

impl From<rustls::Error> for Error {
    fn from(e: rustls::Error) -> Error {
        Self::tls_operation(e)
    }
}

impl From<rustls::pki_types::pem::Error> for Error {
    fn from(e: rustls::pki_types::pem::Error) -> Error {
        Self::new(ErrorKind::PemFileOperation, Some(Box::new(e)))
    }
}

#[cfg(feature = "arrow")]
impl From<arrow_schema::ArrowError> for Error {
    fn from(e: arrow_schema::ArrowError) -> Self {
        Self::new(ErrorKind::ArrowOperation, Some(Box::new(e)))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0.kind {
            ErrorKind::ArrowOperation => {
                fmt.write_str("Arrow operation failed")?
            }
            ErrorKind::AuthRequiresTcps => fmt.write_str(
                "authentication requires use of the tcps protocol",
            )?,
            ErrorKind::CallInterrupted => {
                fmt.write_str("the call was interrupted")?
            }
            ErrorKind::CallTimeoutExceeded => {
                fmt.write_str("the configured call timeout was exceeded")?
            }
            ErrorKind::CannotConvertToArrowDecimal(num, precision, scale) => {
                write!(
                    fmt,
                    "{num} cannot be converted to an Apache Arrow \
                 decimal({precision}, {scale})"
                )?
            }
            ErrorKind::ColumnTruncated(col_value_size, actual_size) => write!(
                fmt,
                "column truncated to {col_value_size} bytes. \
                 Untruncated was {actual_size} bytes."
            )?,
            ErrorKind::DbError(db_error) => {
                fmt.write_str(db_error.message())?
            }
            ErrorKind::DeadConnection => {
                fmt.write_str("the database or network closed the connection")?
            }
            ErrorKind::EmptyStatement => {
                fmt.write_str("statement has no SQL text to execute")?
            }
            ErrorKind::EndUserSecurityContextRequiresTcps => fmt.write_str(
                "end_user_security_context requires use of the tcps protocol",
            )?,
            ErrorKind::IfileCycleDetected(
                including_file_name,
                included_file_name,
            ) => write!(
                fmt,
                "file \"{}\" includes file \"{}\" which forms a cycle",
                including_file_name, included_file_name
            )?,
            ErrorKind::IntegerTooLarge(max_size, actual_size) => write!(
                fmt,
                "internal error: read integer of length {actual_size} when \
                 expecting an integer of no more than length {max_size}"
            )?,
            ErrorKind::InternalError(error) => {
                write!(fmt, "internal error: {error}",)?
            }
            ErrorKind::InvalidBindName(name) => write!(
                fmt,
                "no bind placeholder named \":{name}\" was found \
                 in the SQL text"
            )?,
            ErrorKind::InvalidColumnIndex(index) => {
                write!(fmt, "invalid column index {} (zero-based)", index)?
            }
            ErrorKind::InvalidColumnName(name) => {
                write!(fmt, "invalid column name \"{}\"", name)?
            }
            ErrorKind::InvalidConnectString(connect_string, reason) => write!(
                fmt,
                "invalid connect string: {connect_string}: {reason}"
            )?,
            ErrorKind::InvalidDbObjectTypeName(name) => {
                write!(fmt, "{name} is not a valid object type name")?
            }
            ErrorKind::InvalidDescriptorNode(key, expected_type) => write!(
                fmt,
                "full descriptor node {key} is not a valid {expected_type}"
            )?,
            ErrorKind::InvalidEncodedString => {
                fmt.write_str("invalid encoded string")?
            }
            ErrorKind::InvalidEncodedVector => {
                write!(fmt, "invalid encoded vector")?
            }
            ErrorKind::InvalidEndUserSecurityContext(message) => {
                fmt.write_str(message)?
            }
            ErrorKind::InvalidEndUserSecurityContextLength(actual_length) => {
                write!(
                    fmt,
                    "end user security context is too long: {actual_length} \
                     bytes"
                )?
            }
            ErrorKind::InvalidNetworkName(value) => write!(
                fmt,
                "\"{value}\" includes characters that are not allowed"
            )?,
            ErrorKind::InvalidOracleNumber(v) => {
                write!(fmt, "invalid number {}", v)?
            }
            ErrorKind::InvalidOsonEncodedBytes => {
                fmt.write_str("invalid OSON encoded bytes")?
            }
            ErrorKind::InvalidRedirect(s) => {
                write!(fmt, "invalid redirect: {}", s)?
            }
            ErrorKind::InvalidServiceName(
                connection_id,
                service_name,
                host,
                port,
            ) => write!(
                fmt,
                "service \"{service_name}\" is not registered with the \
                 listener at host \"{host}\" port {port}. \
                 (Similar to ORA-12514) (CONNECTION_ID={connection_id})"
            )?,
            ErrorKind::InvalidSid(connection_id, sid, host, port) => write!(
                fmt,
                "SID \"{sid}\" is not registered with the listener at \
                 host \"{host}\" port {port}. (Similar to ORA-12505) \
                 (CONNECTION_ID={connection_id})"
            )?,
            ErrorKind::ListenerRefusedConnection(
                connection_id,
                host,
                port,
                error_num,
            ) => write!(
                fmt,
                "listener at host \"{host}\" port {port} refused \
                     connection. (Similar to ORA-{error_num}) \
                     (CONNECTION_ID={connection_id})"
            )?,
            ErrorKind::LockPoisoned => fmt.write_str("lock poisoned")?,
            ErrorKind::NumericConversion => {
                fmt.write_str("number conversion failed")?
            }
            ErrorKind::OutOfData => fmt.write_str("out of data")?,
            ErrorKind::OutOfRange(m) => write!(fmt, "{}", m)?,
            ErrorKind::ParseError(s, p) => {
                write!(fmt, "parse error at position {p} in text {s}")?
            }
            ErrorKind::MissingBindValue(name) => write!(
                fmt,
                "a bind variable replacement value for \
                placeholder \":{name}\" was not provided"
            )?,
            ErrorKind::NameHasEmbeddedQuotes => {
                fmt.write_str("name has embedded quotes")?
            }
            ErrorKind::NoConfigDir => {
                fmt.write_str("no configuration directory specified")?
            }
            ErrorKind::NoConnectString => {
                fmt.write_str("no connect string specified")?
            }
            ErrorKind::NoCredentials => {
                fmt.write_str("no credentials specified")?
            }
            ErrorKind::NoDataFound => fmt.write_str("no data found")?,
            ErrorKind::NotConnected => {
                fmt.write_str("not connected to database")?
            }
            ErrorKind::NotImplemented(feature) => {
                write!(fmt, "not implemented: {}", feature)?
            }
            ErrorKind::OperationNotSupportedOnBfile => {
                fmt.write_str("operation is not supported on BFILE LOBs")?
            }
            ErrorKind::OperationOnlySupportedOnBfile => {
                fmt.write_str("operation is only supported on BFILE LOBs")?
            }
            ErrorKind::PemFileOperation => {
                fmt.write_str("PEM file read operation failed")?
            }
            ErrorKind::PoolHasBusyConnections => fmt.write_str(
                "pool cannot be closed because connections are busy",
            )?,
            ErrorKind::PoolIncrementZero => fmt.write_str(
                "dynamically sized pools must have a non-zero increment",
            )?,
            ErrorKind::PoolMaxInvalid => fmt.write_str(
                "pool max connections must be greater or equal to pool min \
                 connections and must be non-zero",
            )?,
            ErrorKind::PoolNotOpen => fmt.write_str("pool is not open")?,
            ErrorKind::ServerVersionNotSupported => fmt.write_str(
                "connections to this database server are not supported",
            )?,
            ErrorKind::PrivateKeyInvalid(s) => write!(
                fmt,
                "private key for OCI IAM token authentication is invalid: {s}"
            )?,
            ErrorKind::StreamOperation => {
                fmt.write_str("stream operation failed")?
            }
            ErrorKind::TlsOperation => {
                fmt.write_str("TLS operation failed")?
            }
            ErrorKind::TnsAliasNotFound(file_name, alias) => {
                write!(fmt, "unable to find \"{}\" in {}", alias, file_name)?
            }
            ErrorKind::UnableToRecover => fmt.write_str(
                "unable to recover from error: connection has been closed",
            )?,
            ErrorKind::UnexpectedError => fmt.write_str("unexpected error")?,
            ErrorKind::UnexpectedNegativeInteger => fmt.write_str(
                "internal error: read a negative integer when expecting a \
                 positive integer",
            )?,
            ErrorKind::UnexpectedRefuse(connection_id) => write!(
                fmt,
                "the listener refused the connection but an \
                 unexpected error format was returned \
                 (CONNECTION_ID={connection_id})",
            )?,
            ErrorKind::UnexpectedResult => {
                fmt.write_str("unexpected result")?
            }
            ErrorKind::UnknownPacketType(packet_type) => write!(
                fmt,
                "internal error: unknown packet type {} in connect phase",
                packet_type
            )?,
            ErrorKind::UnknownServerSidePiggyback(opcode) => write!(
                fmt,
                "internal error: unknown server-side piggyback opcode {opcode}"
            )?,
            ErrorKind::UnknownTtcMessageType(ttc_message_type, location) => {
                write!(
                    fmt,
                    "internal error: unknown TTC message type {} at {}",
                    ttc_message_type, location
                )?
            }
            ErrorKind::UnsupportedArrowType(arrow_type) => {
                write!(fmt, "binding Arow type {}", arrow_type)?
            }
            ErrorKind::UnsupportedConversion(from_type, to_type) => write!(
                fmt,
                "unsupported conversion from {} to {}",
                from_type, to_type
            )?,
            ErrorKind::UnsupportedDbType(db_type) => {
                write!(fmt, "unsupported database type {}", db_type.name())?
            }
            ErrorKind::UnsupportedDeepDataSecurityFeature => fmt.write_str(
                "database does not support the Oracle Deep Data Security \
                 feature",
            )?,
            ErrorKind::UnsupportedObjectMetadataType(name) => write!(
                fmt,
                "datatype {name} is not supported in object metadata"
            )?,
            ErrorKind::UnsupportedOsonNodeType(node_type) => {
                write!(fmt, "unsupported OSON node type {node_type}")?
            }
            ErrorKind::UnsupportedOsonVersion(version) => {
                write!(fmt, "unsupported OSON version {version}")?
            }
            ErrorKind::UnsupportedTdsType(code) => {
                write!(fmt, "TDS type code {code} is not supported")?
            }
            ErrorKind::UnsupportedVectorFormat(vector_format) => {
                write!(fmt, "unsupported vector format {}", vector_format)?
            }
            ErrorKind::UnsupportedVectorVersion(version) => {
                write!(fmt, "unsupported version: {}", version)?
            }
            ErrorKind::ValueWasNull => {
                fmt.write_str("database value was null")?
            }
            ErrorKind::WalletPasswordMissingOrInvalid(name, message) => {
                write!(
                    fmt,
                    "password for wallet file {name} is missing or invalid: \
                    {message}"
                )?
            }
            ErrorKind::WalletPrivateKeyInvalid(m) => {
                write!(fmt, "private key in wallet is invalid: {m}")?
            }
            ErrorKind::WalletUnreadable(file_name) => {
                write!(fmt, "wallet with name {file_name} unreadable")?
            }
            ErrorKind::WrongArrowSchemaLength(
                num_schema_fields,
                num_fetched_columns,
            ) => write!(
                fmt,
                "requested Arrow schema has {num_schema_fields} fields \
                     but query returned {num_fetched_columns} columns",
            )?,
            ErrorKind::WrongNumPositionalBinds(expected_num, actual_num) => {
                write!(
                    fmt,
                    "{expected_num} positional bind values are required but \
                     {actual_num} were provided",
                )?
            }
        };
        Ok(())
    }
}

impl error::Error for Error {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        self.0.cause.as_deref().map(|cause| cause as &dyn error::Error)
    }
}

impl Error {
    fn new(
        kind: ErrorKind,
        cause: Option<Box<dyn error::Error + Sync + Send>>,
    ) -> Error {
        Error(Box::new(ErrorInner {
            kind,
            cause,
            backtrace: std::backtrace::Backtrace::capture(),
        }))
    }

    pub(crate) fn auth_requires_tcps() -> Self {
        Self::new(ErrorKind::AuthRequiresTcps, None)
    }

    pub(crate) fn call_interrupted() -> Self {
        Self::new(ErrorKind::CallInterrupted, None)
    }

    #[cfg(feature = "arrow")]
    pub(crate) fn cannot_convert_to_arrow_decimal(
        num: String,
        precision: u8,
        scale: i8,
    ) -> Self {
        Self::new(
            ErrorKind::CannotConvertToArrowDecimal(num, precision, scale),
            None,
        )
    }

    pub(crate) fn column_truncated(
        col_value_size: usize,
        actual_size: usize,
    ) -> Error {
        Error::new(
            ErrorKind::ColumnTruncated(col_value_size, actual_size),
            None,
        )
    }

    /// Returns an error raised by the database.
    pub(crate) fn db_error(db_error: DbError) -> Error {
        Error::new(ErrorKind::DbError(db_error), None)
    }

    /// Returns a dead connection error that took place because the network
    /// socket was closed.
    pub(crate) fn dead_connection() -> Error {
        Error::new(ErrorKind::DeadConnection, None)
    }

    /// Returns a dead connection error that took place because of a database
    /// error.
    pub(crate) fn dead_connection_from_db_error(cause: Error) -> Error {
        Error::new(ErrorKind::DeadConnection, Some(Box::new(cause)))
    }

    /// Creates an error for an empty statement, that is, a statement with no
    /// SQL text and no cursor associated it it.
    pub(crate) fn empty_statement() -> Self {
        Self::new(ErrorKind::EmptyStatement, None)
    }

    /// Creates an error for attempting Deep Data Security over a non-TCPS
    /// connection.
    pub(crate) fn end_user_security_context_requires_tcps() -> Error {
        Error::new(ErrorKind::EndUserSecurityContextRequiresTcps, None)
    }

    pub(crate) fn ifile_cycle_detected(
        including_file_name: String,
        included_file_name: String,
    ) -> Error {
        Error::new(
            ErrorKind::IfileCycleDetected(
                including_file_name,
                included_file_name,
            ),
            None,
        )
    }

    pub(crate) fn integer_too_large(
        max_size: usize,
        actual_size: usize,
    ) -> Error {
        Error::new(ErrorKind::IntegerTooLarge(max_size, actual_size), None)
    }

    pub(crate) fn internal_error(message: impl Into<String>) -> Error {
        Error::new(ErrorKind::InternalError(message.into()), None)
    }

    pub(crate) fn invalid_bind_name(name: &str) -> Error {
        Error::new(ErrorKind::InvalidBindName(name.to_string()), None)
    }

    pub(crate) fn invalid_column_index(index: usize) -> Error {
        Error::new(ErrorKind::InvalidColumnIndex(index), None)
    }

    pub(crate) fn invalid_column_name(name: &str) -> Error {
        Error::new(ErrorKind::InvalidColumnName(name.to_string()), None)
    }

    pub(crate) fn invalid_connect_string(
        connect_string: &str,
        reason: &str,
    ) -> Error {
        Error::new(
            ErrorKind::InvalidConnectString(
                connect_string.to_string(),
                reason.to_string(),
            ),
            None,
        )
    }

    /// Creates an error for a name that does not identify a database object
    /// type.
    pub(crate) fn invalid_db_object_type_name(name: &str) -> Error {
        Error::new(ErrorKind::InvalidDbObjectTypeName(name.to_string()), None)
    }

    pub(crate) fn invalid_descriptor_node(
        key: String,
        expected_type: String,
    ) -> Error {
        Error::new(ErrorKind::InvalidDescriptorNode(key, expected_type), None)
    }

    pub(crate) fn invalid_encoded_vector() -> Error {
        Error::new(ErrorKind::InvalidEncodedVector, None)
    }

    /// Creates an error for invalid Deep Data Security context input.
    pub(crate) fn invalid_end_user_security_context(message: &str) -> Error {
        Error::new(
            ErrorKind::InvalidEndUserSecurityContext(message.to_string()),
            None,
        )
    }

    /// Creates an error for a Deep Data Security context payload that exceeds
    /// protocol limits.
    pub(crate) fn invalid_end_user_security_context_length(
        length: usize,
    ) -> Error {
        Error::new(
            ErrorKind::InvalidEndUserSecurityContextLength(length),
            None,
        )
    }

    pub(crate) fn invalid_network_name(value: String) -> Error {
        Error::new(ErrorKind::InvalidNetworkName(value), None)
    }

    pub(crate) fn invalid_oracle_number(v: String) -> Error {
        Error::new(ErrorKind::InvalidOracleNumber(v), None)
    }

    pub(crate) fn invalid_oson_encoded_bytes() -> Error {
        Error::new(ErrorKind::InvalidOsonEncodedBytes, None)
    }

    pub(crate) fn invalid_redirect(data: &str) -> Error {
        Error::new(ErrorKind::InvalidRedirect(data.to_string()), None)
    }

    pub(crate) fn invalid_service_name(
        connection_id: String,
        service_name: String,
        host: String,
        port: u16,
    ) -> Error {
        Error::new(
            ErrorKind::InvalidServiceName(
                connection_id,
                service_name,
                host,
                port,
            ),
            None,
        )
    }

    pub(crate) fn invalid_sid(
        connection_id: String,
        sid: String,
        host: String,
        port: u16,
    ) -> Error {
        Error::new(ErrorKind::InvalidSid(connection_id, sid, host, port), None)
    }

    /// Returns a boolean indicating if the error is a call timeout exceeded
    /// error.
    pub(crate) fn is_call_interrupted(&self) -> bool {
        self.kind() == &ErrorKind::CallInterrupted
    }

    pub(crate) fn is_call_timeout_exceeded(&self) -> bool {
        self.kind() == &ErrorKind::CallTimeoutExceeded
    }

    /// Returns a boolean indicating if the error is an out of data error.
    pub(crate) fn is_out_of_data(&self) -> bool {
        self.kind() == &ErrorKind::OutOfData
    }

    pub(crate) fn listener_refused_connection(
        connection_id: String,
        host: String,
        port: u16,
        error_num: usize,
    ) -> Error {
        Error::new(
            ErrorKind::ListenerRefusedConnection(
                connection_id,
                host,
                port,
                error_num,
            ),
            None,
        )
    }

    pub(crate) fn missing_bind_value(name: &str) -> Error {
        Error::new(ErrorKind::MissingBindValue(name.to_string()), None)
    }

    pub(crate) fn name_has_embedded_quotes() -> Error {
        Error::new(ErrorKind::NameHasEmbeddedQuotes, None)
    }

    pub(crate) fn no_config_dir() -> Error {
        Error::new(ErrorKind::NoConfigDir, None)
    }

    pub(crate) fn no_connect_string() -> Error {
        Error::new(ErrorKind::NoConnectString, None)
    }

    pub(crate) fn no_credentials() -> Error {
        Error::new(ErrorKind::NoCredentials, None)
    }

    pub(crate) fn no_data_found() -> Error {
        Error::new(ErrorKind::NoDataFound, None)
    }

    pub(crate) fn not_connected() -> Error {
        Error::new(ErrorKind::NotConnected, None)
    }

    pub(crate) fn not_implemented(feature: impl Into<String>) -> Error {
        Error::new(ErrorKind::NotImplemented(feature.into()), None)
    }

    pub(crate) fn operation_not_supported_on_bfile() -> Error {
        Error::new(ErrorKind::OperationNotSupportedOnBfile, None)
    }

    pub(crate) fn operation_only_supported_on_bfile() -> Error {
        Error::new(ErrorKind::OperationOnlySupportedOnBfile, None)
    }

    pub(crate) fn out_of_data() -> Error {
        Error::new(ErrorKind::OutOfData, None)
    }

    pub(crate) fn out_of_range(m: impl Into<String>) -> Error {
        Error::new(ErrorKind::OutOfRange(m.into()), None)
    }

    pub(crate) fn parse_error(s: String, p: usize) -> Error {
        Error::new(ErrorKind::ParseError(s, p), None)
    }

    pub(crate) fn pool_has_busy_connections() -> Error {
        Error::new(ErrorKind::PoolHasBusyConnections, None)
    }

    pub(crate) fn pool_increment_zero() -> Error {
        Error::new(ErrorKind::PoolIncrementZero, None)
    }

    pub(crate) fn pool_max_invalid() -> Error {
        Error::new(ErrorKind::PoolMaxInvalid, None)
    }

    pub(crate) fn pool_not_open() -> Error {
        Error::new(ErrorKind::PoolNotOpen, None)
    }

    pub(crate) fn private_key_invalid(reason: String) -> Error {
        Error::new(ErrorKind::PrivateKeyInvalid(reason), None)
    }

    pub(crate) fn server_version_not_supported() -> Error {
        Error::new(ErrorKind::ServerVersionNotSupported, None)
    }

    pub(crate) fn tls_operation(e: rustls::Error) -> Error {
        Error::new(ErrorKind::TlsOperation, Some(Box::new(e)))
    }

    pub(crate) fn tns_alias_not_found(
        file_name: String,
        alias: String,
    ) -> Error {
        Error::new(ErrorKind::TnsAliasNotFound(file_name, alias), None)
    }

    pub(crate) fn unable_to_recover() -> Error {
        Error::new(ErrorKind::UnableToRecover, None)
    }

    pub(crate) fn unexpected_error(
        e: Box<dyn error::Error + Sync + Send>,
    ) -> Error {
        Error::new(ErrorKind::UnexpectedError, Some(e))
    }

    pub(crate) fn unexpected_negative_integer() -> Error {
        Error::new(ErrorKind::UnexpectedNegativeInteger, None)
    }

    pub(crate) fn unexpected_refuse(connection_id: String) -> Error {
        Error::new(ErrorKind::UnexpectedRefuse(connection_id), None)
    }

    pub(crate) fn unexpected_result() -> Error {
        Error::new(ErrorKind::UnexpectedResult, None)
    }

    pub(crate) fn unknown_packet_type(packet_type: u8) -> Error {
        Error::new(ErrorKind::UnknownPacketType(packet_type), None)
    }

    pub(crate) fn unknown_server_side_piggyback(opcode: u8) -> Error {
        Error::new(ErrorKind::UnknownServerSidePiggyback(opcode), None)
    }

    pub(crate) fn unknown_ttc_message_type(
        ttc_message_type: u8,
        location: ResponseLocation,
    ) -> Error {
        Error::new(
            ErrorKind::UnknownTtcMessageType(ttc_message_type, location),
            None,
        )
    }

    #[cfg(feature = "arrow")]
    pub(crate) fn unsupported_arrow_type(arrow_type: String) -> Error {
        Error::new(ErrorKind::UnsupportedArrowType(arrow_type), None)
    }

    pub(crate) fn unsupported_conversion(
        from_type: &str,
        to_type: &str,
    ) -> Error {
        Error::new(
            ErrorKind::UnsupportedConversion(
                from_type.to_string(),
                to_type.to_string(),
            ),
            None,
        )
    }

    pub(crate) fn unsupported_db_type(db_type: &'static DbType) -> Error {
        Error::new(ErrorKind::UnsupportedDbType(db_type), None)
    }

    /// Creates an error for a server that does not support Deep Data Security.
    pub(crate) fn unsupported_deep_data_security_feature() -> Error {
        Error::new(ErrorKind::UnsupportedDeepDataSecurityFeature, None)
    }

    /// Creates an error for an unsupported dictionary datatype name.
    pub(crate) fn unsupported_object_metadata_type(name: &str) -> Error {
        Error::new(
            ErrorKind::UnsupportedObjectMetadataType(name.to_string()),
            None,
        )
    }

    pub(crate) fn unsupported_oson_node_type(node_type: u8) -> Error {
        Error::new(ErrorKind::UnsupportedOsonNodeType(node_type), None)
    }

    pub(crate) fn unsupported_oson_version(version: u8) -> Error {
        Error::new(ErrorKind::UnsupportedOsonVersion(version), None)
    }

    /// Creates an error for an unsupported type descriptor code.
    pub(crate) fn unsupported_tds_type(code: u8) -> Error {
        Error::new(ErrorKind::UnsupportedTdsType(code), None)
    }

    pub(crate) fn unsupported_vector_format(vector_format: u8) -> Error {
        Error::new(ErrorKind::UnsupportedVectorFormat(vector_format), None)
    }

    pub(crate) fn unsupported_vector_version(version: u8) -> Error {
        Error::new(ErrorKind::UnsupportedVectorVersion(version), None)
    }

    pub(crate) fn value_was_null() -> Error {
        Error::new(ErrorKind::ValueWasNull, None)
    }

    pub(crate) fn wallet_password_missing_or_invalid(
        name: String,
        message: String,
    ) -> Error {
        Error::new(
            ErrorKind::WalletPasswordMissingOrInvalid(name, message),
            None,
        )
    }

    pub(crate) fn wallet_missing(e: io::Error, file_name: String) -> Error {
        Error::new(ErrorKind::WalletUnreadable(file_name), Some(Box::new(e)))
    }

    pub(crate) fn wallet_private_key_invalid(reason: String) -> Error {
        Error::new(ErrorKind::WalletPrivateKeyInvalid(reason), None)
    }

    #[cfg(feature = "arrow")]
    pub(crate) fn wrong_arrow_schema_length(
        num_schema_fields: usize,
        num_fetched_columns: usize,
    ) -> Self {
        Self::new(
            ErrorKind::WrongArrowSchemaLength(
                num_schema_fields,
                num_fetched_columns,
            ),
            None,
        )
    }

    pub(crate) fn wrong_num_positional_binds(
        expected_num: usize,
        actual_num: usize,
    ) -> Error {
        Error::new(
            ErrorKind::WrongNumPositionalBinds(expected_num, actual_num),
            None,
        )
    }

    /// Returns the database error, if applicable.
    pub fn db_error_code(&self) -> Option<usize> {
        match self.kind() {
            ErrorKind::DbError(error) => Some(error.code()),
            _ => None,
        }
    }

    /// Returns the kind of error.
    pub fn kind(&self) -> &ErrorKind {
        &self.0.kind
    }
}
