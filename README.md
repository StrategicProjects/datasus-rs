# datasus-rs

[![CI](https://github.com/StrategicProjects/datasus-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/StrategicProjects/datasus-rs/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/datasus-cli)](https://crates.io/crates/datasus-cli)
[![PyPI](https://img.shields.io/pypi/v/datasuspy)](https://pypi.org/project/datasuspy/)
[![DOI](https://zenodo.org/badge/1462245859.svg)](https://zenodo.org/badge/latestdoi/1462245859)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/StrategicProjects/datasus-rs/blob/main/LICENSE)

Reader for DATASUS `.dbc` files (and plain `.dbf`) in Rust, shared by three
front ends. Site: <https://strategicprojects.github.io/datasus-rs/> (API
reference under [`/api`](https://strategicprojects.github.io/datasus-rs/api/datasus_core/)).

| Crate | What it is |
|---|---|
| `crates/datasus-core` | The reader: PKWare DCL decompression + dBase parsing. No dependencies. |
| `crates/datasus-arrow` | Core → Apache Arrow record batches. |
| `crates/datasus-cli` | `datasus` command: convert to Parquet/CSV, inspect, decompress. |
| `crates/datasus-py` | `datasuspy` Python package (PyO3 + maturin). |

The core is a port of the C reader of the
[datasusr](https://github.com/StrategicProjects/datasusr) R package and is
tested to return the same values for the same options (see
[Validation](#validation)). Catalog, FTP download and cache are **not** part
of this project; they live in datasusr.

## CLI

```sh
brew install strategicprojects/tap/datasus     # Homebrew (macOS, Linux)
cargo install datasus-cli                      # or with Cargo
```

```sh
datasus convert RDPE2401.dbc                       # -> RDPE2401.parquet (zstd)
datasus convert *.dbc --out-dir parquet/           # many files
datasus convert RDPE2401.dbc -o rd.csv --select uf_zi,val_tot --n-max 1000
datasus schema RDPE2401.dbc                        # fields and inferred types
datasus decompress RDPE2401.dbc                    # -> RDPE2401.dbf
```

`convert` options mirror `read_datasus_dbc()`: `--select`, `--n-max`,
`--no-trim`, `--encoding`, `--no-guess-types`, `--col-type NAME=TYPE`,
`--parse-dates`, `--keep-names`. Outputs are written to a `.part` file and
renamed on success; existing outputs need `--force`.

## Python

```sh
pip install datasuspy
```

From source: `cd crates/datasus-py && maturin develop --release` inside a
virtualenv.

```python
import datasuspy

table = datasuspy.read_dbc("RDPE2401.dbc", select=["uf_zi", "val_tot"])  # pyarrow.Table
df = table.to_pandas()

import polars as pl
df = pl.from_arrow(datasuspy.read_dbc("RDPE2401.dbc"))

# Streaming, without pyarrow: any Arrow PyCapsule consumer works
reader = datasuspy.open_dbc("RDPE2401.dbc", batch_size=100_000)
```

## Rust

```sh
cargo add datasus-core        # the reader, no dependencies
cargo add datasus-arrow       # Arrow record batches
```

```rust
use datasus_core::{open, ReadOptions};

let table = open("RDPE2401.dbc", &ReadOptions::default())?;
let columns = table.collect();           // Vec<ColumnData>
```

To fill your own buffers without an intermediate copy, implement
`datasus_core::Sink` and call `Table::read_rows`.

The record area of a `.dbc` file is never held in memory. It is decompressed
once to count the rows and settle the column types, and again, a few records
at a time, while the rows are read, so peak memory is the size of what you
build from the rows plus the compressed file.

If your destination can take a row count that is only an upper bound and a
column that changes from integer to double on the way, `open_one_pass` skips
the first of those two passes:

```rust
use datasus_core::{open_one_pass, ReadOptions};

let mut reader = open_one_pass("RDPE2401.dbc", &ReadOptions::default())?;
let columns = reader.collect()?;         // or drive `reader.next()` yourself
```

## Behaviour (same as datasusr 0.1.1)

- Records flagged as deleted (`*`) are dropped; `n_max` counts live records.
- Character fields are never null: a blank field is an empty string.
- Numeric, date and logical fields are always trimmed before parsing;
  `trim_ws` only affects character fields. A value ends at the first NUL.
- `N`/`F` fields with no decimals are integers unless a value does not fit
  a 32-bit integer (then the column is double). `i32::MIN` is not accepted
  as an integer (it is R's `NA`).
- `D` fields are text unless `parse_dates` is set; invalid dates are null.
- A header declaring more records than the file holds is a warning.
- Decompression stops at the record count declared in the header and never
  goes past 4 GiB (`decode_with_limit` changes the bound), so a crafted file
  cannot expand without limit.

Known differences from the C reader:

- Whitespace is always the six ASCII characters of the "C" locale. The C
  reader uses `isspace()`, which on macOS under a UTF-8 locale also trims
  `0xA0` (NBSP).
- Latin-1 text is decoded as strict ISO-8859-1. R on macOS and Windows
  converts `latin1` strings as Windows-1252, so bytes `0x80`–`0x9F` come out
  differently there.
- With `encoding = "utf-8"`, invalid sequences become U+FFFD.
- A numeric field holding `0x1A` or `nan(...)` is null: only decimal numbers are numbers. The C
  reader reads them as numbers because `strtod()` accepts them. This does not occur in DATASUS files.

## Speed

Seconds to read a whole file, every column, on one macOS arm64 laptop
(December 2026, best of three):

| File | Rows × columns | datasuspy 0.3.0 → Arrow | datasusr 0.2.1 → R |
|---|---|---|---|
| `SPPE2601.dbc` | 792,024 × 37 | 0.99 | 1.02 |
| `PFPE2402.dbc` | 207,921 × 40 | 0.43 | 0.64 |

The two do different work: R creates its own strings, Arrow does not;
datasuspy uses `Table` (two passes), datasusr uses `OnePass`. Neither holds
the uncompressed file in memory. The R package compares itself with the other
R readers in its
[comparison article](https://strategicprojects.github.io/datasusr/articles/comparison.html).

## Changes

### 0.3.0

- New `OnePass` reader (`open_one_pass`), which decompresses a `.dbc` once
  instead of twice. It delivers rows as it goes and reports on the way what
  `Table` knows up front: the row count is an upper bound until the end, and
  a numeric column starts as integer and is promoted to double when a value
  requires it. It returns the same values as `Table`; datasusr reads a whole
  file about 16% faster with it, at the same peak memory.
- `Table` is unchanged. Use it when the column types must be known before
  the first row, as when writing Arrow or Parquet.

### 0.2.0

- The record area of a `.dbc` file is decompressed in a stream instead of
  into one buffer. Reading the 1.3 million outpatient records of
  `PAPE2401.dbc` into R went from a peak of 1241 MB to 758 MB; the second
  decompression pass makes a full read 15 to 25% slower. Values, types,
  warnings and errors are unchanged, with one exception: a file with both an
  invalid header and a corrupt record area now reports the header.
- New `blast::Stream`, which decompresses a PKWare DCL stream in pieces.
- `Table::container()` and `Table::records_len()` replace `Table::data()`.
  `Cursor` is no longer `Copy`. `decode()` still returns the whole record
  area in memory, for callers that want the uncompressed bytes.

## Validation

```sh
cargo test                                   # unit + ported datasusr tests
cargo build --release -p datasus-cli

# Oracle: compare against datasusr's C reader (needs R with datasusr + arrow)
Rscript tests/oracle/compare.R <path to datasus binary> \
  <datasusr repo>/tests/testthat/helper-dbf.R  [real .dbc files...]

cd crates/datasus-py && maturin develop --release && pytest tests
```

## License

MIT. `blast.rs` is a translation of Mark Adler's `blast.c` (zlib license).
