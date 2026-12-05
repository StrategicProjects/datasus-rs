//! dBase (DBF) parsing: header validation, column typing and record
//! decoding.  Mirrors `dbf_parser.c` from the datasusr R package.
//!
//! Values are pushed into a [`Sink`] so each front end (Arrow builders, R
//! vectors, ...) allocates its own columns and no intermediate table is
//! built.

use std::sync::Arc;

use crate::blast::BlastError;
use crate::container::{
    record_area_limit, truncated_dbf, Container, DbfData, Packed, RecordStream, Source,
};
use crate::Error;

/// Output type of a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColType {
    Character,
    Integer,
    Double,
    Logical,
    Date,
}

impl ColType {
    /// Parse the names used by datasusr's `col_types`.
    pub fn from_name(x: &str) -> Option<ColType> {
        match x {
            "character" => Some(ColType::Character),
            "integer" => Some(ColType::Integer),
            "double" => Some(ColType::Double),
            "logical" => Some(ColType::Logical),
            "date" => Some(ColType::Date),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            ColType::Character => "character",
            ColType::Integer => "integer",
            ColType::Double => "double",
            ColType::Logical => "logical",
            ColType::Date => "date",
        }
    }
}

/// Encoding of character fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Encoding {
    /// ISO-8859-1, the encoding of DATASUS files.
    #[default]
    Latin1,
    Utf8,
}

impl Encoding {
    /// Accepts the same aliases as datasusr (case-insensitive).
    pub fn from_name(x: &str) -> Option<Encoding> {
        match x.to_ascii_lowercase().as_str() {
            "latin1" | "latin-1" | "iso-8859-1" | "iso8859-1" => Some(Encoding::Latin1),
            "utf-8" | "utf8" => Some(Encoding::Utf8),
            _ => None,
        }
    }

    /// Append `raw` to `out` as UTF-8.  Invalid UTF-8 input is replaced
    /// with U+FFFD.
    pub fn decode_into(self, raw: &[u8], out: &mut String) {
        match std::str::from_utf8(raw) {
            Ok(s) if self == Encoding::Utf8 || raw.is_ascii() => out.push_str(s),
            _ => match self {
                Encoding::Latin1 => out.extend(raw.iter().map(|&b| b as char)),
                Encoding::Utf8 => out.push_str(&String::from_utf8_lossy(raw)),
            },
        }
    }

    pub fn decode(self, raw: &[u8]) -> String {
        let mut s = String::with_capacity(raw.len());
        self.decode_into(raw, &mut s);
        s
    }
}

/// Reader options; the defaults match `read_datasus_dbc()`.
#[derive(Debug, Clone)]
pub struct ReadOptions {
    /// Columns to keep (case-insensitive).  `None` or empty keeps all.
    pub select: Option<Vec<String>>,
    /// Maximum number of live (non-deleted) records to read.
    pub n_max: Option<u64>,
    /// Trim whitespace from character fields.  Numeric, date and logical
    /// fields are always trimmed before parsing.
    pub trim_ws: bool,
    pub encoding: Encoding,
    /// Scan numeric fields to tell integer columns from double columns.
    pub guess_types: bool,
    /// Explicit column types, matched case-insensitively by field name.
    pub col_types: Vec<(String, ColType)>,
    /// Return `D` fields as dates instead of text.
    pub parse_dates: bool,
}

impl Default for ReadOptions {
    fn default() -> Self {
        ReadOptions {
            select: None,
            n_max: None,
            trim_ws: true,
            encoding: Encoding::Latin1,
            guess_types: true,
            col_types: Vec::new(),
            parse_dates: false,
        }
    }
}

/// A field as declared in the DBF header.
#[derive(Debug, Clone)]
pub struct Field {
    /// Field name as stored (decoded as Latin-1).
    pub name: String,
    /// dBase type byte (`C`, `N`, `F`, `D`, `L`, ...).
    pub dbf_type: u8,
    pub len: u8,
    pub dec: u8,
    /// Output type; `None` when the field was not selected.
    pub col_type: Option<ColType>,
    offset: usize,
}

/// Receives decoded values, one call per selected column per row, in row
/// order.  `col` indexes [`Table::columns`]; `row` restarts at 0 on every
/// [`Table::read_rows`] call.
pub trait Sink {
    fn int(&mut self, col: usize, row: usize, value: Option<i32>);
    fn double(&mut self, col: usize, row: usize, value: Option<f64>);
    fn logical(&mut self, col: usize, row: usize, value: Option<bool>);
    /// Days since 1970-01-01.
    fn date(&mut self, col: usize, row: usize, value: Option<i32>);
    /// Raw field bytes in the file encoding (see [`Encoding::decode_into`]),
    /// already trimmed.  Character values are never missing; a blank field
    /// is the empty string.
    fn text(&mut self, col: usize, row: usize, raw: &[u8]);
}

/// Position inside the record area, so rows can be read in batches.
#[derive(Default)]
pub struct Cursor {
    raw: usize,
    row: usize,
    /// Decompression state, for a record area that is not held in memory.
    stream: Option<RecordStream>,
}

/// Where the records of a [`Table`] are.
enum Records {
    Memory(DbfData),
    Packed(Packed),
}

/// A parsed DBF header plus the record area it describes.
///
/// The record area of a DBC file is not kept in memory: it is decompressed
/// once to count the rows and settle the column types, and again, a few
/// records at a time, while the rows are read.
pub struct Table {
    records: Records,
    container: Container,
    records_len: usize,
    fields: Vec<Field>,
    columns: Vec<usize>,
    record_len: usize,
    n_scan: usize,
    n_rows: usize,
    declared_records: u32,
    trim_ws: bool,
    encoding: Encoding,
    warnings: Vec<String>,
    unmatched_select: Vec<String>,
}

fn le_u16(p: &[u8]) -> u16 {
    u16::from_le_bytes([p[0], p[1]])
}

fn le_u32(p: &[u8]) -> u32 {
    u32::from_le_bytes([p[0], p[1], p[2], p[3]])
}

/// C `isspace()` in the "C" locale.
#[inline]
fn is_space(b: u8) -> bool {
    b == b' ' || (0x09..=0x0D).contains(&b)
}

#[inline]
fn trim(src: &[u8]) -> &[u8] {
    let mut s = 0;
    let mut e = src.len();
    while s < e && is_space(src[s]) {
        s += 1;
    }
    while e > s && is_space(src[e - 1]) {
        e -= 1;
    }
    &src[s..e]
}

/// The C reader copies fields into NUL-terminated strings, so a value ends
/// at the first NUL byte (DATASUS files do pad some fields with NULs).
#[inline]
fn until_nul(src: &[u8]) -> &[u8] {
    match src.iter().position(|&b| b == 0) {
        Some(i) => &src[..i],
        None => src,
    }
}

/// Decimal integer representable as a non-missing R integer: `i32::MIN` is
/// rejected because it is R's `NA_integer_`.
fn parse_int(x: &[u8]) -> Option<i32> {
    let (neg, digits) = match x.first() {
        Some(b'-') => (true, &x[1..]),
        Some(b'+') => (false, &x[1..]),
        _ => (false, x),
    };
    if digits.is_empty() {
        return None;
    }
    let mut val: i64 = 0;
    for &b in digits {
        if !b.is_ascii_digit() {
            return None;
        }
        val = val * 10 + (b - b'0') as i64;
        if val > i32::MAX as i64 + 1 {
            return None;
        }
    }
    let val = if neg { -val } else { val };
    if val <= i32::MIN as i64 || val > i32::MAX as i64 {
        return None;
    }
    Some(val as i32)
}

/// `strtod()` over the whole string.  Hexadecimal floats and `nan(...)`,
/// which `strtod()` accepts, are not supported.
fn parse_double(x: &[u8]) -> Option<f64> {
    std::str::from_utf8(x).ok()?.parse::<f64>().ok()
}

fn days_in_month(year: i32, month: i32) -> i32 {
    const MDAYS: [i32; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if month == 2 {
        let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
        return if leap { 29 } else { 28 };
    }
    MDAYS[(month - 1) as usize]
}

/// `YYYYMMDD` (first 8 bytes of `src`) to days since 1970-01-01.
fn parse_date(src: &[u8]) -> Option<i32> {
    if src.len() < 8 || !src[..8].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let d = |i: usize| (src[i] - b'0') as i32;
    let year = d(0) * 1000 + d(1) * 100 + d(2) * 10 + d(3);
    let month = d(4) * 10 + d(5);
    let day = d(6) * 10 + d(7);
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    // Howard Hinnant's days_from_civil.
    let y = year - (month <= 2) as i32;
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146097 + doe - 719468)
}

/// What the header and the options say about a file, before its records
/// are looked at.
struct Plan {
    fields: Vec<Field>,
    columns: Vec<usize>,
    /// Numeric fields whose type depends on the values: indexes into `fields`.
    infer: Vec<usize>,
    record_len: usize,
    declared_records: u32,
    unmatched_select: Vec<String>,
}

impl Plan {
    fn new(header: &[u8], opts: &ReadOptions) -> Result<Plan, Error> {
        if header.len() < 32 {
            return Err(Error::Header("Invalid DBF header: too small.".into()));
        }
        let declared_records = le_u32(&header[4..]);
        let header_len_decl = le_u16(&header[8..]) as usize;
        let record_len = le_u16(&header[10..]) as usize;

        if header_len_decl > header.len() || record_len == 0 {
            return Err(Error::Header("Invalid DBF header.".into()));
        }
        if header_len_decl < 33 || (header_len_decl - 33) % 32 != 0 {
            return Err(Error::Header("Invalid DBF header field descriptor section.".into()));
        }
        let n_fields = (header_len_decl - 33) / 32;
        if n_fields == 0 {
            return Err(Error::Header("No DBF fields found.".into()));
        }

        let mut sum_len = 1usize;
        for i in 0..n_fields {
            let flen = header[32 + i * 32 + 16] as usize;
            if flen == 0 {
                return Err(Error::Header(format!(
                    "Invalid DBF header: field {} has length 0.",
                    i + 1
                )));
            }
            sum_len += flen;
        }
        if sum_len > record_len {
            return Err(Error::Header(format!(
                "Invalid DBF header: field lengths (1 + {} bytes) exceed the declared record length ({} bytes).",
                sum_len - 1,
                record_len
            )));
        }

        let select: Vec<String> = opts
            .select
            .iter()
            .flatten()
            .map(|s| s.to_uppercase())
            .collect();
        let declared: Vec<(String, ColType)> = opts
            .col_types
            .iter()
            .map(|(n, t)| (n.to_uppercase(), *t))
            .collect();

        let mut fields = Vec::with_capacity(n_fields);
        let mut columns = Vec::new();
        let mut infer = Vec::new();
        let mut upper_names = Vec::new();
        let mut offset = 1usize;

        for i in 0..n_fields {
            let fd = &header[32 + i * 32..32 + i * 32 + 32];
            let name = Encoding::Latin1.decode(until_nul(&fd[..11]));
            let upper = name.to_ascii_uppercase();
            let dbf_type = fd[11];
            let len = fd[16];
            let dec = fd[17];
            let keep = select.is_empty() || select.contains(&upper);

            let mut field = Field { name, dbf_type, len, dec, col_type: None, offset };
            offset += len as usize;

            if keep {
                let target = match declared.iter().find(|(n, _)| *n == upper) {
                    Some((_, t)) => *t,
                    None => match dbf_type {
                        b'L' => ColType::Logical,
                        b'D' if opts.parse_dates => ColType::Date,
                        b'D' => ColType::Character,
                        b'N' | b'F' if dec > 0 => ColType::Double,
                        b'N' | b'F' if opts.guess_types => {
                            // Integer unless some value needs a double.
                            infer.push(i);
                            ColType::Integer
                        }
                        b'N' | b'F' => ColType::Integer,
                        _ => ColType::Character,
                    },
                };
                field.col_type = Some(target);
                columns.push(i);
                upper_names.push(upper);
            }
            fields.push(field);
        }

        let mut unmatched_select: Vec<String> = Vec::new();
        for s in opts.select.iter().flatten() {
            let up = s.to_uppercase();
            if !upper_names.contains(&up) && !unmatched_select.contains(s) {
                unmatched_select.push(s.clone());
            }
        }

        Ok(Plan { fields, columns, infer, record_len, declared_records, unmatched_select })
    }
}

/// One pass over the records: counts the rows to read and finds the numeric
/// fields that need a double.  Deleted records (`*` flag) are skipped and
/// `n_max` counts live records.
struct Scan {
    n_max: u64,
    n_scan: usize,
    n_rows: usize,
    /// Fields still taken for integers: (index, offset, length).
    pending: Vec<(usize, usize, usize)>,
    doubles: Vec<usize>,
}

impl Scan {
    fn new(plan: &Plan, opts: &ReadOptions) -> Scan {
        let pending = plan
            .infer
            .iter()
            .map(|&i| (i, plan.fields[i].offset, plan.fields[i].len as usize))
            .collect();
        Scan {
            n_max: opts.n_max.unwrap_or(u64::MAX),
            n_scan: 0,
            n_rows: 0,
            pending,
            doubles: Vec::new(),
        }
    }

    /// Look at the whole records in `chunk`, which follow the ones already
    /// seen.
    fn feed(&mut self, chunk: &[u8], record_len: usize) {
        for rec in chunk.chunks_exact(record_len) {
            if self.n_rows as u64 >= self.n_max {
                return;
            }
            self.n_scan += 1;
            if rec[0] == b'*' {
                continue;
            }
            self.n_rows += 1;

            let doubles = &mut self.doubles;
            self.pending.retain(|&(i, offset, len)| {
                let t = until_nul(trim(&rec[offset..offset + len]));
                let double = !t.is_empty()
                    && (t.iter().any(|&b| b == b'.' || b == b'e' || b == b'E')
                        || parse_int(t).is_none());
                if double {
                    doubles.push(i);
                }
                !double
            });
        }
    }
}

impl Table {
    /// Validate the header of `data` and decide which columns to read and
    /// with which types.
    pub fn new(data: DbfData, opts: &ReadOptions) -> Result<Table, Error> {
        let plan = Plan::new(data.header(), opts)?;
        Table::from_memory(data, plan, opts)
    }

    /// Same as [`Table::new`], for a file whose record area may still be
    /// compressed.
    pub(crate) fn from_source(source: Source, opts: &ReadOptions) -> Result<Table, Error> {
        let (buf, header_len, offsets, max_bytes) = match source {
            Source::Memory(data) => return Table::new(data, opts),
            Source::Packed { buf, header_len, offsets, max_bytes } => {
                (buf, header_len, offsets, max_bytes)
            }
        };

        let plan = Plan::new(&buf[..header_len], opts)?;
        let record_len = plan.record_len;
        let (limit, limit_is_end) = record_area_limit(&buf[..header_len], max_bytes);
        let buf = Arc::new(buf);
        let mut failure = BlastError::OutOfInput;

        for payload in offsets {
            let packed = Packed { buf: Arc::clone(&buf), payload, limit, limit_is_end };
            let mut scan = Scan::new(&plan, opts);
            let mut stream = packed.records();
            let result = loop {
                match stream.peek(record_len, usize::MAX) {
                    Ok([]) => break Ok(()),
                    Ok(chunk) => {
                        let n = chunk.len();
                        scan.feed(chunk, record_len);
                        stream.consume(n);
                    }
                    Err(e) => break Err(e),
                }
            };
            match result {
                Ok(()) => {
                    let records_len = stream.produced();
                    drop(stream);
                    return Ok(Table::finish(
                        Records::Packed(packed),
                        Container::Dbc,
                        records_len,
                        plan,
                        scan,
                        opts,
                    ));
                }
                Err(BlastError::OutputLimit) => return Err(Error::TooLarge { max_bytes }),
                Err(e) => failure = e,
            }
        }

        // Not a DBC: a truncated plain DBF.  Read what is there.
        let buf = Arc::try_unwrap(buf).unwrap_or_else(|shared| (*shared).clone());
        match truncated_dbf(buf, header_len) {
            Ok(data) => Table::from_memory(data, plan, opts),
            Err(_) => Err(Error::Blast { code: failure.code(), record_area: true }),
        }
    }

    fn from_memory(data: DbfData, plan: Plan, opts: &ReadOptions) -> Result<Table, Error> {
        let records = data.records();
        let n_records = (plan.declared_records as usize).min(records.len() / plan.record_len);
        let mut scan = Scan::new(&plan, opts);
        scan.feed(&records[..n_records * plan.record_len], plan.record_len);
        let (container, records_len) = (data.container(), records.len());
        Ok(Table::finish(Records::Memory(data), container, records_len, plan, scan, opts))
    }

    fn finish(
        records: Records,
        container: Container,
        records_len: usize,
        plan: Plan,
        scan: Scan,
        opts: &ReadOptions,
    ) -> Table {
        let Plan { mut fields, columns, record_len, declared_records, unmatched_select, .. } = plan;
        for i in scan.doubles {
            fields[i].col_type = Some(ColType::Double);
        }

        let mut warnings = Vec::new();
        let n_records = declared_records as usize;
        let available = (records_len / record_len).min(u32::MAX as usize);
        if available < n_records {
            warnings.push(format!(
                "DBF declares {n_records} records but only {available} are present; reading {available}."
            ));
        }

        Table {
            records,
            container,
            records_len,
            fields,
            columns,
            record_len,
            n_scan: scan.n_scan,
            n_rows: scan.n_rows,
            declared_records,
            trim_ws: opts.trim_ws,
            encoding: opts.encoding,
            warnings,
            unmatched_select,
        }
    }

    /// All fields declared in the header, selected or not.
    pub fn fields(&self) -> &[Field] {
        &self.fields
    }

    /// Selected columns, in file order.
    pub fn columns(&self) -> impl ExactSizeIterator<Item = &Field> + '_ {
        self.columns.iter().map(|&i| &self.fields[i])
    }

    pub fn n_cols(&self) -> usize {
        self.columns.len()
    }

    /// Number of rows that reading will produce (live records, capped by
    /// `n_max`).
    pub fn n_rows(&self) -> usize {
        self.n_rows
    }

    /// Record count declared in the header (includes deleted records).
    pub fn declared_records(&self) -> u32 {
        self.declared_records
    }

    pub fn encoding(&self) -> Encoding {
        self.encoding
    }

    /// Non-fatal problems found in the file (e.g. missing records).
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Names in `select` that matched no field.
    pub fn unmatched_select(&self) -> &[String] {
        &self.unmatched_select
    }

    /// How the file was recognised.
    pub fn container(&self) -> Container {
        self.container
    }

    /// Size in bytes of the uncompressed record area.
    pub fn records_len(&self) -> usize {
        self.records_len
    }

    /// Decode up to `max_rows` rows starting at `cursor`, pushing the values
    /// into `sink`.  Returns the number of rows decoded; 0 means the end.
    ///
    /// A cursor belongs to the table it was first used with.
    pub fn read_rows<S: Sink>(&self, cursor: &mut Cursor, max_rows: usize, sink: &mut S) -> usize {
        let mut done = 0usize;

        match &self.records {
            Records::Memory(data) => {
                let records = data.records();
                while cursor.raw < self.n_scan && cursor.row < self.n_rows && done < max_rows {
                    let start = cursor.raw * self.record_len;
                    let rec = &records[start..start + self.record_len];
                    cursor.raw += 1;
                    if rec[0] == b'*' {
                        continue;
                    }
                    decode_record(&self.fields, &self.columns, self.trim_ws, rec, done, sink);
                    done += 1;
                    cursor.row += 1;
                }
            }
            Records::Packed(packed) => {
                if cursor.stream.is_none() {
                    if cursor.raw != 0 {
                        return 0;
                    }
                    cursor.stream = Some(packed.records());
                }
                let Some(stream) = cursor.stream.as_mut() else { return 0 };

                while cursor.raw < self.n_scan && cursor.row < self.n_rows && done < max_rows {
                    // The first pass already decompressed these records, so
                    // an error here cannot happen; stop if it does.
                    let chunk = match stream.peek(self.record_len, self.n_scan - cursor.raw) {
                        Ok(chunk) if !chunk.is_empty() => chunk,
                        _ => break,
                    };
                    let mut used = 0usize;
                    for rec in chunk.chunks_exact(self.record_len) {
                        if cursor.row >= self.n_rows || done >= max_rows {
                            break;
                        }
                        used += 1;
                        if rec[0] == b'*' {
                            continue;
                        }
                        decode_record(&self.fields, &self.columns, self.trim_ws, rec, done, sink);
                        done += 1;
                        cursor.row += 1;
                    }
                    cursor.raw += used;
                    stream.consume(used * self.record_len);
                }
            }
        }
        done
    }
}

/// Push the selected fields of one live record into `sink` as row `row`.
#[inline]
fn decode_record<S: Sink>(
    fields: &[Field],
    columns: &[usize],
    trim_ws: bool,
    rec: &[u8],
    row: usize,
    sink: &mut S,
) {
    for (c, &fi) in columns.iter().enumerate() {
        let f = &fields[fi];
        let raw = &rec[f.offset..f.offset + f.len as usize];

        match f.col_type {
            Some(ColType::Integer) => sink.int(c, row, parse_int(until_nul(trim(raw)))),
            Some(ColType::Double) => sink.double(c, row, parse_double(until_nul(trim(raw)))),
            Some(ColType::Logical) => {
                let v = match trim(raw).first() {
                    Some(b'Y' | b'y' | b'T' | b't') => Some(true),
                    Some(b'N' | b'n' | b'F' | b'f') => Some(false),
                    _ => None,
                };
                sink.logical(c, row, v);
            }
            Some(ColType::Date) => {
                let v = if f.dbf_type == b'D' {
                    parse_date(trim(raw))
                } else {
                    let t = until_nul(trim(raw));
                    if t.len() == 8 { parse_date(t) } else { None }
                };
                sink.date(c, row, v);
            }
            Some(ColType::Character) | None => {
                let t = if trim_ws { trim(raw) } else { raw };
                sink.text(c, row, until_nul(t));
            }
        }
    }
}

/// Whether a numeric field value cannot be stored as an integer.
#[inline]
fn needs_double(raw: &[u8]) -> bool {
    let t = until_nul(trim(raw));
    !t.is_empty()
        && (t.iter().any(|&b| b == b'.' || b == b'e' || b == b'E') || parse_int(t).is_none())
}

/// What one call to [`OnePass::next`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// This many rows were pushed into the sink (never 0).
    Rows(usize),
    /// A column taken for integers needs doubles from the next row on: its
    /// index in [`OnePass::columns`].  The values already delivered must be
    /// converted by the caller.  No row was pushed.
    Promoted(usize),
    /// The file turned out to have another layout.  Every row delivered so
    /// far is void and the column types may have changed: start over.
    Restart,
    /// No more rows.
    End,
}

/// Where a [`OnePass`] takes its records from.
enum Mode {
    /// A DBC record area, decompressed while it is read.
    Packed {
        buf: Arc<Vec<u8>>,
        header_len: usize,
        /// Payload offsets not tried yet.
        offsets: Vec<usize>,
        stream: RecordStream,
        max_bytes: u64,
    },
    /// Records in memory: an ordinary [`Table`].
    Table { table: Table, cursor: Cursor },
}

/// A reader that goes over a DBC file once.
///
/// [`Table`] decompresses a DBC twice, so that the number of rows and the
/// column types are known before the first row is read.  `OnePass` reads as
/// it decompresses and reports what it learns on the way:
///
/// - [`OnePass::max_rows`] is an upper bound on the rows, to size buffers;
///   [`OnePass::rows`] is exact once [`Step::End`] is returned;
/// - a numeric column starts as integer and may become double
///   ([`Step::Promoted`]);
/// - warnings are complete only at the end.
///
/// The values are the ones [`Table`] returns for the same options.
pub struct OnePass {
    mode: Mode,
    opts: ReadOptions,
    fields: Vec<Field>,
    initial_fields: Vec<Field>,
    columns: Vec<usize>,
    infer: Vec<usize>,
    /// Fields still taken for integers: (field index, offset, length).
    pending: Vec<(usize, usize, usize)>,
    record_len: usize,
    declared_records: u32,
    unmatched_select: Vec<String>,
    n_max: u64,
    rows: usize,
    /// Whether the caller received rows or promotions in this attempt.
    delivered: bool,
    finished: bool,
    failure: BlastError,
    records_len: usize,
    warnings: Vec<String>,
}

impl OnePass {
    /// Same as [`crate::from_bytes`], without the first pass over the records.
    pub fn from_bytes(bytes: Vec<u8>, opts: &ReadOptions) -> Result<OnePass, Error> {
        let source = crate::container::classify(bytes, crate::DEFAULT_MAX_DECOMPRESSED)?;
        let (buf, header_len, mut offsets, max_bytes) = match source {
            Source::Memory(data) => return Ok(OnePass::over(Table::new(data, opts)?, opts)),
            Source::Packed { buf, header_len, offsets, max_bytes } => {
                (buf, header_len, offsets, max_bytes)
            }
        };

        let plan = Plan::new(&buf[..header_len], opts)?;
        let buf = Arc::new(buf);
        offsets.reverse();
        let payload = offsets.pop().unwrap_or(header_len);
        let stream = packed(&buf, header_len, payload, max_bytes).records();
        let pending = pending_of(&plan.infer, &plan.fields);
        // The caller sizes its buffers with `max_rows`, so no more rows than
        // that are ever delivered.  The header alone must not decide that
        // size: the densest thing the format has is a 518-byte copy in 22
        // bits, under 189 bytes out per byte in, so the payload bounds the
        // record area as well.
        let room = (buf.len() as u64).saturating_mul(189).saturating_add(518)
            / plan.record_len as u64;
        let n_max = opts.n_max.unwrap_or(u64::MAX).min(plan.declared_records as u64).min(room);

        Ok(OnePass {
            mode: Mode::Packed { buf, header_len, offsets, stream, max_bytes },
            opts: opts.clone(),
            initial_fields: plan.fields.clone(),
            fields: plan.fields,
            columns: plan.columns,
            infer: plan.infer,
            pending,
            record_len: plan.record_len,
            declared_records: plan.declared_records,
            unmatched_select: plan.unmatched_select,
            n_max,
            rows: 0,
            delivered: false,
            finished: false,
            failure: BlastError::OutOfInput,
            records_len: 0,
            warnings: Vec::new(),
        })
    }

    /// A `OnePass` over records that are already in memory.
    fn over(table: Table, opts: &ReadOptions) -> OnePass {
        OnePass {
            opts: opts.clone(),
            fields: Vec::new(),
            initial_fields: Vec::new(),
            columns: Vec::new(),
            infer: Vec::new(),
            pending: Vec::new(),
            record_len: table.record_len,
            declared_records: table.declared_records,
            unmatched_select: Vec::new(),
            n_max: opts.n_max.unwrap_or(u64::MAX),
            rows: 0,
            delivered: false,
            finished: false,
            failure: BlastError::OutOfInput,
            records_len: 0,
            warnings: Vec::new(),
            mode: Mode::Table { table, cursor: Cursor::default() },
        }
    }

    /// All fields declared in the header, selected or not.
    pub fn fields(&self) -> &[Field] {
        match &self.mode {
            Mode::Table { table, .. } => table.fields(),
            Mode::Packed { .. } => &self.fields,
        }
    }

    /// Selected columns, in file order, with their current types.
    pub fn columns(&self) -> Vec<&Field> {
        match &self.mode {
            Mode::Table { table, .. } => table.columns().collect(),
            Mode::Packed { .. } => self.columns.iter().map(|&i| &self.fields[i]).collect(),
        }
    }

    pub fn n_cols(&self) -> usize {
        match &self.mode {
            Mode::Table { table, .. } => table.n_cols(),
            Mode::Packed { .. } => self.columns.len(),
        }
    }

    /// Upper bound on the number of rows reading will produce.
    pub fn max_rows(&self) -> usize {
        match &self.mode {
            Mode::Table { table, .. } => table.n_rows(),
            Mode::Packed { .. } => self.n_max as usize,
        }
    }

    /// Rows delivered so far.
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Record count declared in the header (includes deleted records).
    pub fn declared_records(&self) -> u32 {
        self.declared_records
    }

    pub fn encoding(&self) -> Encoding {
        self.opts.encoding
    }

    /// How the file was recognised.  May change on [`Step::Restart`].
    pub fn container(&self) -> Container {
        match &self.mode {
            Mode::Table { table, .. } => table.container(),
            Mode::Packed { .. } => Container::Dbc,
        }
    }

    /// Size in bytes of the uncompressed record area; for a DBC, known at
    /// the end.
    pub fn records_len(&self) -> usize {
        match &self.mode {
            Mode::Table { table, .. } => table.records_len(),
            Mode::Packed { .. } => self.records_len,
        }
    }

    /// Non-fatal problems found in the file; complete at the end.
    pub fn warnings(&self) -> &[String] {
        match &self.mode {
            Mode::Table { table, .. } => table.warnings(),
            Mode::Packed { .. } => &self.warnings,
        }
    }

    /// Names in `select` that matched no field.
    pub fn unmatched_select(&self) -> &[String] {
        match &self.mode {
            Mode::Table { table, .. } => table.unmatched_select(),
            Mode::Packed { .. } => &self.unmatched_select,
        }
    }

    /// Decode up to `max_rows` rows into `sink`; see [`Step`].
    pub fn next<S: Sink>(&mut self, max_rows: usize, sink: &mut S) -> Result<Step, Error> {
        loop {
            if let Mode::Table { table, cursor } = &mut self.mode {
                let n = table.read_rows(cursor, max_rows, sink);
                self.rows += n;
                return Ok(if n > 0 { Step::Rows(n) } else { Step::End });
            }
            if self.finished {
                return Ok(Step::End);
            }
            let failure = match self.advance(max_rows, sink) {
                Ok(step) => return Ok(step),
                Err(e) => e,
            };

            // The record area did not decompress from this offset.
            let Mode::Packed { buf, header_len, offsets, stream, max_bytes } = &mut self.mode
            else {
                unreachable!()
            };
            if failure == BlastError::OutputLimit {
                return Err(Error::TooLarge { max_bytes: *max_bytes });
            }
            self.failure = failure;
            let had_output = self.delivered;
            self.fields = self.initial_fields.clone();
            self.pending = pending_of(&self.infer, &self.fields);
            self.rows = 0;
            self.delivered = false;

            if let Some(payload) = offsets.pop() {
                *stream = packed(buf, *header_len, payload, *max_bytes).records();
            } else {
                // Not a DBC: a truncated plain DBF.  Read what is there.
                let header_len = *header_len;
                let bytes = (**buf).clone();
                match truncated_dbf(bytes, header_len) {
                    Ok(data) => {
                        let table = Table::new(data, &self.opts)?;
                        self.mode = Mode::Table { table, cursor: Cursor::default() };
                    }
                    Err(_) => {
                        return Err(Error::Blast { code: self.failure.code(), record_area: true })
                    }
                }
            }
            if had_output {
                return Ok(Step::Restart);
            }
        }
    }

    /// Read from the current stream.  An error means the stream is not a
    /// valid record area.
    fn advance<S: Sink>(&mut self, max_rows: usize, sink: &mut S) -> Result<Step, BlastError> {
        let Mode::Packed { stream, .. } = &mut self.mode else { unreachable!() };
        let record_len = self.record_len;
        let mut done = 0usize;

        while (self.rows as u64) < self.n_max && done < max_rows {
            let chunk = stream.peek(record_len, usize::MAX)?;
            if chunk.is_empty() {
                break;
            }
            let mut used = 0usize;
            let mut promote = None;
            for rec in chunk.chunks_exact(record_len) {
                if self.rows as u64 >= self.n_max || done >= max_rows {
                    break;
                }
                if rec[0] != b'*' {
                    promote = self
                        .pending
                        .iter()
                        .position(|&(_, offset, len)| needs_double(&rec[offset..offset + len]));
                    if promote.is_some() {
                        break;
                    }
                    decode_record(&self.fields, &self.columns, self.opts.trim_ws, rec, done, sink);
                    done += 1;
                    self.rows += 1;
                    self.delivered = true;
                }
                used += 1;
            }
            stream.consume(used * record_len);

            if let Some(at) = promote {
                // The record that needs the double is read in the next step.
                self.delivered = true;
                if done > 0 {
                    return Ok(Step::Rows(done));
                }
                let (field, _, _) = self.pending.remove(at);
                self.fields[field].col_type = Some(ColType::Double);
                let column = self.columns.iter().position(|&i| i == field).unwrap_or(0);
                return Ok(Step::Promoted(column));
            }
        }

        if done > 0 && done == max_rows && (self.rows as u64) < self.n_max {
            self.delivered = true;
            return Ok(Step::Rows(done));
        }

        // The rows are all read.  Go to the end of the record area anyway:
        // a corrupt or short file is reported as [`Table`] reports it.
        loop {
            let n = stream.peek(record_len, usize::MAX)?.len();
            if n == 0 {
                break;
            }
            stream.consume(n);
        }
        self.records_len = stream.produced();
        let declared = self.declared_records as usize;
        let available = (self.records_len / record_len).min(u32::MAX as usize);
        if available < declared {
            self.warnings.push(format!(
                "DBF declares {declared} records but only {available} are present; reading {available}."
            ));
        }
        self.finished = true;
        self.delivered = true;
        Ok(if done > 0 { Step::Rows(done) } else { Step::End })
    }
}

impl OnePass {
    /// Read every row into owned columns (text decoded to UTF-8).
    pub fn collect(&mut self) -> Result<Vec<ColumnData>, Error> {
        // `max_rows` is only a bound: reserve a little and let the columns
        // grow with the rows that are really there.
        let reserve = self.max_rows().min(1 << 16);
        let mut sink =
            Collect { cols: empty_columns(&self.columns(), reserve), encoding: self.encoding() };
        loop {
            match self.next(usize::MAX, &mut sink)? {
                Step::Rows(_) => {}
                Step::Promoted(c) => {
                    if let ColumnData::Integer(v) = &mut sink.cols[c] {
                        let doubles = v.iter().map(|x| x.map(f64::from)).collect();
                        sink.cols[c] = ColumnData::Double(doubles);
                    }
                }
                Step::Restart => sink.cols = empty_columns(&self.columns(), reserve),
                Step::End => return Ok(sink.cols),
            }
        }
    }
}

fn empty_columns(columns: &[&Field], n: usize) -> Vec<ColumnData> {
    columns
        .iter()
        .map(|f| match f.col_type {
            Some(ColType::Integer) => ColumnData::Integer(Vec::with_capacity(n)),
            Some(ColType::Double) => ColumnData::Double(Vec::with_capacity(n)),
            Some(ColType::Logical) => ColumnData::Logical(Vec::with_capacity(n)),
            Some(ColType::Date) => ColumnData::Date(Vec::with_capacity(n)),
            _ => ColumnData::Character(Vec::with_capacity(n)),
        })
        .collect()
}

fn packed(buf: &Arc<Vec<u8>>, header_len: usize, payload: usize, max_bytes: u64) -> Packed {
    let (limit, limit_is_end) = record_area_limit(&buf[..header_len], max_bytes);
    Packed { buf: Arc::clone(buf), payload, limit, limit_is_end }
}

fn pending_of(infer: &[usize], fields: &[Field]) -> Vec<(usize, usize, usize)> {
    infer.iter().map(|&i| (i, fields[i].offset, fields[i].len as usize)).collect()
}

/// A decoded column, for callers that just want the data in memory.
#[derive(Debug, Clone, PartialEq)]
pub enum ColumnData {
    Integer(Vec<Option<i32>>),
    Double(Vec<Option<f64>>),
    Logical(Vec<Option<bool>>),
    /// Days since 1970-01-01.
    Date(Vec<Option<i32>>),
    Character(Vec<String>),
}

struct Collect {
    cols: Vec<ColumnData>,
    encoding: Encoding,
}

impl Sink for Collect {
    fn int(&mut self, col: usize, _: usize, value: Option<i32>) {
        if let ColumnData::Integer(v) = &mut self.cols[col] {
            v.push(value);
        }
    }
    fn double(&mut self, col: usize, _: usize, value: Option<f64>) {
        if let ColumnData::Double(v) = &mut self.cols[col] {
            v.push(value);
        }
    }
    fn logical(&mut self, col: usize, _: usize, value: Option<bool>) {
        if let ColumnData::Logical(v) = &mut self.cols[col] {
            v.push(value);
        }
    }
    fn date(&mut self, col: usize, _: usize, value: Option<i32>) {
        if let ColumnData::Date(v) = &mut self.cols[col] {
            v.push(value);
        }
    }
    fn text(&mut self, col: usize, _: usize, raw: &[u8]) {
        if let ColumnData::Character(v) = &mut self.cols[col] {
            v.push(self.encoding.decode(raw));
        }
    }
}

impl Table {
    /// Read every row into owned columns (text decoded to UTF-8).
    pub fn collect(&self) -> Vec<ColumnData> {
        let n = self.n_rows;
        let cols = self
            .columns()
            .map(|f| match f.col_type {
                Some(ColType::Integer) => ColumnData::Integer(Vec::with_capacity(n)),
                Some(ColType::Double) => ColumnData::Double(Vec::with_capacity(n)),
                Some(ColType::Logical) => ColumnData::Logical(Vec::with_capacity(n)),
                Some(ColType::Date) => ColumnData::Date(Vec::with_capacity(n)),
                _ => ColumnData::Character(Vec::with_capacity(n)),
            })
            .collect();
        let mut sink = Collect { cols, encoding: self.encoding };
        self.read_rows(&mut Cursor::default(), usize::MAX, &mut sink);
        sink.cols
    }
}

/// Make column names unique the way tibble's `"unique"` repair does: empty
/// and duplicated names get a `...<position>` suffix.  With `clean`, names
/// are lowercased afterwards (datasusr's `clean_names`).
pub fn repair_names<'a>(names: impl Iterator<Item = &'a str>, clean: bool) -> Vec<String> {
    let names: Vec<&str> = names.collect();
    names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let dup = n.is_empty() || names.iter().filter(|m| m == &n).count() > 1;
            let out = if dup { format!("{n}...{}", i + 1) } else { n.to_string() };
            if clean { out.to_lowercase() } else { out }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ints() {
        assert_eq!(parse_int(b"12"), Some(12));
        assert_eq!(parse_int(b"-7"), Some(-7));
        assert_eq!(parse_int(b"+7"), Some(7));
        assert_eq!(parse_int(b"2147483647"), Some(i32::MAX));
        assert_eq!(parse_int(b"2147483648"), None);
        assert_eq!(parse_int(b"-2147483647"), Some(-2147483647));
        assert_eq!(parse_int(b"-2147483648"), None);
        assert_eq!(parse_int(b"99999999999999999999999999"), None);
        assert_eq!(parse_int(b""), None);
        assert_eq!(parse_int(b"-"), None);
        assert_eq!(parse_int(b"1 2"), None);
        assert_eq!(parse_int(b"1.0"), None);
    }

    #[test]
    fn dates() {
        assert_eq!(parse_date(b"19700101"), Some(0));
        assert_eq!(parse_date(b"20240115"), Some(19737));
        assert_eq!(parse_date(b"20240229"), Some(19782));
        assert_eq!(parse_date(b"20230229"), None);
        assert_eq!(parse_date(b"19000229"), None);
        assert_eq!(parse_date(b"2024130a"), None);
        assert_eq!(parse_date(b"2024"), None);
    }

    #[test]
    fn trimming() {
        assert_eq!(trim(b"  ab \t"), b"ab");
        assert_eq!(trim(b"    "), b"");
        assert_eq!(until_nul(b"ab\0\0"), b"ab");
        assert_eq!(until_nul(trim(b"\0\0\0")), b"");
    }

    #[test]
    fn names() {
        let r = repair_names(["A", "B", "A", ""].into_iter(), true);
        assert_eq!(r, ["a...1", "b", "a...3", "...4"]);
    }
}
