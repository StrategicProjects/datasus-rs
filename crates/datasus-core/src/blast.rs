//! Decompressor for PKWare Data Compression Library (DCL "implode") streams.
//!
//! This is a Rust port of `blast.c` 1.3 by Mark Adler (zlib `contrib/blast`),
//! distributed under the zlib license:
//!
//! > Copyright (C) 2003, 2012, 2013 Mark Adler
//! >
//! > This software is provided 'as-is', without any express or implied
//! > warranty.  In no event will the author be held liable for any damages
//! > arising from the use of this software.
//! >
//! > Permission is granted to anyone to use this software for any purpose,
//! > including commercial applications, and to alter it and redistribute it
//! > freely, subject to the following restrictions:
//! >
//! > 1. The origin of this software must not be misrepresented; you must not
//! >    claim that you wrote the original software. If you use this software
//! >    in a product, an acknowledgment in the product documentation would be
//! >    appreciated but is not required.
//! > 2. Altered source versions must be plainly marked as such, and must not
//! >    be misrepresented as being the original software.
//! > 3. This notice may not be removed or altered from any source distribution.
//!
//! This file is an altered version: it was translated to Rust, works on
//! in-memory slices instead of callbacks, and uses the output vector itself
//! as the sliding window.

const MAXBITS: usize = 13;

/// Error codes follow `blast.c` so messages stay comparable with the C reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlastError {
    /// Ran out of input before the end code (`blast()` code 2).
    OutOfInput,
    /// First byte (coded-literal flag) is not 0 or 1 (code -1).
    BadLiteralFlag,
    /// Dictionary size is not 4, 5 or 6 (code -2).
    BadDictSize,
    /// Distance points before the start of the output (code -3).
    DistanceTooFar,
    /// Invalid Huffman code (cannot happen with the fixed tables; code -9).
    BadCode,
    /// The output reached the caller's limit (`blast()` code 1, its output
    /// error).  The output holds exactly the limit's worth of bytes.
    OutputLimit,
}

impl BlastError {
    pub fn code(self) -> i32 {
        match self {
            BlastError::OutOfInput => 2,
            BlastError::BadLiteralFlag => -1,
            BlastError::BadDictSize => -2,
            BlastError::DistanceTooFar => -3,
            BlastError::BadCode => -9,
            BlastError::OutputLimit => 1,
        }
    }
}

struct Huffman {
    count: [u16; MAXBITS + 1],
    symbol: [u16; 256],
}

/// Build decoding tables from the compact (repeat, length) representation.
fn construct(rep: &[u8]) -> Huffman {
    let mut length = [0u8; 256];
    let mut n = 0usize;
    for &r in rep {
        let len = r & 15;
        for _ in 0..(r >> 4) + 1 {
            length[n] = len;
            n += 1;
        }
    }

    let mut h = Huffman { count: [0; MAXBITS + 1], symbol: [0; 256] };
    for &len in &length[..n] {
        h.count[len as usize] += 1;
    }

    let mut offs = [0u16; MAXBITS + 1];
    for len in 1..MAXBITS {
        offs[len + 1] = offs[len] + h.count[len];
    }
    for (symbol, &len) in length[..n].iter().enumerate() {
        if len != 0 {
            h.symbol[offs[len as usize] as usize] = symbol as u16;
            offs[len as usize] += 1;
        }
    }
    h
}

/// Bit lengths of literal codes.
const LITLEN: [u8; 98] = [
    11, 124, 8, 7, 28, 7, 188, 13, 76, 4, 10, 8, 12, 10, 12, 10, 8, 23, 8, 9, 7, 6, 7, 8, 7, 6,
    55, 8, 23, 24, 12, 11, 7, 9, 11, 12, 6, 7, 22, 5, 7, 24, 6, 11, 9, 6, 7, 22, 7, 11, 38, 7, 9,
    8, 25, 11, 8, 11, 9, 12, 8, 12, 5, 38, 5, 38, 5, 11, 7, 5, 6, 21, 6, 10, 53, 8, 7, 24, 10, 27,
    44, 253, 253, 253, 252, 252, 252, 13, 12, 45, 12, 45, 12, 61, 12, 45, 44, 173,
];
/// Bit lengths of length codes 0..15.
const LENLEN: [u8; 6] = [2, 35, 36, 53, 38, 23];
/// Bit lengths of distance codes 0..63.
const DISTLEN: [u8; 7] = [2, 20, 53, 230, 247, 151, 248];
/// Base for length codes.
const BASE: [u32; 16] = [3, 2, 4, 5, 6, 7, 8, 9, 10, 12, 16, 24, 40, 72, 136, 264];
/// Extra bits for length codes.
const EXTRA: [u32; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];

struct State<'a> {
    input: &'a [u8],
    pos: usize,
    bitbuf: u32,
    bitcnt: u32,
}

impl State<'_> {
    #[inline]
    fn next_byte(&mut self) -> Result<u32, BlastError> {
        let b = *self.input.get(self.pos).ok_or(BlastError::OutOfInput)?;
        self.pos += 1;
        Ok(b as u32)
    }

    /// Return `need` (0..=8) bits from the stream, least significant first.
    #[inline]
    fn bits(&mut self, need: u32) -> Result<u32, BlastError> {
        let mut val = self.bitbuf;
        while self.bitcnt < need {
            val |= self.next_byte()? << self.bitcnt;
            self.bitcnt += 8;
        }
        self.bitbuf = val >> need;
        self.bitcnt -= need;
        Ok(val & ((1 << need) - 1))
    }

    /// Decode one symbol.  Codes are stored bit-reversed and inverted; see
    /// the format notes in `blast.c`.
    #[inline]
    fn decode(&mut self, h: &Huffman) -> Result<usize, BlastError> {
        let mut bitbuf = self.bitbuf;
        let mut left = self.bitcnt;
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        let mut len: u32 = 1;
        loop {
            while left > 0 {
                left -= 1;
                code |= ((bitbuf & 1) ^ 1) as i32;
                bitbuf >>= 1;
                let count = h.count[len as usize] as i32;
                if code < first + count {
                    self.bitbuf = bitbuf;
                    self.bitcnt = self.bitcnt.wrapping_sub(len) & 7;
                    return Ok(h.symbol[(index + (code - first)) as usize] as usize);
                }
                index += count;
                first += count;
                first <<= 1;
                code <<= 1;
                len += 1;
            }
            left = (MAXBITS as u32 + 1) - len;
            if left == 0 {
                break;
            }
            bitbuf = self.next_byte()?;
            if left > 8 {
                left = 8;
            }
        }
        Err(BlastError::BadCode)
    }
}

/// Largest distance a match can reach back: 64 distance codes with up to 6
/// extra bits.  A [`Stream`] caller must keep at least this many bytes of
/// already produced output in the buffer.
pub const WINDOW: usize = 4096;

/// A PKWare DCL stream decompressed in pieces.
///
/// [`blast`] produces the whole output at once; a `Stream` produces it on
/// demand, so a caller that consumes the output as it comes never holds
/// more than a window of it in memory.
pub struct Stream {
    pos: usize,
    bitbuf: u32,
    bitcnt: u32,
    lit: u32,
    dict: u32,
    started: bool,
    finished: bool,
    produced: usize,
    max_out: usize,
    litcode: Huffman,
    lencode: Huffman,
    distcode: Huffman,
}

impl Stream {
    /// A stream that produces at most `max_out` bytes; see [`blast`].
    pub fn new(max_out: usize) -> Stream {
        Stream {
            pos: 0,
            bitbuf: 0,
            bitcnt: 0,
            lit: 0,
            dict: 0,
            started: false,
            finished: false,
            produced: 0,
            max_out,
            litcode: construct(&LITLEN),
            lencode: construct(&LENLEN),
            distcode: construct(&DISTLEN),
        }
    }

    /// Bytes produced so far.
    pub fn produced(&self) -> usize {
        self.produced
    }

    /// Whether the end code was reached.
    pub fn finished(&self) -> bool {
        self.finished
    }

    /// Decompress from `input`, appending to `out`, until at least `want`
    /// bytes were appended by this call or the stream ended.
    ///
    /// Every call must receive the same `input`.  Between calls the caller
    /// may drop bytes from the front of `out`, as long as the last
    /// [`WINDOW`] bytes this stream produced stay at its end.
    pub fn fill(&mut self, input: &[u8], out: &mut Vec<u8>, want: usize) -> Result<(), BlastError> {
        if self.finished {
            return Ok(());
        }
        let mut s = State { input, pos: self.pos, bitbuf: self.bitbuf, bitcnt: self.bitcnt };
        let result = self.run(&mut s, out, want);
        self.pos = s.pos;
        self.bitbuf = s.bitbuf;
        self.bitcnt = s.bitcnt;
        result
    }

    fn run(&mut self, s: &mut State, out: &mut Vec<u8>, want: usize) -> Result<(), BlastError> {
        if !self.started {
            self.lit = s.bits(8)?;
            if self.lit > 1 {
                return Err(BlastError::BadLiteralFlag);
            }
            self.dict = s.bits(8)?;
            if !(4..=6).contains(&self.dict) {
                return Err(BlastError::BadDictSize);
            }
            self.started = true;
        }
        let (lit, dict) = (self.lit, self.dict);
        let target = out.len().saturating_add(want);

        while out.len() < target {
            if s.bits(1)? != 0 {
                let symbol = s.decode(&self.lencode)?;
                let len = (BASE[symbol] + s.bits(EXTRA[symbol])?) as usize;
                if len == 519 {
                    self.finished = true; // end code
                    break;
                }

                let shift = if len == 2 { 2 } else { dict };
                let mut dist = s.decode(&self.distcode)? << shift;
                dist += s.bits(shift)? as usize;
                dist += 1;

                if dist > self.produced || dist > out.len() {
                    return Err(BlastError::DistanceTooFar);
                }

                let room = self.max_out - self.produced;
                let over = len > room;
                let len = len.min(room);
                let from = out.len() - dist;
                if dist >= len {
                    out.extend_from_within(from..from + len);
                } else {
                    // Overlapped copy: repeats the last `dist` bytes.
                    out.reserve(len);
                    for i in 0..len {
                        let b = out[from + i];
                        out.push(b);
                    }
                }
                self.produced += len;
                if over {
                    return Err(BlastError::OutputLimit);
                }
            } else {
                let symbol = if lit != 0 { s.decode(&self.litcode)? as u32 } else { s.bits(8)? };
                if self.produced >= self.max_out {
                    return Err(BlastError::OutputLimit);
                }
                out.push(symbol as u8);
                self.produced += 1;
            }
        }
        Ok(())
    }
}

/// Decompress a PKWare DCL stream from `input`, appending at most `max_out`
/// bytes to `out`.
///
/// The format can expand a few bytes into hundreds, so untrusted input
/// needs a bound: when the stream would produce more than `max_out` bytes,
/// decompression stops with [`BlastError::OutputLimit`].
///
/// Input after the end code is ignored.  On error, `out` holds whatever was
/// decompressed so far.
pub fn blast(input: &[u8], out: &mut Vec<u8>, max_out: usize) -> Result<(), BlastError> {
    if out.is_empty() {
        return Stream::new(max_out).fill(input, out, usize::MAX);
    }
    // A match may only reach back into what this call produced.
    let mut tail = Vec::new();
    let result = Stream::new(max_out).fill(input, &mut tail, usize::MAX);
    out.append(&mut tail);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adler_example() {
        // From the header comment of blast.c.
        let input = [0x00, 0x04, 0x82, 0x24, 0x25, 0x8f, 0x80, 0x7f];
        let mut out = Vec::new();
        blast(&input, &mut out, usize::MAX).unwrap();
        assert_eq!(out, b"AIAIAIAIAIAIA");
    }

    #[test]
    fn output_limit() {
        let input = [0x00, 0x04, 0x82, 0x24, 0x25, 0x8f, 0x80, 0x7f];
        for max in [0, 1, 2, 5, 12] {
            let mut out = Vec::new();
            assert_eq!(blast(&input, &mut out, max), Err(BlastError::OutputLimit));
            assert_eq!(out, &b"AIAIAIAIAIAIA"[..max]);
        }
        let mut out = Vec::new();
        assert_eq!(blast(&input, &mut out, 13), Ok(()));
    }

    #[test]
    fn errors() {
        let mut out = Vec::new();
        assert_eq!(blast(&[], &mut out, usize::MAX), Err(BlastError::OutOfInput));
        assert_eq!(blast(&[2, 4], &mut out, usize::MAX), Err(BlastError::BadLiteralFlag));
        assert_eq!(blast(&[0, 7], &mut out, usize::MAX), Err(BlastError::BadDictSize));
        assert_eq!(blast(&[0x00, 0x04, 0x82], &mut out, usize::MAX), Err(BlastError::OutOfInput));
        assert_eq!(BlastError::OutOfInput.code(), 2);
    }
}
