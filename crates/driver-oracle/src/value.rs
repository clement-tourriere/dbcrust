//! Result cells as text.
//!
//! Numbers keep every digit, DATE keeps its time, a TIMESTAMP shows the
//! column's precision, the zoned types are UTC (the client gives no offset),
//! binary values are upper-case hex and LOBs are read up to a cap.

use crate::backend::Failure;
use crate::thin::failure;
use oracledb::{
    DB_TYPE_BFILE, DB_TYPE_BINARY_DOUBLE, DB_TYPE_BINARY_FLOAT, DB_TYPE_BINARY_INTEGER,
    DB_TYPE_BLOB, DB_TYPE_BOOLEAN, DB_TYPE_CHAR, DB_TYPE_CLOB, DB_TYPE_CURSOR, DB_TYPE_DATE,
    DB_TYPE_INTERVAL_DS, DB_TYPE_INTERVAL_YM, DB_TYPE_JSON, DB_TYPE_LONG, DB_TYPE_LONG_NVARCHAR,
    DB_TYPE_LONG_RAW, DB_TYPE_NCHAR, DB_TYPE_NCLOB, DB_TYPE_NUMBER, DB_TYPE_NVARCHAR,
    DB_TYPE_OBJECT, DB_TYPE_RAW, DB_TYPE_ROWID, DB_TYPE_TIMESTAMP, DB_TYPE_TIMESTAMP_LTZ,
    DB_TYPE_TIMESTAMP_TZ, DB_TYPE_UROWID, DB_TYPE_VARCHAR, DB_TYPE_VECTOR, JsonValue, Lob,
    Metadata, OracleIntervalDS, OracleIntervalYM, OracleNumber, OracleTimestamp, Row, Vector,
    VectorData,
};
use std::fmt::Write as _;
use std::io::Read;

/// LOB bytes kept for a screen, and for a program (`-o json`, Python).
pub(crate) const SCREEN_LOB_BYTES: usize = 64 * 1024;
pub(crate) const MACHINE_LOB_BYTES: usize = 16 * 1024 * 1024;
/// One LOB round trip.
const LOB_CHUNK: usize = 48 * 1024;

/// The text of column `index` of `row`; `None` for NULL.
///
/// A LOB that was read is put into `read_lobs`, to be kept until the fetch
/// ends: dropping it frees a temporary LOB on the server with the next round
/// trip, and later rows can share it (ORA-22922).
pub(crate) fn cell(
    row: &mut Row,
    index: usize,
    column: &Metadata,
    lob_bytes: usize,
    read_lobs: &mut Vec<Lob>,
) -> Result<Option<String>, Failure> {
    let db_type = column.db_type();
    let is = |types: &[&oracledb::DbType]| types.contains(&db_type);
    macro_rules! take {
        ($kind:ty) => {
            row.take::<Option<$kind>>(index).map_err(failure)?
        };
    }

    Ok(if is(&[DB_TYPE_NUMBER, DB_TYPE_BINARY_INTEGER]) {
        take!(OracleNumber).map(|number| number.to_string())
    } else if is(&[
        DB_TYPE_VARCHAR,
        DB_TYPE_CHAR,
        DB_TYPE_NVARCHAR,
        DB_TYPE_NCHAR,
        DB_TYPE_LONG,
        DB_TYPE_LONG_NVARCHAR,
        DB_TYPE_ROWID,
        DB_TYPE_UROWID,
    ]) {
        take!(String)
    } else if is(&[DB_TYPE_DATE]) {
        take!(OracleTimestamp).map(|value| timestamp(&value, 0))
    } else if is(&[DB_TYPE_TIMESTAMP]) {
        take!(OracleTimestamp).map(|value| timestamp(&value, column.scale()))
    } else if is(&[DB_TYPE_TIMESTAMP_TZ, DB_TYPE_TIMESTAMP_LTZ]) {
        take!(OracleTimestamp).map(|value| timestamp(&value, column.scale()) + " +00:00")
    } else if is(&[DB_TYPE_INTERVAL_YM]) {
        take!(OracleIntervalYM).map(|value| interval_ym(value.years(), value.months()))
    } else if is(&[DB_TYPE_INTERVAL_DS]) {
        take!(OracleIntervalDS).map(|value| interval_ds(&value, column.scale()))
    } else if is(&[DB_TYPE_RAW, DB_TYPE_LONG_RAW]) {
        take!(Vec<u8>).map(|bytes| hex(&bytes))
    } else if is(&[DB_TYPE_BINARY_FLOAT]) {
        take!(f32).map(|value| float(f64::from(value), value.to_string()))
    } else if is(&[DB_TYPE_BINARY_DOUBLE]) {
        take!(f64).map(|value| float(value, value.to_string()))
    } else if is(&[DB_TYPE_BOOLEAN]) {
        take!(bool).map(|value| value.to_string())
    } else if is(&[DB_TYPE_JSON]) {
        take!(JsonValue).map(|value| {
            let mut text = String::new();
            json(&value, &mut text);
            text
        })
    } else if is(&[DB_TYPE_VECTOR]) {
        take!(Vector).map(|value| vector(&value))
    } else if is(&[DB_TYPE_CLOB, DB_TYPE_NCLOB]) {
        match take!(Lob) {
            Some(mut lob) => {
                let text = text_lob(&mut lob, lob_bytes)?;
                read_lobs.push(lob);
                Some(text)
            }
            None => None,
        }
    } else if is(&[DB_TYPE_BLOB]) {
        match take!(Lob) {
            Some(mut lob) => {
                // two hex digits a byte
                let text = binary_lob(&mut lob, lob_bytes / 2)?;
                read_lobs.push(lob);
                Some(text)
            }
            None => None,
        }
    } else if is(&[DB_TYPE_BFILE, DB_TYPE_CURSOR, DB_TYPE_OBJECT]) {
        // the value is not shown, but NULL is still NULL: asking for any
        // type answers that before it tries to convert
        let null = matches!(row.get::<Option<bool>>(index), Ok(None));
        let marker = if db_type == DB_TYPE_BFILE {
            "(BFILE)"
        } else if db_type == DB_TYPE_CURSOR {
            "(cursor)"
        } else {
            "(object)"
        };
        (!null).then(|| marker.to_string())
    } else {
        return Err(Failure::statement(format!(
            "column {} has a type this driver cannot show ({})",
            column.name(),
            column.data_type()
        )));
    })
}

/// `2026-12-24 13:05:09.000001`, with `digits` of fraction.
pub(crate) fn timestamp(value: &OracleTimestamp, digits: i8) -> String {
    let mut text = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        value.year(),
        value.month(),
        value.day(),
        value.hour(),
        value.minute(),
        value.second()
    );
    fraction(value.nanoseconds(), digits, &mut text);
    text
}

/// `.123` for 123000000 nanoseconds and 3 digits.
fn fraction(nanoseconds: u32, digits: i8, text: &mut String) {
    let digits = usize::try_from(digits).unwrap_or(0).min(9);
    if digits > 0 {
        let all = format!("{nanoseconds:09}");
        text.push('.');
        text.push_str(&all[..digits]);
    }
}

/// `+01-06`, `-00-03`: as SQL*Plus shows INTERVAL YEAR TO MONTH.
pub(crate) fn interval_ym(years: i32, months: i8) -> String {
    let sign = if years < 0 || months < 0 { '-' } else { '+' };
    format!(
        "{sign}{:02}-{:02}",
        years.unsigned_abs(),
        months.unsigned_abs()
    )
}

/// `+02 03:04:05.000000`: as SQL*Plus shows INTERVAL DAY TO SECOND.
pub(crate) fn interval_ds(value: &OracleIntervalDS, digits: i8) -> String {
    let negative = value.days() < 0
        || value.hours() < 0
        || value.minutes() < 0
        || value.seconds() < 0
        || value.nanoseconds() < 0;
    let mut text = format!(
        "{}{:02} {:02}:{:02}:{:02}",
        if negative { '-' } else { '+' },
        value.days().unsigned_abs(),
        value.hours().unsigned_abs(),
        value.minutes().unsigned_abs(),
        value.seconds().unsigned_abs()
    );
    fraction(value.nanoseconds().unsigned_abs(), digits, &mut text);
    text
}

/// Upper-case hex, as RAWTOHEX.
pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
            let _ = write!(text, "{byte:02X}");
            text
        })
}

/// `finite` is the shortest text of the value at its own width.
pub(crate) fn float(value: f64, finite: String) -> String {
    if value.is_nan() {
        "NaN".to_string()
    } else if value.is_infinite() {
        if value > 0.0 { "Infinity" } else { "-Infinity" }.to_string()
    } else {
        finite
    }
}

/// An OSON document as JSON text: keys sorted, numbers with every digit.
pub(crate) fn json(value: &JsonValue, out: &mut String) {
    let string = |text: &str, out: &mut String| {
        out.push_str(&serde_json::Value::from(text).to_string());
    };
    match value {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Boolean(value) => out.push_str(if *value { "true" } else { "false" }),
        JsonValue::Number(number) => out.push_str(&number.to_string()),
        JsonValue::BinaryDouble(number) if number.is_finite() => {
            out.push_str(&number.to_string());
        }
        JsonValue::BinaryFloat(number) if number.is_finite() => {
            out.push_str(&number.to_string());
        }
        JsonValue::BinaryDouble(number) => string(&float(*number, String::new()), out),
        JsonValue::BinaryFloat(number) => string(&float(f64::from(*number), String::new()), out),
        JsonValue::String(text) => string(text, out),
        JsonValue::Raw(bytes) | JsonValue::JsonId(bytes) => string(&hex(bytes), out),
        JsonValue::Timestamp(value) => string(&timestamp(value, 6), out),
        JsonValue::IntervalYM(value) => {
            string(&interval_ym(value.years(), value.months()), out);
        }
        JsonValue::IntervalDS(value) => string(&interval_ds(value, 6), out),
        JsonValue::Vector(value) => out.push_str(&vector(value)),
        JsonValue::JsonArray(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                json(item, out);
            }
            out.push(']');
        }
        JsonValue::JsonObject(fields) => {
            let mut keys: Vec<&String> = fields.keys().collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                string(key, out);
                out.push(':');
                if let Some(field) = fields.get(key) {
                    json(field, out);
                }
            }
            out.push('}');
        }
    }
}

/// `[1,2.5,3]`; a sparse vector is `[dimensions,[positions],[values]]` with
/// positions counted from 1, as Oracle writes it.
pub(crate) fn vector(value: &Vector) -> String {
    match value {
        Vector::Dense(data) => vector_data(data),
        Vector::Sparse(sparse) => {
            let positions: Vec<String> = sparse
                .indices()
                .iter()
                .map(|index| (index + 1).to_string())
                .collect();
            format!(
                "[{},[{}],{}]",
                sparse.num_dimensions(),
                positions.join(","),
                vector_data(sparse.values())
            )
        }
    }
}

fn vector_data(data: &VectorData) -> String {
    fn list<T: ToString>(items: &[T]) -> String {
        let text: Vec<String> = items.iter().map(ToString::to_string).collect();
        format!("[{}]", text.join(","))
    }
    match data {
        VectorData::Float32(items) => list(items),
        VectorData::Float64(items) => list(items),
        VectorData::Int8(items) => list(items),
        VectorData::Binary(items) => list(items),
    }
}

/// Mark a value that was not read to its end.
fn truncated(mut text: String, total: usize, unit: &str) -> String {
    let _ = write!(text, "… (truncated: {total} {unit} in all)");
    text
}

/// The bytes of a CLOB read through `lob`, until past `cap`.
pub(crate) fn read_text(lob: &mut impl Read, cap: usize) -> std::io::Result<Vec<u8>> {
    let mut text = Vec::new();
    // Room for three UTF-8 bytes per UTF-16 unit, the client's own rule
    let mut chunk = vec![0; LOB_CHUNK];
    while text.len() <= cap {
        let read = match lob.read(&mut chunk) {
            // the chunk ended inside a surrogate pair: one unit less. Only
            // once: a value that is no text stays so, and every try is a
            // round trip
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                lob.read(&mut chunk[..LOB_CHUNK - 3])?
            }
            read => read?,
        };
        if read == 0 {
            break;
        }
        text.extend_from_slice(&chunk[..read]);
    }
    Ok(text)
}

/// A CLOB or NCLOB, up to `cap` bytes of text.
fn text_lob(lob: &mut Lob, cap: usize) -> Result<String, Failure> {
    let size = lob.get_size().map_err(failure)?;
    let mut text = read_text(lob, cap).map_err(lob_failure)?;
    let complete = text.len() <= cap;
    text.truncate(cap);
    // The cut may split a character: drop its first bytes
    let valid = std::str::from_utf8(&text).map_or_else(|error| error.valid_up_to(), str::len);
    text.truncate(valid);
    let text = String::from_utf8(text)
        .map_err(|_| Failure::statement("a CLOB value is not valid text"))?;
    Ok(if complete {
        text
    } else {
        truncated(text, size, "characters")
    })
}

/// A BLOB as hex, up to `cap` bytes of data.
fn binary_lob(lob: &mut Lob, cap: usize) -> Result<String, Failure> {
    let size = lob.get_size().map_err(failure)?;
    let mut bytes = Vec::new();
    let mut chunk = vec![0; LOB_CHUNK];
    while bytes.len() < cap {
        let want = chunk.len().min(cap - bytes.len());
        let read = lob.read(&mut chunk[..want]).map_err(lob_failure)?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    let text = hex(&bytes);
    Ok(if bytes.len() < size {
        truncated(text, size, "bytes")
    } else {
        text
    })
}

/// A LOB read that failed: the client wraps its own error in an `io::Error`.
fn lob_failure(error: std::io::Error) -> Failure {
    match error
        .into_inner()
        .and_then(|inner| inner.downcast::<oracledb::Error>().ok())
    {
        Some(error) => failure(*error),
        None => Failure::lost("a LOB value could not be read"),
    }
}
