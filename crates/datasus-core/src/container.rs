//! Container detection: turn the bytes of a `.dbc` (or `.dbf`) file into a
//! DBF header plus an uncompressed record area.
//!
//! Mirrors `dbc_reader.c` from the datasusr R package, including the order
//! in which the three layouts are tried.

use std::ops::Range;
use std::sync::Arc;

use crate::blast::{blast, BlastError, Stream, WINDOW};
use crate::Error;

/// Bytes between the DBF header and the compressed payload in a DBC file.
const CRC_OFFSET: usize = 4;

/// Default bound on decompressed size used by [`decode`]: 4 GiB, twice the
/// largest file dBase itself can address.
pub const DEFAULT_MAX_DECOMPRESSED: u64 = 4 << 30;

/// How the input was recognised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    /// Uncompressed DBF with all declared records present.
    PlainDbf,
    /// Uncompressed DBF with fewer bytes than the header declares.
    TruncatedDbf,
    /// DATASUS DBC: plain DBF header followed by a compressed record area.
    Dbc,
    /// A whole DBF file compressed as a single PKWare DCL stream.
    WholeFileDbc,
}

enum Records {
    InBuf(Range<usize>),
    Owned(Vec<u8>),
}

/// An uncompressed DBF: header bytes and record area.
pub struct DbfData {
    buf: Vec<u8>,
    header_len: usize,
    records: Records,
    container: Container,
}

impl DbfData {
    pub fn header(&self) -> &[u8] {
        &self.buf[..self.header_len]
    }

    pub fn records(&self) -> &[u8] {
        match &self.records {
            Records::InBuf(r) => &self.buf[r.clone()],
            Records::Owned(v) => v,
        }
    }

    pub fn container(&self) -> Container {
        self.container
    }
}

fn le_u16(p: &[u8]) -> u16 {
    u16::from_le_bytes([p[0], p[1]])
}

fn le_u32(p: &[u8]) -> u32 {
    u32::from_le_bytes([p[0], p[1], p[2], p[3]])
}

fn looks_like_dbf_header(buf: &[u8]) -> bool {
    if buf.len() < 32 {
        return false;
    }
    let version_ok = matches!(
        buf[0],
        0x02 | 0x03 | 0x04 | 0x05 | 0x30 | 0x31 | 0x32 | 0x43 | 0x63 | 0x7B | 0x83 | 0x8B | 0x8E
            | 0xCB | 0xF5
    );
    if !version_ok {
        return false;
    }
    let header_len = le_u16(&buf[8..]) as usize;
    let record_len = le_u16(&buf[10..]) as usize;
    if header_len < 33 || record_len < 1 || header_len >= buf.len() {
        return false;
    }
    matches!(buf[header_len - 1], 0x0D | 0x00)
}

fn looks_like_complete_dbf(buf: &[u8]) -> bool {
    if !looks_like_dbf_header(buf) {
        return false;
    }
    let n_records = le_u32(&buf[4..]) as u64;
    let header_len = le_u16(&buf[8..]) as u64;
    let record_len = le_u16(&buf[10..]) as u64;
    buf.len() as u64 >= header_len + n_records * record_len
}

/// Every record of a plain DBF starts with a deletion flag (`' '` live,
/// `'*'` deleted), optionally followed by the 0x1A end-of-file marker.
fn looks_like_plain_dbf_records(buf: &[u8], header_len: usize, record_len: usize) -> bool {
    if header_len > buf.len() || record_len == 0 {
        return false;
    }
    let mut off = header_len;
    while off < buf.len() {
        if off == buf.len() - 1 && buf[off] == 0x1A {
            break;
        }
        if buf[off] != b' ' && buf[off] != b'*' {
            return false;
        }
        off += record_len;
    }
    true
}

/// Capacity hint for the decompressed record area, bounded so a hostile
/// header cannot trigger a huge allocation up front.
fn capacity_hint(header: &[u8], compressed_len: usize) -> usize {
    let declared = le_u32(&header[4..]) as u64 * le_u16(&header[10..]) as u64 + 1;
    declared.min(compressed_len as u64 * 64).min(1 << 31) as usize
}

/// Decompress `payload` as the record area described by `header`.
///
/// Records past the count declared in the header are never read, so
/// decompression stops once the declared area (plus the end-of-file marker)
/// is complete; that also bounds what a crafted payload can expand to.
fn blast_records(
    header: &[u8],
    payload: &[u8],
    out: &mut Vec<u8>,
    max_bytes: u64,
) -> Result<(), BlastError> {
    out.clear();
    let declared = le_u32(&header[4..]) as u64 * le_u16(&header[10..]) as u64 + 1;
    let limit = declared.min(max_bytes).min(usize::MAX as u64) as usize;
    out.reserve(capacity_hint(header, payload.len()).min(limit));
    match blast(payload, out, limit) {
        Err(BlastError::OutputLimit) if declared <= max_bytes => Ok(()),
        other => other,
    }
}

/// Recognise the layout of `buf` and decompress the record area if needed.
///
/// Decompressed data is limited to [`DEFAULT_MAX_DECOMPRESSED`]; use
/// [`decode_with_limit`] to change that.
pub fn decode(buf: Vec<u8>) -> Result<DbfData, Error> {
    decode_with_limit(buf, DEFAULT_MAX_DECOMPRESSED)
}

/// Same as [`decode`], failing with [`Error::TooLarge`] if the file would
/// decompress to more than `max_bytes`.  Lower it when reading untrusted
/// files: a PKWare DCL stream can expand to hundreds of times its size.
pub fn decode_with_limit(buf: Vec<u8>, max_bytes: u64) -> Result<DbfData, Error> {
    // A plain DBF must not only be long enough for the declared records:
    // every record must also start with a deletion flag.  A small DBC whose
    // compressed payload is larger than the uncompressed record area passes
    // the size test alone.
    if looks_like_complete_dbf(&buf) {
        let header_len = le_u16(&buf[8..]) as usize;
        let record_len = le_u16(&buf[10..]) as usize;
        if looks_like_plain_dbf_records(&buf, header_len, record_len) {
            let records = Records::InBuf(header_len..buf.len());
            return Ok(DbfData { buf, header_len, records, container: Container::PlainDbf });
        }
    }

    if looks_like_dbf_header(&buf) {
        let header_len = le_u16(&buf[8..]) as usize;
        let record_len = le_u16(&buf[10..]) as usize;

        let mut out = Vec::new();
        let mut result = Err(BlastError::OutOfInput);

        if header_len + CRC_OFFSET < buf.len() {
            result = blast_records(&buf, &buf[header_len + CRC_OFFSET..], &mut out, max_bytes);
        }

        // Some DBC files have no CRC bytes between header and payload.
        if result.is_err() && result != Err(BlastError::OutputLimit) {
            result = blast_records(&buf, &buf[header_len..], &mut out, max_bytes);
        }

        if let Err(e) = result {
            if e == BlastError::OutputLimit {
                return Err(Error::TooLarge { max_bytes });
            }
            let code = e.code();
            // Not a DBC: a truncated plain DBF.  Read what is there.
            if looks_like_plain_dbf_records(&buf, header_len, record_len) {
                let records = Records::InBuf(header_len..buf.len());
                return Ok(DbfData { buf, header_len, records, container: Container::TruncatedDbf });
            }
            return Err(Error::Blast { code, record_area: true });
        }

        return Ok(DbfData {
            buf,
            header_len,
            records: Records::Owned(out),
            container: Container::Dbc,
        });
    }

    let mut out = Vec::new();
    let limit = max_bytes.min(usize::MAX as u64) as usize;
    match blast(&buf, &mut out, limit) {
        Ok(()) => {}
        Err(BlastError::OutputLimit) => return Err(Error::TooLarge { max_bytes }),
        Err(e) => return Err(Error::Blast { code: e.code(), record_area: false }),
    }
    if !looks_like_complete_dbf(&out) {
        return Err(Error::NotDbf);
    }
    let header_len = le_u16(&out[8..]) as usize;
    let records = Records::InBuf(header_len..out.len());
    Ok(DbfData { buf: out, header_len, records, container: Container::WholeFileDbc })
}

/// A DBC file whose record area is decompressed on demand instead of being
/// held in memory.
pub(crate) struct Packed {
    pub(crate) buf: Arc<Vec<u8>>,
    /// Offset of the compressed payload in `buf`.
    pub(crate) payload: usize,
    /// Most bytes the record area may decompress to.
    pub(crate) limit: usize,
    /// Whether reaching `limit` means the declared record area is complete
    /// (as opposed to the file being larger than allowed).
    pub(crate) limit_is_end: bool,
}

impl Packed {
    pub(crate) fn records(&self) -> RecordStream {
        RecordStream {
            buf: Arc::clone(&self.buf),
            payload: self.payload,
            limit_is_end: self.limit_is_end,
            stream: Stream::new(self.limit),
            out: Vec::new(),
            read: 0,
            done: false,
        }
    }
}

/// What [`classify`] found in a file.
pub(crate) enum Source {
    /// Records already uncompressed in memory.
    Memory(DbfData),
    /// A DBF header followed by something that is not plain records: a DBC
    /// record area or a truncated plain DBF.  `offsets` are the places
    /// where the compressed payload may start, in the order to try them.
    Packed { buf: Vec<u8>, header_len: usize, offsets: Vec<usize>, max_bytes: u64 },
}

/// Recognise the layout of `buf` without decompressing a DBC record area.
pub(crate) fn classify(buf: Vec<u8>, max_bytes: u64) -> Result<Source, Error> {
    if looks_like_complete_dbf(&buf) {
        let header_len = le_u16(&buf[8..]) as usize;
        let record_len = le_u16(&buf[10..]) as usize;
        if looks_like_plain_dbf_records(&buf, header_len, record_len) {
            let records = Records::InBuf(header_len..buf.len());
            return Ok(Source::Memory(DbfData {
                buf,
                header_len,
                records,
                container: Container::PlainDbf,
            }));
        }
    }

    if looks_like_dbf_header(&buf) {
        let header_len = le_u16(&buf[8..]) as usize;
        let mut offsets = Vec::with_capacity(2);
        if header_len + CRC_OFFSET < buf.len() {
            offsets.push(header_len + CRC_OFFSET);
        }
        // Some DBC files have no CRC bytes between header and payload.
        offsets.push(header_len);
        return Ok(Source::Packed { buf, header_len, offsets, max_bytes });
    }

    decode_with_limit(buf, max_bytes).map(Source::Memory)
}

/// The view of a [`Source::Packed`] file as a truncated plain DBF, if its
/// bytes allow that reading.
pub(crate) fn truncated_dbf(buf: Vec<u8>, header_len: usize) -> Result<DbfData, Vec<u8>> {
    let record_len = le_u16(&buf[10..]) as usize;
    if looks_like_plain_dbf_records(&buf, header_len, record_len) {
        let records = Records::InBuf(header_len..buf.len());
        Ok(DbfData { buf, header_len, records, container: Container::TruncatedDbf })
    } else {
        Err(buf)
    }
}

/// Limits for decompressing the record area declared by `header`.
pub(crate) fn record_area_limit(header: &[u8], max_bytes: u64) -> (usize, bool) {
    let declared = le_u32(&header[4..]) as u64 * le_u16(&header[10..]) as u64 + 1;
    let limit = declared.min(max_bytes).min(usize::MAX as u64) as usize;
    (limit, declared <= max_bytes)
}

/// Bytes decompressed per step of a [`RecordStream`].
const STEP: usize = 1 << 18;

/// The record area of a DBC file, decompressed a few records at a time.
pub(crate) struct RecordStream {
    buf: Arc<Vec<u8>>,
    payload: usize,
    limit_is_end: bool,
    stream: Stream,
    /// Decompressed bytes: a window of already consumed output followed by
    /// the bytes not yet handed out, which start at `read`.
    out: Vec<u8>,
    read: usize,
    done: bool,
}

impl RecordStream {
    /// Bytes decompressed so far.
    pub(crate) fn produced(&self) -> usize {
        self.stream.produced()
    }

    /// Up to `max_records` whole records, without consuming them.  An empty
    /// slice means the record area ended.
    pub(crate) fn peek(&mut self, record_len: usize, max_records: usize) -> Result<&[u8], BlastError> {
        let per_step = (STEP / record_len).max(1);
        let want = max_records.clamp(1, per_step) * record_len;

        if self.out.len() - self.read < want && !self.done {
            // Drop consumed output, keeping the window matches can refer to.
            let cut = self.read.min(self.out.len().saturating_sub(WINDOW));
            if cut >= STEP {
                self.out.drain(..cut);
                self.read -= cut;
            }
            while self.out.len() - self.read < want && !self.done {
                let missing = want - (self.out.len() - self.read);
                match self.stream.fill(&self.buf[self.payload..], &mut self.out, missing) {
                    Ok(()) => self.done = self.stream.finished(),
                    Err(BlastError::OutputLimit) if self.limit_is_end => self.done = true,
                    Err(e) => return Err(e),
                }
            }
        }

        let n = ((self.out.len() - self.read) / record_len).min(max_records);
        Ok(&self.out[self.read..self.read + n * record_len])
    }

    /// Mark `bytes` (whole records returned by [`RecordStream::peek`]) as read.
    pub(crate) fn consume(&mut self, bytes: usize) {
        self.read += bytes;
    }
}
