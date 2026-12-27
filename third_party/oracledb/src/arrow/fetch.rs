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
// fetch.rs
//
// Defines support for fetching query results as Arrow record batches.
//-----------------------------------------------------------------------------

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;

use arrow_array::ArrayRef;
use arrow_array::ArrowPrimitiveType;
use arrow_array::RecordBatch;
use arrow_array::RecordBatchReader;
use arrow_array::builder::ArrayBuilder;
use arrow_array::builder::BinaryBuilder;
use arrow_array::builder::BooleanBuilder;
use arrow_array::builder::Decimal128Builder;
use arrow_array::builder::Decimal256Builder;
use arrow_array::builder::Float32Builder;
use arrow_array::builder::Float64Builder;
use arrow_array::builder::GenericByteBuilder;
use arrow_array::builder::Int8Builder;
use arrow_array::builder::Int16Builder;
use arrow_array::builder::Int32Builder;
use arrow_array::builder::Int64Builder;
use arrow_array::builder::IntervalMonthDayNanoBuilder;
use arrow_array::builder::LargeBinaryBuilder;
use arrow_array::builder::LargeStringBuilder;
use arrow_array::builder::PrimitiveBuilder;
use arrow_array::builder::StringBuilder;
use arrow_array::builder::TimestampMicrosecondBuilder;
use arrow_array::builder::TimestampMillisecondBuilder;
use arrow_array::builder::TimestampNanosecondBuilder;
use arrow_array::builder::TimestampSecondBuilder;
use arrow_array::builder::UInt8Builder;
use arrow_array::builder::UInt16Builder;
use arrow_array::builder::UInt32Builder;
use arrow_array::builder::UInt64Builder;
use arrow_array::types::ByteArrayType;
use arrow_array::types::Decimal128Type;
use arrow_array::types::Decimal256Type;
use arrow_array::types::IntervalMonthDayNano;
use arrow_array::types::IntervalMonthDayNanoType;
use arrow_array::types::validate_decimal_precision_and_scale;
use arrow_schema::ArrowError;
use arrow_schema::DataType;
use arrow_schema::Field;
use arrow_schema::FieldRef;
use arrow_schema::IntervalUnit;
use arrow_schema::Schema;
use arrow_schema::SchemaRef;
use arrow_schema::TimeUnit;

use crate::bind_params::BindParameters;
use crate::client::Client;
use crate::client::ClientRef;
use crate::constants;
use crate::db_object::DbObjectType;
use crate::db_object::DbObjectTypeIdentity;
use crate::error::Error;
use crate::metadata::Metadata;
use crate::ora_type::OracleIntervalDS;
use crate::ora_type::OracleIntervalYM;
use crate::ora_type::OracleNumber;
use crate::ora_type::OracleTimestamp;
use crate::read_buffer::FromBuf;
use crate::row::Row;
use crate::row_sink::RowSink;
use crate::row_sink::RowSinkCore;
use crate::statement::Statement;
use crate::wire_value::WireValue;

type ArrowI256 = <Decimal256Type as ArrowPrimitiveType>::Native;

/// Streams query results as Arrow record batches.
///
/// Created by
/// [Connection::query_arrow_batches()](crate::Connection::query_arrow_batches)
/// or [Statement::query_arrow_batches()].
///
/// Implements Arrow's [RecordBatchReader] interface, which exposes a schema
/// and yields one [RecordBatch] at a time. Use it to process query results
/// incrementally instead of collecting the full result into one batch.
///
/// The schema is available before iteration. Use
/// [crate::StatementBuilder::arrow_batch_size()] to control output batch size.
/// The default output batch size is 1,024 rows. Errors are returned as
/// [ArrowError::ExternalError] containing the original [Error].
pub struct ArrowBatchReader<'params> {
    statement: Statement,
    params: BindParameters<'params>,
    param_index: usize,
    row_sink: ArrowRowSink,
    executed: bool,
    end_of_fetch: bool,
}

impl<'params> ArrowBatchReader<'params> {
    /// Discards any remaining data that is to be fetched.
    fn discard_data(&mut self) {
        self.param_index = self.params.num_rows();
        self.end_of_fetch = true;
        self.row_sink.discard_data();
    }

    /// Fills an output batch with fetched rows. There are two possibilities
    /// for how output batches are determined:
    ///     - all rows from all inputs are placed in one batch
    ///     - rows from all inputs are split into chunks corresponding to the
    ///       specified batch size
    fn get_next_batch(&mut self) -> Result<RecordBatch, Error> {
        loop {
            // if a batch has been cached previously, return it
            if let Some(batch) = self.row_sink.get_cached_batch() {
                return Ok(batch);
            }

            // if no more parameters need to be processed and the current
            // execution has reached the end of fetch, no more rows will be
            // fetched
            if self.param_index == self.params.num_rows() && self.end_of_fetch
            {
                break;
            }

            // perform execute of current parameter, if that has not been done
            // yet
            if !self.executed {
                let response = self.statement.get_execute_response(
                    self.params.slice(self.param_index, 1),
                    &mut self.row_sink,
                    false,
                )?;
                self.end_of_fetch = response.is_end_of_fetch();
                self.executed = !self.end_of_fetch;
                self.param_index += 1;
            } else {
                let response = self.statement.fetch(&mut self.row_sink)?;
                self.end_of_fetch = response.is_end_of_fetch();
            }
        }
        self.row_sink.get_final_batch()
    }

    /// Returns whether any more batches remain. This is true if there are
    /// pending batches, pending fetches or pending inputs.
    fn has_more_batches(&self) -> bool {
        !self.row_sink.cached_batches.is_empty()
            || self.row_sink.pending_row_count() > 0
            || !self.end_of_fetch
            || self.param_index < self.params.num_rows()
    }

    /// Collects all responses into one batch without concatenating arrays.
    pub(crate) fn into_single_batch(mut self) -> Result<RecordBatch, Error> {
        self.row_sink.single_batch = true;
        self.get_next_batch()
    }

    /// Executes the first set of parameters and determines the schema.
    pub(crate) fn new(
        mut statement: Statement,
        params: BindParameters<'params>,
    ) -> Result<Self, Error> {
        let mut row_sink = ArrowRowSink::new(&statement);
        let response = statement.get_execute_response(
            params.slice(0, 1),
            &mut row_sink,
            false,
        )?;
        let end_of_fetch = response.is_end_of_fetch();
        Ok(Self {
            statement,
            params,
            param_index: 1,
            row_sink,
            executed: !end_of_fetch,
            end_of_fetch,
        })
    }

    /// Returns the database column metadata, available before the first batch.
    pub fn columns(&self) -> &[Metadata] {
        self.row_sink.get_metadata()
    }

    /// Returns the Arrow schema, available before the first batch.
    pub fn schema(&self) -> SchemaRef {
        self.row_sink.schema.as_ref().cloned().unwrap()
    }
}

impl Iterator for ArrowBatchReader<'_> {
    type Item = Result<RecordBatch, ArrowError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.has_more_batches() {
            Some(self.get_next_batch().map_err(|error| {
                self.discard_data();
                ArrowError::ExternalError(Box::new(error))
            }))
        } else {
            None
        }
    }
}

impl RecordBatchReader for ArrowBatchReader<'_> {
    fn schema(&self) -> SchemaRef {
        ArrowBatchReader::schema(self)
    }
}

/// Returns the default schema to use for fetching data in the Arrow format.
fn default_schema(columns: &[Metadata]) -> Result<Schema, Error> {
    let mut fields: Vec<Field> = Vec::with_capacity(columns.len());
    for col in columns {
        let data_type = default_type(col)?;
        let metadata =
            HashMap::from([("oracle.type-name".to_string(), col.data_type())]);
        fields.push(
            Field::new(col.name(), data_type, col.nullable())
                .with_metadata(metadata),
        );
    }
    Ok(Schema::new(fields))
}

/// Returns the default type to use for fetching data in the Arrow format.
fn default_type(col: &Metadata) -> Result<DataType, Error> {
    let db_type = col.db_type();
    if db_type == crate::DB_TYPE_LONG
        || db_type == crate::DB_TYPE_LONG_NVARCHAR
    {
        Ok(DataType::LargeUtf8)
    } else if db_type == crate::DB_TYPE_LONG_RAW {
        Ok(DataType::LargeBinary)
    } else if db_type.is_string_type() {
        Ok(DataType::Utf8)
    } else if db_type.is_binary_type() {
        Ok(DataType::Binary)
    } else if col.db_type().is_date_type() {
        let unit = match col.scale() {
            0 => TimeUnit::Second,
            1..=3 => TimeUnit::Millisecond,
            4..=6 => TimeUnit::Microsecond,
            _ => TimeUnit::Nanosecond,
        };
        let timezone = match db_type.ora_type_num {
            constants::ORA_TYPE_NUM_TIMESTAMP_TZ
            | constants::ORA_TYPE_NUM_TIMESTAMP_LTZ => Some("UTC".into()),
            _ => None,
        };
        Ok(DataType::Timestamp(unit, timezone))
    } else {
        match col.db_type().ora_type_num {
            constants::ORA_TYPE_NUM_BINARY_DOUBLE => Ok(DataType::Float64),
            constants::ORA_TYPE_NUM_BINARY_FLOAT => Ok(DataType::Float32),
            constants::ORA_TYPE_NUM_INTERVAL_DS
            | constants::ORA_TYPE_NUM_INTERVAL_YM => {
                Ok(DataType::Interval(IntervalUnit::MonthDayNano))
            }
            constants::ORA_TYPE_NUM_BOOLEAN => Ok(DataType::Boolean),
            constants::ORA_TYPE_NUM_NUMBER => {
                let precision = col.precision();
                let scale = col.scale();
                // Arrow decimal values require a fixed precision and scale.
                // Oracle uses a precision of 0 to indicate that the precision
                // and scale of the stored numbers may vary. Arrow decimal
                // values also require that the absolute value of the scale
                // does not exceed precision. If these constraints are not met
                // then Float64 is used instead.
                if precision == 0 || scale.unsigned_abs() > precision {
                    Ok(DataType::Float64)
                } else if scale != 0 || precision > 18 {
                    Ok(DataType::Decimal128(precision, scale))
                } else if precision <= 2 {
                    Ok(DataType::Int8)
                } else if precision <= 4 {
                    Ok(DataType::Int16)
                } else if precision <= 9 {
                    Ok(DataType::Int32)
                } else {
                    Ok(DataType::Int64)
                }
            }
            _ => Err(Error::unsupported_db_type(col.db_type())),
        }
    }
}

/// Validates that an Oracle result column supports the requested Arrow type.
fn validate_fetch_type(column: &Metadata, field: &Field) -> Result<(), Error> {
    let data_type = field.data_type();
    if let DataType::Decimal128(precision, scale) = data_type {
        validate_decimal_precision_and_scale::<Decimal128Type>(
            *precision, *scale,
        )?;
    }
    if let DataType::Decimal256(precision, scale) = data_type {
        validate_decimal_precision_and_scale::<Decimal256Type>(
            *precision, *scale,
        )?;
    }
    let db_type = column.db_type();
    let is_compatible = if db_type == crate::DB_TYPE_NUMBER {
        matches!(
            data_type,
            DataType::Decimal128(_, _)
                | DataType::Decimal256(_, _)
                | DataType::Float32
                | DataType::Float64
                | DataType::Int8
                | DataType::Int16
                | DataType::Int32
                | DataType::Int64
                | DataType::UInt8
                | DataType::UInt16
                | DataType::UInt32
                | DataType::UInt64
                | DataType::Utf8
                | DataType::LargeUtf8
        )
    } else if db_type.is_binary_type() {
        matches!(data_type, DataType::Binary | DataType::LargeBinary)
    } else if db_type == crate::DB_TYPE_BOOLEAN {
        matches!(data_type, DataType::Boolean)
    } else if db_type == crate::DB_TYPE_INTERVAL_DS
        || db_type == crate::DB_TYPE_INTERVAL_YM
    {
        matches!(data_type, DataType::Interval(IntervalUnit::MonthDayNano))
    } else if db_type.is_date_type() {
        matches!(data_type, DataType::Timestamp(_, _))
    } else if db_type.is_string_type() {
        matches!(data_type, DataType::Utf8 | DataType::LargeUtf8)
    } else if db_type == crate::DB_TYPE_BINARY_FLOAT {
        matches!(data_type, DataType::Float32)
    } else if db_type == crate::DB_TYPE_BINARY_DOUBLE {
        matches!(data_type, DataType::Float64)
    } else {
        false
    };
    if is_compatible {
        Ok(())
    } else {
        Err(Error::unsupported_conversion(
            &format!("{} column {}", column.data_type(), field.name()),
            &data_type.to_string(),
        ))
    }
}

struct ArrowRowSink {
    core: RowSinkCore,
    schema: Option<SchemaRef>,
    columns: Vec<Column>,
    batch_size: usize,
    single_batch: bool,
    requested_schema: Option<SchemaRef>,
    cached_batches: VecDeque<RecordBatch>,
}

impl RowSink for ArrowRowSink {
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
        _client: &Client,
        data: &mut Vec<WireValue<'_>>,
    ) -> Result<(), Error> {
        if !self.single_batch && self.pending_row_count() == self.batch_size {
            let batch = self.create_batch(false)?;
            self.cached_batches.push_back(batch);
        }
        for (value, column) in data.drain(..).zip(self.columns.iter_mut()) {
            column.append_value(value)?;
        }
        Ok(())
    }

    fn put_row_data_buffer(&mut self, data: Vec<WireValue<'_>>) {
        self.core.put_row_data_buffer(data);
    }

    fn requires_metadata(&self) -> bool {
        self.schema.is_none()
    }

    fn set_metadata(&mut self, metadata: &[Metadata]) -> Result<(), Error> {
        self.core.set_metadata(metadata);
        if let Some(schema) = self.requested_schema.take() {
            if schema.fields().len() != metadata.len() {
                return Err(Error::wrong_arrow_schema_length(
                    schema.fields().len(),
                    metadata.len(),
                ));
            }
            for (column, field) in metadata.iter().zip(schema.fields()) {
                validate_fetch_type(column, field)?;
            }
            self.schema = Some(schema)
        } else {
            self.schema = Some(Arc::new(default_schema(metadata)?));
        }
        self.columns = self
            .schema
            .as_ref()
            .unwrap()
            .fields()
            .iter()
            .zip(metadata.iter())
            .map(|(f, m)| Column::new(f.clone(), m.clone()))
            .collect::<Result<Vec<Column>, _>>()?;
        Ok(())
    }

    fn take_row_data_buffer(&mut self) -> Vec<WireValue<'static>> {
        self.core.take_row_data_buffer()
    }

    fn take_rows(
        &mut self,
        _client_ref: &ClientRef,
        _end_of_fetch: bool,
    ) -> Result<Vec<Row>, Error> {
        unreachable!("Arrow never builds rows but only populate arrays");
    }
}

impl ArrowRowSink {
    /// Creates the RecordBatch and returns it.
    fn create_batch(&mut self, is_final: bool) -> Result<RecordBatch, Error> {
        let schema = self.schema.as_ref().cloned().unwrap();
        let arrays: Vec<ArrayRef> =
            self.columns.iter_mut().map(|c| c.flush(is_final)).collect();
        Ok(RecordBatch::try_new(schema, arrays)?)
    }

    /// Discards any remaining data that is to be fetched.
    fn discard_data(&mut self) {
        self.cached_batches.clear();
        for column in self.columns.iter_mut() {
            column.builder.finish();
        }
    }

    /// Gets the next cached batch from the list of cached batches.
    fn get_cached_batch(&mut self) -> Option<RecordBatch> {
        self.cached_batches.pop_front()
    }

    /// Returns the metadata for the columns being fetched.
    pub(crate) fn get_metadata(&self) -> &[Metadata] {
        self.core.get_metadata()
    }

    /// Returns the final batch.
    fn get_final_batch(&mut self) -> Result<RecordBatch, Error> {
        self.create_batch(true)
    }

    /// Creates a new Arrow row sink.
    fn new(statement: &Statement) -> Self {
        Self {
            core: RowSinkCore::new(),
            schema: None,
            requested_schema: statement.options().requested_schema().cloned(),
            batch_size: statement.options().arrow_batch_size(),
            single_batch: false,
            columns: Vec::new(),
            cached_batches: VecDeque::new(),
        }
    }

    /// Returns the number of rows that are currently pending.
    fn pending_row_count(&self) -> usize {
        self.columns.first().map_or(0, |c| c.builder.len())
    }
}

enum ColumnBuilder {
    Binary(BinaryBuilder),
    Boolean(BooleanBuilder),
    Decimal128(Decimal128Builder, u8, i8),
    Decimal256(Decimal256Builder, u8, i8),
    Float32(Float32Builder),
    Float64(Float64Builder),
    Int8(Int8Builder),
    Int16(Int16Builder),
    Int32(Int32Builder),
    Int64(Int64Builder),
    IntervalMonthDayNano(IntervalMonthDayNanoBuilder),
    LargeBinary(LargeBinaryBuilder),
    LargeString(LargeStringBuilder),
    String(StringBuilder),
    TimestampMicrosecond(TimestampMicrosecondBuilder),
    TimestampMillisecond(TimestampMillisecondBuilder),
    TimestampNanosecond(TimestampNanosecondBuilder),
    TimestampSecond(TimestampSecondBuilder),
    UInt8(UInt8Builder),
    UInt16(UInt16Builder),
    UInt32(UInt32Builder),
    UInt64(UInt64Builder),
}

impl ColumnBuilder {
    /// Appends the last value that was taken as a snapshot from the previous
    /// builder.
    fn append_last_value(&mut self, value: &ArrowValue) -> Result<(), Error> {
        match value {
            ArrowValue::Empty => {
                return Err(Error::internal_error(
                    "cannot duplicate previous cell as no prior rows exist",
                ));
            }
            ArrowValue::Null => {
                self.append_null();
                return Ok(());
            }
            _ => {}
        }
        match (self, value) {
            (Self::Binary(b), ArrowValue::Bytes(v)) => b.append_value(v),
            (Self::Boolean(b), ArrowValue::Bool(v)) => b.append_value(*v),
            (Self::Decimal128(b, _, _), ArrowValue::Decimal128(v)) => {
                b.append_value(*v)
            }
            (Self::Decimal256(b, _, _), ArrowValue::Decimal256(v)) => {
                b.append_value(*v)
            }
            (Self::Float32(b), ArrowValue::Float32(v)) => b.append_value(*v),
            (Self::Float64(b), ArrowValue::Float64(v)) => b.append_value(*v),
            (Self::Int8(b), ArrowValue::Int8(v)) => b.append_value(*v),
            (Self::Int16(b), ArrowValue::Int16(v)) => b.append_value(*v),
            (Self::Int32(b), ArrowValue::Int32(v)) => b.append_value(*v),
            (Self::Int64(b), ArrowValue::Int64(v)) => b.append_value(*v),
            (
                Self::IntervalMonthDayNano(b),
                ArrowValue::IntervalMonthDayNano(v),
            ) => b.append_value(*v),
            (Self::LargeBinary(b), ArrowValue::Bytes(v)) => b.append_value(v),
            (Self::LargeString(b), ArrowValue::Bytes(v)) => {
                let s = std::str::from_utf8(v)?;
                b.append_value(s);
            }
            (Self::String(b), ArrowValue::Bytes(v)) => {
                let s = std::str::from_utf8(v)?;
                b.append_value(s);
            }
            (Self::TimestampMicrosecond(b), ArrowValue::Int64(v)) => {
                b.append_value(*v)
            }
            (Self::TimestampMillisecond(b), ArrowValue::Int64(v)) => {
                b.append_value(*v)
            }
            (Self::TimestampNanosecond(b), ArrowValue::Int64(v)) => {
                b.append_value(*v)
            }
            (Self::TimestampSecond(b), ArrowValue::Int64(v)) => {
                b.append_value(*v)
            }
            (Self::UInt8(b), ArrowValue::UInt8(v)) => b.append_value(*v),
            (Self::UInt16(b), ArrowValue::UInt16(v)) => b.append_value(*v),
            (Self::UInt32(b), ArrowValue::UInt32(v)) => b.append_value(*v),
            (Self::UInt64(b), ArrowValue::UInt64(v)) => b.append_value(*v),
            _ => {
                return Err(Error::internal_error(
                    "mismatched ArrowValue and ColumnBuilder",
                ));
            }
        }
        Ok(())
    }

    #[inline]
    /// Appends a null value to the array.
    fn append_null(&mut self) {
        match self {
            Self::Binary(b) => b.append_null(),
            Self::Boolean(b) => b.append_null(),
            Self::Decimal128(b, _, _) => b.append_null(),
            Self::Decimal256(b, _, _) => b.append_null(),
            Self::Float32(b) => b.append_null(),
            Self::Float64(b) => b.append_null(),
            Self::Int8(b) => b.append_null(),
            Self::Int16(b) => b.append_null(),
            Self::Int32(b) => b.append_null(),
            Self::Int64(b) => b.append_null(),
            Self::IntervalMonthDayNano(b) => b.append_null(),
            Self::LargeBinary(b) => b.append_null(),
            Self::LargeString(b) => b.append_null(),
            Self::String(b) => b.append_null(),
            Self::TimestampMicrosecond(b) => b.append_null(),
            Self::TimestampMillisecond(b) => b.append_null(),
            Self::TimestampNanosecond(b) => b.append_null(),
            Self::TimestampSecond(b) => b.append_null(),
            Self::UInt8(b) => b.append_null(),
            Self::UInt16(b) => b.append_null(),
            Self::UInt32(b) => b.append_null(),
            Self::UInt64(b) => b.append_null(),
        }
    }

    /// Appends a non-null value to the array.
    fn append_value(
        &mut self,
        _metadata: &Metadata,
        value: WireValue<'_>,
    ) -> Result<(), Error> {
        match (self, value) {
            (Self::Binary(b), WireValue::Bytes(v)) => b.append_value(&*v),
            (Self::Boolean(b), WireValue::Boolean(v)) => b.append_value(v),
            (Self::Decimal128(b, precision, scale), WireValue::Number(v)) => {
                let value = OracleNumber::from_buf(&v)
                    .as_decimal128(*precision, *scale)?;
                b.append_value(value);
            }
            (Self::Decimal256(b, precision, scale), WireValue::Number(v)) => {
                let value = OracleNumber::from_buf(&v)
                    .as_decimal256(*precision, *scale)?;
                b.append_value(value);
            }
            (Self::Float32(b), WireValue::BinaryFloat(v)) => b.append_value(v),
            (Self::Float32(b), WireValue::Number(v)) => {
                b.append_value(OracleNumber::from_buf(&v).to_string().parse()?)
            }
            (Self::Float64(b), WireValue::BinaryDouble(v)) => {
                b.append_value(v)
            }
            (Self::Float64(b), WireValue::Number(v)) => {
                b.append_value(OracleNumber::from_buf(&v).to_string().parse()?)
            }
            (Self::Int8(b), WireValue::Number(v)) => {
                b.append_value(OracleNumber::from_buf(&v).to_string().parse()?)
            }
            (Self::Int16(b), WireValue::Number(v)) => {
                b.append_value(OracleNumber::from_buf(&v).to_string().parse()?)
            }
            (Self::Int32(b), WireValue::Number(v)) => {
                b.append_value(OracleNumber::from_buf(&v).to_string().parse()?)
            }
            (Self::Int64(b), WireValue::Number(v)) => {
                b.append_value(OracleNumber::from_buf(&v).to_string().parse()?)
            }
            (Self::IntervalMonthDayNano(b), WireValue::IntervalDS(v)) => {
                let value = OracleIntervalDS::from_buf(&v);
                let nanoseconds = i64::from(value.hours()) * 3_600_000_000_000
                    + i64::from(value.minutes()) * 60_000_000_000
                    + i64::from(value.seconds()) * 1_000_000_000
                    + i64::from(value.nanoseconds());
                let arrow_value = IntervalMonthDayNanoType::make_value(
                    0,
                    value.days(),
                    nanoseconds,
                );
                b.append_value(arrow_value);
            }
            (Self::IntervalMonthDayNano(b), WireValue::IntervalYM(v)) => {
                let value = OracleIntervalYM::from_buf(&v);
                let months64 =
                    i64::from(value.years()) * 12 + i64::from(value.months());
                let months = i32::try_from(months64).map_err(|_| {
                    Error::out_of_range(
                        "INTERVAL YEAR TO MONTH exceeds Arrow month range",
                    )
                })?;
                let arrow_value =
                    IntervalMonthDayNanoType::make_value(months, 0, 0);
                b.append_value(arrow_value);
            }
            (Self::LargeBinary(b), WireValue::Bytes(v)) => b.append_value(&*v),
            (Self::LargeString(b), WireValue::NationalText(v)) => {
                b.append_value(&v.to_string_from_utf16()?);
            }
            (Self::LargeString(b), WireValue::Number(v)) => {
                b.append_value(OracleNumber::from_buf(&v).to_string())
            }
            (Self::LargeString(b), WireValue::Text(v)) => {
                b.append_value(std::str::from_utf8(&v)?)
            }
            (Self::String(b), WireValue::NationalText(v)) => {
                b.append_value(&v.to_string_from_utf16()?);
            }
            (Self::String(b), WireValue::Number(v)) => {
                b.append_value(OracleNumber::from_buf(&v).to_string())
            }
            (Self::String(b), WireValue::Text(v)) => {
                b.append_value(std::str::from_utf8(&v)?)
            }
            (Self::TimestampMicrosecond(b), WireValue::Timestamp(v)) => {
                b.append_value(
                    OracleTimestamp::from_buf(&v)
                        .to_arrow_timestamp(TimeUnit::Microsecond)?,
                );
            }
            (Self::TimestampMillisecond(b), WireValue::Timestamp(v)) => {
                b.append_value(
                    OracleTimestamp::from_buf(&v)
                        .to_arrow_timestamp(TimeUnit::Millisecond)?,
                );
            }
            (Self::TimestampNanosecond(b), WireValue::Timestamp(v)) => {
                b.append_value(
                    OracleTimestamp::from_buf(&v)
                        .to_arrow_timestamp(TimeUnit::Nanosecond)?,
                );
            }
            (Self::TimestampSecond(b), WireValue::Timestamp(v)) => {
                b.append_value(
                    OracleTimestamp::from_buf(&v)
                        .to_arrow_timestamp(TimeUnit::Second)?,
                );
            }
            (Self::UInt8(b), WireValue::Number(v)) => {
                b.append_value(OracleNumber::from_buf(&v).to_string().parse()?)
            }
            (Self::UInt16(b), WireValue::Number(v)) => {
                b.append_value(OracleNumber::from_buf(&v).to_string().parse()?)
            }
            (Self::UInt32(b), WireValue::Number(v)) => {
                b.append_value(OracleNumber::from_buf(&v).to_string().parse()?)
            }
            (Self::UInt64(b), WireValue::Number(v)) => {
                b.append_value(OracleNumber::from_buf(&v).to_string().parse()?)
            }
            (builder, value) => {
                let message = format!(
                    "unexpected append request for {} (from {})",
                    builder,
                    value.type_name()
                );
                return Err(Error::internal_error(message));
            }
        }
        Ok(())
    }

    #[inline]
    /// Duplicates the last value from the current in progress batch buffers.
    /// This assumes that at least one row is the buffers!
    fn duplicate_last_value(
        &mut self,
        scratch: &mut Vec<u8>,
    ) -> Result<(), Error> {
        match self {
            Self::Binary(b) => duplicate_last_bytes(b, scratch),
            Self::Boolean(b) => duplicate_last_bool(b),
            Self::Decimal128(b, _, _) => duplicate_last_primitive(b),
            Self::Decimal256(b, _, _) => duplicate_last_primitive(b),
            Self::Float32(b) => duplicate_last_primitive(b),
            Self::Float64(b) => duplicate_last_primitive(b),
            Self::Int8(b) => duplicate_last_primitive(b),
            Self::Int16(b) => duplicate_last_primitive(b),
            Self::Int32(b) => duplicate_last_primitive(b),
            Self::Int64(b) => duplicate_last_primitive(b),
            Self::IntervalMonthDayNano(b) => duplicate_last_primitive(b),
            Self::LargeBinary(b) => duplicate_last_bytes(b, scratch),
            Self::LargeString(b) => duplicate_last_str(b, scratch),
            Self::String(b) => duplicate_last_str(b, scratch),
            Self::TimestampMicrosecond(b) => duplicate_last_primitive(b),
            Self::TimestampMillisecond(b) => duplicate_last_primitive(b),
            Self::TimestampNanosecond(b) => duplicate_last_primitive(b),
            Self::TimestampSecond(b) => duplicate_last_primitive(b),
            Self::UInt8(b) => duplicate_last_primitive(b),
            Self::UInt16(b) => duplicate_last_primitive(b),
            Self::UInt32(b) => duplicate_last_primitive(b),
            Self::UInt64(b) => duplicate_last_primitive(b),
        }
    }

    #[inline]
    /// Finishes building the column and returns the array reference.
    fn finish(&mut self) -> ArrayRef {
        match self {
            Self::Binary(b) => Arc::new(b.finish()),
            Self::Boolean(b) => Arc::new(b.finish()),
            Self::Decimal128(b, ..) => Arc::new(b.finish()),
            Self::Decimal256(b, ..) => Arc::new(b.finish()),
            Self::Float32(b) => Arc::new(b.finish()),
            Self::Float64(b) => Arc::new(b.finish()),
            Self::Int8(b) => Arc::new(b.finish()),
            Self::Int16(b) => Arc::new(b.finish()),
            Self::Int32(b) => Arc::new(b.finish()),
            Self::Int64(b) => Arc::new(b.finish()),
            Self::IntervalMonthDayNano(b) => Arc::new(b.finish()),
            Self::LargeBinary(b) => Arc::new(b.finish()),
            Self::LargeString(b) => Arc::new(b.finish()),
            Self::String(b) => Arc::new(b.finish()),
            Self::TimestampMicrosecond(b) => Arc::new(b.finish()),
            Self::TimestampMillisecond(b) => Arc::new(b.finish()),
            Self::TimestampNanosecond(b) => Arc::new(b.finish()),
            Self::TimestampSecond(b) => Arc::new(b.finish()),
            Self::UInt8(b) => Arc::new(b.finish()),
            Self::UInt16(b) => Arc::new(b.finish()),
            Self::UInt32(b) => Arc::new(b.finish()),
            Self::UInt64(b) => Arc::new(b.finish()),
        }
    }

    #[inline]
    /// Returns whether builder currently has rows or not.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    /// Returns the number of rows currently in the builder.
    fn len(&self) -> usize {
        match self {
            Self::Binary(b) => b.len(),
            Self::Boolean(b) => b.len(),
            Self::Decimal128(b, ..) => b.len(),
            Self::Decimal256(b, ..) => b.len(),
            Self::Float32(b) => b.len(),
            Self::Float64(b) => b.len(),
            Self::Int8(b) => b.len(),
            Self::Int16(b) => b.len(),
            Self::Int32(b) => b.len(),
            Self::Int64(b) => b.len(),
            Self::IntervalMonthDayNano(b) => b.len(),
            Self::LargeBinary(b) => b.len(),
            Self::LargeString(b) => b.len(),
            Self::String(b) => b.len(),
            Self::TimestampMicrosecond(b) => b.len(),
            Self::TimestampMillisecond(b) => b.len(),
            Self::TimestampNanosecond(b) => b.len(),
            Self::TimestampSecond(b) => b.len(),
            Self::UInt8(b) => b.len(),
            Self::UInt16(b) => b.len(),
            Self::UInt32(b) => b.len(),
            Self::UInt64(b) => b.len(),
        }
    }

    #[inline]
    /// Creates a new column builder given the Arrow data type.
    fn new(data_type: &DataType) -> Result<Self, Error> {
        let builder = match data_type {
            DataType::Binary => Self::Binary(BinaryBuilder::new()),
            DataType::Boolean => Self::Boolean(BooleanBuilder::new()),
            DataType::Decimal128(p, s) => Self::Decimal128(
                Decimal128Builder::new().with_precision_and_scale(*p, *s)?,
                *p,
                *s,
            ),
            DataType::Decimal256(p, s) => Self::Decimal256(
                Decimal256Builder::new().with_precision_and_scale(*p, *s)?,
                *p,
                *s,
            ),
            DataType::Float32 => Self::Float32(Float32Builder::new()),
            DataType::Float64 => Self::Float64(Float64Builder::new()),
            DataType::Int8 => Self::Int8(Int8Builder::new()),
            DataType::Int16 => Self::Int16(Int16Builder::new()),
            DataType::Int32 => Self::Int32(Int32Builder::new()),
            DataType::Int64 => Self::Int64(Int64Builder::new()),
            DataType::Interval(IntervalUnit::MonthDayNano) => {
                Self::IntervalMonthDayNano(IntervalMonthDayNanoBuilder::new())
            }
            DataType::LargeBinary => {
                Self::LargeBinary(LargeBinaryBuilder::new())
            }
            DataType::LargeUtf8 => {
                Self::LargeString(LargeStringBuilder::new())
            }
            DataType::Timestamp(TimeUnit::Microsecond, tz) => {
                Self::TimestampMicrosecond(
                    TimestampMicrosecondBuilder::new()
                        .with_timezone_opt(tz.clone()),
                )
            }
            DataType::Timestamp(TimeUnit::Millisecond, tz) => {
                Self::TimestampMillisecond(
                    TimestampMillisecondBuilder::new()
                        .with_timezone_opt(tz.clone()),
                )
            }
            DataType::Timestamp(TimeUnit::Nanosecond, tz) => {
                Self::TimestampNanosecond(
                    TimestampNanosecondBuilder::new()
                        .with_timezone_opt(tz.clone()),
                )
            }
            DataType::Timestamp(TimeUnit::Second, tz) => {
                Self::TimestampSecond(
                    TimestampSecondBuilder::new()
                        .with_timezone_opt(tz.clone()),
                )
            }
            DataType::UInt8 => Self::UInt8(UInt8Builder::new()),
            DataType::UInt16 => Self::UInt16(UInt16Builder::new()),
            DataType::UInt32 => Self::UInt32(UInt32Builder::new()),
            DataType::UInt64 => Self::UInt64(UInt64Builder::new()),
            DataType::Utf8 => Self::String(StringBuilder::new()),
            _ => {
                return Err(Error::internal_error(
                    "missed supported data types check",
                ));
            }
        };
        Ok(builder)
    }

    /// Copies the last cell of this non-empty builder into `out` before
    /// calling `finish()`.
    fn snapshot_last_value(&self, out: &mut ArrowValue) {
        match self {
            Self::Binary(b) => snapshot_bytes(b, out),
            Self::Boolean(b) => {
                let idx = b.len() - 1;
                *out = if has_value(b.validity_slice(), idx) {
                    ArrowValue::Bool(get_bit(b.values_slice(), idx))
                } else {
                    ArrowValue::Null
                };
            }
            Self::Decimal128(b, ..) => {
                snapshot_primitive(b, out, ArrowValue::Decimal128)
            }
            Self::Decimal256(b, ..) => {
                snapshot_primitive(b, out, ArrowValue::Decimal256)
            }
            Self::Float32(b) => {
                snapshot_primitive(b, out, ArrowValue::Float32)
            }
            Self::Float64(b) => {
                snapshot_primitive(b, out, ArrowValue::Float64)
            }
            Self::Int8(b) => snapshot_primitive(b, out, ArrowValue::Int8),
            Self::Int16(b) => snapshot_primitive(b, out, ArrowValue::Int16),
            Self::Int32(b) => snapshot_primitive(b, out, ArrowValue::Int32),
            Self::Int64(b) => snapshot_primitive(b, out, ArrowValue::Int64),
            Self::IntervalMonthDayNano(b) => {
                snapshot_primitive(b, out, ArrowValue::IntervalMonthDayNano)
            }
            Self::LargeBinary(b) => snapshot_bytes(b, out),
            Self::LargeString(b) => snapshot_bytes(b, out),
            Self::String(b) => snapshot_bytes(b, out),
            Self::TimestampMicrosecond(b) => {
                snapshot_primitive(b, out, ArrowValue::Int64)
            }
            Self::TimestampMillisecond(b) => {
                snapshot_primitive(b, out, ArrowValue::Int64)
            }
            Self::TimestampNanosecond(b) => {
                snapshot_primitive(b, out, ArrowValue::Int64)
            }
            Self::TimestampSecond(b) => {
                snapshot_primitive(b, out, ArrowValue::Int64)
            }
            Self::UInt8(b) => snapshot_primitive(b, out, ArrowValue::UInt8),
            Self::UInt16(b) => snapshot_primitive(b, out, ArrowValue::UInt16),
            Self::UInt32(b) => snapshot_primitive(b, out, ArrowValue::UInt32),
            Self::UInt64(b) => snapshot_primitive(b, out, ArrowValue::UInt64),
        }
    }
}

impl std::fmt::Display for ColumnBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Binary(_) => f.write_str("Binary"),
            Self::Boolean(_) => f.write_str("Boolean"),
            Self::Decimal128(_, p, s) => write!(f, "Decimal128({p},{s})"),
            Self::Decimal256(_, p, s) => write!(f, "Decimal256({p},{s})"),
            Self::Float32(_) => f.write_str("Float32"),
            Self::Float64(_) => f.write_str("Float64"),
            Self::Int8(_) => f.write_str("Int8"),
            Self::Int16(_) => f.write_str("Int16"),
            Self::Int32(_) => f.write_str("Int32"),
            Self::Int64(_) => f.write_str("Int64"),
            Self::IntervalMonthDayNano(_) => {
                f.write_str("IntervalMonthDayNano")
            }
            Self::LargeBinary(_) => f.write_str("LargeBinary"),
            Self::LargeString(_) => f.write_str("LargeString"),
            Self::String(_) => f.write_str("String"),
            Self::TimestampMicrosecond(_) => {
                f.write_str("TimestampMicrosecond")
            }
            Self::TimestampMillisecond(_) => {
                f.write_str("TimestampMillisecond")
            }
            Self::TimestampNanosecond(_) => f.write_str("TimestampNanosecond"),
            Self::TimestampSecond(_) => f.write_str("TimestampSecond"),
            Self::UInt8(_) => f.write_str("UInt8"),
            Self::UInt16(_) => f.write_str("UInt16"),
            Self::UInt32(_) => f.write_str("UInt32"),
            Self::UInt64(_) => f.write_str("UInt64"),
        }
    }
}

struct Column {
    builder: ColumnBuilder,
    metadata: Metadata,
    last_value: ArrowValue,
    scratch: Vec<u8>,
}

impl Column {
    /// Appends the value to the column array.
    fn append_value(&mut self, value: WireValue<'_>) -> Result<(), Error> {
        match value {
            WireValue::Null => {
                self.builder.append_null();
                Ok(())
            }
            WireValue::Duplicated => {
                if self.builder.is_empty() {
                    self.builder.append_last_value(&self.last_value)
                } else {
                    self.builder.duplicate_last_value(&mut self.scratch)
                }
            }
            _ => self.builder.append_value(&self.metadata, value),
        }
    }

    /// Creates a new column given the Arrow field and Oracle metadata.
    fn new(field: FieldRef, metadata: Metadata) -> Result<Self, Error> {
        let builder = ColumnBuilder::new(field.data_type())?;
        Ok(Self {
            builder,
            metadata,
            last_value: ArrowValue::Empty,
            scratch: Vec::new(),
        })
    }

    /// Takes a snapshot of the final cell in the builder and finishes the
    /// builder into an `ArrayRef`. This assumes that the builder is not empty!
    fn flush(&mut self, is_final: bool) -> ArrayRef {
        if !is_final {
            self.builder.snapshot_last_value(&mut self.last_value);
        }
        self.builder.finish()
    }
}

enum ArrowValue {
    Empty,
    Null,
    Bool(bool),
    Int8(i8),
    Int16(i16),
    Int32(i32),
    Int64(i64),
    IntervalMonthDayNano(IntervalMonthDayNano),
    UInt8(u8),
    UInt16(u16),
    UInt32(u32),
    UInt64(u64),
    Float32(f32),
    Float64(f64),
    Decimal128(i128),
    Decimal256(ArrowI256),
    Bytes(Vec<u8>),
}

#[inline]
/// Duplicates the last boolean value in the buffer.
fn duplicate_last_bool(b: &mut BooleanBuilder) -> Result<(), Error> {
    let idx = b.len() - 1;
    if has_value(b.validity_slice(), idx) {
        let last = get_bit(b.values_slice(), idx);
        b.append_value(last);
    } else {
        b.append_null();
    }
    Ok(())
}

#[inline]
/// Duplicates the last bytes value in the buffer.
fn duplicate_last_bytes<T: ByteArrayType<Native = [u8]>>(
    b: &mut GenericByteBuilder<T>,
    scratch: &mut Vec<u8>,
) -> Result<(), Error>
where
    T::Offset: TryInto<usize>,
{
    let idx = b.len() - 1;
    if has_value(b.validity_slice(), idx) {
        let offsets = b.offsets_slice();
        let start: usize = offsets[idx].try_into().unwrap_or(0);
        let end: usize = offsets[idx + 1].try_into().unwrap_or(0);
        scratch.clear();
        scratch.extend_from_slice(&b.values_slice()[start..end]);
        b.append_value(scratch.as_slice());
    } else {
        b.append_null();
    }
    Ok(())
}

#[inline]
/// Duplicates the last primitive value in the buffer.
fn duplicate_last_primitive<T: ArrowPrimitiveType>(
    b: &mut PrimitiveBuilder<T>,
) -> Result<(), Error> {
    let idx = b.len() - 1;
    if has_value(b.validity_slice(), idx) {
        let last = b.values_slice()[idx];
        b.append_value(last);
    } else {
        b.append_null();
    }
    Ok(())
}

#[inline]
fn duplicate_last_str<T: ByteArrayType<Native = str>>(
    b: &mut GenericByteBuilder<T>,
    scratch: &mut Vec<u8>,
) -> Result<(), Error>
where
    T::Offset: TryInto<usize>,
{
    let idx = b.len() - 1;
    if has_value(b.validity_slice(), idx) {
        let offsets = b.offsets_slice();
        let start: usize = offsets[idx].try_into().unwrap_or(0);
        let end: usize = offsets[idx + 1].try_into().unwrap_or(0);
        scratch.clear();
        scratch.extend_from_slice(&b.values_slice()[start..end]);
        let s = std::str::from_utf8(scratch.as_slice())?;
        b.append_value(s);
    } else {
        b.append_null();
    }
    Ok(())
}

/// Gets the value of the bit from the given bit array.
#[inline]
fn get_bit(buf: &[u8], idx: usize) -> bool {
    (buf[idx / 8] >> (idx % 8)) & 1 != 0
}

/// Returns whether the builder has a value at the given index.
#[inline]
fn has_value(validity: Option<&[u8]>, idx: usize) -> bool {
    validity.is_none_or(|buf| get_bit(buf, idx))
}

/// Snapshots the last bytes in an Arrow builder.
fn snapshot_bytes<T: ByteArrayType>(
    b: &GenericByteBuilder<T>,
    out: &mut ArrowValue,
) where
    T::Offset: TryInto<usize>,
{
    let idx = b.len() - 1;
    if has_value(b.validity_slice(), idx) {
        let offsets = b.offsets_slice();
        let start: usize = offsets[idx].try_into().unwrap_or(0);
        let end: usize = offsets[idx + 1].try_into().unwrap_or(0);
        let slice = &b.values_slice()[start..end];

        if let ArrowValue::Bytes(buf) = out {
            buf.clear();
            buf.extend_from_slice(slice);
        } else {
            *out = ArrowValue::Bytes(slice.to_vec());
        }
    } else {
        *out = ArrowValue::Null;
    }
}

// Snapshots the last primitive value in an Arrow builder.
fn snapshot_primitive<T: ArrowPrimitiveType>(
    b: &PrimitiveBuilder<T>,
    out: &mut ArrowValue,
    wrap: impl FnOnce(T::Native) -> ArrowValue,
) {
    let idx = b.len() - 1;
    *out = if has_value(b.validity_slice(), idx) {
        wrap(b.values_slice()[idx])
    } else {
        ArrowValue::Null
    };
}
