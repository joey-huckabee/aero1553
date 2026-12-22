//! A deterministic estimate for callers that assemble their own row groups.

use std::num::NonZeroUsize;
use tablekit::{Batch, Column, Field, TableError, Value};
use tablekit_profile::{ParquetPhysicalType, Profile};

/// How a row fits into the current estimated group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowDecision {
    /// The row was counted in the current group.
    Accepted,
    /// Write the current group, reset the sizer, and retry this row.
    /// The current estimate was unchanged.
    FlushBefore,
    /// An oversized row was counted as the sole member of an empty group.
    /// Write it alone or reject it and reset the sizer.
    OversizedSingleRow,
}

#[derive(Clone, Copy)]
enum Width {
    Fixed(usize),
    Text,
}

/// Estimates the nominal uncompressed size so callers can cut a group before
/// appending another row to their own buffers. Passing a batch to the writer
/// still writes one row group.
///
/// The estimate charges two bytes per definition level. Present fixed-width
/// values add their Parquet width (one byte for a boolean). Present text adds
/// four bytes for its length plus its UTF-8 byte count. Missing values add
/// no payload bytes. The estimate excludes input allocation capacity, codec
/// and writer scratch, page overhead and accumulated metadata.
///
/// ```
/// use std::num::NonZeroUsize;
/// use tablekit::{DataType, Field, Value};
/// use tablekit_parquet::{Profile, RowDecision, RowGroupSizer};
///
/// let schema = [Field { name: "reading".into(), data_type: DataType::U16 }];
/// let target = NonZeroUsize::new(6).ok_or("invalid target")?;
/// let mut groups = RowGroupSizer::new(&schema, Profile::builtin(), target, None)?;
/// assert_eq!(groups.consider(&[Value::U16(7)])?, RowDecision::Accepted);
/// assert_eq!(groups.estimated_bytes(), 6);
/// assert_eq!(groups.consider(&[Value::U16(8)])?, RowDecision::FlushBefore);
/// // The caller writes the first group and resets before retrying the second row.
/// groups.reset();
/// assert_eq!(groups.consider(&[Value::U16(8)])?, RowDecision::Accepted);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct RowGroupSizer {
    columns: Vec<(Field, Width)>,
    target_bytes: NonZeroUsize,
    max_rows: Option<NonZeroUsize>,
    rows: usize,
    bytes: usize,
}

impl RowGroupSizer {
    /// Resolves the profile's physical widths for a schema once.
    ///
    /// # Errors
    /// The schema is empty, has duplicate names, or contains an unsupported type.
    pub fn new(
        schema: &[Field],
        profile: &Profile,
        target_bytes: NonZeroUsize,
        max_rows: Option<NonZeroUsize>,
    ) -> Result<Self, TableError> {
        if schema.is_empty() {
            return Err(TableError::NoColumns);
        }
        tablekit::unique_names(schema)?;
        let columns = schema
            .iter()
            .map(|field| {
                let parquet = profile
                    .mapping(field.data_type)
                    .map_err(super::profile_error)?
                    .parquet();
                let width = match parquet.physical() {
                    ParquetPhysicalType::Boolean => Width::Fixed(1),
                    ParquetPhysicalType::Int32 | ParquetPhysicalType::Float => Width::Fixed(4),
                    ParquetPhysicalType::Int64 | ParquetPhysicalType::Double => Width::Fixed(8),
                    ParquetPhysicalType::ByteArray => Width::Text,
                    ParquetPhysicalType::FixedLenByteArray => {
                        let len = parquet
                            .fixed_length()
                            .and_then(|n| usize::try_from(n).ok())
                            .and_then(NonZeroUsize::new)
                            .ok_or_else(invalid_width)?;
                        Width::Fixed(len.get())
                    }
                    _ => return Err(invalid_width()),
                };
                Ok((field.clone(), width))
            })
            .collect::<Result<_, TableError>>()?;
        Ok(Self {
            columns,
            target_bytes,
            max_rows,
            rows: 0,
            bytes: 0,
        })
    }

    /// Counts an incoming row before it is appended to caller-owned buffers.
    ///
    /// # Errors
    /// The row does not match the schema or its estimate does not fit in `usize`.
    // HOT PATH: called per row.
    pub fn consider(&mut self, row: &[Value<'_>]) -> Result<RowDecision, TableError> {
        if row.len() != self.columns.len() {
            return Err(invalid_row());
        }
        let mut bytes = 0_usize;
        // HOT PATH: begin.
        for (value, (field, width)) in row.iter().zip(&self.columns) {
            if value.data_type().is_some_and(|ty| ty != field.data_type) {
                return Err(invalid_row());
            }
            bytes = bytes
                .checked_add(width.cell(*value)?)
                .ok_or_else(estimate_overflow)?;
        }
        // HOT PATH: end.
        let target = self.target_bytes.get();
        if self.rows > 0
            && (bytes > target.saturating_sub(self.bytes)
                || self.max_rows.is_some_and(|n| self.rows >= n.get()))
        {
            return Ok(RowDecision::FlushBefore);
        }

        let next_bytes = self
            .bytes
            .checked_add(bytes)
            .ok_or_else(estimate_overflow)?;
        let next_rows = self.rows.checked_add(1).ok_or_else(estimate_overflow)?;
        self.bytes = next_bytes;
        self.rows = next_rows;
        if bytes > target {
            Ok(RowDecision::OversizedSingleRow)
        } else {
            Ok(RowDecision::Accepted)
        }
    }

    /// Estimates a materialized batch without changing the current streaming group.
    ///
    /// # Errors
    /// The batch schema differs or the estimate does not fit in `usize`.
    pub fn estimate_batch(&self, batch: &Batch) -> Result<usize, TableError> {
        if self.columns.len() != batch.columns().len()
            || self
                .columns
                .iter()
                .zip(batch.columns())
                .any(|((field, _), column)| {
                    field.name != column.name() || field.data_type != column.values().data_type()
                })
        {
            return Err(TableError::SchemaMismatch {
                expected: self
                    .columns
                    .iter()
                    .map(|(field, _)| field.clone())
                    .collect(),
                found: batch.schema(),
            });
        }
        batch.columns().iter().zip(&self.columns).try_fold(
            0_usize,
            |total, (column, (_, width))| {
                total
                    .checked_add(width.column(column)?)
                    .ok_or_else(estimate_overflow)
            },
        )
    }

    /// Rows accepted into the current group.
    #[must_use]
    pub const fn rows(&self) -> usize {
        self.rows
    }

    /// Estimated uncompressed bytes in the current group.
    #[must_use]
    pub const fn estimated_bytes(&self) -> usize {
        self.bytes
    }

    /// Starts the next group after the caller writes or discards the current one.
    pub fn reset(&mut self) {
        self.rows = 0;
        self.bytes = 0;
    }
}

const LEVEL_BYTES: usize = 2;

impl Width {
    // HOT PATH: called per value.
    fn cell(self, value: Value<'_>) -> Result<usize, TableError> {
        let payload = match (self, value) {
            (_, Value::Missing) => 0,
            (Self::Fixed(width), _) => width,
            (Self::Text, Value::Text(value)) => {
                value.len().checked_add(4).ok_or_else(estimate_overflow)?
            }
            (Self::Text, _) => return Err(invalid_row()),
        };
        payload
            .checked_add(LEVEL_BYTES)
            .ok_or_else(estimate_overflow)
    }

    fn column(self, column: &Column) -> Result<usize, TableError> {
        let rows = column.values().len();
        if let Self::Fixed(width) = self {
            let present = if column.has_missing() {
                (0..rows).filter(|&row| column.is_present(row)).count()
            } else {
                rows
            };
            return fixed_bytes(rows, present, width).ok_or_else(estimate_overflow);
        }
        (0..rows).try_fold(0_usize, |total, row| {
            total
                .checked_add(self.cell(column.value(row))?)
                .ok_or_else(estimate_overflow)
        })
    }
}

fn fixed_bytes(rows: usize, present: usize, width: usize) -> Option<usize> {
    rows.checked_mul(LEVEL_BYTES)?
        .checked_add(present.checked_mul(width)?)
}

#[cold]
fn estimate_overflow() -> TableError {
    TableError::Format("Parquet size estimate exceeds usize".into())
}

#[cold]
fn invalid_width() -> TableError {
    TableError::Format("unsupported Parquet estimation width".into())
}

#[cold]
fn invalid_row() -> TableError {
    TableError::Format("row does not match the size estimator schema".into())
}

#[cfg(test)]
mod tests {
    use super::fixed_bytes;

    #[test]
    fn fixed_width_estimation_checks_all_arithmetic() {
        assert_eq!(fixed_bytes(usize::MAX, 0, 1), None);
        assert_eq!(fixed_bytes(usize::MAX / 2, 1, 8), None);
        assert_eq!(fixed_bytes(1, 2, usize::MAX), None);
        assert_eq!(fixed_bytes(3, 2, 8), Some(22));
    }
}
