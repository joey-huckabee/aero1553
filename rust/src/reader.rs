//! Streaming sequential reader.
//!
//! `MieFileReader` opens an MIE binary file, reads it through a fixed-size
//! window of positional reads (`source.rs`, L3-RS-003), finds the first
//! valid record (skipping any header), auto-detects the timestamp format from
//! the first records if requested (bounded multi-record probe, L2-DEC-015),
//! and yields decoded `MieMessage`s in file order.
//!
//! Sync recovery happens internally — only unrecoverable errors (or strict
//! mode opt-ins) surface as `Err` items from the iterator.

use std::fs::File;
use std::io::Read;
use std::marker::PhantomData;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::decode::{
    DEFAULT_DETECT_RECORDS, DEFAULT_MUX_DELIMITER, DEFAULT_MUX_ENABLED, DEFAULT_MUX_FIELD,
    DetectionConfidence, MIN_RECORD_BYTES_STANDARD, classify_message_format, decode_command_word,
    decode_irig_timestamp, decode_standard_timestamp, decode_type_word, is_terminator_type_word,
    mux_from_filename, probe_timestamp_format, read_u16,
};
use crate::delta::{DeltaOutcome, DeltaTracker};
use crate::error::{MieError, MieResult};
use crate::models::{
    CommandWord, DataWords, DeltaSeconds, ERROR_SPURIOUS_CONTINUATION, ERROR_SPURIOUS_STANDALONE,
    MessageFormat, MessageType, MieMessage, OptionalWords, Timestamp, TimestampFormat, TypeWord,
    ddc_error_description_or_unknown, is_known_ddc_error_code, timestamp_word_count,
};
use crate::source::{DEFAULT_CHUNK, Window, open_input};
use crate::sync::{
    DEFAULT_LOOKAHEAD_RECORDS, MAX_SCAN_BYTES, ScanHit, ValidationFailure, find_first_record,
    recover_sync, validate_record_detailed,
};
use crate::{log_debug, log_error, log_info, log_warn};

/// How far past an offset a sync helper can read: `recover_sync` /
/// `find_first_record` scan `MAX_SCAN_BYTES` of candidates, each validated
/// with up to 32 look-ahead records (plus the follower's Type Word); the
/// format probe walks at most 32 records and the homogeneity check 4. The
/// window is made to reach this far before start-up and before each resync,
/// so those helpers see exactly what they would in the whole file.
const STREAM_REACH: usize = MAX_SCAN_BYTES + 34 * crate::sync::MAX_RECORD_BYTES;

/// What decoding one record in an already-locked chain can read: the record
/// itself (depth-1 validation) and nothing after it.
const STREAM_RECORD_NEED: usize = crate::sync::MAX_RECORD_BYTES + 2;

/// How far past an end-of-records terminator to look for data that will not
/// be decoded (L2-RDR-022). Past it, zeros are taken for padding.
const AFTER_TERMINATOR_SCAN: usize = 1 << 20;

/// Reader handle. Construct with [`Self::new`]; iterate by calling `.iter()`
/// or using `IntoIterator`.
pub struct MieFileReader {
    path: Arc<Path>,
    /// What iterators read: a file shared by every iterator, each through a
    /// window of its own, or standard input, which only one can read.
    input: Input,
    file_size: u64,
    strict: bool,
    input_time_format: TimestampFormat,
    /// L2-DEC-015: number of records the auto-detect probe walks
    /// before committing to IRIG vs Standard. Ignored when
    /// `input_time_format` is anything other than `Auto`. Default
    /// `DEFAULT_DETECT_RECORDS` (8).
    detect_records: usize,
    /// L2-SYN-026: total number of records `validate_record` checks
    /// (1 candidate + N-1 look-ahead). Default
    /// `DEFAULT_LOOKAHEAD_RECORDS` (2), preserving the historical
    /// two-record look-ahead behavior.
    lookahead_records: usize,
    /// L2-DEC-017: optional Standard-counter tick rate in Hz. When `Some`
    /// with a finite, strictly-positive value, Standard timestamps are
    /// converted to microseconds and participate in DELTA tracking like
    /// IRIG. `None` (the default) preserves the historical empty-DELTA
    /// behavior for Standard records.
    standard_tick_rate_hz: Option<f64>,
    /// L2-WRT-020: MUX column value derived once from this file's name
    /// (`None` when MUX population is disabled or the configured field is
    /// absent/empty). Shared per file as an `Arc<String>` and cloned (a refcount
    /// bump) onto each decoded message, so per-record carry is O(1).
    mux: Option<Arc<String>>,
    /// Cumulative sync-recovery attempts during the most recent `iter()`
    /// call. Reset to 0 at the start of each `iter()`. Shared with the
    /// active `RecordIter` via a reference so the CLI can query it
    /// post-iteration (e.g., to distinguish L1-EXIT-003 partial-recovered
    /// from L1-EXIT-002 complete in the exit-class summary).
    sync_losses: Arc<AtomicU64>,
    /// L1-EXIT-010 / L2-RDR-021: set true during `iter()` when the input is a
    /// valid but *empty* recording — its record stream opens directly on the
    /// end-of-records terminator (a null Type Word), so zero records are
    /// yielded but the file is a legitimate MIE recording (not a wrong-file
    /// `NoValidRecords` rejection). The CLI queries this after a successful
    /// zero-record decode to emit the `empty-recording` exit class and write a
    /// header-only CSV at exit 0. Reset at the start of each `iter()` call.
    empty_recording: AtomicBool,
    /// L2-WRT-026 clause 4 / L2-LOG-002: the calendar year in force, or `None`
    /// under the `doy` rendering. See `ReaderOptions::calendar_year`.
    calendar_year: Option<u16>,
}

/// The source of a reader's bytes.
enum Input {
    File(Arc<File>),
    /// A forward-only stream (L2-CLI-023): taken by the first iteration.
    Stream(Mutex<Option<Box<dyn Read + Send + Sync>>>),
}

/// The name standard input goes by wherever a reader names its input.
pub(crate) const STDIN_NAME: &str = "<stdin>";

/// Builder-style options. `strict=false`, `input_time_format=Auto`,
/// `detect_records=DEFAULT_DETECT_RECORDS` by default.
#[derive(Debug, Clone)]
pub struct ReaderOptions {
    pub strict: bool,
    pub input_time_format: TimestampFormat,
    /// L2-DEC-015 probe size. Number of records auto-detection
    /// walks before committing to a format. Clamped to [1, 32]
    /// upstream by config / CLI parsing.
    pub detect_records: usize,
    /// L2-SYN-026 look-ahead depth. Total number of records
    /// `validate_record` checks (1 candidate + N-1 look-ahead).
    /// Clamped to [1, 32] upstream by config / CLI parsing.
    pub lookahead_records: usize,
    /// L2-DEC-017 Standard-counter tick rate in Hz. `Some` with a
    /// finite, strictly-positive value enables tick→microsecond
    /// conversion and DELTA for Standard records; `None` keeps the
    /// historical empty-DELTA behavior. Validated upstream by
    /// config / CLI parsing.
    pub standard_tick_rate_hz: Option<f64>,
    /// L2-WRT-020: when true (the default), populate the MUX column from a
    /// field of this file's name. When false, MUX is left empty
    /// (vendor-exact output).
    pub mux_enabled: bool,
    /// Field delimiter for MUX extraction (default `.`).
    pub mux_delimiter: String,
    /// 0-based field index for MUX extraction; negative counts from the end
    /// (default `4`).
    pub mux_field: i64,
    /// L2-WRT-026: the calendar year a calendar rendering will resolve
    /// day-of-year against, or `None` when the output rendering is `doy`.
    ///
    /// The reader has no rendering concern of its own; it takes this because
    /// two of its diagnostics change meaning when the day-of-year field becomes
    /// load-bearing -- the L2-LOG-002 advisory escalates to WARN, and a
    /// backward day step becomes a year-rollover warning (clause 4).
    pub calendar_year: Option<u16>,
}

impl Default for ReaderOptions {
    fn default() -> Self {
        Self {
            strict: false,
            input_time_format: TimestampFormat::Auto,
            detect_records: DEFAULT_DETECT_RECORDS,
            lookahead_records: DEFAULT_LOOKAHEAD_RECORDS,
            standard_tick_rate_hz: None,
            mux_enabled: DEFAULT_MUX_ENABLED,
            mux_delimiter: DEFAULT_MUX_DELIMITER.to_string(),
            mux_field: DEFAULT_MUX_FIELD,
            calendar_year: None,
        }
    }
}

impl MieFileReader {
    /// # Errors
    ///
    /// As [`MieFileReader::with_options`], with the default options.
    pub fn new(path: impl AsRef<Path>) -> MieResult<Self> {
        Self::with_options(path, ReaderOptions::default())
    }

    /// # Errors
    ///
    /// Returns [`MieError::FileNotFound`] if the path does not exist,
    /// [`MieError::FileEmpty`] for a zero-byte file, or [`MieError::FileIo`]
    /// for anything else the OS reported (a directory included).
    ///
    /// A file that opens but contains no valid records is **not** an error
    /// here: that surfaces from the first `next()` on the returned iterator, so
    /// "unreadable" and "readable but not a recording" stay distinguishable.
    pub fn with_options(path: impl AsRef<Path>, opts: ReaderOptions) -> MieResult<Self> {
        let path = path.as_ref().to_path_buf();
        let (file, file_size) = open_input(&path)?;

        log_debug!(
            "reader opened {} ({} bytes, strict={}, input_time_format={:?}, detect_records={})",
            crate::text::show(&path),
            file_size,
            opts.strict,
            opts.input_time_format,
            opts.detect_records
        );

        // L2-WRT-020: resolve the per-file MUX value once, from the file name.
        let mux: Option<Arc<String>> = if opts.mux_enabled {
            path.file_name()
                .and_then(std::ffi::OsStr::to_str)
                .and_then(|n| mux_from_filename(n, &opts.mux_delimiter, opts.mux_field))
                .map(Arc::new)
        } else {
            None
        };

        Ok(Self {
            path: Arc::from(path),
            input: Input::File(Arc::new(file)),
            file_size,
            strict: opts.strict,
            input_time_format: opts.input_time_format,
            detect_records: opts.detect_records.max(1),
            lookahead_records: opts.lookahead_records.max(1),
            standard_tick_rate_hz: opts.standard_tick_rate_hz,
            mux,
            sync_losses: Arc::new(AtomicU64::new(0)),
            empty_recording: AtomicBool::new(false),
            calendar_year: opts.calendar_year,
        })
    }

    /// A reader over standard input, for `decode -` and `count -`
    /// (L2-CLI-023). Crate-internal: the stream can be read once, which the
    /// public reader -- iterable any number of times -- does not promise.
    ///
    /// # Errors
    ///
    /// [`MieError::FileEmpty`] if the stream ends before its first byte, the
    /// same class an empty file gets; [`MieError::FileIo`] if reading fails.
    pub(crate) fn from_stdin(opts: &ReaderOptions) -> MieResult<Self> {
        Self::from_stream(Box::new(std::io::stdin()), opts)
    }

    /// [`Self::from_stdin`] over any stream, so tests can supply one.
    pub(crate) fn from_stream(
        mut stream: Box<dyn Read + Send + Sync>,
        opts: &ReaderOptions,
    ) -> MieResult<Self> {
        let path = Path::new(STDIN_NAME).to_path_buf();
        // Read the first bytes now, so an empty input is refused when it is
        // opened -- as an empty file is -- not at the first record.
        let mut first = vec![0u8; DEFAULT_CHUNK];
        let n = loop {
            match stream.read(&mut first) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                other => {
                    break other.map_err(|source| MieError::FileIo {
                        path: path.clone(),
                        source,
                    })?;
                }
            }
        };
        if n == 0 {
            return Err(MieError::FileEmpty { path });
        }
        first.truncate(n);
        let stream: Box<dyn Read + Send + Sync> =
            Box::new(std::io::Cursor::new(first).chain(stream));
        log_debug!(
            "reader opened {} (stream, strict={}, input_time_format={:?}, detect_records={})",
            STDIN_NAME,
            opts.strict,
            opts.input_time_format,
            opts.detect_records
        );
        Ok(Self {
            path: Arc::from(path),
            input: Input::Stream(Mutex::new(Some(stream))),
            // Unknown until the stream ends; see `file_size`.
            file_size: 0,
            strict: opts.strict,
            input_time_format: opts.input_time_format,
            detect_records: opts.detect_records.max(1),
            lookahead_records: opts.lookahead_records.max(1),
            standard_tick_rate_hz: opts.standard_tick_rate_hz,
            // No file name to take a MUX value from.
            mux: None,
            sync_losses: Arc::new(AtomicU64::new(0)),
            empty_recording: AtomicBool::new(false),
            calendar_year: opts.calendar_year,
        })
    }

    /// This reader with a fixed MUX value on every record it yields, in place
    /// of the value taken from the file name (L2-WRT-028). An empty `value`
    /// leaves MUX empty. A method rather than a [`ReaderOptions`] field so
    /// that adding it did not break code that builds `ReaderOptions` with a
    /// struct literal.
    #[must_use]
    pub fn with_mux_value(mut self, value: impl Into<String>) -> Self {
        let value = value.into();
        self.mux = (!value.is_empty()).then(|| Arc::new(value));
        self
    }

    /// Whether this reader reads a stream (standard input) rather than a file.
    pub(crate) fn is_stream(&self) -> bool {
        matches!(self.input, Input::Stream(_))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn file_size(&self) -> u64 {
        self.file_size
    }

    /// Cumulative sync-recovery count from the most recent `iter()` call.
    /// Reset to 0 each time `iter()` is invoked. Query after the
    /// iterator is exhausted to derive the L1-EXIT-003/005 exit class.
    pub fn sync_losses(&self) -> u64 {
        self.sync_losses.load(Ordering::Relaxed)
    }

    /// Whether the most recent `iter()` classified the input as a valid but
    /// empty recording (record stream opens on the end-of-records terminator;
    /// zero records, but not a wrong-file rejection). Reset each `iter()` call.
    /// Per L1-EXIT-010 the CLI uses this to emit the `empty-recording` exit
    /// class and write a header-only CSV at exit 0.
    pub fn empty_recording(&self) -> bool {
        self.empty_recording.load(Ordering::Relaxed)
    }

    /// Borrow an iterator over decoded messages.
    /// The format iteration falls back to when detection never runs (Auto with
    /// no records found → IRIG placeholder; otherwise the explicit choice).
    fn default_resolved_format(&self) -> TimestampFormat {
        match self.input_time_format {
            TimestampFormat::Auto => TimestampFormat::Irig,
            explicit => explicit,
        }
    }

    /// Resolve the timestamp format for a found first record: reject a
    /// homogeneous-payload pad (L2-SYN-018), else auto-detect (L2-DEC-015) or
    /// sanity-check a forced format (L2-DEC-013). Returns the resolved format
    /// and any pending error (which, if set, stops iteration before decoding).
    fn resolve_format_for_hit(
        &self,
        data: &[u8],
        hit: ScanHit,
    ) -> (TimestampFormat, Option<MieError>) {
        let candidate_type_raw = read_u16(data, hit.offset).unwrap_or(0);
        let candidate_tw = decode_type_word(candidate_type_raw);
        let candidate_record_bytes = usize::from(candidate_tw.word_count()) * 2;
        if crate::sync::is_homogeneous_payload(data, hit.offset, candidate_record_bytes) {
            log_error!(
                "pathological homogeneous-payload input at offset 0x{:X} \
                 in {}: {} consecutive candidate records are byte-identical",
                hit.offset,
                crate::text::show(&self.path),
                crate::sync::HOMOGENEITY_SAMPLE_RECORDS,
            );
            return (
                self.default_resolved_format(),
                Some(MieError::HomogeneousPayload {
                    path: self.path.to_path_buf(),
                    offset: hit.offset as u64,
                    sample_records: u32::try_from(crate::sync::HOMOGENEITY_SAMPLE_RECORDS)
                        .unwrap_or(u32::MAX),
                }),
            );
        }
        if self.input_time_format == TimestampFormat::Auto {
            self.resolve_auto_format(data, hit)
        } else {
            self.check_forced_format(data, hit)
        }
    }

    /// L2-DEC-015 multi-record probe to auto-detect IRIG vs Standard. In strict
    /// mode an Ambiguous result (L2-DEC-016) rejects the file; lenient mode uses
    /// the chosen format with a WARN.
    fn resolve_auto_format(
        &self,
        data: &[u8],
        hit: ScanHit,
    ) -> (TimestampFormat, Option<MieError>) {
        let outcome = probe_timestamp_format(data, hit.offset, self.detect_records);
        let err = match outcome.confidence {
            DetectionConfidence::Decisive => {
                log_info!(
                    "auto-detected timestamp format: {:?} \
                     (Decisive: IRIG={} STD={} over {} record(s))",
                    outcome.format,
                    outcome.irig_score,
                    outcome.std_score,
                    outcome.records_probed,
                );
                None
            }
            DetectionConfidence::Marginal => {
                log_info!(
                    "auto-detected timestamp format: {:?} \
                     (Marginal: IRIG={} STD={} over {} record(s)) -- \
                     pass --input-time-format to force the choice if this is wrong",
                    outcome.format,
                    outcome.irig_score,
                    outcome.std_score,
                    outcome.records_probed,
                );
                None
            }
            DetectionConfidence::Ambiguous if self.strict => {
                log_error!(
                    "timestamp-format auto-detection is ambiguous in {} \
                     starting at offset 0x{:X}: IRIG={} STD={} over {} \
                     record(s) -- strict mode rejects ambiguous files; \
                     pass --input-time-format to force the choice",
                    crate::text::show(&self.path),
                    hit.offset,
                    outcome.irig_score,
                    outcome.std_score,
                    outcome.records_probed,
                );
                Some(MieError::TimestampFormatMismatch {
                    offset: hit.offset as u64,
                    irig_score: outcome.irig_score,
                    std_score: outcome.std_score,
                    records_probed: u32::try_from(outcome.records_probed).unwrap_or(u32::MAX),
                })
            }
            DetectionConfidence::Ambiguous => {
                log_warn!(
                    "auto-detected timestamp format: {:?} \
                     (Ambiguous: IRIG={} STD={} over {} record(s)) -- \
                     using best guess; pass --input-time-format to force the \
                     choice or --strict to reject ambiguous files",
                    outcome.format,
                    outcome.irig_score,
                    outcome.std_score,
                    outcome.records_probed,
                );
                None
            }
        };
        (outcome.format, err)
    }

    /// L2-DEC-013: the format was forced via `--input-time-format`. If the probe is
    /// *Decisive* about the OTHER format the forced choice is wrong; strict mode
    /// rejects, lenient WARNs and proceeds. The forced format is always kept.
    fn check_forced_format(
        &self,
        data: &[u8],
        hit: ScanHit,
    ) -> (TimestampFormat, Option<MieError>) {
        let outcome = probe_timestamp_format(data, hit.offset, self.detect_records);
        let contradicts = outcome.confidence == DetectionConfidence::Decisive
            && outcome.format != self.input_time_format;
        let err = if !contradicts {
            None
        } else if self.strict {
            log_error!(
                "forced timestamp format {:?} contradicts the recording in {} \
                 at offset 0x{:X}: detection is decisive for {:?} (IRIG={} \
                 STD={} over {} record(s)) -- strict mode rejects the mismatch; \
                 drop --input-time-format to auto-detect",
                self.input_time_format,
                crate::text::show(&self.path),
                hit.offset,
                outcome.format,
                outcome.irig_score,
                outcome.std_score,
                outcome.records_probed,
            );
            Some(MieError::TimestampFormatMismatch {
                offset: hit.offset as u64,
                irig_score: outcome.irig_score,
                std_score: outcome.std_score,
                records_probed: u32::try_from(outcome.records_probed).unwrap_or(u32::MAX),
            })
        } else {
            log_warn!(
                "forced timestamp format {:?} contradicts the recording at \
                 offset 0x{:X}: detection is decisive for {:?} (IRIG={} STD={} \
                 over {} record(s)) -- decoding with the forced format anyway; \
                 drop --input-time-format to auto-detect or pass --strict to reject \
                 the mismatch",
                self.input_time_format,
                hit.offset,
                outcome.format,
                outcome.irig_score,
                outcome.std_score,
                outcome.records_probed,
            );
            None
        };
        (self.input_time_format, err)
    }

    /// No first record found: classify as an empty recording (opens on the
    /// L2-RDR-021 terminator), a truncated first record (L2-RDR-004), or a
    /// wrong file (L1-EXIT-002). Returns `(early_done, pending_error)` and sets
    /// the empty-recording flag when applicable.
    fn diagnose_no_records(
        &self,
        data: &[u8],
        file_len: usize,
        format_hint: Option<TimestampFormat>,
    ) -> (bool, Option<MieError>) {
        // L1-EXIT-010 / L2-RDR-021: a valid but *empty* recording opens directly
        // on the end-of-records terminator. Yield zero records cleanly (the
        // writer emits a header-only CSV); a non-null lead word still falls
        // through to the wrong-file diagnosis, preserving that guard.
        if read_u16(data, 0).is_some_and(is_terminator_type_word) {
            log_warn!(
                "{}: recording contains no records -- the stream opens on \
                 the end-of-records terminator (empty capture); writing \
                 header-only output",
                crate::text::show(&self.path)
            );
            self.empty_recording.store(true, Ordering::Relaxed);
            // L2-RDR-022, for a terminator at offset 0. The start-up window
            // already holds the bytes to check, so none are read for this.
            if let Some(i) = data
                .get(2..)
                .and_then(|rest| rest.iter().position(|&b| b != 0))
            {
                log_warn!(
                    "{}: data after the end-of-records terminator at 0x0 was not \
                     decoded (first non-zero byte at 0x{:X}). A recording ends at its \
                     terminator, so recordings joined end to end decode as the first \
                     one only: to combine recordings, pass them as separate inputs",
                    crate::text::show(&self.path),
                    i + 2
                );
            }
            return (true, None);
        }
        // L2-RDR-004: distinguish "no MIE record at all" from "structurally-
        // valid Type Word truncated past EOF".
        match crate::sync::diagnose_header_scan_failure(data, file_len, format_hint, MAX_SCAN_BYTES)
        {
            Some((trunc_offset, record_bytes, available)) if self.strict => {
                log_error!(
                    "first record after header detection is truncated \
                     at 0x{:X}: declared {} bytes, only {} available",
                    trunc_offset,
                    record_bytes,
                    available
                );
                (
                    false,
                    Some(MieError::FirstRecordTruncated {
                        offset: trunc_offset as u64,
                        record_bytes: record_bytes as u64,
                        available_bytes: available as u64,
                    }),
                )
            }
            // Lenient: the WARN keeps the specific diagnosis, but the outcome is
            // the no-valid-records class (exit 2). This arm once returned a
            // clean end of stream, so a file that decodes to no rows -- a text
            // file, say, whose bytes happen to form one plausible Type Word --
            // exited 0 with a header-only CSV, indistinguishable from success.
            Some((trunc_offset, record_bytes, available)) => {
                log_warn!(
                    "first record after header detection is truncated \
                     at 0x{:X}: declared {} bytes, only {} available -- \
                     no records decoded",
                    trunc_offset,
                    record_bytes,
                    available
                );
                (
                    false,
                    Some(MieError::NoValidRecords {
                        path: self.path.to_path_buf(),
                        scan_bytes: file_len.min(MAX_SCAN_BYTES) as u64,
                    }),
                )
            }
            None => {
                let scan_bytes = file_len.min(MAX_SCAN_BYTES) as u64;
                log_error!(
                    "no valid records found in first {} bytes of {}",
                    scan_bytes,
                    crate::text::show(&self.path)
                );
                (
                    false,
                    Some(MieError::NoValidRecords {
                        path: self.path.to_path_buf(),
                        scan_bytes,
                    }),
                )
            }
        }
    }

    pub fn iter(&self) -> RecordIter<'_> {
        self.start_iter()
    }

    /// An iterator that does not borrow this reader.
    ///
    /// Yields exactly what [`iter`](Self::iter) yields. The difference is
    /// ownership: the iterator shares the file handle, the sync-loss counter
    /// and the path with the reader through reference counts, so it may
    /// outlive the reader -- the file is closed when the last of the two
    /// is dropped. That is what an embedder needs when the iterator's lifetime
    /// is not a Rust scope: the Python binding stores one inside a Python
    /// object.
    ///
    /// [`sync_losses`](Self::sync_losses) and
    /// [`empty_recording`](Self::empty_recording) report on the most recently
    /// started iteration, whichever of the two methods started it.
    #[must_use]
    pub fn iter_detached(&self) -> RecordIter<'static> {
        self.start_iter()
    }

    fn start_iter<'a>(&self) -> RecordIter<'a> {
        // Reset the per-call counter so successive iter() calls on the
        // same reader handle don't accumulate stale counts.
        self.sync_losses.store(0, Ordering::Relaxed);
        self.empty_recording.store(false, Ordering::Relaxed);

        // `format_hint` is the Option-typed value threaded through
        // `find_first_record` and `diagnose_header_scan_failure`: None
        // tells those helpers to scan format-agnostically; Some pins the
        // expected layout.
        let format_hint = if self.input_time_format == TimestampFormat::Auto {
            None
        } else {
            Some(self.input_time_format)
        };

        let (mut window, mut file_len, reused_stream) = match &self.input {
            Input::File(file) => (
                Window::new(Arc::clone(file), DEFAULT_CHUNK),
                usize::try_from(self.file_size).unwrap_or(usize::MAX),
                false,
            ),
            // The length is learnt when the stream ends. A second iteration
            // finds the stream taken and reads nothing.
            Input::Stream(slot) => {
                let taken = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
                let reused = taken.is_none();
                let stream = taken.unwrap_or_else(|| Box::new(std::io::empty()));
                (Window::stream(stream, DEFAULT_CHUNK), usize::MAX, reused)
            }
        };
        let open_error = if reused_stream {
            Some(std::io::Error::other(
                "standard input can be read only once",
            ))
        } else {
            window.ensure(0, STREAM_REACH, &mut file_len).err()
        }
        .map(|source| MieError::FileIo {
            path: self.path.to_path_buf(),
            source,
        });
        // The window starts at 0 and reaches STREAM_REACH or EOF, so the
        // start-up helpers see what they would see in the whole file.
        let data: &[u8] = window.bytes();
        let win_len = data.len();

        let start_offset = find_first_record(
            data,
            win_len,
            format_hint,
            MAX_SCAN_BYTES,
            self.lookahead_records,
        );

        // Tracks whether the iterator should terminate immediately with no
        // records and no error (empty recording / L2-RDR-004 lenient case).
        let mut early_done = false;
        // The format used for the whole decode. Defaults per
        // `default_resolved_format`; rewritten by the L2-DEC-015 probe when a
        // real start offset is found under input_time_format=Auto.
        let mut resolved_format = self.default_resolved_format();

        let pending_error = match start_offset {
            Some(hit) => {
                if hit.offset == 0 {
                    log_debug!("first record at offset 0 (no header)");
                } else {
                    log_info!(
                        "file header detected: {} bytes before first record at 0x{:X}",
                        hit.offset,
                        hit.offset
                    );
                }
                let (fmt, err) = self.resolve_format_for_hit(data, hit);
                resolved_format = fmt;
                err
            }
            // The start-up read failed: what arrived before the failure is not
            // the recording, so it is neither diagnosed nor taken for an empty
            // one (which would end the iteration cleanly and drop the error).
            None if open_error.is_some() => None,
            None => {
                let (early, err) = self.diagnose_no_records(data, win_len, format_hint);
                early_done = early;
                err
            }
        };

        let pending_error = open_error.or(pending_error);

        log_info!("beginning decode of {}", crate::text::show(&self.path));

        RecordIter {
            src: window,
            _reader: PhantomData,
            file_len,
            offset: start_offset.map_or(file_len, |h| h.offset),
            done: early_done,
            pending_error,
            pending_unrecoverable: None,
            strict: self.strict,
            resolved_format,
            lookahead_records: self.lookahead_records,
            prev_error_timestamp: None,
            delta_tracker: DeltaTracker::new(self.standard_tick_rate_hz),
            warned_irig_day: false,
            msg_count: 0,
            sync_losses: 0,
            sync_losses_atomic: Arc::clone(&self.sync_losses),
            path_for_log: Arc::clone(&self.path),
            mux: self.mux.clone(),
            calendar_year: self.calendar_year,
            last_irig_day: None,
            warned_day_rollover: false,
        }
    }
}

impl<'a> IntoIterator for &'a MieFileReader {
    type Item = MieResult<MieMessage>;
    type IntoIter = RecordIter<'a>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

pub struct RecordIter<'a> {
    /// The bytes, through this iterator's own window on the file. Offsets in
    /// this struct (`offset`, `file_len`) are file-absolute; reads go through
    /// [`Self::win`] at [`Self::rel`].
    src: Window,
    /// Keeps `RecordIter<'a>`'s lifetime parameter, which is public API. The
    /// iterator no longer borrows its reader -- it shares the file handle, the
    /// sync-loss counter and the path through `Arc`s -- so `'a` constrains
    /// nothing; [`MieFileReader::iter_detached`] returns `RecordIter<'static>`.
    _reader: PhantomData<&'a MieFileReader>,
    file_len: usize,
    offset: usize,
    done: bool,
    /// If set, the very next call to `next()` returns `Some(Err(_))` and
    /// then transitions to `done = true`. Used to surface conditions
    /// detected at iterator construction (e.g. no valid records in the
    /// scan window) without silently yielding an empty stream.
    pending_error: Option<MieError>,
    /// Set when lenient-mode sync recovery exhausts mid-file. The next
    /// `next()` call yields this terminal Err once, then transitions to
    /// done = true. Distinct from `pending_error` so the message-decoding
    /// loop can populate it without entangling with construction-time
    /// errors. Per L1-EXIT-004 the CLI catches this variant to decide
    /// between exit 3 (default) and a `.partial` commit + exit 0
    /// (when `--allow-partial` is set).
    pending_unrecoverable: Option<MieError>,
    strict: bool,
    /// L2-DEC-011 / L2-DEC-015: format is resolved eagerly in
    /// `iter()` (via `probe_timestamp_format`) before the iterator is
    /// constructed, so by the time `next()` runs the format is final
    /// and stays fixed for the rest of the decode.
    resolved_format: TimestampFormat,
    /// L2-SYN-026 look-ahead depth threaded from the reader. Used by
    /// the per-record `validate_record` call inside `next()` and by
    /// the `recover_sync` call on sync-loss recovery.
    lookahead_records: usize,
    /// The timestamp of the record just decoded, when that record was an
    /// errored one (L2-ERR-005); `None` otherwise. One value carries both
    /// facts a following `SPURIOUS_DATA` record needs: whether it is a
    /// continuation (`0x2000`), and the time it takes on — its parent's.
    prev_error_timestamp: Option<Timestamp>,
    /// Per-RT/MSG `DELTA` state (L2-RDR-009/010/017/018/019).
    ///
    /// Owned by `crate::delta`, which is also what `merge` uses for
    /// `--delta-scope global`. Before that extraction the two paths kept
    /// separate trackers keyed differently — a `u32` here and a `String`
    /// there — with nothing asserting the two agreed on what "the same
    /// RT/MSG" meant.
    delta_tracker: DeltaTracker,
    /// Whether the one-time IRIG day-of-year discrepancy advisory has been
    /// emitted for this decode (PRA-9). Fires once on the first
    /// calendar-locked (non-freerun) IRIG record.
    warned_irig_day: bool,
    msg_count: u64,
    /// Per-iteration sync-loss counter, kept locally to avoid an
    /// atomic load on every record. Mirrored to `sync_losses_atomic`
    /// so the reader-level getter can surface it post-iteration.
    sync_losses: u64,
    /// Shared with `MieFileReader::sync_losses` so the CLI can query
    /// the cumulative count after iteration ends.
    sync_losses_atomic: Arc<AtomicU64>,
    path_for_log: Arc<Path>,
    /// L2-WRT-020 per-file MUX value, cloned (refcount bump) onto each message.
    mux: Option<Arc<String>>,
    /// L2-WRT-026 clause 4 / L2-LOG-002: the calendar year in force, or `None`
    /// under `doy`. Threaded from the reader; see `ReaderOptions::calendar_year`.
    calendar_year: Option<u16>,
    /// Highest day-of-year seen so far from a calendar-locked record, for the
    /// L2-WRT-026 clause 4 rollover watch. `None` until the first such record.
    last_irig_day: Option<u16>,
    /// Whether the clause 4 rollover WARN has already fired for this input.
    /// One per decode, like every other observational warning here.
    warned_day_rollover: bool,
}

fn log_validation_context(data: &[u8], rel: usize, base: usize) {
    if !crate::log::enabled(crate::log::Level::Debug) {
        return;
    }
    let offset = base + rel;
    let start = rel.saturating_sub(16);
    let end = data.len().min(start.saturating_add(32));
    let hex = data[start..end]
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(" ");
    log_debug!(
        "validation context at 0x{:X} (bytes 0x{:X}..0x{:X}, max 32): {}",
        offset,
        start,
        end,
        hex
    );
}

/// Outcome of decoding one record in the loop body (`decode_one`), so the loop
/// body's `continue` / `return Some(item)` / `return None` can be expressed from
/// helper methods that cannot themselves drive the caller's loop.
enum Step {
    /// Advance/recover already happened — loop again.
    Continue,
    /// Emit this item.
    Yield(MieResult<MieMessage>),
    /// End of stream (`next` returns `None`). The `done` flag and any
    /// `log_complete` are set by whichever branch produced the stop, matching
    /// the pre-refactor paths (some stops set `done`, the OOB timestamp read
    /// historically did not).
    Stop,
}

impl Iterator for RecordIter<'_> {
    type Item = MieResult<MieMessage>;

    #[allow(
        clippy::needless_continue,
        reason = "the three arms map 1:1 onto the three `Step` variants; `Step::Continue => continue` names the control flow the variant is named for"
    )]
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        // Surface a pending construction-time error exactly once, then
        // transition to Done. This makes "no valid records" a real Err
        // item rather than a silent empty stream.
        if let Some(err) = self.pending_error.take() {
            self.done = true;
            return Some(Err(err));
        }
        // Surface a deferred mid-iteration unrecoverable-sync-loss
        // error exactly once. Lenient mode populates this when
        // `recover_sync` exhausts; emitting it as a terminal Err item
        // (instead of silently returning None) lets the CLI distinguish
        // exit 3 from a clean completion and lets `--allow-partial`
        // commit the partial output.
        if let Some(err) = self.pending_unrecoverable.take() {
            self.done = true;
            return Some(Err(err));
        }

        loop {
            match self.decode_one() {
                Step::Continue => continue,
                Step::Yield(item) => return Some(item),
                // `done` and any `log_complete` were set by the producing branch.
                Step::Stop => return None,
            }
        }
    }
}

impl RecordIter<'_> {
    /// Decode one record at the current offset, returning how the loop should
    /// proceed. All the original loop-body paths are preserved exactly; only the
    /// control flow is expressed via [`Step`] so the work can live in helpers.
    fn decode_one(&mut self) -> Step {
        if let Err(source) = self
            .src
            .ensure(self.offset, STREAM_RECORD_NEED, &mut self.file_len)
        {
            self.done = true;
            return Step::Yield(Err(MieError::FileIo {
                path: self.path_for_log.to_path_buf(),
                source,
            }));
        }
        // Need at least a Type Word + minimum-format payload. A tail of 2-7
        // bytes still holds a readable Type Word, and unless it is the null
        // terminator it is a record cut short. Strict mode falls through so the
        // validator reports it (L2-RDR-003): no valid record fits in fewer than
        // 8 bytes, so validation fails before a byte past the Type Word is
        // read. Lenient mode stops cleanly (L2-RDR-002) and says what it
        // dropped, as it does for every other byte it discards.
        let remaining = self.file_len.saturating_sub(self.offset);
        if remaining < MIN_RECORD_BYTES_STANDARD {
            let tail = if remaining >= 2 {
                read_u16(self.win(), self.rel()).filter(|&raw| !is_terminator_type_word(raw))
            } else {
                None
            };
            if !(self.strict && tail.is_some()) {
                if let Some(raw) = tail {
                    self.warn_truncated_tail(raw);
                } else if remaining >= 2 {
                    // The tail opens on the terminator: anything after it was
                    // not decoded (L2-RDR-022), however few bytes it is.
                    self.warn_data_after_terminator(self.offset);
                }
                self.done = true;
                self.log_complete();
                return Step::Stop;
            }
        }
        let Some(type_raw) = read_u16(self.win(), self.rel()) else {
            self.done = true;
            return Step::Stop;
        };
        // L2-RDR-021: a null Type Word (0x0000) at a record boundary is the
        // end-of-records terminator — a normal end of stream, not a sync loss.
        if is_terminator_type_word(type_raw) {
            log_debug!(
                "end-of-records terminator at 0x{:X}; decode complete",
                self.offset
            );
            self.done = true;
            self.warn_data_after_terminator(self.offset);
            self.log_complete();
            return Step::Stop;
        }
        let tw = decode_type_word(type_raw);
        let resolved = self.resolved_format;
        let ts_words = timestamp_word_count(resolved);
        let record_bytes = usize::from(tw.word_count()) * 2;

        // Validate via the shared sync path (same heuristics as header-skip and
        // recovery), so corrupt-but-plausible records don't slip through.
        //
        // Depth 1 — no look-ahead — is deliberate here, and is the one place it
        // differs from `find_first_record` / `recover_sync`, which keep the
        // configured `lookahead_records` (L2-SYN-026). Those two answer "is this
        // the start of a record stream?", where a wrong answer costs nothing but
        // a resumption point. This call site walks a chain that is *already*
        // locked on, and rejecting here discards the record.
        //
        // With look-ahead, a well-formed record sitting immediately before a
        // corrupt region was dropped because its *successor* failed — one valid
        // record lost per corruption site at the default depth of 2, and N-1 at
        // depth N. A record that passes checks 1-5 is complete and in-bounds;
        // whether the *next* boundary is corrupt is the next iteration's
        // problem, and sync recovery already handles it (L2-SYN-005).
        if let Err(failure) =
            validate_record_detailed(self.win(), self.rel(), self.win().len(), Some(resolved), 1)
        {
            return self.handle_sync_loss(failure, type_raw, tw, record_bytes);
        }

        // Timestamp. An OOB read here historically returned None without setting
        // `done`; preserve that (Stop with no `done`).
        let Some(timestamp) = self.decode_timestamp_at(resolved) else {
            return Step::Stop;
        };
        // Window-relative, like every byte position below: used only to read.
        let cmd_byte_offset = self.rel() + 2 + usize::from(ts_words) * 2;

        // SPURIOUS_DATA: no Command Word.
        if tw.message_type() == MessageType::SpuriousData as u8 {
            let msg = self.spurious_message(tw, timestamp, ts_words, cmd_byte_offset, record_bytes);
            return Step::Yield(Ok(msg));
        }

        let Some(cmd_raw) = read_u16(self.win(), cmd_byte_offset) else {
            self.done = true;
            return Step::Stop;
        };
        let cmd = decode_command_word(cmd_raw);

        // Errored record (Type Word bit 14 set).
        if tw.error() {
            // The Error Word is the record's last word, so it needs a slot of
            // its own after the Command Word (L2-ERR-002). Sync validation
            // admits a record that ends AT the Command Word, and reading "the
            // last word" of that one reads the Command Word as the error code.
            // Checked before `delta_for`, which would otherwise advance the
            // DELTA state for a record that is then skipped.
            let min_words = 1 + ts_words + 1 + 1;
            if tw.word_count() < min_words {
                let detail = format!(
                    "errored record has no Error Word: word count {} ends at the \
                     Command Word (needs at least {min_words})",
                    tw.word_count()
                );
                if self.strict {
                    self.done = true;
                    return Step::Yield(Err(MieError::PayloadError {
                        offset: self.offset as u64,
                        detail,
                    }));
                }
                log_warn!("{} at 0x{:X}; skipping record", detail, self.offset);
                self.offset += record_bytes;
                self.prev_error_timestamp = None;
                return Step::Continue;
            }
            let delta = self.delta_for(cmd, &timestamp);
            let msg =
                self.decode_error_record(tw, timestamp, cmd, cmd_byte_offset, ts_words, delta);
            // A failure here (strict-mode `UnknownErrorCode`, or an out-of-bounds
            // Error Word) is terminal, exactly like every other error this
            // iterator yields — `handle_sync_loss` and `decode_normal_record`
            // both set `done` before surfacing an `Err`. Without this the
            // iterator stayed live after yielding the error and kept decoding,
            // so a library caller iterating `RecordIter` directly saw a
            // non-terminal failure where the Python reader's generator is
            // already dead (its raise ends iteration). The CLI masked the
            // difference because the writer returns on the first `Err`.
            if msg.is_err() {
                self.done = true;
                self.log_complete();
                return Step::Yield(msg);
            }
            self.advance_after_yield(record_bytes);
            self.prev_error_timestamp = Some(timestamp);
            return Step::Yield(msg);
        }

        self.decode_normal_record(tw, cmd, timestamp, ts_words, cmd_byte_offset, record_bytes)
    }

    /// Validation failed at the current offset: strict mode surfaces a terminal
    /// record error; lenient mode scans forward (`recover_sync`) and either
    /// continues from the recovered offset, stops cleanly on truncation, or
    /// surfaces a terminal `UnrecoverableSyncLoss` (L1-EXIT-004).
    fn handle_sync_loss(
        &mut self,
        failure: ValidationFailure,
        type_raw: u16,
        tw: TypeWord,
        record_bytes: usize,
    ) -> Step {
        log_validation_context(self.win(), self.rel(), self.src.base());
        if self.strict {
            self.count_sync_loss();
            let err = match failure {
                ValidationFailure::UnknownMessageType => MieError::UnknownTypeWord {
                    offset: self.offset as u64,
                    raw_type_word: type_raw,
                    message_type: tw.message_type(),
                },
                ValidationFailure::InvalidWordCount => MieError::InvalidTypeWord {
                    offset: self.offset as u64,
                    raw_type_word: type_raw,
                    word_count: tw.word_count(),
                },
                ValidationFailure::RecordTruncated => MieError::RecordTruncated {
                    offset: self.offset as u64,
                    record_bytes: record_bytes as u64,
                    available_bytes: self.file_len.saturating_sub(self.offset) as u64,
                },
                other => MieError::PayloadError {
                    offset: self.offset as u64,
                    detail: format!("{other} (raw_type=0x{type_raw:04X})"),
                },
            };
            self.done = true;
            return Step::Yield(Err(err));
        }

        // Lenient: scan first, narrate after. A plausible Type Word whose record
        // runs past EOF is either the recording's truncated final record or
        // corruption with whole records still behind it, and only the scan can
        // tell which. Narrating before the scan called every truncated tail a
        // sync loss -- "sync lost", "1 sync recoveries", partial-recovered --
        // for a file in which nothing was lost or recovered.
        if let Err(source) = self
            .src
            .ensure(self.offset, STREAM_REACH, &mut self.file_len)
        {
            self.done = true;
            return Step::Yield(Err(MieError::FileIo {
                path: self.path_for_log.to_path_buf(),
                source,
            }));
        }
        let base = self.src.base();
        let scan = recover_sync(
            self.win(),
            self.rel(),
            self.win().len(),
            Some(self.resolved_format),
            MAX_SCAN_BYTES,
            self.lookahead_records,
        )
        .map(|hit| ScanHit {
            offset: hit.offset + base,
            skipped: hit.skipped,
        });
        if scan.is_none() && matches!(failure, ValidationFailure::RecordTruncated) {
            // Nothing decodable follows and the record runs past EOF: the file
            // ends inside it. A truncated final record (L2-RDR-002), reported
            // exactly as a tail too short to hold a record is.
            self.warn_truncated_tail(type_raw);
            self.done = true;
            self.log_complete();
            return Step::Stop;
        }

        self.count_sync_loss();
        log_warn!(
            "sync lost at 0x{:X} (type=0x{:02X} wc={}); scanning forward",
            self.offset,
            tw.message_type(),
            tw.word_count()
        );
        match scan {
            Some(hit) => {
                log_info!(
                    "sync recovered at 0x{:X} (skipped {} bytes from 0x{:X})",
                    hit.offset,
                    hit.skipped,
                    self.offset
                );
                self.offset = hit.offset;
                self.prev_error_timestamp = None;
                Step::Continue
            }
            None => {
                // Distinguish truncation (ran out of file before the scan window
                // exhausted) from genuine mid-file corruption.
                let bytes_remaining = self.file_len.saturating_sub(self.offset);
                if bytes_remaining < MAX_SCAN_BYTES {
                    log_info!(
                        "lenient mode: scan exhausted at EOF \
                         (offset 0x{:X}, {} bytes remain < {} \
                         scan window); treating as truncation",
                        self.offset,
                        bytes_remaining,
                        MAX_SCAN_BYTES
                    );
                    self.done = true;
                    self.log_complete();
                    return Step::Stop;
                }
                log_error!(
                    "unrecoverable sync loss at 0x{:X} after {} messages",
                    self.offset,
                    self.msg_count
                );
                // Surface UnrecoverableSyncLoss as a terminal Err (pre-refactor
                // this routed through `pending_unrecoverable` + a self.next()
                // recursion; the net effect — log_complete, done, one Err item —
                // is identical).
                self.log_complete();
                self.done = true;
                Step::Yield(Err(MieError::UnrecoverableSyncLoss {
                    offset: self.offset as u64,
                    sync_losses: self.sync_losses,
                }))
            }
        }
    }

    /// Decode the record's timestamp at the current offset (IRIG or Standard).
    /// Returns `None` on an out-of-bounds read (the caller stops), mirroring the
    /// pre-refactor `?` behavior. Emits the freerun / one-time IRIG day-of-year
    /// advisories as a side effect.
    fn decode_timestamp_at(&mut self, resolved: TimestampFormat) -> Option<Timestamp> {
        match resolved {
            TimestampFormat::Standard => {
                let upper = read_u16(self.win(), self.rel() + 2)?;
                let lower = read_u16(self.win(), self.rel() + 4)?;
                Some(Timestamp::Standard(decode_standard_timestamp(upper, lower)))
            }
            // Irig — and Auto, which is resolved to a concrete format eagerly in
            // `iter()` (`resolve_format_for_hit` / `default_resolved_format` map
            // Auto → Irig). A stray Auto here is therefore decoded as Irig, the
            // same fallback, keeping the reader total instead of panicking
            // (L1-ROB-001) — the earlier `unreachable!()` nicked the no-panic
            // invariant even though it was provably unreachable.
            TimestampFormat::Irig | TimestampFormat::Auto => {
                let upper = read_u16(self.win(), self.rel() + 2)?;
                let middle = read_u16(self.win(), self.rel() + 4)?;
                let lower = read_u16(self.win(), self.rel() + 6)?;
                let irig = decode_irig_timestamp(upper, middle, lower);
                // L2-WRT-026 clause 4: under a calendar rendering, a backward
                // day step means the recording crosses New Year while the whole
                // decode uses one configured year, so every row after the wrap
                // is dated a year early. WARN once and carry on -- the decoder
                // deliberately does NOT auto-increment, because sync-loss
                // corruption produces this same signal, and advancing the year
                // on corrupt data would be a worse error than the one it fixed.
                if let Some(year) = self.calendar_year
                    && !irig.freerun
                {
                    if let Some(previous) = self.last_irig_day
                        && irig.day < previous
                        && !self.warned_day_rollover
                    {
                        self.warned_day_rollover = true;
                        log_warn!(
                            "day-of-year stepped back from {} to {} at 0x{:X}: this recording \
                             appears to cross a year boundary, but every row is dated {}. \
                             Rows after the wrap are a year early. Split the recording at the \
                             boundary and decode each part with its own --year",
                            previous,
                            irig.day,
                            self.offset,
                            year
                        );
                    }
                    self.last_irig_day = Some(irig.day);
                }

                if irig.freerun {
                    log_warn!("freerun timestamp at 0x{:X}", self.offset);
                } else if !self.warned_irig_day && crate::log::irig_day_advisory() {
                    // PRA-9: one-time IRIG day-of-year discrepancy advisory.
                    //
                    // INFO, not WARN (L2-LOG-001). It is a standing disclaimer
                    // about a firmware limitation, not an observation about this
                    // recording -- nothing here compares the decoded day against
                    // anything, so it fires on every calendar-locked IRIG file
                    // from every card. At WARN it sat in the default output of
                    // every run and crowded out the WARNs that ARE observations
                    // (sync recovery, non-monotonic DELTA, a hit sort cap).
                    self.warned_irig_day = true;
                    // L2-LOG-002: the same disclaimer, at a level that follows
                    // what the operator asked for. Under `doy` a skewed day is
                    // one field a human reads as "day 192" and can re-examine.
                    // Under a calendar rendering it is resolved into
                    // 2026-07-11 -- something that looks like a fact, gets
                    // pasted into reports, and is correlated against systems
                    // with no way to know it is suspect. Choosing a calendar
                    // rendering IS the operator saying this field is
                    // load-bearing, which is when a standing caveat about it
                    // earns the default level's attention.
                    if self.calendar_year.is_some() {
                        log_warn!(
                            "IRIG day-of-year is being resolved into calendar dates, and that \
                             field has a known firmware-dependent discrepancy on some DDC cards \
                             (hour/minute/second/microsecond are unaffected). Verify your card \
                             model against vendor CSV before relying on these dates -- see \
                             docs/VENDOR-CSV-DIFFS.md section 5"
                        );
                    } else {
                        log_info!(
                            "IRIG day-of-year decoded for this recording; the day-of-year field \
                             has a known firmware-dependent discrepancy on some DDC cards \
                             (hour/minute/second/microsecond are unaffected) -- see \
                             docs/VENDOR-CSV-DIFFS.md section 5"
                        );
                    }
                }
                Some(Timestamp::Irig(irig))
            }
        }
    }

    /// Build the `SPURIOUS_DATA` message (no Command/Status), advance past it, and
    /// clear the prev-was-error flag. The `0x2000`/`0x2001` continuation code is
    /// chosen from whether the immediately preceding decoded record errored.
    fn spurious_message(
        &mut self,
        tw: TypeWord,
        timestamp: Timestamp,
        ts_words: u16,
        cmd_byte_offset: usize,
        record_bytes: usize,
    ) -> MieMessage {
        let raw_word_count = i32::from(tw.word_count()) - 1 - i32::from(ts_words);
        let mut data_words = DataWords::new();
        if raw_word_count > 0 {
            // Guarded by `raw_word_count > 0` above.
            let n = usize::try_from(raw_word_count).unwrap_or(0);
            let n_capped = n.min(crate::models::MAX_DATA_WORDS);
            // Bound the read to the current record (defense-in-depth).
            let record_end = self.rel() + record_bytes;
            let record_data = &self.win()[..record_end];
            if let Some(bytes) = record_data.get(cmd_byte_offset..cmd_byte_offset + n_capped * 2) {
                data_words = DataWords::from_le_bytes(bytes);
            }
        }

        // A continuation takes its errored parent's timestamp, not the one the
        // card stamped on it (L2-ERR-005). The leftover words belong to the
        // parent's transaction, and sharing its time is what keeps the two rows
        // adjacent through every later stage: the canonical-order stage only
        // pins within one timestamp, and a merge interleaves by timestamp, so a
        // later stamp let another record -- from this run's tie, or from another
        // recorder -- land between them. The card's own value stays visible in
        // `dump`, which reports the bytes on disk.
        let (error_code, timestamp) = match self.prev_error_timestamp {
            Some(parent) => (ERROR_SPURIOUS_CONTINUATION, parent),
            None => (ERROR_SPURIOUS_STANDALONE, timestamp),
        };
        log_debug!(
            "SPURIOUS_DATA at 0x{:X}: {} raw words, {}",
            self.offset,
            raw_word_count.max(0),
            if error_code == ERROR_SPURIOUS_CONTINUATION {
                "continuation"
            } else {
                "standalone"
            }
        );

        let msg = MieMessage {
            timestamp,
            type_word: tw,
            message_format: MessageFormat::SpuriousData,
            command_word: None,
            command_word_2: None,
            optional_words: OptionalWords::new(None, None, Some(error_code)),
            data_words,
            delta: DeltaSeconds::NONE,
            file_offset: self.offset as u64,
            mux: self.mux.clone(),
        };
        self.advance_after_yield(record_bytes);
        self.prev_error_timestamp = None;
        msg
    }

    /// Classify, apply the L2-SYN structural invariants, extract the payload, and
    /// emit a normal record — or, on a lenient-mode invariant failure / classify
    /// error, skip it (`Continue`); strict mode surfaces a terminal `PayloadError`.
    fn decode_normal_record(
        &mut self,
        tw: TypeWord,
        cmd: CommandWord,
        timestamp: Timestamp,
        ts_words: u16,
        cmd_byte_offset: usize,
        record_bytes: usize,
    ) -> Step {
        let Ok(msg_fmt) =
            classify_message_format(tw.message_type(), &cmd, tw.word_count(), ts_words)
        else {
            log_warn!(
                "cannot classify record at 0x{:X} (type=0x{:02X}); skipping",
                self.offset,
                tw.message_type()
            );
            self.offset += record_bytes;
            self.prev_error_timestamp = None;
            return Step::Continue;
        };

        log_debug!(
            "record at 0x{:X}: type=0x{:02X} fmt={:?} RT{} SA{}",
            self.offset,
            tw.message_type(),
            msg_fmt,
            cmd.rt,
            cmd.subaddress
        );

        // L2-SYN-020..025 pre-extract invariants.
        if let Err(v) = crate::decode::validate_structural_invariants(&tw, &cmd, msg_fmt, ts_words)
        {
            if self.strict {
                self.done = true;
                return Step::Yield(Err(crate::error::MieError::PayloadError {
                    offset: self.offset as u64,
                    detail: format!("L2-SYN structural invariant violation: {}", v.detail),
                }));
            }
            log_warn!(
                "L2-SYN structural invariant violation at 0x{:X}: {}; skipping record",
                self.offset,
                v.detail
            );
            self.offset += record_bytes;
            self.prev_error_timestamp = None;
            return Step::Continue;
        }

        // Bound payload reads to this record's byte range so an over-claiming
        // Command Word cannot read into the next record.
        let record_end = self.rel() + record_bytes;
        let record_data = &self.win()[..record_end];
        let payload_offset = cmd_byte_offset + 2;
        let (cmd2, status, status2, data_words) =
            extract_payload(record_data, payload_offset, msg_fmt, cmd);

        // L2-SYN-023 / L2-SYN-027 post-extract invariants.
        if let Err(v) =
            crate::decode::validate_post_extract_invariants(msg_fmt, &cmd, cmd2.as_ref())
        {
            if self.strict {
                self.done = true;
                return Step::Yield(Err(crate::error::MieError::PayloadError {
                    offset: self.offset as u64,
                    detail: format!("L2-SYN structural invariant violation: {}", v.detail),
                }));
            }
            log_warn!(
                "L2-SYN structural invariant violation at 0x{:X}: {}; skipping record",
                self.offset,
                v.detail
            );
            self.offset += record_bytes;
            self.prev_error_timestamp = None;
            return Step::Continue;
        }

        // L2-SYN-024 / L2-SYN-025 anomaly observations (WARN, still emitted).
        for v in crate::decode::detect_record_anomalies(&tw, &cmd, status) {
            log_warn!("L2-SYN anomaly at 0x{:X}: {}", self.offset, v.detail);
        }

        let delta = self.delta_for(cmd, &timestamp);

        let msg = MieMessage {
            timestamp,
            type_word: tw,
            message_format: msg_fmt,
            command_word: Some(cmd),
            command_word_2: cmd2,
            optional_words: OptionalWords::new(status, status2, None),
            data_words,
            delta: delta.into(),
            file_offset: self.offset as u64,
            mux: self.mux.clone(),
        };
        self.advance_after_yield(record_bytes);
        self.prev_error_timestamp = None;

        if self.msg_count > 0 && self.msg_count.is_multiple_of(100_000) {
            log_info!(
                "decoded {} messages (0x{:X} / 0x{:X})",
                self.msg_count,
                self.offset,
                self.file_len
            );
        }

        Step::Yield(Ok(msg))
    }

    /// The bytes reads go through: this iterator's window on the file.
    fn win(&self) -> &[u8] {
        self.src.bytes()
    }

    /// The current offset, as a position in [`Self::win`].
    fn rel(&self) -> usize {
        self.offset - self.src.base()
    }

    /// Record one sync loss, in this reader's count and the shared counter.
    fn count_sync_loss(&mut self) {
        self.sync_losses += 1;
        self.sync_losses_atomic.fetch_add(1, Ordering::Relaxed);
    }

    /// The lenient-mode WARN for a recording that ends inside a record
    /// (L2-RDR-002): the bytes from the current offset to EOF are dropped. One
    /// wording for every length of tail, whether it was too short to hold a
    /// record or a whole Type Word whose record runs past EOF.
    fn warn_truncated_tail(&self, type_raw: u16) {
        log_warn!(
            "{} trailing byte(s) at 0x{:X} do not hold a complete record \
             (Type Word 0x{:04X}); stopping",
            self.file_len.saturating_sub(self.offset),
            self.offset,
            type_raw
        );
    }

    fn advance_after_yield(&mut self, record_bytes: usize) {
        self.offset += record_bytes;
        self.msg_count += 1;
    }

    /// L2-RDR-022: report data the end-of-records terminator at `terminator`
    /// leaves undecoded -- most often a second recording appended to the first
    /// (`cat a.mie b.mie | aero1553 decode -`), which was dropped silently.
    ///
    /// Zero bytes are padding a recorder may write, not data, so only a
    /// non-zero byte counts, and the scan stops at the first. It also stops
    /// [`AFTER_TERMINATOR_SCAN`] past the terminator: a file padded with
    /// gigabytes of zeros must not cost a full read. The report is the same for
    /// a file and a stream (L2-CLI-023), so it names offsets, not a byte count
    /// a stream would have to be read to the end to know.
    fn warn_data_after_terminator(&mut self, terminator: usize) {
        let start = terminator + 2;
        let limit = start.saturating_add(AFTER_TERMINATOR_SCAN);
        let mut pos = start;
        let mut found = None;
        while pos < limit && pos < self.file_len {
            if self.src.ensure(pos, 1, &mut self.file_len).is_err() {
                return; // A read error here changes nothing already decoded.
            }
            let Some(bytes) = self.src.bytes().get(pos - self.src.base()..) else {
                return;
            };
            if bytes.is_empty() {
                break;
            }
            let bytes = &bytes[..bytes.len().min(limit - pos)];
            if let Some(i) = bytes.iter().position(|&b| b != 0) {
                found = Some(pos + i);
                break;
            }
            pos += bytes.len();
        }
        let Some(at) = found else {
            return;
        };
        log_warn!(
            "{}: data after the end-of-records terminator at 0x{:X} was not decoded \
             (first non-zero byte at 0x{:X}). A recording ends at its terminator, so \
             recordings joined end to end decode as the first one only: to combine \
             recordings, pass them as separate inputs",
            crate::text::show(&self.path_for_log),
            terminator,
            at
        );
    }

    fn log_complete(&self) {
        log_info!(
            "decode complete: {} messages, {} sync recoveries, format={:?}, file={}",
            self.msg_count,
            self.sync_losses,
            self.resolved_format,
            crate::text::show(&self.path_for_log)
        );
    }

    fn decode_error_record(
        &self,
        tw: TypeWord,
        timestamp: Timestamp,
        cmd: CommandWord,
        cmd_byte_offset: usize,
        ts_words: u16,
        delta: Option<f64>,
    ) -> MieResult<MieMessage> {
        let error_word_offset = self.rel() + (usize::from(tw.word_count()) - 1) * 2;
        let Some(error_code) = read_u16(self.win(), error_word_offset) else {
            return Err(MieError::PayloadError {
                offset: self.offset as u64,
                detail: "error word out of bounds".into(),
            });
        };

        if !is_known_ddc_error_code(error_code) {
            if self.strict {
                return Err(MieError::UnknownErrorCode {
                    offset: self.offset as u64,
                    error_code,
                });
            }
            log_warn!(
                "unknown DDC error code 0x{:04X} at 0x{:X}",
                error_code,
                self.offset
            );
        }

        // Payload words = total - Type(1) - TS - Cmd(1) - ErrorWord(1)
        let payload_words = i32::from(tw.word_count()) - 1 - i32::from(ts_words) - 1 - 1;
        let mut data_words = DataWords::new();
        if payload_words > 0 {
            // Guarded by `payload_words > 0` above; try_from makes that
            // guarantee syntactic rather than positional.
            let n = usize::try_from(payload_words).unwrap_or(0);
            let n_capped = n.min(crate::models::MAX_DATA_WORDS);
            // Bound to the current record's bytes. payload_words is
            // already derived from tw.word_count, so this is structurally
            // safe; bounding makes it explicit.
            let record_end = self.rel() + usize::from(tw.word_count()) * 2;
            let record_data = &self.win()[..record_end];
            let start = cmd_byte_offset + 2;
            if let Some(bytes) = record_data.get(start..start + n_capped * 2) {
                data_words = DataWords::from_le_bytes(bytes);
            }
        }

        let msg_fmt = classify_message_format(tw.message_type(), &cmd, tw.word_count(), ts_words)
            .unwrap_or(MessageFormat::Receive);

        log_info!(
            "error record at 0x{:X}: RT{} SA{} {:?}, code=0x{:04X} ({}), {} payload words",
            self.offset,
            cmd.rt,
            cmd.subaddress,
            cmd.direction,
            error_code,
            ddc_error_description_or_unknown(error_code),
            payload_words.max(0),
        );

        Ok(MieMessage {
            timestamp,
            type_word: tw,
            message_format: msg_fmt,
            command_word: Some(cmd),
            command_word_2: None,
            optional_words: OptionalWords::new(None, None, Some(error_code)),
            data_words,
            delta: delta.into(),
            file_offset: self.offset as u64,
            mux: self.mux.clone(),
        })
    }

    /// DELTA for this record, and the WARN that sometimes goes with it.
    ///
    /// The arithmetic and the per-key state belong to [`DeltaTracker`]; what is
    /// left here is narration, which is the reader's job and nobody else's. The
    /// tracker deliberately does not log: it cannot know that a backward step
    /// is worth a line in a single-file decode and merely noise in a merge that
    /// already reports unsorted inputs at file granularity (L2-MRG-006).
    fn delta_for(&mut self, cmd: CommandWord, timestamp: &Timestamp) -> Option<f64> {
        let outcome = self.delta_tracker.observe(Some(&cmd), timestamp);
        if let DeltaOutcome::Backward {
            prev_us,
            curr_us,
            first_for_key: true,
        } = outcome
        {
            log_warn!(
                "non-monotonic timestamp at 0x{:X} for RT/MSG key 0x{:08X}: \
                 prev_us={} curr_us={} (further out-of-order occurrences for \
                 this key suppressed)",
                self.offset,
                crate::delta::delta_key(
                    cmd.rt,
                    cmd.subaddress,
                    matches!(cmd.direction, crate::models::Direction::Transmit)
                ),
                prev_us,
                curr_us
            );
        }
        outcome.value()
    }
}

/// Per-format payload extraction. Returns the second command word (for
/// RT-to-RT formats), primary status, secondary status, and data words.
fn extract_payload(
    data: &[u8],
    p: usize,
    fmt: MessageFormat,
    cmd: CommandWord,
) -> (Option<CommandWord>, Option<u16>, Option<u16>, DataWords) {
    use MessageFormat::{
        ModeCodeBcastData, ModeCodeBcastNoData, ModeCodeNoData, ModeCodeRxData, ModeCodeTxData,
        Receive, ReceiveBroadcast, RtToRt, RtToRtBroadcast, SpuriousData, Transmit,
    };

    // All `n` words or none, as before: a payload running past the data is
    // empty, not partial.
    let read_n = |start: usize, n: usize| -> DataWords {
        let n_capped = n.min(crate::models::MAX_DATA_WORDS);
        data.get(start..start + n_capped * 2)
            .map_or_else(DataWords::new, DataWords::from_le_bytes)
    };

    match fmt {
        Receive => {
            let n = usize::from(cmd.data_word_count);
            let dw = read_n(p, n);
            let status = read_u16(data, p + n * 2);
            (None, status, None, dw)
        }
        Transmit => {
            let status = read_u16(data, p);
            let n = usize::from(cmd.data_word_count);
            let dw = read_n(p + 2, n);
            (None, status, None, dw)
        }
        RtToRt => {
            let cmd2_raw = read_u16(data, p).unwrap_or(0);
            let cmd2 = decode_command_word(cmd2_raw);
            let tx_status = read_u16(data, p + 2);
            let n = usize::from(cmd2.data_word_count);
            let dw = read_n(p + 4, n);
            let rx_status = read_u16(data, p + 4 + n * 2);
            (Some(cmd2), tx_status, rx_status, dw)
        }
        ReceiveBroadcast => {
            let n = usize::from(cmd.data_word_count);
            let dw = read_n(p, n);
            (None, None, None, dw)
        }
        RtToRtBroadcast => {
            let cmd2_raw = read_u16(data, p).unwrap_or(0);
            let cmd2 = decode_command_word(cmd2_raw);
            let tx_status = read_u16(data, p + 2);
            let n = usize::from(cmd2.data_word_count);
            let dw = read_n(p + 4, n);
            (Some(cmd2), tx_status, None, dw)
        }
        ModeCodeTxData => {
            let status = read_u16(data, p);
            let dw = match read_u16(data, p + 2) {
                Some(w) => DataWords::from_slice(&[w]),
                None => DataWords::new(),
            };
            (None, status, None, dw)
        }
        ModeCodeRxData => {
            let dw = match read_u16(data, p) {
                Some(w) => DataWords::from_slice(&[w]),
                None => DataWords::new(),
            };
            let status = read_u16(data, p + 2);
            (None, status, None, dw)
        }
        ModeCodeNoData => {
            let status = read_u16(data, p);
            (None, status, None, DataWords::new())
        }
        ModeCodeBcastNoData => (None, None, None, DataWords::new()),
        ModeCodeBcastData => {
            let dw = match read_u16(data, p) {
                Some(w) => DataWords::from_slice(&[w]),
                None => DataWords::new(),
            };
            (None, None, None, dw)
        }
        SpuriousData => (None, None, None, DataWords::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ERROR_MANCHESTER_PARITY;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Minimal temp-file helper. Removes itself on drop.
    struct TempFile(PathBuf);
    impl TempFile {
        fn write(bytes: &[u8]) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("aero1553-test-{pid}-{n}.bin"));
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(bytes).unwrap();
            f.flush().unwrap();
            Self(path)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    // The Python `tests/conftest.py` RECORD_RT15_SA11_RCV fixture, as a
    // ground-truth byte sequence we can write out and decode end-to-end.
    fn rt15_sa11_rcv() -> Vec<u8> {
        // 1 type + 3 ts + 1 cmd + 30 data + 1 status = 36 words = 72 bytes
        let mut hex = String::new();
        hex.push_str("02240F1826DB21F6"); // Type 0x2402 + TS (8 bytes)
        hex.push_str("7E79"); // Cmd 0x797E (RT15, R, SA11, 30 dw)
        hex.push_str("0004"); // wd01
        hex.push_str("0000"); // wd02
        hex.push_str("0000"); // wd03
        hex.push_str("2F00"); // wd04
        hex.push_str("22CA"); // wd05
        hex.push_str("2F00"); // wd06
        hex.push_str("22CA"); // wd07
        // wd08–wd29 zero (22 words = 88 hex chars)
        for _ in 0..22 {
            hex.push_str("0000");
        }
        hex.push_str("71C7"); // wd30
        hex.push_str("0078"); // status 0x7800
        hex_decode(&hex)
    }

    fn hex_decode(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn write_temp(bytes: &[u8]) -> TempFile {
        TempFile::write(bytes)
    }

    /// Requirements: L2-RDR-005
    #[test]
    fn rejects_missing_file() {
        match MieFileReader::new("/no/such/path/12345.mie") {
            Err(e) => assert_eq!(e.kind(), crate::error::MieErrorKind::FileNotFound),
            Ok(_) => panic!("expected FileNotFound"),
        }
    }

    /// Requirements: L2-RDR-006
    #[test]
    fn rejects_empty_file() {
        let f = write_temp(&[]);
        match MieFileReader::new(f.path()) {
            Err(e) => assert_eq!(e.kind(), crate::error::MieErrorKind::FileEmpty),
            Ok(_) => panic!("expected FileEmpty"),
        }
    }

    /// Requirements: L2-RDR-007, L3-RS-003
    #[test]
    fn decodes_rt15_sa11_record() {
        let bytes = rt15_sa11_rcv();
        assert_eq!(bytes.len(), 72);
        let f = write_temp(&bytes);
        let reader = MieFileReader::new(f.path()).unwrap();
        let msgs: Vec<_> = reader.iter().collect::<Result<_, _>>().unwrap();
        assert_eq!(msgs.len(), 1);
        let m = &msgs[0];
        assert_eq!(m.command_word.unwrap().rt, 15);
        assert_eq!(m.command_word.unwrap().subaddress, 11);
        assert_eq!(m.message_format, MessageFormat::Receive);
        assert_eq!(m.data_words.len(), 30);
        assert_eq!(m.status_word(), Some(0x7800));
        assert_eq!(m.file_offset, 0);
    }

    /// Requirements: L2-SYN-006
    #[test]
    fn skips_proprietary_header() {
        let mut bytes = b"DDC-EQUIPMENT-NAME\0\0".to_vec(); // 20 bytes, even
        bytes.extend(rt15_sa11_rcv());
        let f = write_temp(&bytes);
        let reader = MieFileReader::new(f.path()).unwrap();
        let msgs: Vec<_> = reader.iter().collect::<Result<_, _>>().unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].file_offset, 20);
    }

    /// Regression: a non-empty file with no decodable records must
    /// surface `MieError::NoValidRecords` on the first `iter()` call,
    /// then return None forever after. Previously the iterator was
    /// silently marked done so callers like `count` and `decode` saw
    /// zero messages and exited successfully — producing a header-only
    /// CSV for a TOML file passed as input.
    /// Requirements: L2-SYN-011, L1-EXIT-002
    #[test]
    fn no_valid_records_surfaces_as_iter_error() {
        // 1 KB of 0xFF — definitely no valid Type Word (message_type
        // bits = 0x7F) and no chance of a coincidental valid record.
        let bytes = vec![0xFFu8; 1024];
        let f = write_temp(&bytes);
        let reader = MieFileReader::new(f.path()).unwrap();
        let mut it = reader.iter();

        // First call: Err(NoValidRecords).
        match it.next() {
            Some(Err(e)) => {
                assert_eq!(e.kind(), crate::error::MieErrorKind::NoValidRecords);
                if let crate::error::MieError::NoValidRecords { scan_bytes, .. } = e {
                    assert!(scan_bytes > 0);
                    assert!(scan_bytes <= 1024);
                } else {
                    unreachable!()
                }
            }
            other => panic!("expected Some(Err(NoValidRecords)), got {other:?}"),
        }

        // Subsequent calls: None forever.
        assert!(it.next().is_none());
        assert!(it.next().is_none());
    }

    /// Two clean records, then `tail`. The second record is re-timed and its
    /// first data word changed, so the pair is not a homogeneous pad.
    fn two_records_then(tail: &[u8]) -> Vec<u8> {
        let mut second = rt15_sa11_rcv();
        second[6] = 0x22; // a later IRIG timestamp
        second[10] ^= 0x01; // a different first data word
        let mut data = rt15_sa11_rcv();
        data.extend(second);
        data.extend_from_slice(tail);
        data
    }

    /// Decode `data` to completion, returning the rows and the terminal error.
    fn decode_tail(data: &[u8], strict: bool) -> (usize, Option<MieError>) {
        let f = write_temp(data);
        let reader = MieFileReader::with_options(
            f.path(),
            ReaderOptions {
                strict,
                input_time_format: TimestampFormat::Irig,
                ..Default::default()
            },
        )
        .unwrap();
        let mut rows = 0;
        for item in &reader {
            match item {
                Ok(_) => rows += 1,
                Err(e) => return (rows, Some(e)),
            }
        }
        (rows, None)
    }

    /// Lenient mode, then the reader's sync-loss count afterwards.
    fn lenient_rows_and_sync_losses(data: &[u8]) -> (usize, u64) {
        let f = write_temp(data);
        let reader = MieFileReader::with_options(
            f.path(),
            ReaderOptions {
                input_time_format: TimestampFormat::Irig,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = reader.iter().flatten().count();
        (rows, reader.sync_losses())
    }

    /// Lenient mode scans before it narrates. A whole Type Word whose record
    /// runs past EOF, with nothing decodable after it, is the recording's
    /// truncated final record: no sync loss is counted, however long the tail
    /// (L2-RDR-002). A Type Word that runs past EOF with a whole record still
    /// behind it is corruption, and the scan recovers the record -- a sync
    /// loss, as before.
    /// Requirements: L2-RDR-002, L2-SYN-010
    #[test]
    fn lenient_names_a_truncated_tail_and_still_recovers_past_corruption() {
        // 10 bytes of a 72-byte record: truncated, nothing after it.
        let mut cut = rt15_sa11_rcv();
        cut.truncate(10);
        let (rows, losses) = lenient_rows_and_sync_losses(&two_records_then(&cut));
        assert_eq!(
            (rows, losses),
            (2, 0),
            "a truncated tail is not a sync loss"
        );

        // Type Word 0x3F02 declares 126 bytes; only a 72-byte record follows,
        // so it runs past EOF -- but the record behind it is whole and decodes.
        let mut corrupt = vec![0x02, 0x3F];
        let mut third = rt15_sa11_rcv();
        third[6] = 0x23; // later than both leading records
        corrupt.extend(third);
        let (rows, losses) = lenient_rows_and_sync_losses(&two_records_then(&corrupt));
        assert_eq!(
            (rows, losses),
            (3, 1),
            "corruption before a whole record is a sync loss"
        );
    }

    /// A tail of 2-7 bytes after the last whole record holds a readable Type
    /// Word, so strict mode reports it like any longer truncated tail
    /// (L2-RDR-003): `RecordTruncated` for a plausible Type Word, and the
    /// Type-Word classes for an implausible one. A null Type Word is the
    /// terminator and a single byte holds no Type Word; both end cleanly.
    /// Lenient mode keeps every whole record either way (L2-RDR-002).
    /// Requirements: L2-RDR-002, L2-RDR-003
    #[test]
    fn strict_reports_a_truncated_tail_of_two_to_seven_bytes() {
        use crate::error::MieErrorKind;
        let cases: [(&[u8], Option<MieErrorKind>); 7] = [
            (&[0x02, 0x24], Some(MieErrorKind::RecordTruncated)),
            (
                &[0x02, 0x24, 0xAA, 0xAA],
                Some(MieErrorKind::RecordTruncated),
            ),
            (
                &[0x02, 0x24, 1, 2, 3, 4, 5],
                Some(MieErrorKind::RecordTruncated),
            ),
            (
                &[0x7F, 0x24, 0xAA, 0xAA],
                Some(MieErrorKind::UnknownTypeWord),
            ),
            (
                &[0x02, 0x01, 0xAA, 0xAA],
                Some(MieErrorKind::InvalidTypeWord),
            ),
            (&[0x00, 0x00], None),
            (&[0x02], None),
        ];
        for (tail, want) in cases {
            let data = two_records_then(tail);
            let (rows, err) = decode_tail(&data, true);
            assert_eq!(rows, 2, "tail {tail:02X?}");
            assert_eq!(err.as_ref().map(MieError::kind), want, "tail {tail:02X?}");
            if let Some(MieError::RecordTruncated {
                offset,
                available_bytes,
                ..
            }) = err
            {
                assert_eq!(offset, 144);
                assert_eq!(available_bytes, tail.len() as u64);
            }

            let (rows, err) = decode_tail(&data, false);
            assert_eq!(rows, 2, "lenient, tail {tail:02X?}");
            assert!(err.is_none(), "lenient, tail {tail:02X?}: {err:?}");
        }
    }

    /// Regression: L2-RDR-004. A file that contains a structurally-
    /// valid Type Word whose declared extent runs past EOF SHALL surface
    /// `MieError::FirstRecordTruncated` in strict mode (distinct from the
    /// generic `RecordTruncated`). The lenient half is the next test.
    /// Requirements: L2-RDR-004
    #[test]
    fn first_record_truncated_strict_raises_distinct_error() {
        // First 20 bytes of a 72-byte record: Type Word looks valid
        // (msg_type=0x02, bus A, wc=36) but the declared 72-byte extent
        // runs past EOF.
        let full = rt15_sa11_rcv();
        let truncated = &full[..20];
        let f = write_temp(truncated);
        let reader = MieFileReader::with_options(
            f.path(),
            ReaderOptions {
                strict: true,
                input_time_format: TimestampFormat::Auto,
                detect_records: DEFAULT_DETECT_RECORDS,
                lookahead_records: DEFAULT_LOOKAHEAD_RECORDS,
                standard_tick_rate_hz: None,
                mux_enabled: false,
                mux_delimiter: ".".to_string(),
                mux_field: 4,
                calendar_year: None,
            },
        )
        .unwrap();
        let mut it = reader.iter();
        match it.next() {
            Some(Err(e)) => {
                assert_eq!(
                    e.kind(),
                    crate::error::MieErrorKind::FirstRecordTruncated,
                    "expected FirstRecordTruncated, got {:?}",
                    e.kind()
                );
                if let crate::error::MieError::FirstRecordTruncated {
                    record_bytes,
                    available_bytes,
                    ..
                } = e
                {
                    assert_eq!(record_bytes, 72);
                    assert_eq!(available_bytes, 20);
                } else {
                    unreachable!()
                }
            }
            other => panic!("expected Some(Err(FirstRecordTruncated)), got {other:?}"),
        }
        assert!(it.next().is_none());
    }

    /// L2-RDR-004, lenient half: zero records, and the no-valid-records class
    /// (exit 2) rather than a clean end of stream. A clean end was the v2.12.0
    /// route by which a non-MIE input reported a successful decode -- and this
    /// test once pinned exactly that.
    /// Requirements: L2-RDR-004
    #[test]
    fn first_record_truncated_lenient_reports_no_valid_records() {
        let full = rt15_sa11_rcv();
        let truncated = &full[..20];
        let f = write_temp(truncated);
        let reader = MieFileReader::new(f.path()).unwrap();
        let mut it = reader.iter();
        match it.next() {
            Some(Err(e)) => assert_eq!(
                e.kind(),
                crate::error::MieErrorKind::NoValidRecords,
                "expected NoValidRecords, got {:?}",
                e.kind()
            ),
            other => panic!("expected Some(Err(NoValidRecords)), got {other:?}"),
        }
        assert!(it.next().is_none());
        assert!(
            !reader.empty_recording(),
            "a truncated first record is not an empty recording"
        );
    }

    /// L2-DEC-013: forcing the wrong timestamp format on a recording the
    /// detection probe is *decisive* about SHALL surface a mismatch in
    /// strict mode rather than silently emit garbage timestamps.
    /// Requirements: L2-DEC-013
    #[test]
    fn forced_format_mismatch_strict_errors() {
        // Two valid IRIG records → the probe is decisive for IRIG.
        let mut data = rt15_sa11_rcv();
        data.extend(rt15_sa11_rcv());
        let f = write_temp(&data);
        let reader = MieFileReader::with_options(
            f.path(),
            ReaderOptions {
                strict: true,
                input_time_format: TimestampFormat::Standard,
                detect_records: DEFAULT_DETECT_RECORDS,
                lookahead_records: DEFAULT_LOOKAHEAD_RECORDS,
                standard_tick_rate_hz: None,
                mux_enabled: false,
                mux_delimiter: ".".to_string(),
                mux_field: 4,
                calendar_year: None,
            },
        )
        .unwrap();
        match reader.iter().next() {
            Some(Err(e)) => assert_eq!(
                e.kind(),
                crate::error::MieErrorKind::TimestampFormatMismatch,
                "expected TimestampFormatMismatch, got {:?}",
                e.kind()
            ),
            other => panic!("expected Some(Err(TimestampFormatMismatch)), got {other:?}"),
        }
    }

    /// L2-DEC-013: in lenient mode the same forced-format mismatch SHALL
    /// log a WARN but proceed with the forced format rather than abort.
    /// Requirements: L2-DEC-013
    #[test]
    fn forced_format_mismatch_lenient_proceeds() {
        let mut data = rt15_sa11_rcv();
        data.extend(rt15_sa11_rcv());
        let f = write_temp(&data);
        let reader = MieFileReader::with_options(
            f.path(),
            ReaderOptions {
                strict: false,
                input_time_format: TimestampFormat::Standard,
                detect_records: DEFAULT_DETECT_RECORDS,
                lookahead_records: DEFAULT_LOOKAHEAD_RECORDS,
                standard_tick_rate_hz: None,
                mux_enabled: false,
                mux_delimiter: ".".to_string(),
                mux_field: 4,
                calendar_year: None,
            },
        )
        .unwrap();
        // Lenient mode must not abort *on the mismatch itself* — the whole
        // point of L2-DEC-013 is that TimestampFormatMismatch is a strict-mode
        // signal. It proceeds with the forced format and skips what will not
        // decode under it.
        //
        // Since v2.12.0 a stream that decodes *nothing* ends with
        // NoValidRecords (L1-EXIT-002): forcing Standard onto IRIG records
        // means none of them validate, and silently reporting success with a
        // header-only CSV is the outcome that change removed. So the terminal
        // error, if any, must be NoValidRecords and never a format mismatch.
        let result: Result<Vec<_>, _> = reader.iter().collect();
        if let Err(e) = result {
            assert_eq!(
                e.kind(),
                crate::error::MieErrorKind::NoValidRecords,
                "lenient forced-format mismatch must not abort on the mismatch; \
                 only a zero-record stream may terminate, and as NoValidRecords"
            );
        }
    }

    /// L2-DEC-013: forcing a format the probe agrees with (or is not
    /// decisive against) SHALL NOT trip the mismatch check.
    /// Requirements: L2-DEC-013
    #[test]
    fn forced_format_matching_is_not_flagged() {
        let mut data = rt15_sa11_rcv();
        data.extend(rt15_sa11_rcv());
        let f = write_temp(&data);
        let reader = MieFileReader::with_options(
            f.path(),
            ReaderOptions {
                strict: true,
                input_time_format: TimestampFormat::Irig,
                detect_records: DEFAULT_DETECT_RECORDS,
                lookahead_records: DEFAULT_LOOKAHEAD_RECORDS,
                standard_tick_rate_hz: None,
                mux_enabled: false,
                mux_delimiter: ".".to_string(),
                mux_field: 4,
                calendar_year: None,
            },
        )
        .unwrap();
        let msgs: Vec<_> = reader
            .iter()
            .collect::<Result<_, _>>()
            .expect("forcing the correct format must decode cleanly");
        assert_eq!(msgs.len(), 2);
    }

    /// An errored record (Type Word bit 14) carrying an Error Word outside the
    /// known DDC set, followed by a perfectly decodable record.
    fn unknown_error_code_then_clean_record() -> Vec<u8> {
        let mut errored = rt15_sa11_rcv();
        // Set Type Word bit 14 (0x2402 -> 0x6402) to flag the record as errored.
        errored[1] = 0x64;
        // The last word of an errored record is the Error Word. 0x0199 is not in
        // the known DDC 0x01xx set, so strict mode rejects it (L2-ERR-004).
        let last = errored.len() - 2;
        errored[last] = 0x99;
        errored[last + 1] = 0x01;

        let mut data = errored;
        data.extend(rt15_sa11_rcv());
        data
    }

    /// A strict-mode failure on an errored record SHALL end iteration, exactly
    /// like every other error this iterator surfaces.
    ///
    /// The error-record arm used to yield its `Err` without setting `done`, so
    /// the iterator stayed live and kept decoding — a library caller iterating
    /// `RecordIter` directly saw a *non-terminal* failure, where the Python
    /// reader's generator is already dead once it raises. The CLI hid the
    /// difference because the writer returns on the first `Err`.
    /// Requirements: L2-ERR-004, L3-RS-006
    #[test]
    fn strict_unknown_error_code_terminates_iteration() {
        let f = write_temp(&unknown_error_code_then_clean_record());
        let reader = MieFileReader::with_options(
            f.path(),
            ReaderOptions {
                strict: true,
                input_time_format: TimestampFormat::Irig,
                ..Default::default()
            },
        )
        .unwrap();

        let mut it = reader.iter();
        match it.next() {
            Some(Err(e)) => assert_eq!(
                e.kind(),
                crate::error::MieErrorKind::UnknownErrorCode,
                "expected UnknownErrorCode, got {:?}",
                e.kind()
            ),
            other => panic!("expected Some(Err(UnknownErrorCode)), got {other:?}"),
        }
        // The clean record that follows must NOT be yielded: the error was
        // terminal. Without this the iterator handed back a second item.
        assert!(
            it.next().is_none(),
            "a strict-mode error record must end the stream, not resume decoding"
        );
    }

    /// The lenient counterpart is unchanged: an unknown code WARNs and the row
    /// is still emitted, so both records decode.
    /// Requirements: L2-ERR-004
    #[test]
    fn lenient_unknown_error_code_keeps_decoding() {
        let f = write_temp(&unknown_error_code_then_clean_record());
        let reader = MieFileReader::with_options(
            f.path(),
            ReaderOptions {
                input_time_format: TimestampFormat::Irig,
                ..Default::default()
            },
        )
        .unwrap();
        let msgs: Vec<_> = reader
            .iter()
            .collect::<Result<_, _>>()
            .expect("lenient mode must not abort on an unknown error code");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].error_word(), Some(0x0199));
    }

    /// An errored record with exactly `word_count` words, between two clean
    /// records. Type + timestamp + Command Word, then `tail` (an Error Word
    /// and nothing else, or nothing at all).
    ///
    /// The Command Word is `0x0120` -- RT0 SA9 R, and also the known DDC code
    /// `ERROR_NO_RESPONSE` -- so reading it as the Error Word passes the
    /// known-code check silently, in strict mode too. That is what made the
    /// defect invisible.
    fn errored_record_between_clean(fmt: TimestampFormat, tail: &[u8]) -> Vec<u8> {
        let ts: &[u8] = match fmt {
            TimestampFormat::Standard => &[0xA0, 0x86, 0x01, 0x00],
            _ => &[0x0F, 0x18, 0x26, 0xDB, 0x21, 0xF6],
        };
        let words = 1 + ts.len() / 2 + 1 + tail.len() / 2;
        let type_word = 0x4000 | (u16::try_from(words).unwrap() << 8) | 0x02;
        let mut errored = type_word.to_le_bytes().to_vec();
        errored.extend_from_slice(ts);
        errored.extend_from_slice(&0x0120u16.to_le_bytes());
        errored.extend_from_slice(tail);

        let clean = || {
            let mut r = rt15_sa11_rcv();
            if fmt == TimestampFormat::Standard {
                // Drop one timestamp word: Standard is 2 words, IRIG 3.
                r.drain(6..8);
                r[1] -= 1;
            }
            r
        };
        let mut data = clean();
        data.extend(errored);
        data.extend(clean());
        data
    }

    fn decode_all(data: &[u8], fmt: TimestampFormat, strict: bool) -> Vec<MieResult<MieMessage>> {
        let f = write_temp(data);
        let reader = MieFileReader::with_options(
            f.path(),
            ReaderOptions {
                strict,
                input_time_format: fmt,
                ..Default::default()
            },
        )
        .unwrap();
        reader.iter().collect()
    }

    /// An errored record that ends at its Command Word has no Error Word.
    /// Strict mode SHALL reject it as a `PayloadError` naming the missing word,
    /// in both timestamp formats -- not read the Command Word as the code.
    /// Requirements: L2-ERR-002
    #[test]
    fn strict_rejects_errored_record_without_error_word() {
        for fmt in [TimestampFormat::Irig, TimestampFormat::Standard] {
            let got = decode_all(&errored_record_between_clean(fmt, &[]), fmt, true);
            assert_eq!(
                got.len(),
                2,
                "{fmt:?}: clean record, then the error, then nothing"
            );
            assert!(got[0].is_ok(), "{fmt:?}: the leading clean record decodes");
            let err = got[1]
                .as_ref()
                .expect_err("the short errored record must fail");
            assert_eq!(
                err.kind(),
                crate::error::MieErrorKind::PayloadError,
                "{fmt:?}"
            );
            assert!(
                err.to_string().contains("errored record has no Error Word"),
                "{fmt:?}: {err}"
            );
        }
    }

    /// Lenient mode SHALL skip the record with a WARN and keep decoding; no
    /// record may come out carrying the Command Word as its error code.
    /// Requirements: L2-ERR-002
    #[test]
    fn lenient_skips_errored_record_without_error_word() {
        for fmt in [TimestampFormat::Irig, TimestampFormat::Standard] {
            let msgs: Vec<MieMessage> =
                decode_all(&errored_record_between_clean(fmt, &[]), fmt, false)
                    .into_iter()
                    .collect::<Result<_, _>>()
                    .expect("lenient mode must not abort");
            assert_eq!(msgs.len(), 2, "{fmt:?}: both clean records, nothing else");
            assert!(
                msgs.iter()
                    .all(|m| !m.is_error() && m.error_word().is_none()),
                "{fmt:?}: {msgs:?}"
            );
        }
    }

    /// A skipped record leaves no errored predecessor (L2-ERR-002 rationale):
    /// the `SPURIOUS_DATA` after it is standalone `0x2001`, not a `0x2000`
    /// continuation of the well-formed error two records back.
    /// Requirements: L2-ERR-002, L2-ERR-006
    #[test]
    fn skipped_errored_record_breaks_the_continuation() {
        let fmt = TimestampFormat::Irig;
        // clean, well-formed error (Error Word present), short error, then:
        let mut data = errored_record_between_clean(fmt, &ERROR_MANCHESTER_PARITY.to_le_bytes());
        data.truncate(data.len() - rt15_sa11_rcv().len());
        let short = errored_record_between_clean(fmt, &[]);
        let clean_len = rt15_sa11_rcv().len();
        data.extend_from_slice(&short[clean_len..short.len() - clean_len]);
        // SPURIOUS_DATA: Type 0x20, 6 words = Type + IRIG + 2 leftover words.
        data.extend_from_slice(&[0x20, 0x06, 0x0F, 0x18, 0x26, 0xDB, 0x21, 0xF6]);
        data.extend_from_slice(&[0xAA, 0xAA, 0xBB, 0xBB]);
        data.extend(rt15_sa11_rcv());

        let msgs: Vec<MieMessage> = decode_all(&data, fmt, false)
            .into_iter()
            .collect::<Result<_, _>>()
            .expect("lenient mode must not abort");
        let codes: Vec<_> = msgs.iter().map(MieMessage::error_word).collect();
        assert_eq!(
            codes,
            [
                None,
                Some(ERROR_MANCHESTER_PARITY),
                Some(crate::models::ERROR_SPURIOUS_STANDALONE),
                None
            ]
        );
    }

    /// The boundary: one word more holds the Error Word and nothing else, and
    /// that record decodes with its real code and an empty payload.
    /// Requirements: L2-ERR-002
    #[test]
    fn errored_record_with_only_an_error_word_decodes() {
        for fmt in [TimestampFormat::Irig, TimestampFormat::Standard] {
            let data = errored_record_between_clean(fmt, &ERROR_MANCHESTER_PARITY.to_le_bytes());
            let msgs: Vec<MieMessage> = decode_all(&data, fmt, true)
                .into_iter()
                .collect::<Result<_, _>>()
                .expect("a record with its Error Word is well formed");
            assert_eq!(msgs.len(), 3, "{fmt:?}");
            assert!(msgs[1].is_error(), "{fmt:?}");
            assert_eq!(
                msgs[1].error_word(),
                Some(ERROR_MANCHESTER_PARITY),
                "{fmt:?}"
            );
            assert!(msgs[1].data_words.is_empty(), "{fmt:?}");
        }
    }

    /// L2-SYN-018: 0x20-fill parses as a `SPURIOUS_DATA` Type Word
    /// (`msg_type=0x20`, wc=32) and passes basic validation, but every
    /// "record" is byte-identical to its successor. The reader SHALL
    /// reject the input with `MieError::HomogeneousPayload` rather than
    /// emit a torrent of synthetic `SPURIOUS_DATA` frames.
    /// Requirements: L2-SYN-018
    #[test]
    fn homogeneous_payload_input_rejected() {
        // 1 KB of 0x20 — enough for 4 candidate records of 64 bytes each.
        let bytes = vec![0x20u8; 1024];
        let f = write_temp(&bytes);
        let reader = MieFileReader::new(f.path()).unwrap();
        let mut it = reader.iter();
        match it.next() {
            Some(Err(e)) => {
                assert_eq!(
                    e.kind(),
                    crate::error::MieErrorKind::HomogeneousPayload,
                    "expected HomogeneousPayload, got {:?}",
                    e.kind()
                );
            }
            other => panic!("expected Some(Err(HomogeneousPayload)), got {other:?}"),
        }
        // Subsequent calls: None forever.
        assert!(it.next().is_none());
    }

    /// L2-SYN-018: one message polled four times with an unchanging payload
    /// is a recording, not padding -- its timestamps advance. Through 5.2.0
    /// the check ignored the timestamp and rejected this file outright. The
    /// same four records with one shared timestamp are still rejected.
    /// Requirements: L2-SYN-018
    #[test]
    fn identical_payloads_with_advancing_timestamps_are_a_recording() {
        let polls = |step_us: u16| {
            let mut data = Vec::new();
            for i in 0..4u16 {
                let mut r = rt15_sa11_rcv();
                let lower = u16::from_le_bytes([r[6], r[7]]).wrapping_add(i * step_us);
                r[6..8].copy_from_slice(&lower.to_le_bytes());
                data.extend_from_slice(&r);
            }
            data
        };

        let f = write_temp(&polls(1000));
        let reader = MieFileReader::new(f.path()).unwrap();
        let msgs: Vec<_> = reader.iter().collect::<Result<_, _>>().unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0].data_words, msgs[3].data_words);
        assert_ne!(msgs[0].timestamp, msgs[3].timestamp);

        let f = write_temp(&polls(0));
        let reader = MieFileReader::new(f.path()).unwrap();
        match reader.iter().next() {
            Some(Err(e)) => assert_eq!(e.kind(), crate::error::MieErrorKind::HomogeneousPayload),
            other => panic!("expected HomogeneousPayload, got {other:?}"),
        }
    }

    /// L2-SYN-018: the defense SHALL NOT false-positive on legitimate
    /// recordings whose payload bytes vary between records. The
    /// canonical RT15-SA11 fixture replicated 4 times has identical
    /// bytes everywhere (including timestamp triple, which is the same
    /// fixture), so it would trip the defense — but real multi-record
    /// streams use varied records. Test with the 3-record multi stream
    /// used by other tests.
    /// Requirements: L2-SYN-018
    #[test]
    fn non_homogeneous_valid_records_accepted() {
        // Stitch together 3 of the canonical records, then a 4th of
        // a different type to make sure consecutive candidate-sized
        // chunks differ in non-timestamp bytes.
        let r1 = rt15_sa11_rcv(); // 72 bytes, type 0x02
        let mut data = Vec::new();
        data.extend_from_slice(&r1);
        // Second record: same shape but with non-zero data words so
        // the byte content differs from r1.
        let mut r2 = r1.clone();
        // Patch Cmd word position to a different value to break payload
        // identity outside the timestamp range.
        if r2.len() > 9 {
            r2[8] = 0xCB;
            r2[9] = 0x7A;
        }
        data.extend_from_slice(&r2);
        data.extend_from_slice(&r1);
        data.extend_from_slice(&r2);
        let f = write_temp(&data);
        let reader = MieFileReader::new(f.path()).unwrap();
        // Should decode without HomogeneousPayload firing. The records
        // may or may not all decode cleanly (the patched CmdWord may
        // trigger an L2-SYN invariant rejection in lenient mode), but
        // we should NOT see a HomogeneousPayload error.
        let result: Result<Vec<_>, _> = reader.iter().collect();
        if let Err(e) = result {
            assert_ne!(
                e.kind(),
                crate::error::MieErrorKind::HomogeneousPayload,
                "defense false-fired on legitimately varied records: {e}"
            );
        }
    }

    /// L1-EXIT-010 / L2-RDR-021: a file whose record stream opens directly on
    /// the end-of-records terminator (a null Type Word) is a valid but *empty*
    /// recording — it SHALL yield zero records with NO error (distinct from
    /// the `NoValidRecords` wrong-file rejection) and flag `empty_recording()`.
    /// Regression: an "unused channel" recording is literally the two bytes
    /// `00 00`; the decoder previously raised `NoValidRecords` and exited 2.
    /// Requirements: L1-EXIT-010, L2-RDR-021
    #[test]
    fn empty_recording_terminator_only_yields_zero_records() {
        let f = write_temp(&[0x00, 0x00]);
        let reader = MieFileReader::new(f.path()).unwrap();
        let msgs: Vec<_> = reader
            .iter()
            .collect::<Result<_, _>>()
            .expect("empty recording must not surface an error");
        assert!(msgs.is_empty(), "empty recording yields zero records");
        assert!(
            reader.empty_recording(),
            "empty_recording() must be set for a terminator-only file"
        );
    }

    /// L1-EXIT-010: a wrong-file input (no terminator, no valid record) must
    /// still surface `NoValidRecords` and NOT be mistaken for an empty
    /// recording. Guards the positive terminator signature against masking
    /// genuinely non-MIE inputs.
    /// Requirements: L1-EXIT-010, L2-RDR-021
    #[test]
    fn wrong_file_is_not_an_empty_recording() {
        let bytes = vec![0xFFu8; 256];
        let f = write_temp(&bytes);
        let reader = MieFileReader::new(f.path()).unwrap();
        let mut it = reader.iter();
        assert_eq!(
            it.next().unwrap().unwrap_err().kind(),
            crate::error::MieErrorKind::NoValidRecords
        );
        drop(it);
        assert!(
            !reader.empty_recording(),
            "a 0xFF wrong-file must not be flagged as an empty recording"
        );
    }

    /// L2-SYN-028: a file containing exactly one valid record followed by the
    /// terminator SHALL decode that record. Regression: the single record's
    /// look-ahead follower is the terminator, which the pre-fix 2-record
    /// look-ahead rejected — the lone record was dropped and the file failed
    /// as `NoValidRecords`.
    /// Requirements: L2-SYN-028
    #[test]
    fn single_record_then_terminator_decodes() {
        let mut bytes = rt15_sa11_rcv();
        bytes.extend_from_slice(&[0x00, 0x00]);
        let f = write_temp(&bytes);
        let reader = MieFileReader::new(f.path()).unwrap();
        let msgs: Vec<_> = reader.iter().collect::<Result<_, _>>().unwrap();
        assert_eq!(
            msgs.len(),
            1,
            "the lone record before the terminator decodes"
        );
        assert!(!reader.empty_recording());
    }

    /// A recording several times the read window decodes whole: records
    /// straddle refills, and junk planted every 997 records makes the reader
    /// lose and recover sync over and over, some of it across a refill.
    /// Requirements: L3-RS-003
    #[test]
    fn a_recording_larger_than_the_window_decodes_across_refills() {
        const N: u16 = 8_000; // 72-byte records: ~560 KiB, over two windows
        let junk = [0xFF, 0xFF, 0x13, 0x37, 0xDE, 0xAD, 0xBE, 0xEF];
        let base = rt15_sa11_rcv();
        let (mut bytes, mut planted) = (Vec::new(), 0u64);
        for i in 0..N {
            let mut r = base.clone();
            r[10..12].copy_from_slice(&i.to_le_bytes()); // first data word
            bytes.extend_from_slice(&r);
            if i % 997 == 996 {
                bytes.extend_from_slice(&junk);
                planted += 1;
            }
        }
        bytes.extend_from_slice(&[0x00, 0x00]);
        assert!(bytes.len() > 2 * crate::source::DEFAULT_CHUNK);
        let f = write_temp(&bytes);

        let reader = MieFileReader::new(f.path()).unwrap();
        let firsts: Vec<u16> = reader
            .iter()
            .map(|m| m.unwrap().data_words.as_slice()[0])
            .collect();
        assert!(firsts.iter().copied().eq(0..N), "every record, in order");
        assert_eq!(reader.sync_losses(), planted);
    }

    /// `iter_detached` yields exactly what `iter` yields, and keeps working
    /// after the reader is gone: the file handle is shared, so it stays open
    /// until the last of reader and iterator is dropped. That is the whole
    /// point of the method -- the Python binding holds the iterator inside a
    /// Python object whose lifetime no Rust scope bounds.
    /// Requirements: L3-RS-003
    #[test]
    fn detached_iterator_matches_iter_and_outlives_the_reader() {
        let mut bytes = rt15_sa11_rcv();
        bytes.extend_from_slice(&rt15_sa11_rcv());
        bytes.extend_from_slice(&[0x00, 0x00]);
        let f = write_temp(&bytes);

        let reader = MieFileReader::new(f.path()).unwrap();
        let borrowed: Vec<_> = reader.iter().collect::<Result<_, _>>().unwrap();
        let detached = reader.iter_detached();
        drop(reader);
        let owned: Vec<_> = detached.collect::<Result<_, _>>().unwrap();

        assert_eq!(borrowed.len(), 2);
        assert_eq!(owned, borrowed);
    }

    /// L2-SYN-028: the LAST record before the terminator SHALL NOT be dropped.
    /// Regression: every well-formed recording ends `...record, 00 00`; the
    /// pre-fix look-ahead failed the final record (its follower is the
    /// terminator) and silently lost it. The conformance fixtures never
    /// included a real terminator, which is why the bug went unnoticed.
    /// Requirements: L2-SYN-028
    #[test]
    fn last_record_before_terminator_not_dropped() {
        let mut bytes = rt15_sa11_rcv();
        bytes.extend(rt15_sa11_rcv());
        bytes.extend_from_slice(&[0x00, 0x00]);
        let f = write_temp(&bytes);
        let reader = MieFileReader::new(f.path()).unwrap();
        let msgs: Vec<_> = reader.iter().collect::<Result<_, _>>().unwrap();
        assert_eq!(
            msgs.len(),
            2,
            "both records survive; terminator ends cleanly"
        );
    }

    /// L2-RDR-021: a terminator followed by trailing padding (not EOF) still
    /// ends the stream cleanly at the terminator without a sync-loss.
    /// Requirements: L2-RDR-021
    #[test]
    fn terminator_with_trailing_padding_ends_clean() {
        let mut bytes = rt15_sa11_rcv();
        bytes.extend_from_slice(&[0x00, 0x00]); // terminator
        bytes.extend_from_slice(&[0x00; 40]); // trailing zero padding
        let f = write_temp(&bytes);
        let reader = MieFileReader::new(f.path()).unwrap();
        let msgs: Vec<_> = reader.iter().collect::<Result<_, _>>().unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(!reader.empty_recording());
    }

    // ── Standard input (L2-CLI-023) ───────────────────────────────────────

    /// A stream that hands out its bytes in uneven pieces, and is interrupted
    /// by a signal now and then -- what a pipe does that a file never does.
    struct ChoppyStream {
        data: Vec<u8>,
        pos: usize,
        calls: usize,
    }

    impl Read for ChoppyStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.calls += 1;
            if self.calls.is_multiple_of(7) {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            // 1, 2, ... 4099 bytes: odd sizes that split records anywhere.
            let piece = 1 + (self.calls * 613) % 4099;
            let n = piece.min(buf.len()).min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    /// A stream that hands out `data`, then fails.
    struct FailingStream {
        data: Vec<u8>,
        pos: usize,
    }

    impl Read for FailingStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos == self.data.len() {
                return Err(std::io::Error::other("device read failed"));
            }
            let n = buf.len().min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    /// A read that fails after the bytes of an empty recording's terminator
    /// is a read failure, not an empty recording: the error is yielded, and
    /// the reader does not report the recording empty. It once set the
    /// empty-recording state first, which ended the iteration cleanly and
    /// never delivered the error -- exit 0 and header-only output.
    /// Requirements: L2-RDR-005, L1-EXIT-010
    #[test]
    fn a_failed_start_up_read_is_not_an_empty_recording() {
        let stream = Box::new(FailingStream {
            data: vec![0x00, 0x00],
            pos: 0,
        });
        let reader = MieFileReader::from_stream(stream, &ReaderOptions::default()).unwrap();
        let items: Vec<_> = reader.iter().collect();
        assert_eq!(items.len(), 1, "{items:?}");
        let err = items[0].as_ref().unwrap_err();
        assert_eq!(err.kind(), crate::error::MieErrorKind::FileIo, "{err}");
        assert!(!reader.empty_recording());
    }

    fn choppy(data: &[u8]) -> Box<dyn Read + Send + Sync> {
        Box::new(ChoppyStream {
            data: data.to_vec(),
            pos: 0,
            calls: 0,
        })
    }

    /// Everything one iteration reports, as text, so the file and the stream
    /// can be compared whole -- records, errors and the counters.
    fn transcript(reader: &MieFileReader) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        for item in reader {
            let _ = writeln!(out, "{item:?}");
        }
        let _ = writeln!(
            out,
            "sync_losses={} empty={}",
            reader.sync_losses(),
            reader.empty_recording()
        );
        out.replace(&format!("{:?}", reader.path()), "<PATH>")
            .replace(&reader.path().display().to_string(), "<PATH>")
    }

    /// A recording that crosses several 256 KiB windows: a header, then
    /// clean records broken by junk of growing size -- the last gap wider
    /// than the 64 KiB resync scan, so recovery gives up mid-stream.
    fn long_recording(with_unrecoverable_gap: bool, tail: &[u8]) -> Vec<u8> {
        let rec = rt15_sa11_rcv();
        let mut data = vec![0xA5; 38]; // a header to skip
        for i in 0..12_000u32 {
            // Vary a data word: identical records are refused as pathological.
            let mut r = rec.clone();
            r[10..14].copy_from_slice(&i.to_le_bytes());
            data.extend_from_slice(&r);
            if i % 997 == 0 {
                let junk = 4 + (i as usize % 5) * 402; // even: records are word-aligned
                data.extend(std::iter::repeat_n(0xFF, junk));
            }
        }
        if with_unrecoverable_gap {
            data.extend(std::iter::repeat_n(0xFF, MAX_SCAN_BYTES + 4096));
            for i in 0..50u32 {
                let mut r = rec.clone();
                r[10..14].copy_from_slice(&i.to_le_bytes());
                data.extend_from_slice(&r);
            }
        }
        data.extend_from_slice(tail);
        data
    }

    fn same_from_file_and_stream(data: &[u8], strict: bool) {
        let opts = ReaderOptions {
            strict,
            ..ReaderOptions::default()
        };
        let tmp = write_temp(data);
        let file = MieFileReader::with_options(tmp.path(), opts.clone()).unwrap();
        let stream = MieFileReader::from_stream(choppy(data), &opts).unwrap();
        let (a, b) = (transcript(&file), transcript(&stream));
        if a != b {
            let first = a.lines().zip(b.lines()).position(|(x, y)| x != y);
            panic!("file and stream differ (strict={strict}) at line {first:?}");
        }
    }

    /// Requirements: L2-CLI-023
    #[test]
    fn a_stream_decodes_exactly_as_the_same_bytes_in_a_file() {
        let rec = rt15_sa11_rcv();
        for strict in [false, true] {
            let long = long_recording(false, &[]);
            assert!(long.len() > 3 * DEFAULT_CHUNK, "must cross several windows");
            same_from_file_and_stream(&long, strict);
            if !strict {
                // The case must exercise recovery, not just clean records.
                let tmp = write_temp(&long);
                let reader = MieFileReader::new(tmp.path()).unwrap();
                let decoded = reader.iter().flatten().count();
                assert!(decoded > 11_900, "{decoded}");
                assert!(reader.sync_losses() >= 12, "{}", reader.sync_losses());
                // And the wide gap must end the decode with an error.
                let tmp = write_temp(&long_recording(true, &[]));
                let reader = MieFileReader::new(tmp.path()).unwrap();
                let last = reader.iter().last().unwrap();
                assert!(last.is_err(), "{last:?}");
            }
            same_from_file_and_stream(&long_recording(true, &[]), strict);
            // A truncated last record, and a tail too short for any record.
            same_from_file_and_stream(&long_recording(false, &rec[..40]), strict);
            same_from_file_and_stream(&long_recording(false, &rec[..5]), strict);
            // Short inputs, inside one window and inside one piece.
            same_from_file_and_stream(&rec, strict);
            same_from_file_and_stream(&rec[..30], strict);
            same_from_file_and_stream(&[0u8, 0, 0, 0], strict);
            same_from_file_and_stream(b"not a recording at all", strict);
        }
    }

    /// Requirements: L2-CLI-023
    #[test]
    fn an_empty_stream_is_refused_as_an_empty_file_is() {
        let err = MieFileReader::from_stream(Box::new(std::io::empty()), &ReaderOptions::default())
            .err()
            .unwrap();
        assert_eq!(err.kind(), crate::error::MieErrorKind::FileEmpty);
        assert!(err.to_string().contains(STDIN_NAME), "{err}");
    }

    /// Requirements: L2-CLI-023
    #[test]
    fn a_stream_is_read_once_and_a_second_iteration_says_so() {
        let reader =
            MieFileReader::from_stream(choppy(&rt15_sa11_rcv()), &ReaderOptions::default())
                .unwrap();
        assert!(reader.is_stream());
        assert_eq!(reader.iter().flatten().count(), 1);
        let second: Vec<_> = reader.iter().collect();
        assert_eq!(second.len(), 1);
        let err = second[0].as_ref().unwrap_err().to_string();
        assert!(err.contains("only once"), "{err}");
    }

    /// Requirements: L2-CLI-023
    #[test]
    fn a_stream_has_no_mux_value() {
        let reader =
            MieFileReader::from_stream(choppy(&rt15_sa11_rcv()), &ReaderOptions::default())
                .unwrap();
        let msg = reader.iter().next().unwrap().unwrap();
        assert!(msg.mux.is_none());
    }

    /// Requirements: L2-WRT-028
    #[test]
    fn with_mux_value_replaces_the_name_and_empty_clears_it() {
        let dir = std::env::temp_dir().join(format!("aero1553-muxv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.b.c.d.R7.mie");
        std::fs::write(&path, rt15_sa11_rcv()).unwrap();
        let mux_of = |r: &MieFileReader| {
            r.iter()
                .next()
                .unwrap()
                .unwrap()
                .mux
                .map(|m| m.as_str().to_string())
        };
        assert_eq!(
            mux_of(&MieFileReader::new(&path).unwrap()).as_deref(),
            Some("R7")
        );
        let fixed = MieFileReader::new(&path).unwrap().with_mux_value("FIXED");
        assert_eq!(mux_of(&fixed).as_deref(), Some("FIXED"));
        assert_eq!(
            mux_of(&MieFileReader::new(&path).unwrap().with_mux_value("")),
            None
        );
        let stream =
            MieFileReader::from_stream(choppy(&rt15_sa11_rcv()), &ReaderOptions::default())
                .unwrap()
                .with_mux_value("S1");
        assert_eq!(mux_of(&stream).as_deref(), Some("S1"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
