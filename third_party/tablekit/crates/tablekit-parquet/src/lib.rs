//! Writes a [`Batch`] as Parquet, with the types Impala reads: `docs/PARQUET.md`.
//!
//! Impala has no unsigned integers, so each unsigned type is written as the next wider signed
//! one, so a SQL generator using the same profile can declare matching types:
//!
//! | tablekit | Parquet (physical, logical) | Impala |
//! |---|---|---|
//! | `Bool` | `BOOLEAN` | `BOOLEAN` |
//! | `I8` | `INT32`, `INT(8, signed)` | `TINYINT` |
//! | `I16`, `U8` | `INT32`, `INT(16, signed)` | `SMALLINT` |
//! | `I32`, `U16` | `INT32`, `INT(32, signed)` | `INT` |
//! | `I64`, `U32` | `INT64`, `INT(64, signed)` | `BIGINT` |
//! | `U64` | `FIXED_LEN_BYTE_ARRAY(9)`, `DECIMAL(20, 0)` | `DECIMAL(20,0)` |
//! | `F32` | `FLOAT` | `FLOAT` |
//! | `F64` | `DOUBLE` | `DOUBLE` |
//! | `Text` | `BYTE_ARRAY`, `STRING` | `STRING` |
//!
//! Every column is optional, so a missing value is a null. Pages use Snappy by default.
//!
//! ```
//! use tablekit::{Batch, Column, Values};
//! use tablekit_parquet::{ParquetOptions, write_to};
//!
//! let batch = Batch::new(vec![
//!     Column::new("record_time", Values::F64(vec![0.5, 1.0])),
//!     Column::with_missing("speed", Values::U16(vec![120, 0]), vec![true, false])?,
//! ])?;
//! let mut out = Vec::new();
//! assert_eq!(write_to(&mut out, &batch, &ParquetOptions::default())?, 2);
//! assert_eq!(&out[..4], b"PAR1");
//! # Ok::<(), tablekit::TableError>(())
//! ```

#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable
    )
)]

mod parallel;
mod sizing;

pub use sizing::{RowDecision, RowGroupSizer};

use std::collections::HashSet;
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;

use parquet::basic::{Compression, LogicalType, Repetition, TimeUnit, Type as PhysicalType};
use parquet::column::writer::ColumnWriter;
use parquet::data_type::{ByteArray, FixedLenByteArray};
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;
use parquet::file::writer::SerializedFileWriter;
use parquet::schema::types::Type;
use tablekit::{
    Batch, BatchWriter, Column, Field, Source, TableError, Text, Values, copy, unique_names,
    write_atomically,
};
pub use tablekit_profile::{BUILTIN_TOML as DEFAULT_PARQUET_PROFILE, Profile, TargetProfile};
use tablekit_profile::{
    FieldIdPolicy, ParquetLogicalType as Logical, ParquetPhysicalType as Physical,
};

// These are byte-format markers, not the actual crate or repository version. Keep them
// fixed across version bumps so unchanged schemas retain identical footer bytes.
const LEGACY_CREATED_BY_FORMAT_MARKER: &str = "tablekit 0.8.0";
const TIMESTAMP_CREATED_BY_FORMAT_MARKER: &str = "tablekit 0.9.0";

/// How the file is compressed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ParquetCompression {
    /// Snappy, Impala's default. The default.
    #[default]
    Snappy,
    /// None.
    None,
    /// Gzip with its library default compression level.
    Gzip,
    /// Zstandard with its library default compression level.
    Zstd,
}

impl std::str::FromStr for ParquetCompression {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "snappy" => Ok(Self::Snappy),
            "none" => Ok(Self::None),
            "gzip" => Ok(Self::Gzip),
            "zstd" => Ok(Self::Zstd),
            _ => Err(format!(
                "compression must be snappy, none, gzip or zstd, not {value:?}"
            )),
        }
    }
}

/// The choices a user may make.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParquetOptions {
    /// How pages are compressed. Default [`ParquetCompression::Snappy`].
    pub compression: ParquetCompression,
    /// Dictionary-encode columns where it helps. Default `true`. The file is Parquet format
    /// version 1.0 either way, but the parquet crate labels a dictionary-encoded page
    /// `RLE_DICTIONARY`, the name format 2.0 gave it; a reader that knows only version 1's
    /// `PLAIN_DICTIONARY` (an old Impala) may refuse it. `false` writes every value `PLAIN`,
    /// which every Parquet reader reads, in somewhat larger files.
    pub dictionary: bool,
    /// Approximate uncompressed data page size limit in bytes; positive, default 1 MiB.
    pub data_page_bytes: usize,
    /// Values processed per encoder batch; positive, default 1024.
    pub write_batch_rows: usize,
}

impl Default for ParquetOptions {
    fn default() -> Self {
        ParquetOptions {
            compression: ParquetCompression::Snappy,
            dictionary: true,
            data_page_bytes: 1 << 20,
            write_batch_rows: 1024,
        }
    }
}

/// Constructor-time options for a generic target profile.
#[derive(Default)]
pub struct ParquetProfileOptions<'a> {
    field_ids: Option<&'a [i32]>,
    metadata: Vec<(String, String)>,
}

impl<'a> ParquetProfileOptions<'a> {
    /// Supplies a complete field ID override in file schema order.
    #[must_use]
    pub fn with_field_ids(mut self, ids: &'a [i32]) -> Self {
        self.field_ids = Some(ids);
        self
    }

    /// Supplies ordered footer metadata, including duplicate and empty entries.
    #[must_use]
    pub fn with_metadata(mut self, metadata: Vec<(String, String)>) -> Self {
        self.metadata = metadata;
        self
    }
}

// Keep the sink recoverable after Parquet has emitted and flushed its footer.
struct Sink<W>(Option<W>);

impl<W: Write> Write for Sink<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.as_mut().ok_or_else(missing_sink)?.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.as_mut().ok_or_else(missing_sink)?.flush()
    }
}

#[cold]
fn missing_sink() -> std::io::Error {
    std::io::Error::other("Parquet output sink is unavailable")
}

/// Writes a table as Parquet in one or more batches, one row group per batch.
///
/// The writer can retain up to 4 MiB of conversion scratch capacity between writes.
/// Active row-group staging, Parquet encoder memory, and file metadata are additional.
pub struct ParquetWriter<W: Write + Send> {
    writer: SerializedFileWriter<Sink<W>>,
    schema: Vec<Field>,
    rows: u64,
    dictionary: bool,
    scratch: Scratch,
    column_workers: NonZeroUsize,
    failed: bool,
}

impl<W: Write + Send> ParquetWriter<W> {
    /// Starts a file with these columns.
    ///
    /// # Errors
    ///
    /// [`TableError::NoColumns`], [`TableError::DuplicateName`] (Parquet needs unique
    /// names), or the Parquet writer refused the schema.
    pub fn new(out: W, schema: Vec<Field>, options: &ParquetOptions) -> Result<Self, TableError> {
        Self::new_with_target(
            out,
            schema,
            options,
            Profile::builtin(),
            ParquetProfileOptions::default(),
        )
    }

    /// Starts a file using an explicit, already validated target profile.
    ///
    /// # Errors
    /// As [`Self::new`]. The profile determines the physical and logical schema before
    /// the writer sees any values. Unsupported or lossy mappings fail at profile loading.
    pub fn new_with_profile(
        out: W,
        schema: Vec<Field>,
        options: &ParquetOptions,
        profile: &TargetProfile,
    ) -> Result<Self, TableError> {
        Self::new_with_profile_and_metadata(out, schema, options, profile, Vec::new())
    }

    /// Starts a file with the bundled profile and caller-owned UTF-8 footer metadata.
    /// Pairs are retained exactly, in order, including duplicates and empty strings.
    /// An empty vector is identical to [`Self::new`], including absence of metadata.
    ///
    /// ```
    /// use tablekit::{Batch, Column, Values};
    /// use tablekit_parquet::{ParquetOptions, ParquetWriter};
    /// let batch = Batch::new(vec![Column::new("time", Values::TimestampMicrosUtc(vec![0, -1]))])?;
    /// let mut bytes = Vec::new();
    /// let mut writer = ParquetWriter::new_with_metadata(
    ///     &mut bytes, batch.schema(), &ParquetOptions::default(),
    ///     vec![("source".into(), "already resolved UTC".into())],
    /// )?;
    /// writer.write(&batch)?;
    /// let (_, rows) = writer.finish()?;
    /// assert_eq!(rows, 2);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    /// As [`Self::new`].
    pub fn new_with_metadata(
        out: W,
        schema: Vec<Field>,
        options: &ParquetOptions,
        metadata: Vec<(String, String)>,
    ) -> Result<Self, TableError> {
        Self::new_with_target(
            out,
            schema,
            options,
            Profile::builtin(),
            ParquetProfileOptions::default().with_metadata(metadata),
        )
    }

    /// Starts a file with a validated profile and the same metadata contract as
    /// [`Self::new_with_metadata`]. No entries are injected or interpreted.
    ///
    /// # Errors
    /// As [`Self::new_with_profile`].
    pub fn new_with_profile_and_metadata(
        out: W,
        schema: Vec<Field>,
        options: &ParquetOptions,
        profile: &TargetProfile,
        metadata: Vec<(String, String)>,
    ) -> Result<Self, TableError> {
        Self::new_with_target(
            out,
            schema,
            options,
            profile.profile(),
            ParquetProfileOptions::default().with_metadata(metadata),
        )
    }

    /// Starts a file using an application-independent profile.
    ///
    /// # Errors
    /// The schema, options or explicit field IDs are invalid, or writing failed.
    pub fn new_with_target(
        out: W,
        schema: Vec<Field>,
        options: &ParquetOptions,
        profile: &Profile,
        config: ParquetProfileOptions<'_>,
    ) -> Result<Self, TableError> {
        if options.data_page_bytes == 0 || options.write_batch_rows == 0 {
            return Err(TableError::Format(
                "Parquet page size and write batch rows must be positive".into(),
            ));
        }
        if schema.is_empty() {
            return Err(TableError::NoColumns);
        }
        unique_names(&schema)?;
        let ids = field_ids(profile.field_id_policy(), schema.len(), config.field_ids)?;
        let fields = schema
            .iter()
            .zip(ids)
            .map(|(field, id)| column_type(field, profile, id).map(Arc::new))
            .collect::<Result<Vec<_>, _>>()?;
        let root = Type::group_type_builder("schema")
            .with_fields(fields)
            .build()
            .map_err(format_error)?;
        let compression = match options.compression {
            ParquetCompression::Snappy => Compression::SNAPPY,
            ParquetCompression::None => Compression::UNCOMPRESSED,
            ParquetCompression::Gzip => Compression::GZIP(parquet::basic::GzipLevel::default()),
            ParquetCompression::Zstd => Compression::ZSTD(parquet::basic::ZstdLevel::default()),
        };
        let created_by = if schema
            .iter()
            .any(|f| f.data_type == tablekit::DataType::TimestampMicrosUtc)
        {
            TIMESTAMP_CREATED_BY_FORMAT_MARKER
        } else {
            LEGACY_CREATED_BY_FORMAT_MARKER
        };
        let mut properties = WriterProperties::builder()
            .set_compression(compression)
            .set_dictionary_enabled(options.dictionary)
            .set_data_page_size_limit(options.data_page_bytes)
            .set_write_batch_size(options.write_batch_rows)
            .set_created_by(created_by.to_owned());
        if !config.metadata.is_empty() {
            properties = properties.set_key_value_metadata(Some(
                config
                    .metadata
                    .into_iter()
                    .map(|(key, value)| KeyValue::new(key, Some(value)))
                    .collect(),
            ));
        }
        let properties = properties.build();
        let writer =
            SerializedFileWriter::new(Sink(Some(out)), Arc::new(root), Arc::new(properties))
                .map_err(format_error)?;
        Ok(ParquetWriter {
            writer,
            schema,
            rows: 0,
            dictionary: options.dictionary,
            scratch: Scratch::default(),
            column_workers: NonZeroUsize::MIN,
            failed: false,
        })
    }

    /// Chooses the maximum column workers per row group. The default is one.
    ///
    /// Parallel encoding uses one worker per active column and caps the width to the
    /// schema's column count. Empty batches use the serial path.
    #[must_use]
    pub fn with_column_workers(mut self, count: NonZeroUsize) -> Self {
        self.column_workers = count;
        self
    }

    /// Appends `batch` as one row group.
    ///
    /// # Errors
    ///
    /// [`TableError::SchemaMismatch`] if its columns differ from the file's, or writing
    /// failed.
    pub fn write(&mut self, batch: &Batch) -> Result<(), TableError> {
        if self.failed {
            return Err(failed_writer());
        }
        let found = batch.schema();
        if found != self.schema {
            return Err(TableError::SchemaMismatch {
                expected: self.schema.clone(),
                found,
            });
        }
        let result = self.write_group(batch);
        self.failed = result.is_err();
        result?;
        self.rows += batch.rows() as u64;
        Ok(())
    }

    fn write_group(&mut self, batch: &Batch) -> Result<(), TableError> {
        let workers = self.column_workers.get().min(batch.columns().len());
        if workers > 1 && batch.rows() > 0 {
            let descriptors = self.writer.schema_descr().columns().to_vec();
            let properties = Arc::clone(self.writer.properties());
            let mut group = self.writer.next_row_group().map_err(format_error)?;
            parallel::write_columns(
                &mut group,
                batch.columns(),
                &descriptors,
                &properties,
                self.dictionary,
                workers,
            )?;
            group.close().map_err(format_error)?;
            return Ok(());
        }

        let mut group = self.writer.next_row_group().map_err(format_error)?;
        for column in batch.columns() {
            let Some(mut chunk) = group.next_column().map_err(format_error)? else {
                return Err(TableError::Format(
                    "fewer Parquet columns than table columns".into(),
                ));
            };
            self.scratch
                .write(chunk.untyped(), column, self.dictionary)?;
            chunk.close().map_err(format_error)?;
        }
        group.close().map_err(format_error)?;
        Ok(())
    }

    /// Finalizes the file, flushes its sink, and returns the sink and rows written.
    /// The caller can use the returned sink for any additional persistence steps.
    ///
    /// # Errors
    ///
    /// Writing failed.
    pub fn finish(mut self) -> Result<(W, u64), TableError> {
        if self.failed {
            return Err(failed_writer());
        }
        self.writer.finish().map_err(format_error)?;
        let sink = self.writer.inner_mut().0.take().ok_or_else(missing_sink)?;
        Ok((sink, self.rows))
    }
}

impl<W: Write + Send> BatchWriter for ParquetWriter<W> {
    fn write_batch(&mut self, batch: &Batch) -> Result<(), TableError> {
        self.write(batch)
    }
}

#[cold]
fn failed_writer() -> TableError {
    TableError::Format("Parquet writer cannot continue after a row group failed".into())
}

#[cold]
fn format_error(e: parquet::errors::ParquetError) -> TableError {
    match e {
        parquet::errors::ParquetError::External(inner) => {
            match inner.downcast::<std::io::Error>() {
                Ok(io) => TableError::Io(*io),
                Err(other) => TableError::Format(other.to_string()),
            }
        }
        other => TableError::Format(other.to_string()),
    }
}

/// The Parquet type of one column: optional, with the physical and logical types in the
/// table above.
fn column_type(field: &Field, profile: &Profile, id: Option<i32>) -> Result<Type, TableError> {
    let mapping = profile
        .mapping(field.data_type)
        .map_err(profile_error)?
        .parquet();
    let physical = match mapping.physical() {
        Physical::Boolean => PhysicalType::BOOLEAN,
        Physical::Int32 => PhysicalType::INT32,
        Physical::Int64 => PhysicalType::INT64,
        Physical::FixedLenByteArray => PhysicalType::FIXED_LEN_BYTE_ARRAY,
        Physical::Float => PhysicalType::FLOAT,
        Physical::Double => PhysicalType::DOUBLE,
        Physical::ByteArray => PhysicalType::BYTE_ARRAY,
        other => {
            return Err(TableError::Format(format!(
                "unsupported physical type {other:?}"
            )));
        }
    };
    let logical = match mapping.logical() {
        Logical::None => None,
        Logical::SignedInteger(bits) => Some(LogicalType::integer(bits, true)),
        Logical::Decimal => {
            let (Some(scale), Some(precision)) = (mapping.scale(), mapping.precision()) else {
                return Err(TableError::Format(
                    "decimal profile requires scale and precision".into(),
                ));
            };
            Some(LogicalType::decimal(scale, precision))
        }
        Logical::String => Some(LogicalType::String),
        Logical::TimestampMicrosUtc => Some(LogicalType::timestamp(true, TimeUnit::MICROS)),
        other => {
            return Err(TableError::Format(format!(
                "unsupported logical type {other:?}"
            )));
        }
    };
    let mut builder = Type::primitive_type_builder(&field.name, physical)
        .with_repetition(Repetition::OPTIONAL)
        .with_logical_type(logical)
        .with_id(id);
    if let Some(length) = mapping.fixed_length() {
        builder = builder.with_length(length);
    }
    if let Some(precision) = mapping.precision() {
        builder = builder.with_precision(precision);
    }
    if let Some(scale) = mapping.scale() {
        builder = builder.with_scale(scale);
    }
    builder.build().map_err(format_error)
}

fn field_ids(
    policy: FieldIdPolicy,
    count: usize,
    supplied: Option<&[i32]>,
) -> Result<Vec<Option<i32>>, TableError> {
    match (policy, supplied) {
        (FieldIdPolicy::Omit, None) => Ok(vec![None; count]),
        (FieldIdPolicy::Sequential { max }, None) => {
            let count = i32::try_from(count).map_err(|_| invalid_field_ids())?;
            if count > max {
                return Err(invalid_field_ids());
            }
            Ok((1..=count).map(Some).collect())
        }
        (FieldIdPolicy::Sequential { max }, Some(ids)) => {
            if ids.len() != count {
                return Err(invalid_field_ids());
            }
            let mut seen = HashSet::with_capacity(ids.len());
            ids.iter()
                .map(|&id| {
                    if (1..=max).contains(&id) && seen.insert(id) {
                        Ok(Some(id))
                    } else {
                        Err(invalid_field_ids())
                    }
                })
                .collect()
        }
        _ => Err(TableError::Format(
            "the target profile does not support explicit Parquet field IDs".into(),
        )),
    }
}

#[cold]
fn invalid_field_ids() -> TableError {
    TableError::Format(
        "Parquet field IDs must cover the schema exactly and be unique and in range".into(),
    )
}

#[cold]
fn profile_error(error: tablekit_profile::ProfileError) -> TableError {
    TableError::Format(error.0)
}

// Eight vectors can each retain 512 KiB (4 MiB total per writer). This keeps typical
// row groups warm even for wider descriptors, while preventing an unusually large group
// from pinning its staging capacity. The limit counts Vec capacity, in bytes.
const RETAINED_BYTES_PER_BUFFER: usize = 512 * 1024;

#[derive(Default)]
struct Scratch {
    levels: Vec<i16>,
    booleans: Vec<bool>,
    int32: Vec<i32>,
    int64: Vec<i64>,
    float: Vec<f32>,
    double: Vec<f64>,
    text: Vec<ByteArray>,
    decimal: Vec<FixedLenByteArray>,
}

impl Scratch {
    fn write(
        &mut self,
        chunk: &mut ColumnWriter<'_>,
        column: &Column,
        dictionary: bool,
    ) -> Result<(), TableError> {
        let rows = column.values().len();
        if column.has_missing() {
            self.levels
                .extend((0..rows).map(|r| i16::from(column.is_present(r))));
        } else {
            self.levels.resize(rows, 1);
        }
        let result = write_column(chunk, column, dictionary, self);
        clear_scratch(&mut self.levels);
        result
    }
}

fn clear_scratch<T>(buffer: &mut Vec<T>) {
    if buffer.capacity() > RETAINED_BYTES_PER_BUFFER / std::mem::size_of::<T>() {
        *buffer = Vec::new();
    } else {
        // For text and decimal this drops every owned payload reference.
        buffer.clear();
    }
}

/// Writes one column chunk with a definition level per row and dense present values.
///
/// HOT PATH: per column, with a loop per value.
fn write_column(
    writer: &mut ColumnWriter<'_>,
    column: &Column,
    dictionary: bool,
    scratch: &mut Scratch,
) -> Result<(), TableError> {
    let rows = column.values().len();
    let present = (0..rows).filter(|&r| column.is_present(r));
    let mismatch =
        || TableError::Format(format!("column {} has an unexpected writer", column.name()));
    macro_rules! encode {
        ($variant:ident, $values:expr) => {{
            match writer {
                ColumnWriter::$variant(w) => w
                    .write_batch($values, Some(&scratch.levels), None)
                    .map_err(format_error),
                _ => Err(mismatch()),
            }
        }};
    }
    macro_rules! put {
        ($variant:ident, $buffer:ident, $values:expr $(,)?) => {{
            let values = &mut scratch.$buffer;
            values.extend($values);
            let result = encode!($variant, values);
            clear_scratch(values);
            result?;
        }};
    }
    macro_rules! primitive {
        ($variant:ident, $buffer:ident, $input:ident, $convert:expr, $dense:expr) => {{
            if column.has_missing() {
                put!(
                    $variant,
                    $buffer,
                    $input
                        .iter()
                        .zip(&scratch.levels)
                        .filter(|&(_, &level)| level == 1)
                        .map(|(&value, _)| $convert(value))
                );
            } else {
                $dense;
            }
        }};
        ($variant:ident, $buffer:ident, $input:ident, borrow) => {{
            // Both paths supply full definition levels and make one encoder call.
            primitive!(
                $variant,
                $buffer,
                $input,
                std::convert::identity,
                encode!($variant, $input)?
            );
        }};
        ($variant:ident, $buffer:ident, $input:ident, $convert:expr) => {{
            primitive!(
                $variant,
                $buffer,
                $input,
                $convert,
                put!($variant, $buffer, $input.iter().copied().map($convert))
            );
        }};
    }
    match column.values() {
        Values::Bool(v) => primitive!(BoolColumnWriter, booleans, v, borrow),
        Values::I8(v) => primitive!(Int32ColumnWriter, int32, v, i32::from),
        Values::I16(v) => primitive!(Int32ColumnWriter, int32, v, i32::from),
        Values::I32(v) => primitive!(Int32ColumnWriter, int32, v, borrow),
        Values::U8(v) => primitive!(Int32ColumnWriter, int32, v, i32::from),
        Values::U16(v) => primitive!(Int32ColumnWriter, int32, v, i32::from),
        Values::I64(v) | Values::TimestampMicrosUtc(v) => {
            primitive!(Int64ColumnWriter, int64, v, borrow);
        }
        Values::U32(v) => primitive!(Int64ColumnWriter, int64, v, i64::from),
        Values::U64(v) => {
            let values = &mut scratch.decimal;
            let result = stage_decimal(v, present, values)
                .and_then(|()| encode!(FixedLenByteArrayColumnWriter, values).map(|_| ()));
            clear_scratch(values);
            result?;
        }
        Values::F32(v) => primitive!(FloatColumnWriter, float, v, borrow),
        Values::F64(v) => primitive!(DoubleColumnWriter, double, v, borrow),
        // Sharing the backing buffer cuts payload allocations and promotion of
        // individual buffers when the dictionary retains values. Plain encoding
        // keeps the cheaper gather observed for dictionary-disabled columns.
        Values::Text(v) if dictionary => {
            let values = &mut scratch.text;
            let result = stage_text(v, present, values)
                .and_then(|()| encode!(ByteArrayColumnWriter, values).map(|_| ()));
            clear_scratch(values);
            result?;
        }
        // The pinned encoder requires owned bytes. The plain path allocates one
        // payload per nonempty value and reuses only the descriptor vector.
        Values::Text(v) => put!(
            ByteArrayColumnWriter,
            text,
            present.map(|r| ByteArray::from(v.get(r).unwrap_or_default().as_bytes().to_vec()))
        ),
    }
    Ok(())
}

#[cold]
fn arena_error() -> TableError {
    TableError::Format("Unable to reserve Parquet value staging capacity".into())
}

/// HOT PATH: per text column. Parquet requires owned bytes, so copy the present strings
/// once into a column-local allocation and share it among the value descriptors.
fn stage_text(
    text: &Text,
    present: impl Iterator<Item = usize>,
    values: &mut Vec<ByteArray>,
) -> Result<(), TableError> {
    let mut present = present.peekable();
    if present.peek().is_none() {
        return Ok(());
    }
    let mut strings = Vec::new();
    strings
        .try_reserve_exact(text.len())
        .map_err(|_| arena_error())?;
    let mut size = 0_usize;
    // HOT PATH: begin.
    for row in present {
        let bytes = text.get(row).unwrap_or_default().as_bytes();
        size = size.checked_add(bytes.len()).ok_or_else(arena_error)?;
        strings.push(bytes);
    }
    let mut payload = Vec::new();
    payload.try_reserve_exact(size).map_err(|_| arena_error())?;
    values
        .try_reserve(strings.len())
        .map_err(|_| arena_error())?;
    for bytes in &strings {
        payload.extend_from_slice(bytes);
    }
    let arena = ByteArray::from(payload);
    let mut start = 0;
    for bytes in strings {
        // The initial size check covers start + len. The same ordered strings were
        // just copied whole, so each range also ends on a UTF-8 boundary.
        values.push(arena.slice(start, bytes.len()));
        start += bytes.len();
    }
    // HOT PATH: end.
    Ok(())
}

/// HOT PATH: per decimal column. Pack the present values into one owned buffer.
fn stage_decimal(
    input: &[u64],
    present: impl Iterator<Item = usize> + Clone,
    values: &mut Vec<FixedLenByteArray>,
) -> Result<(), TableError> {
    // DECIMAL(20,0) uses big-endian two's complement with a zero high byte.
    const WIDTH: usize = 9;
    let size = present
        .clone()
        .count()
        .checked_mul(WIDTH)
        .ok_or_else(arena_error)?;
    let mut payload = Vec::new();
    payload.try_reserve_exact(size).map_err(|_| arena_error())?;
    values
        .try_reserve(size / WIDTH)
        .map_err(|_| arena_error())?;
    // HOT PATH: begin.
    for row in present {
        payload.push(0);
        payload.extend_from_slice(&input[row].to_be_bytes());
    }
    let arena = ByteArray::from(payload);
    for start in (0..size).step_by(WIDTH) {
        values.push(FixedLenByteArray::from(arena.slice(start, WIDTH)));
    }
    // HOT PATH: end.
    Ok(())
}

/// Writes `batch` to `out` as one row group. Returns the rows written.
///
/// # Errors
///
/// See [`ParquetWriter::new`] and [`ParquetWriter::write`].
pub fn write_to(
    out: impl Write + Send,
    batch: &Batch,
    options: &ParquetOptions,
) -> Result<u64, TableError> {
    let mut w = ParquetWriter::new(out, batch.schema(), options)?;
    w.write(batch)?;
    w.finish().map(|(_, rows)| rows)
}

/// Writes `batch` to the file at `path`, whole or not at all (see
/// [`tablekit::write_atomically`]); an existing file is replaced. Returns the rows written.
///
/// # Errors
///
/// See [`write_to`]; or the file could not be written.
pub fn write_file(path: &Path, batch: &Batch, options: &ParquetOptions) -> Result<u64, TableError> {
    write_atomically(path, |out| write_to(out, batch, options))
}

/// Writes one row group with a generic profile and atomically replaces the destination.
///
/// # Errors
/// The schema or options are invalid, or writing the file failed.
pub fn write_file_with_target(
    path: &Path,
    batch: &Batch,
    options: &ParquetOptions,
    profile: &Profile,
    config: ParquetProfileOptions<'_>,
) -> Result<u64, TableError> {
    write_atomically(path, |out| {
        let mut writer =
            ParquetWriter::new_with_target(out, batch.schema(), options, profile, config)?;
        writer.write(batch)?;
        writer.finish().map(|(_, rows)| rows)
    })
}

/// Writes a batch using the explicit target profile, without sampling any values.
///
/// # Errors
/// See [`ParquetWriter::new_with_profile`] and [`ParquetWriter::write`].
pub fn write_to_with_profile(
    out: impl Write + Send,
    batch: &Batch,
    options: &ParquetOptions,
    profile: &TargetProfile,
) -> Result<u64, TableError> {
    let mut writer = ParquetWriter::new_with_profile(out, batch.schema(), options, profile)?;
    writer.write(batch)?;
    writer.finish().map(|(_, rows)| rows)
}

/// Writes a batch atomically using the explicit target profile.
///
/// # Errors
/// See [`write_to_with_profile`]; or the file could not be written.
pub fn write_file_with_profile(
    path: &Path,
    batch: &Batch,
    options: &ParquetOptions,
    profile: &TargetProfile,
) -> Result<u64, TableError> {
    write_atomically(path, |out| {
        write_to_with_profile(out, batch, options, profile)
    })
}

/// Writes every batch of `source` to `out`, one row group per batch. Returns the rows
/// written. One batch is in memory at a time; a reader such as Impala works best with large
/// row groups, so a source written as Parquet should give large batches.
///
/// # Errors
///
/// Whatever the source fails with; see [`ParquetWriter::new`] and [`ParquetWriter::write`].
pub fn write_source<S: Source>(
    out: impl Write + Send,
    source: &mut S,
    options: &ParquetOptions,
) -> Result<u64, S::Error> {
    let mut w = ParquetWriter::new(out, source.schema(), options)?;
    let rows = copy(source, &mut w)?;
    w.finish()?;
    Ok(rows)
}

/// Writes every batch of `source` to the file at `path`, whole or not at all (see
/// [`tablekit::write_atomically`]); an existing file is replaced. Returns the rows written.
///
/// # Errors
///
/// See [`write_source`]; or the file could not be written.
pub fn write_source_file<S: Source>(
    path: &Path,
    source: &mut S,
    options: &ParquetOptions,
) -> Result<u64, S::Error> {
    write_atomically(path, |out| write_source(out, source, options))
}

/// Writes a streaming source using an explicit target profile, one row group per batch.
///
/// # Errors
/// A source, schema or writing error, as for [`write_source`].
pub fn write_source_with_profile<S: Source>(
    out: impl Write + Send,
    source: &mut S,
    options: &ParquetOptions,
    profile: &TargetProfile,
) -> Result<u64, S::Error> {
    let mut writer = ParquetWriter::new_with_profile(out, source.schema(), options, profile)?;
    let rows = copy(source, &mut writer)?;
    writer.finish()?;
    Ok(rows)
}

/// Writes a streaming source atomically using an explicit target profile.
///
/// # Errors
/// See [`write_source_with_profile`]; or the file could not be written.
pub fn write_source_file_with_profile<S: Source>(
    path: &Path,
    source: &mut S,
    options: &ParquetOptions,
    profile: &TargetProfile,
) -> Result<u64, S::Error> {
    write_atomically(path, |out| {
        write_source_with_profile(out, source, options, profile)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_returns_the_owned_sink() -> Result<(), TableError> {
        let batch = Batch::new(vec![Column::new("n", Values::I32(vec![1, 2]))])?;
        let mut writer =
            ParquetWriter::new(Vec::new(), batch.schema(), &ParquetOptions::default())?;
        writer.write(&batch)?;
        let (bytes, rows) = writer.finish()?;
        let mut borrowed = Vec::new();
        assert_eq!(
            write_to(&mut borrowed, &batch, &ParquetOptions::default())?,
            rows
        );
        assert_eq!(rows, 2);
        assert_eq!(bytes, borrowed);
        Ok(())
    }

    #[test]
    fn finish_preserves_flush_errors() -> Result<(), TableError> {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct FlushError(Arc<AtomicBool>);
        impl Write for FlushError {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                if self.0.load(Ordering::Relaxed) {
                    Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
                } else {
                    Ok(())
                }
            }
        }

        let batch = Batch::new(vec![Column::new("n", Values::I32(vec![1]))])?;
        let fail = Arc::new(AtomicBool::new(false));
        let mut writer = ParquetWriter::new(
            FlushError(Arc::clone(&fail)),
            batch.schema(),
            &ParquetOptions::default(),
        )?;
        writer.write(&batch)?;
        fail.store(true, Ordering::Relaxed);
        assert!(matches!(writer.finish(), Err(TableError::Io(error))
            if error.kind() == std::io::ErrorKind::BrokenPipe));
        Ok(())
    }

    #[test]
    fn drops_oversized_scratch_and_reuses_small_buffers() -> Result<(), TableError> {
        let oversized = RETAINED_BYTES_PER_BUFFER / size_of::<i16>() + 1;
        let large = Batch::new(vec![Column::new("n", Values::I8(vec![7; oversized]))])?;
        let small = Batch::new(vec![Column::new("n", Values::I8(vec![7; 1024]))])?;
        let mut writer =
            ParquetWriter::new(std::io::sink(), large.schema(), &ParquetOptions::default())?;

        writer.write(&large)?;
        assert_eq!(writer.scratch.levels.capacity(), 0);
        assert_eq!(writer.scratch.int32.capacity(), 0);

        writer.write(&small)?;
        let levels = writer.scratch.levels.as_ptr();
        let int32 = writer.scratch.int32.as_ptr();
        assert!(writer.scratch.levels.capacity() >= small.rows());
        assert!(writer.scratch.int32.capacity() >= small.rows());
        assert_eq!(writer.scratch.levels, []);
        assert_eq!(writer.scratch.int32, []);

        writer.write(&small)?;
        assert_eq!(writer.scratch.levels.as_ptr(), levels);
        assert_eq!(writer.scratch.int32.as_ptr(), int32);
        assert_eq!(writer.finish()?.1, (oversized + 2 * small.rows()) as u64);
        Ok(())
    }
}
