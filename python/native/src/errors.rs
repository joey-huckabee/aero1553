//! `MieError` -> the matching `aero1553.exceptions` class.
//!
//! The Python exception classes stay the Python package's own: every variant
//! maps to the class whose constructor takes the same fields, and the class
//! builds its own message, so `str(exc)` and every typed attribute are what
//! the pure-Python decoder raised.

use std::path::Path;

use aero1553::error::MieError;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3::types::PyTuple;

/// Convert a decoder error into the Python exception to raise.
pub fn to_py(py: Python<'_>, err: MieError) -> PyErr {
    build(py, err).unwrap_or_else(|failure| failure)
}

/// The path as Python's own file functions spell it: exact, with any byte that
/// is not UTF-8 as a surrogate escape (``os.fsdecode``), so ``exc.path`` names
/// the real file. Messages built from it are escaped (L2-CLI-025).
fn path(p: &Path) -> std::ffi::OsString {
    p.as_os_str().to_os_string()
}

/// The Python `OSError` for an I/O error, as the instance a constructor takes.
fn os_error(py: Python<'_>, source: std::io::Error) -> Bound<'_, PyAny> {
    PyErr::from(source).into_value(py).into_bound(py).into_any()
}

fn build(py: Python<'_>, err: MieError) -> PyResult<PyErr> {
    let module = py.import("aero1553.exceptions")?;
    // The originating OSError, for the two variants that wrap one. The Python
    // decoder raised those `from exc`, so the same instance is both the
    // exception's `source`/`cause` attribute and its `__cause__`.
    let mut cause: Option<Bound<'_, PyAny>> = None;
    let (class, args): (&str, Bound<'_, PyTuple>) = match err {
        MieError::FileNotFound { path: p } => {
            ("MieFileNotFoundError", (path(&p),).into_pyobject(py)?)
        }
        MieError::FileEmpty { path: p } => ("MieFileEmptyError", (path(&p),).into_pyobject(py)?),
        MieError::FileIo { path: p, source } => {
            let source = os_error(py, source);
            cause = Some(source.clone());
            ("MieFileIoError", (path(&p), source).into_pyobject(py)?)
        }
        MieError::InvalidTypeWord {
            offset,
            raw_type_word,
            word_count,
        } => (
            "MieInvalidTypeWordError",
            (offset, raw_type_word, word_count).into_pyobject(py)?,
        ),
        MieError::UnknownTypeWord {
            offset,
            raw_type_word,
            message_type,
        } => (
            "MieUnknownTypeWordError",
            (offset, raw_type_word, message_type).into_pyobject(py)?,
        ),
        MieError::RecordTruncated {
            offset,
            record_bytes,
            available_bytes,
        } => (
            "MieRecordTruncatedError",
            (offset, record_bytes, available_bytes).into_pyobject(py)?,
        ),
        MieError::FirstRecordTruncated {
            offset,
            record_bytes,
            available_bytes,
        } => (
            "MieFirstRecordTruncatedError",
            (offset, record_bytes, available_bytes).into_pyobject(py)?,
        ),
        MieError::PayloadError { offset, detail } => {
            ("MiePayloadError", (offset, detail).into_pyobject(py)?)
        }
        MieError::UnknownErrorCode { offset, error_code } => (
            "MieUnknownErrorCodeError",
            (offset, error_code).into_pyobject(py)?,
        ),
        MieError::NoValidRecords {
            path: p,
            scan_bytes,
        } => (
            "MieNoValidRecordsError",
            (path(&p), scan_bytes).into_pyobject(py)?,
        ),
        MieError::HomogeneousPayload {
            path: p,
            offset,
            sample_records,
        } => (
            "MieHomogeneousPayloadError",
            (path(&p), offset, sample_records).into_pyobject(py)?,
        ),
        MieError::WriterError {
            destination,
            source,
        } => {
            let source = os_error(py, source);
            cause = Some(source.clone());
            ("MieWriterError", (destination, source).into_pyobject(py)?)
        }
        MieError::InputOutputCollision { path: p } => (
            "MieInputOutputCollisionError",
            (path(&p),).into_pyobject(py)?,
        ),
        MieError::ClobberRefused { path: p } => {
            ("MieClobberRefusedError", (path(&p),).into_pyobject(py)?)
        }
        MieError::UnrecoverableSyncLoss {
            offset,
            sync_losses,
        } => (
            "MieUnrecoverableSyncLossError",
            (offset, sync_losses).into_pyobject(py)?,
        ),
        MieError::MergeInputsDropped {
            left_out,
            truncated,
            total,
        } => (
            "MieMergeInputsDroppedError",
            (left_out, truncated, total).into_pyobject(py)?,
        ),
        MieError::TimestampFormatMismatch {
            offset,
            irig_score,
            std_score,
            records_probed,
        } => (
            "MieTimestampFormatMismatchError",
            (offset, irig_score, std_score, records_probed).into_pyobject(py)?,
        ),
        MieError::CalendarUnavailable { detail } => {
            ("MieCalendarUnavailableError", (detail,).into_pyobject(py)?)
        }
        MieError::TimeStampUnavailable { detail } => {
            ("MieTimeStampUnavailableError", (detail,).into_pyobject(py)?)
        }
        MieError::IncompatibleMergeInputs {
            file_index,
            path: p,
            detail,
        } => (
            "MieIncompatibleMergeInputsError",
            (file_index, path(&p), detail).into_pyobject(py)?,
        ),
        MieError::NonMonotonicInput {
            file_index,
            path: p,
            prev_us,
            curr_us,
        } => (
            "MieNonMonotonicInputError",
            (file_index, path(&p), prev_us, curr_us).into_pyobject(py)?,
        ),
        #[allow(
            unreachable_patterns,
            reason = "a variant added to the core crate must still surface"
        )]
        other => return Ok(PyRuntimeError::new_err(other.to_string())),
    };
    let instance = module.getattr(class)?.call1(args)?;
    let raised = PyErr::from_value(instance);
    if let Some(cause) = cause {
        raised.set_cause(py, Some(PyErr::from_value(cause)));
    }
    Ok(raised)
}
