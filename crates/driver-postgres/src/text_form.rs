//! PostgreSQL's binary values as the text PostgreSQL prints for them.
//!
//! Results arrive in the binary format, so every type needs a decoder here or
//! in `format_binary_element`: bytes are never guessed to be text. Each
//! function follows the type's `*_send` (layout) and `*_out` (text) functions
//! in the server. They take bytes from the network, so a short or malformed
//! value is an error, never a panic.

type Text = Result<String, String>;

/// A cursor over one value's bytes.
struct Reader<'a> {
    bytes: &'a [u8],
    what: &'static str,
}

impl<'a> Reader<'a> {
    fn new(what: &'static str, bytes: &'a [u8]) -> Self {
        Self { bytes, what }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let (head, rest) = self
            .bytes
            .split_at_checked(n)
            .ok_or_else(|| format!("{} value is truncated", self.what))?;
        self.bytes = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], String> {
        self.take(N)?
            .try_into()
            .map_err(|_| format!("{} value is truncated", self.what))
    }

    fn u8(&mut self) -> Result<u8, String> {
        self.array::<1>().map(|[b]| b)
    }

    fn u16(&mut self) -> Result<u16, String> {
        self.array().map(u16::from_be_bytes)
    }

    fn u32(&mut self) -> Result<u32, String> {
        self.array().map(u32::from_be_bytes)
    }

    fn u64(&mut self) -> Result<u64, String> {
        self.array().map(u64::from_be_bytes)
    }

    /// A 32-bit count or length that cannot be negative.
    fn count(&mut self) -> Result<usize, String> {
        let raw = self.array().map(i32::from_be_bytes)?;
        usize::try_from(raw).map_err(|_| format!("{} count {raw} is invalid", self.what))
    }

    fn text(&mut self, n: usize) -> Result<&'a str, String> {
        let what = self.what;
        std::str::from_utf8(self.take(n)?).map_err(|_| format!("{what} text is not valid UTF-8"))
    }

    /// A NUL-terminated string.
    fn cstring(&mut self) -> Result<&'a str, String> {
        let end = self
            .bytes
            .iter()
            .position(|b| *b == 0)
            .ok_or_else(|| format!("{} value is truncated", self.what))?;
        let text = self.text(end)?;
        self.take(1)?;
        Ok(text)
    }

    fn point(&mut self) -> Text {
        let x = f64::from_bits(self.u64()?);
        let y = f64::from_bits(self.u64()?);
        Ok(format!("({},{})", float(x), float(y)))
    }

    fn points(&mut self, count: usize) -> Text {
        let mut out = String::new();
        for index in 0..count {
            if index > 0 {
                out.push(',');
            }
            out.push_str(&self.point()?);
        }
        Ok(out)
    }

    fn end(self) -> Result<(), String> {
        if self.bytes.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "{} value has {} bytes too many",
                self.what,
                self.bytes.len()
            ))
        }
    }
}

/// Runs `read` over the whole of `bytes`.
fn whole<'a>(
    what: &'static str,
    bytes: &'a [u8],
    read: impl FnOnce(&mut Reader<'a>) -> Text,
) -> Text {
    let mut reader = Reader::new(what, bytes);
    let text = read(&mut reader)?;
    reader.end()?;
    Ok(text)
}

/// `float8out`: the shortest digits that read back the same, with an exponent
/// below 1e-4 and from 1e15.
pub(crate) fn float(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    let scientific = format!("{value:e}");
    match scientific
        .split_once('e')
        .and_then(|(digits, e)| Some((digits, e.parse::<i32>().ok()?)))
    {
        Some((digits, exponent)) if !(-4..15).contains(&exponent) => {
            let sign = if exponent < 0 { '-' } else { '+' };
            format!("{digits}e{sign}{:02}", exponent.abs())
        }
        _ => value.to_string(),
    }
}

/// The types only DBCrust's own decoders know, by OID. `None` for any other.
pub(crate) fn by_oid(oid: u32, bytes: &[u8]) -> Option<Text> {
    Some(match oid {
        // TID
        27 => whole("TID", bytes, |r| Ok(format!("({},{})", r.u32()?, r.u16()?))),
        // XID, CID, and regproc, regprocedure, regoper, regoperator, regclass,
        // regtype, regconfig, regdictionary, regnamespace, regrole,
        // regcollation: only the number is sent, the name takes a `::text`
        28 | 29 | 24 | 2202..=2206 | 3734 | 3769 | 4089 | 4096 | 4191 => {
            whole("OID", bytes, |r| Ok(r.u32()?.to_string()))
        }
        // XID8
        5069 => whole("XID8", bytes, |r| Ok(r.u64()?.to_string())),
        790 => whole("MONEY", bytes, |r| Ok(money(r.u64()? as i64))),
        3220 => whole("PG_LSN", bytes, |r| {
            Ok(format!("{:X}/{:X}", r.u32()?, r.u32()?))
        }),
        // TXID_SNAPSHOT, PG_SNAPSHOT
        2970 | 5038 => whole("PG_SNAPSHOT", bytes, snapshot),
        1560 | 1562 => whole("BIT", bytes, bits),
        600 => whole("POINT", bytes, Reader::point),
        601 => whole("LSEG", bytes, |r| Ok(format!("[{}]", r.points(2)?))),
        602 => whole("PATH", bytes, |r| {
            let closed = r.u8()? != 0;
            let count = r.count()?;
            let points = r.points(count)?;
            Ok(if closed {
                format!("({points})")
            } else {
                format!("[{points}]")
            })
        }),
        603 => whole("BOX", bytes, |r| r.points(2)),
        604 => whole("POLYGON", bytes, |r| {
            let count = r.count()?;
            Ok(format!("({})", r.points(count)?))
        }),
        628 => whole("LINE", bytes, |r| {
            let [a, b, c] = [r.u64()?, r.u64()?, r.u64()?].map(|x| float(f64::from_bits(x)));
            Ok(format!("{{{a},{b},{c}}}"))
        }),
        718 => whole("CIRCLE", bytes, |r| {
            let center = r.point()?;
            Ok(format!("<{center},{}>", float(f64::from_bits(r.u64()?))))
        }),
        3614 => whole("TSVECTOR", bytes, tsvector),
        3615 => whole("TSQUERY", bytes, tsquery),
        4072 => versioned("JSONPATH", bytes),
        _ => return None,
    })
}

/// The contrib types whose OID differs per database, by name.
pub(crate) fn by_extension_name(name: &str, bytes: &[u8]) -> Option<Text> {
    // `name` is qualified when the type's schema is not on the search path
    let name = name.rsplit('.').next().unwrap_or(name).trim_matches('"');
    Some(match name.to_ascii_lowercase().as_str() {
        "citext" => whole("CITEXT", bytes, |r| r.text(bytes.len()).map(str::to_string)),
        "ltree" | "lquery" | "ltxtquery" => versioned("LTREE", bytes),
        "hstore" => whole("HSTORE", bytes, hstore),
        "cube" => whole("CUBE", bytes, cube),
        _ => return None,
    })
}

/// A version byte (always 1), then the text.
fn versioned(what: &'static str, bytes: &[u8]) -> Text {
    whole(what, bytes, |r| match r.u8()? {
        1 => r.text(bytes.len() - 1).map(str::to_string),
        version => Err(format!("{what} version {version} is unknown")),
    })
}

/// MONEY arrives as a count of the smallest unit. The currency sign, the
/// separators and the number of decimals belong to the server's `lc_monetary`,
/// which a result does not carry: this is the plain amount with the two
/// decimals nearly every locale has.
fn money(units: i64) -> String {
    let sign = if units < 0 { "-" } else { "" };
    let units = units.unsigned_abs();
    format!("{sign}{}.{:02}", units / 100, units % 100)
}

fn bits(r: &mut Reader<'_>) -> Text {
    let count = r.count()?;
    let data = r.take(count.div_ceil(8))?;
    Ok((0..count)
        .map(|bit| {
            if data[bit / 8] & (0x80 >> (bit % 8)) == 0 {
                '0'
            } else {
                '1'
            }
        })
        .collect())
}

fn snapshot(r: &mut Reader<'_>) -> Text {
    let count = r.count()?;
    let mut out = format!("{}:{}:", r.u64()?, r.u64()?);
    for index in 0..count {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&r.u64()?.to_string());
    }
    Ok(out)
}

/// `'word'` with quotes and backslashes doubled.
fn push_lexeme(out: &mut String, lexeme: &str) {
    out.push('\'');
    for c in lexeme.chars() {
        if c == '\'' || c == '\\' {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
}

fn tsvector(r: &mut Reader<'_>) -> Text {
    let mut out = String::new();
    for index in 0..r.count()? {
        if index > 0 {
            out.push(' ');
        }
        push_lexeme(&mut out, r.cstring()?);
        for position in 0..r.u16()? {
            out.push(if position == 0 { ':' } else { ',' });
            // Two bits of weight (D, the default, is not printed), 14 of position
            let entry = r.u16()?;
            out.push_str(&(entry & 0x3FFF).to_string());
            out.push_str(["", "C", "B", "A"][usize::from(entry >> 14)]);
        }
    }
    Ok(out)
}

fn tsquery(r: &mut Reader<'_>) -> Text {
    /// `!` binds tighter than `<->`, then `&`, then `|`.
    const NOT: u8 = 4;
    /// Deeper than any query a person writes; keeps hostile input off the stack.
    const MAX_DEPTH: usize = 500;

    /// The operators come first, then the right operand, then the left one.
    fn node(r: &mut Reader<'_>, parent: u8, right_of_phrase: bool, depth: usize) -> Text {
        if depth > MAX_DEPTH {
            return Err("TSQUERY value is nested too deeply".to_string());
        }
        let mut out = String::new();
        if r.u8()? == 1 {
            let weights = r.u8()?;
            let prefix = r.u8()? != 0;
            push_lexeme(&mut out, r.cstring()?);
            if prefix || weights != 0 {
                out.push(':');
            }
            if prefix {
                out.push('*');
            }
            for (bit, letter) in [(8, 'A'), (4, 'B'), (2, 'C'), (1, 'D')] {
                if weights & bit != 0 {
                    out.push(letter);
                }
            }
            return Ok(out);
        }
        let (priority, text) = match r.u8()? {
            1 => {
                let operand = node(r, NOT, false, depth + 1)?;
                (NOT, format!("!{operand}"))
            }
            operator @ 2..=4 => {
                let (priority, symbol) = match operator {
                    2 => (2, "&".to_string()),
                    3 => (1, "|".to_string()),
                    _ => match r.u16()? {
                        1 => (3, "<->".to_string()),
                        distance => (3, format!("<{distance}>")),
                    },
                };
                let right = node(r, priority, operator == 4, depth + 1)?;
                let left = node(r, priority, false, depth + 1)?;
                (priority, format!("{left} {symbol} {right}"))
            }
            operator => return Err(format!("TSQUERY operator {operator} is unknown")),
        };
        // a <-> (b <-> c) is not (a <-> b) <-> c
        Ok(if priority < parent || (right_of_phrase && priority == 3) {
            format!("( {text} )")
        } else {
            text
        })
    }

    if r.count()? == 0 {
        return Ok(String::new());
    }
    node(r, 0, false, 0)
}

fn hstore(r: &mut Reader<'_>) -> Text {
    fn push(out: &mut String, text: &str) {
        out.push('"');
        for c in text.chars() {
            if c == '"' || c == '\\' {
                out.push('\\');
            }
            out.push(c);
        }
        out.push('"');
    }
    let mut out = String::new();
    for index in 0..r.count()? {
        if index > 0 {
            out.push_str(", ");
        }
        let length = r.count()?;
        push(&mut out, r.text(length)?);
        out.push_str("=>");
        match r.u32()? {
            u32::MAX => out.push_str("NULL"),
            length => push(&mut out, r.text(length as usize)?),
        }
    }
    Ok(out)
}

fn cube(r: &mut Reader<'_>) -> Text {
    // The top bit says the two corners are the same point, sent once
    let header = r.u32()?;
    let dimensions = header & 0x7FFF_FFFF;
    let corners = if header >> 31 == 1 { 1 } else { 2 };
    let mut out = String::new();
    for corner in 0..corners {
        out.push_str(if corner == 0 { "(" } else { ",(" });
        for index in 0..dimensions {
            if index > 0 {
                out.push_str(", ");
            }
            out.push_str(&float(f64::from_bits(r.u64()?)));
        }
        out.push(')');
    }
    Ok(out)
}

/// The type of the bounds of a built-in range or multirange, and whether it
/// is a multirange.
pub(crate) fn range_bounds(oid: u32) -> Option<(u32, bool)> {
    Some(match oid {
        3904 => (23, false),
        3906 => (1700, false),
        3908 => (1114, false),
        3910 => (1184, false),
        3912 => (1082, false),
        3926 => (20, false),
        4451 => (23, true),
        4532 => (1700, true),
        4533 => (1114, true),
        4534 => (1184, true),
        4535 => (1082, true),
        4536 => (20, true),
        _ => return None,
    })
}

/// `[1,5)`, `(,2026-01-01]`, `empty`; `bound` prints one bound.
pub(crate) fn range(bytes: &[u8], bound: &dyn Fn(&[u8]) -> Text) -> Text {
    const EMPTY: u8 = 0x01;
    const LOWER_INCLUSIVE: u8 = 0x02;
    const UPPER_INCLUSIVE: u8 = 0x04;
    const LOWER_INFINITE: u8 = 0x08;
    const UPPER_INFINITE: u8 = 0x10;

    whole("range", bytes, |r| {
        let flags = r.u8()?;
        if flags & EMPTY != 0 {
            return Ok("empty".to_string());
        }
        let mut side = |infinite: u8| -> Text {
            if flags & infinite != 0 {
                return Ok(String::new());
            }
            let length = r.count()?;
            let text = bound(r.take(length)?)?;
            Ok(quote(&text, &['(', ')', '[', ']', ',', '"', '\\']))
        };
        let lower = side(LOWER_INFINITE)?;
        let upper = side(UPPER_INFINITE)?;
        let open = if flags & LOWER_INCLUSIVE != 0 {
            '['
        } else {
            '('
        };
        let close = if flags & UPPER_INCLUSIVE != 0 {
            ']'
        } else {
            ')'
        };
        Ok(format!("{open}{lower},{upper}{close}"))
    })
}

/// `{[1,3),[5,8)}`.
pub(crate) fn multirange(bytes: &[u8], bound: &dyn Fn(&[u8]) -> Text) -> Text {
    whole("multirange", bytes, |r| {
        let mut out = String::from("{");
        for index in 0..r.count()? {
            if index > 0 {
                out.push(',');
            }
            let length = r.count()?;
            out.push_str(&range(r.take(length)?, bound)?);
        }
        out.push('}');
        Ok(out)
    })
}

/// `record_out` and `range_out`: a part that is empty or holds whitespace or a
/// `special` character is quoted, its quotes and backslashes doubled.
pub(crate) fn quote(text: &str, special: &[char]) -> String {
    if !text.is_empty() && !text.contains(special) && !text.contains(is_space) {
        return text.to_string();
    }
    let mut out = String::from("\"");
    for c in text.chars() {
        if c == '"' || c == '\\' {
            out.push(c);
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// What the server's `isspace` calls whitespace.
pub(crate) fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

const DAY: i64 = 86_400_000_000;

/// The proleptic Gregorian date `days` after 2000-01-01, as the server prints
/// it: the year has at least four digits and `BC` follows the whole value.
/// `chrono` covers fewer years than PostgreSQL, hence the arithmetic
/// (Howard Hinnant's `civil_from_days`).
fn civil(days: i64) -> (String, &'static str) {
    let z = days + 10_957 + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    // There is no year 0: it is 1 BC
    let (year, era) = if year > 0 {
        (year, "")
    } else {
        (1 - year, " BC")
    };
    (format!("{year:04}-{month:02}-{day:02}"), era)
}

/// DATE from days since 2000-01-01.
pub(crate) fn date(days: i32) -> String {
    match days {
        i32::MAX => "infinity".to_string(),
        i32::MIN => "-infinity".to_string(),
        days => {
            let (date, era) = civil(i64::from(days));
            date + era
        }
    }
}

/// `HH:MM:SS` with as many decimals as needed; 24:00:00 is a valid TIME.
fn clock(micros: i64) -> String {
    let mut text = format!(
        "{:02}:{:02}:{:02}",
        micros / 3_600_000_000,
        micros / 60_000_000 % 60,
        micros / 1_000_000 % 60
    );
    let fraction = micros % 1_000_000;
    if fraction != 0 {
        text.push_str(format!(".{fraction:06}").trim_end_matches('0'));
    }
    text
}

/// TIMESTAMP from microseconds since 2000-01-01, or TIMESTAMPTZ in UTC with
/// `zone` = `+00`.
pub(crate) fn timestamp(micros: i64, zone: &str) -> String {
    match micros {
        i64::MAX => "infinity".to_string(),
        i64::MIN => "-infinity".to_string(),
        micros => {
            let (date, era) = civil(micros.div_euclid(DAY));
            format!("{date} {}{zone}{era}", clock(micros.rem_euclid(DAY)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn bytes(hex_text: &str) -> Vec<u8> {
        hex::decode(hex_text.replace(' ', "")).unwrap()
    }

    // The bytes are what PostgreSQL 16 sends
    #[rstest]
    #[case::money(790, "00000000000004e2", "12.50")]
    #[case::money_negative(790, "fffffffff8a432eb", "-1234567.89")]
    #[case::money_cents(790, "fffffffffffffffb", "-0.05")]
    #[case::money_minimum(790, "8000000000000000", "-92233720368547758.08")]
    #[case::bit(1560, "00000003 a0", "101")]
    #[case::varbit(1562, "0000000b b3a0", "10110011101")]
    #[case::varbit_empty(1562, "00000000", "")]
    #[case::point(600, "3ff0000000000000 4000000000000000", "(1,2)")]
    #[case::boxes(
        603,
        "3ff0000000000000 3ff0000000000000 0000000000000000 0000000000000000",
        "(1,1),(0,0)"
    )]
    #[case::lseg(
        601,
        "0000000000000000 0000000000000000 3ff0000000000000 3ff0000000000000",
        "[(0,0),(1,1)]"
    )]
    #[case::path_open(602, "00 00000001 3ff0000000000000 4000000000000000", "[(1,2)]")]
    #[case::path_closed(602, "01 00000001 3ff0000000000000 4000000000000000", "((1,2))")]
    #[case::polygon(604, "00000001 3ff0000000000000 4000000000000000", "((1,2))")]
    #[case::line(628, "3ff0000000000000 4000000000000000 4008000000000000", "{1,2,3}")]
    #[case::circle(718, "0000000000000000 0000000000000000 4000000000000000", "<(0,0),2>")]
    #[case::tsvector(3614, "00000002 6100 0000 6200 0000", "'a' 'b'")]
    #[case::tsvector_positions(3614, "00000001 612700 0003 c001 4002 0003", "'a''':1A,2C,3")]
    #[case::tsquery(3615, "00000003 0202 01000062 00 01000061 00", "'a' & 'b'")]
    #[case::tsquery_empty(3615, "00000000", "")]
    #[case::lsn(3220, "00000016 b374d848", "16/B374D848")]
    #[case::regclass(2205, "000004eb", "1259")]
    #[case::xid(28, "ffffffff", "4294967295")]
    #[case::xid8(5069, "0000000000000005", "5")]
    #[case::tid(27, "00000000 0001", "(0,1)")]
    #[case::snapshot(
        2970,
        "00000002 000000000000000a 0000000000000014 000000000000000a 000000000000000e",
        "10:20:10,14"
    )]
    #[case::jsonpath(4072, "01 242e226122", "$.\"a\"")]
    fn a_value_is_printed_like_postgresql(
        #[case] oid: u32,
        #[case] value: &str,
        #[case] expected: &str,
    ) {
        let value = bytes(value);
        assert_eq!(by_oid(oid, &value).unwrap().unwrap(), expected);
        // Cut anywhere, or one byte longer: an error, not a panic
        for end in 0..value.len() {
            assert!(by_oid(oid, &value[..end]).unwrap().is_err() || oid == 4072);
        }
        if oid != 4072 {
            let longer = [value.as_slice(), &[0]].concat();
            assert!(by_oid(oid, &longer).unwrap().is_err());
        }
    }

    #[rstest]
    #[case::hstore(
        "hstore",
        "00000002 00000001 61 00000002 2231 00000001 62 ffffffff",
        r#""a"=>"\"1", "b"=>NULL"#
    )]
    #[case::ltree("ltree", "01 612e62", "a.b")]
    #[case::qualified("ext.ltree", "01 612e62", "a.b")]
    #[case::cube_point("cube", "80000002 3ff0000000000000 4000000000000000", "(1, 2)")]
    #[case::cube("cube", "00000001 3ff0000000000000 4000000000000000", "(1),(2)")]
    fn an_extension_type_is_printed_like_postgresql(
        #[case] name: &str,
        #[case] value: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(
            by_extension_name(name, &bytes(value)).unwrap().unwrap(),
            expected
        );
    }

    #[rstest]
    #[case(0.1, "0.1")]
    #[case(-0.0, "-0")]
    #[case(0.0001, "0.0001")]
    #[case(0.00001, "1e-05")]
    #[case(123_456_789_012_345.0, "123456789012345")]
    #[case(1e15, "1e+15")]
    #[case(-1.5e300, "-1.5e+300")]
    #[case(f64::INFINITY, "Infinity")]
    #[case(f64::NAN, "NaN")]
    fn floats_are_printed_like_postgresql(#[case] value: f64, #[case] expected: &str) {
        assert_eq!(float(value), expected);
    }

    #[rstest]
    #[case(0, "2000-01-01")]
    #[case(-1, "1999-12-31")]
    #[case(59, "2000-02-29")]
    #[case(-730_119, "0001-01-01")]
    #[case(-730_120, "0001-12-31 BC")]
    #[case(2_921_940, "10000-01-01")]
    #[case(i32::MAX, "infinity")]
    #[case(i32::MIN, "-infinity")]
    fn dates_are_printed_like_postgresql(#[case] days: i32, #[case] expected: &str) {
        assert_eq!(date(days), expected);
    }

    #[rstest]
    #[case(0, "", "2000-01-01 00:00:00")]
    #[case(-1, "+00", "1999-12-31 23:59:59.999999+00")]
    #[case(1_500_000, "", "2000-01-01 00:00:01.5")]
    #[case(-730_120 * DAY, "+00", "0001-12-31 00:00:00+00 BC")]
    #[case(i64::MAX, "+00", "infinity")]
    #[case(i64::MIN, "", "-infinity")]
    fn timestamps_are_printed_like_postgresql(
        #[case] micros: i64,
        #[case] zone: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(timestamp(micros, zone), expected);
    }
}
