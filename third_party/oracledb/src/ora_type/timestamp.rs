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
// timestamp.rs
//
// Defines the structure representing Oracle timestamps.
//-----------------------------------------------------------------------------

#[cfg(feature = "chrono")]
use chrono::Datelike;
#[cfg(feature = "chrono")]
use chrono::Timelike;
use std::fmt;
use std::fmt::Write;

#[cfg(feature = "arrow")]
use arrow_schema::TimeUnit;

use crate::constants;
use crate::db_type::DbType;
use crate::error::Error;
use crate::read_buffer::FromBuf;
use crate::write_buffer::ToBuf;
use crate::write_buffer::WriteBuffer;

/// Represents the value of DATE, TIMESTAMP, TIMESTAMP WITH LOCAL TIME ZONE and
/// TIMESTAMP WITH TIME ZONE columns in the database.
#[derive(Clone, Copy, PartialEq)]
pub struct OracleTimestamp {
    year: i16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
    nanoseconds: u32,
    is_utc: bool,
}

impl Default for OracleTimestamp {
    fn default() -> Self {
        Self {
            year: 1970,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
            nanoseconds: 0,
            is_utc: true,
        }
    }
}

impl OracleTimestamp {
    /// Returns the timestamp adjusted to UTC using the database time zone
    /// offset.
    pub(crate) fn adjust_timestamp_ltz_to_utc(
        mut self,
        db_timezone_offset: jiff::SignedDuration,
    ) -> Result<Self, Error> {
        if !db_timezone_offset.is_zero() {
            let date = jiff::civil::DateTime::try_from(self)?;
            let new_date = date
                .checked_sub(db_timezone_offset)
                .map_err(|err| Error::out_of_range(err.to_string()))?;
            self = Self::try_from(new_date)?;
        }
        self.is_utc = true;
        Ok(self)
    }

    #[cfg(feature = "arrow")]
    /// Creates an `OracleTimestamp` value from an Arrow timestamp. Arrow's
    /// `value_as_datetime()` returns a chrono datetime, but since chrono is an
    /// optional crate, use Jiff instead.
    pub(crate) fn from_arrow_timestamp(
        value: i64,
        unit: TimeUnit,
    ) -> Result<Self, Error> {
        let timestamp = match unit {
            TimeUnit::Second => jiff::Timestamp::from_second(value),
            TimeUnit::Millisecond => jiff::Timestamp::from_millisecond(value),
            TimeUnit::Microsecond => jiff::Timestamp::from_microsecond(value),
            TimeUnit::Nanosecond => {
                jiff::Timestamp::from_nanosecond(value.into())
            }
        }
        .map_err(|err| Error::out_of_range(err.to_string()))?;
        Self::try_from(jiff::tz::Offset::UTC.to_datetime(timestamp))
    }

    #[cfg(feature = "arrow")]
    /// Returns the timestamp in the specified Arrow time unit.
    /// Fractional units are truncated toward zero, including before the Unix
    /// epoch.
    pub(crate) fn to_arrow_timestamp(
        self,
        time_unit: TimeUnit,
    ) -> Result<i64, Error> {
        let timestamp = jiff::tz::Offset::UTC
            .to_timestamp(jiff::civil::DateTime::try_from(self)?)
            .map_err(|err| Error::out_of_range(err.to_string()))?;
        match time_unit {
            TimeUnit::Second => Ok(timestamp.as_second()),
            TimeUnit::Millisecond => Ok(timestamp.as_millisecond()),
            TimeUnit::Microsecond => Ok(timestamp.as_microsecond()),
            TimeUnit::Nanosecond => {
                timestamp.as_nanosecond().try_into().map_err(|_| {
                    Error::out_of_range("timestamp is outside Arrow range")
                })
            }
        }
    }

    /// Returns the day of the timestamp.
    pub fn day(&self) -> u8 {
        self.day
    }

    /// Returns the hour of the timestamp.
    pub fn hour(&self) -> u8 {
        self.hour
    }

    /// Returns whether the timestamp is a UTC timestamp or not.
    pub fn is_utc(&self) -> bool {
        self.is_utc
    }

    /// Returns the minute of the timestamp.
    pub fn minute(&self) -> u8 {
        self.minute
    }

    /// Returns the month of the timestamp.
    pub fn month(&self) -> u8 {
        self.month
    }

    /// Returns the nanoseconds of the timestamp.
    pub fn nanoseconds(&self) -> u32 {
        self.nanoseconds
    }

    /// Creates a new timestamp from a date, with the time set to midnight.
    pub fn new_date(year: i16, month: u8, day: u8) -> Result<Self, Error> {
        Self::new_timestamp(year, month, day, 0, 0, 0, 0)
    }

    /// Creates a new naive timestamp given the date and time. Returns an
    /// error for invalid components or a year outside Oracle's range.
    pub fn new_timestamp(
        year: i16,
        month: u8,
        day: u8,
        hour: u8,
        minute: u8,
        second: u8,
        nanoseconds: u32,
    ) -> Result<Self, Error> {
        if !(-4712..=9999).contains(&year) || year == 0 {
            return Err(Error::out_of_range(
                "year must be between -4712 and 9999, excluding zero",
            ));
        }
        let timestamp = Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
            nanoseconds,
            is_utc: false,
        };
        jiff::civil::DateTime::try_from(timestamp)?;
        Ok(timestamp)
    }

    /// Creates a new UTC timestamp given the date and time.
    pub fn new_utc_timestamp(
        year: i16,
        month: u8,
        day: u8,
        hour: u8,
        minute: u8,
        second: u8,
        nanoseconds: u32,
    ) -> Result<Self, Error> {
        let mut timestamp = Self::new_timestamp(
            year,
            month,
            day,
            hour,
            minute,
            second,
            nanoseconds,
        )?;
        timestamp.is_utc = true;
        Ok(timestamp)
    }

    /// Returns the second of the timestamp.
    pub fn second(&self) -> u8 {
        self.second
    }

    /// Returns the year of the timestamp.
    pub fn year(&self) -> i16 {
        self.year
    }
}

impl fmt::Display for OracleTimestamp {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            self.year,
            self.month,
            self.day,
            self.hour,
            self.minute,
            self.second,
        )?;
        if self.nanoseconds != 0 {
            write!(f, ".{:09}", self.nanoseconds)?;
        }
        if self.is_utc {
            f.write_char('Z')?;
        }
        Ok(())
    }
}

impl fmt::Debug for OracleTimestamp {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_tuple("OracleTimestamp").field(&self.to_string()).finish()
    }
}

impl FromBuf for OracleTimestamp {
    fn from_buf(buf: &[u8]) -> Self {
        let mut nanoseconds: u32 = 0;
        if buf.len() >= constants::ORA_TYPE_SIZE_TIMESTAMP {
            nanoseconds = u32::from_be_bytes(buf[7..11].try_into().unwrap());
        }
        let is_utc = buf.len() == constants::ORA_TYPE_SIZE_TIMESTAMP_TZ;
        Self {
            year: ((buf[0] as i16 - 100) * 100 + buf[1] as i16 - 100),
            month: buf[2],
            day: buf[3],
            hour: buf[4] - 1,
            minute: buf[5] - 1,
            second: buf[6] - 1,
            nanoseconds,
            is_utc,
        }
    }
}

impl ToBuf for OracleTimestamp {
    fn to_buf(
        &self,
        buf: &mut WriteBuffer,
        db_type: &'static DbType,
        write_length: bool,
    ) -> Result<(), Error> {
        let mut actual_db_type = db_type;
        if db_type == crate::DB_TYPE_TIMESTAMP && self.nanoseconds() == 0 {
            actual_db_type = crate::DB_TYPE_DATE;
        }
        if write_length {
            buf.write_u8(actual_db_type.buffer_size_factor.try_into()?);
        }
        buf.write_u8((self.year() / 100 + 100).try_into()?);
        buf.write_u8((self.year() % 100 + 100).try_into()?);
        buf.write_u8(self.month());
        buf.write_u8(self.day());
        buf.write_u8(self.hour() + 1);
        buf.write_u8(self.minute() + 1);
        buf.write_u8(self.second() + 1);
        if actual_db_type != crate::DB_TYPE_DATE {
            buf.write_u32be(self.nanoseconds());
            if actual_db_type == crate::DB_TYPE_TIMESTAMP_TZ {
                buf.write_u8(constants::TZ_HOUR_OFFSET);
                buf.write_u8(constants::TZ_MINUTE_OFFSET);
            }
        }
        Ok(())
    }
}

impl TryFrom<jiff::civil::DateTime> for OracleTimestamp {
    type Error = Error;

    /// Converts a Jiff datetime to an Oracle timestamp.
    /// Jiff uses astronomical year numbering: year 0 is 1 BC, while Oracle
    /// uses year -1 for 1 BC. This conversion currently copies the numeric
    /// year without adjustment, so BC dates do not preserve their calendar
    /// meaning and Jiff year zero is rejected.
    fn try_from(value: jiff::civil::DateTime) -> Result<Self, Error> {
        Self::new_timestamp(
            value.year(),
            value.month().try_into()?,
            value.day().try_into()?,
            value.hour().try_into()?,
            value.minute().try_into()?,
            value.second().try_into()?,
            value.subsec_nanosecond().try_into()?,
        )
    }
}

impl TryFrom<OracleTimestamp> for jiff::civil::DateTime {
    type Error = Error;

    /// Converts an Oracle timestamp to a Jiff datetime. Oracle uses year -1
    /// for 1 BC, while Jiff uses year zero. This conversion currently copies
    /// the numeric year without adjustment, so BC dates do not preserve their
    /// calendar meaning. Calendar validation also uses the unadjusted Jiff
    /// year.
    fn try_from(value: OracleTimestamp) -> Result<Self, Error> {
        let out_of_range =
            |_| Error::out_of_range("timestamp component is out of range");
        Self::new(
            value.year,
            value.month.try_into().map_err(out_of_range)?,
            value.day.try_into().map_err(out_of_range)?,
            value.hour.try_into().map_err(out_of_range)?,
            value.minute.try_into().map_err(out_of_range)?,
            value.second.try_into().map_err(out_of_range)?,
            value.nanoseconds.try_into().map_err(out_of_range)?,
        )
        .map_err(|err| Error::out_of_range(err.to_string()))
    }
}

#[cfg(feature = "chrono")]
impl TryFrom<chrono::NaiveDateTime> for OracleTimestamp {
    type Error = Error;

    /// Converts a Chrono datetime to an Oracle timestamp.
    fn try_from(value: chrono::NaiveDateTime) -> Result<Self, Error> {
        let year = value.year().try_into().map_err(|_| {
            Error::out_of_range("timestamp is outside Oracle range")
        })?;
        Self::new_timestamp(
            year,
            value.month().try_into()?,
            value.day().try_into()?,
            value.hour().try_into()?,
            value.minute().try_into()?,
            value.second().try_into()?,
            value.nanosecond(),
        )
    }
}

#[cfg(feature = "chrono")]
impl TryFrom<OracleTimestamp> for chrono::NaiveDateTime {
    type Error = Error;
    fn try_from(ts: OracleTimestamp) -> Result<Self, Self::Error> {
        chrono::NaiveDate::from_ymd_opt(
            ts.year().into(),
            ts.month().into(),
            ts.day().into(),
        )
        .ok_or_else(|| {
            Error::out_of_range(format!(
                "invalid year-month-day: {}-{}-{}",
                ts.year(),
                ts.month(),
                ts.day()
            ))
        })?
        .and_hms_nano_opt(
            ts.hour().into(),
            ts.minute().into(),
            ts.second().into(),
            ts.nanoseconds(),
        )
        .ok_or_else(|| {
            Error::out_of_range(format!(
                "invalid timestamp: {}-{}-{} {}:{}:{}.{:09}",
                ts.year(),
                ts.month(),
                ts.day(),
                ts.hour(),
                ts.minute(),
                ts.second(),
                ts.nanoseconds()
            ))
        })
    }
}
