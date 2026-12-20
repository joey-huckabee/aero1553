//! Column encoding outside the single final file writer.

use std::io::Write;
use std::sync::Arc;
use std::thread;

use parquet::column::page::Page;
use parquet::column::writer::{ColumnCloseResult, get_column_writer};
use parquet::file::properties::WriterPropertiesPtr;
use parquet::file::reader::ChunkReader;
use parquet::file::writer::{SerializedPageWriter, SerializedRowGroupWriter, TrackedWrite};
use parquet::schema::types::ColumnDescPtr;
use tablekit::{Column, TableError};

use super::{Scratch, format_error};

struct EncodedColumn {
    bytes: Vec<u8>,
    close: ColumnCloseResult,
}

fn encode(
    column: &Column,
    descriptor: &ColumnDescPtr,
    properties: &WriterPropertiesPtr,
    dictionary: bool,
) -> Result<EncodedColumn, TableError> {
    let mut sink = TrackedWrite::new(Vec::new());
    let pages = Box::new(SerializedPageWriter::new(&mut sink));
    let mut chunk = get_column_writer(Arc::clone(descriptor), Arc::clone(properties), pages);
    Scratch::default().write(&mut chunk, column, dictionary)?;
    let close = chunk.close().map_err(format_error)?;
    let bytes = sink.into_inner().map_err(format_error)?;
    Ok(EncodedColumn { bytes, close })
}

/// Only one window of columns is submitted at once. All workers are joined before
/// their results are used or another window is submitted.
pub(super) fn write_columns<W: Write + Send>(
    group: &mut SerializedRowGroupWriter<'_, W>,
    columns: &[Column],
    descriptors: &[ColumnDescPtr],
    properties: &WriterPropertiesPtr,
    dictionary: bool,
    workers: usize,
) -> Result<(), TableError> {
    for (columns, descriptors) in columns.chunks(workers).zip(descriptors.chunks(workers)) {
        let encoded = thread::scope(|scope| {
            let mut handles = Vec::with_capacity(columns.len());
            let mut error = None;
            for (column, descriptor) in columns.iter().zip(descriptors) {
                match thread::Builder::new().spawn_scoped(scope, move || {
                    encode(column, descriptor, properties, dictionary)
                }) {
                    Ok(handle) => handles.push(handle),
                    Err(failure) => {
                        error = Some(TableError::Io(failure));
                        break;
                    }
                }
            }
            let mut encoded = Vec::with_capacity(handles.len());
            for handle in handles {
                match handle.join() {
                    Ok(Ok(column)) => encoded.push(column),
                    Ok(Err(failure)) => {
                        error.get_or_insert(failure);
                    }
                    Err(_) => {
                        error.get_or_insert_with(worker_panic);
                    }
                }
            }
            error.map_or(Ok(encoded), Err)
        })?;
        for column in encoded {
            append_column(group, column, Page::buffer)?;
        }
    }
    Ok(())
}

// The public page accessor supplies Parquet's concrete buffer type without adding a
// dependency or using a private API. That buffer already implements ChunkReader.
fn append_column<W: Write + Send, B: ChunkReader + From<Vec<u8>>>(
    group: &mut SerializedRowGroupWriter<'_, W>,
    column: EncodedColumn,
    _buffer_type: fn(&Page) -> &B,
) -> Result<(), TableError> {
    group
        .append_column(&B::from(column.bytes), column.close)
        .map_err(format_error)
}

#[cold]
fn worker_panic() -> TableError {
    TableError::Format("Parquet column worker panicked".into())
}
