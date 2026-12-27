//! Parquet output (`decode --format parquet`, L2-WRT-029), written by tablekit-parquet.
//!
//! The file holds the CSV's 46 columns, with its names, in its order, so a column of one is the
//! same field as the column of the other ([`output_fields`]). Each cell holds the value the CSV
//! shows, typed: `RT` a small integer, the 16-bit words (`WD01`..`WD32`, `STAT`, `CMD`,
//! `ERROR_CODE`) integers where the CSV writes them in hexadecimal, `DELTA` a double where the
//! CSV rounds it to six decimals, and the rest text. **Every cell the CSV leaves empty is a
//! null**, and no other is.
//!
//! Records are gathered into columns on the calling thread and written as one row group per
//! [`ParquetSettings::row_group_rows`] rows, so memory is bounded by a row group, not by the file
//! (`AGENTS.md`, "Streaming CSV"). The output is committed exactly as the CSV is -- a temp
//! file beside the destination, renamed into place only when the whole decode succeeds, main
//! before errors, `.partial` under `--allow-partial`, refused under `--no-clobber` -- through
//! the same [`AtomicCsvFile`] and commit helpers.

use std::fmt::Write as _;
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::mpsc;
use std::thread::{self, ScopedJoinHandle};

use tablekit::{Batch, Column, DataType, Field, TableError, Text, Values};
use tablekit_parquet::{ParquetOptions, ParquetProfileOptions, ParquetWriter, Profile};

use super::{
    AtomicCsvFile, PARQUET_COLUMN_WORKERS_MAX, PARQUET_COLUMN_WORKERS_MIN, ParquetCompression,
    ParquetProfile, ParquetSettings, SplitCommit, WriteOptions, WriteOutcome, commit_single_output,
    commit_split_outputs, error_path_for, output_fields, partial_or_fail, preflight_output,
};
use crate::error::{MieError, MieResult};
use crate::models::{Direction, MAX_DATA_WORDS, MieMessage};
use crate::timebase::{Clock, TimeStampKind};

/// The Parquet file's 46 columns: the CSV's ([`output_fields`]), with `TIME_STAMP` a number
/// rather than text (L2-WRT-030) -- a UTC timestamp when `timestamp`, a plain integer
/// otherwise.
pub(crate) fn parquet_fields(timestamp: bool) -> Vec<Field> {
    let mut fields = output_fields();
    fields[0].data_type = if timestamp {
        DataType::TimestampMicrosUtc
    } else {
        DataType::I64
    };
    fields
}

/// `msg`'s `TIME_STAMP` value (L2-WRT-030), from the output's shared [`Clock`]: resolved
/// at the first record written, from the recording's first record when the caller knows it,
/// so a filter that drops the recording's start neither changes the kind nor moves an anchor.
fn time_value(clock: &mut Clock<'_>, msg: &MieMessage) -> MieResult<i64> {
    clock
        .value(&msg.timestamp, msg.file_offset)
        .map_err(|e| MieError::TimeStampUnavailable {
            detail: e.describe(msg.file_offset),
        })
}

/// Resolve the kind from the recording's first record when no record was written, so the
/// footer states it and a run whose filters dropped every record refuses the settings an
/// unfiltered run refuses (L2-WRT-030).
fn settle(clock: &mut Clock<'_>) -> MieResult<()> {
    clock
        .settle()
        .map(drop)
        .map_err(|(e, offset)| MieError::TimeStampUnavailable {
            detail: e.describe(offset),
        })
}

/// The header a file of this output opens with: the `TIME_STAMP` type its kind calls for,
/// and the footer metadata stating the kind and the settings behind it (L2-WRT-030
/// clauses 1 and 2). Every key is always written; a setting not given is empty, and so is
/// the kind of a file from a recording with no record. `aero1553.parquet_profile` names the tablekit
/// profile that typed the columns (L2-WRT-031).
fn header(clock: &Clock<'_>, profile: &Profile) -> Header {
    let kind = clock.kind();
    let timestamp = kind.is_some_and(TimeStampKind::is_timestamp);
    let s = clock.settings();
    let metadata = [
        ("aero1553.version", env!("CARGO_PKG_VERSION").to_owned()),
        (
            "aero1553.time_stamp",
            kind.map_or_else(String::new, |k| k.as_str().to_owned()),
        ),
        (
            "aero1553.year",
            s.year.map_or_else(String::new, |y| y.to_string()),
        ),
        (
            "aero1553.utc_offset",
            crate::models::format_utc_offset(s.utc_offset_minutes),
        ),
        (
            "aero1553.time_anchor",
            s.anchor
                .as_ref()
                .map_or_else(String::new, |a| a.as_str().to_owned()),
        ),
        (
            "aero1553.standard_tick_rate_hz",
            s.standard_tick_rate_hz
                .map_or_else(String::new, |hz| hz.to_string()),
        ),
        ("aero1553.parquet_profile", profile.id().to_owned()),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect();
    Header {
        fields: parquet_fields(timestamp),
        metadata,
        timestamp,
    }
}

/// A column that may hold nulls: its values, with a placeholder where a row has none, and
/// which rows have one.
struct Nullable<T> {
    values: Vec<T>,
    present: Vec<bool>,
}

impl<T: Copy + Default> Nullable<T> {
    fn new() -> Self {
        Self {
            values: Vec::new(),
            present: Vec::new(),
        }
    }

    fn push(&mut self, value: Option<T>) {
        self.values.push(value.unwrap_or_default());
        self.present.push(value.is_some());
    }

    fn take(&mut self) -> (Vec<T>, Vec<bool>) {
        (
            std::mem::take(&mut self.values),
            std::mem::take(&mut self.present),
        )
    }
}

/// A text column that may hold nulls. An empty string is stored as a null: the CSV cannot
/// tell the two apart, and the Parquet file says what the CSV says.
struct NullableText {
    text: Text,
    present: Vec<bool>,
}

impl NullableText {
    fn new() -> Self {
        Self {
            text: Text::new(),
            present: Vec::new(),
        }
    }

    fn push(&mut self, value: Option<&str>) {
        match value {
            Some(v) if !v.is_empty() => {
                self.text.push(v);
                self.present.push(true);
            }
            _ => {
                self.text.push("");
                self.present.push(false);
            }
        }
    }

    fn take(&mut self) -> (Text, Vec<bool>) {
        (
            std::mem::take(&mut self.text),
            std::mem::take(&mut self.present),
        )
    }
}

/// The rows of one row group, column by column, in [`output_fields`]' order.
struct Rows {
    /// Rows gathered.
    len: usize,
    time_stamp: Vec<i64>,
    rt: Nullable<u8>,
    msg: NullableText,
    words: Vec<Nullable<u16>>,
    stat: Nullable<u16>,
    cmd: Nullable<u16>,
    mux: NullableText,
    bus: Text,
    delta: Nullable<f64>,
    error: NullableText,
    error_code: Nullable<u16>,
    /// A cell's text, built here before it is copied into its column.
    scratch: String,
}

impl Rows {
    fn new() -> Self {
        Self {
            len: 0,
            time_stamp: Vec::new(),
            rt: Nullable::new(),
            msg: NullableText::new(),
            words: (0..MAX_DATA_WORDS).map(|_| Nullable::new()).collect(),
            stat: Nullable::new(),
            cmd: Nullable::new(),
            mux: NullableText::new(),
            bus: Text::new(),
            delta: Nullable::new(),
            error: NullableText::new(),
            error_code: Nullable::new(),
            scratch: String::new(),
        }
    }

    /// Add `msg` as a row: the values [`super::render_message`] writes to the CSV, typed, with
    /// `time` as its `TIME_STAMP`.
    fn push(&mut self, msg: &MieMessage, time: i64) {
        self.time_stamp.push(time);

        match msg.command_word {
            Some(cw) => {
                self.rt.push(Some(cw.rt));
                self.scratch.clear();
                let _ = write!(
                    self.scratch,
                    "{}{}",
                    cw.subaddress,
                    match cw.direction {
                        Direction::Transmit => 'T',
                        Direction::Receive => 'R',
                    }
                );
                self.msg.push(Some(&self.scratch));
            }
            None => {
                self.rt.push(None);
                self.msg.push(None);
            }
        }

        let words = msg.data_words.as_slice();
        for (i, column) in self.words.iter_mut().enumerate() {
            column.push(words.get(i).copied());
        }
        self.stat.push(msg.status_word());
        self.cmd.push(msg.command_word.map(|cw| cw.raw));
        self.mux.push(msg.mux.as_deref().map(String::as_str));
        self.bus.push(msg.bus().as_str());
        self.delta.push(msg.delta.get());
        self.error.push(Some(msg.error_label()));
        self.error_code.push(msg.error_word());
        self.len += 1;
    }

    /// The rows gathered so far as a batch, leaving this empty for the next row group.
    /// `timestamp` types `TIME_STAMP` as a UTC timestamp rather than a plain integer.
    fn take_batch(&mut self, timestamp: bool) -> Result<Batch, TableError> {
        let rows = std::mem::take(&mut self.len);
        let mut values: Vec<(Values, Option<Vec<bool>>)> = Vec::with_capacity(46);
        let times = std::mem::take(&mut self.time_stamp);
        values.push((
            if timestamp {
                Values::TimestampMicrosUtc(times)
            } else {
                Values::I64(times)
            },
            None,
        ));
        let (v, p) = self.rt.take();
        values.push((Values::U8(v), Some(p)));
        let (v, p) = self.msg.take();
        values.push((Values::Text(v), Some(p)));
        for column in &mut self.words {
            let (v, p) = column.take();
            values.push((Values::U16(v), Some(p)));
        }
        for column in [&mut self.stat, &mut self.cmd] {
            let (v, p) = column.take();
            values.push((Values::U16(v), Some(p)));
        }
        let (v, p) = self.mux.take();
        values.push((Values::Text(v), Some(p)));
        values.push(empty_text(rows)); // TERM_NAME
        values.push((Values::Text(std::mem::take(&mut self.bus)), None));
        let (v, p) = self.delta.take();
        values.push((Values::F64(v), Some(p)));
        for _ in ["IM_GAP", "RCV_GAP", "XMT_GAP"] {
            values.push(empty_text(rows));
        }
        let (v, p) = self.error.take();
        values.push((Values::Text(v), Some(p)));
        let (v, p) = self.error_code.take();
        values.push((Values::U16(v), Some(p)));

        let columns = parquet_fields(timestamp)
            .into_iter()
            .zip(values)
            .map(|(field, (values, present))| match present {
                Some(present) => Column::with_missing(field.name, values, present),
                None => Ok(Column::new(field.name, values)),
            })
            .collect::<Result<Vec<_>, _>>()?;
        Batch::new(columns)
    }
}

/// A column the vendor layout keeps and the decoder never fills: `rows` nulls.
fn empty_text(rows: usize) -> (Values, Option<Vec<bool>>) {
    let mut text = Text::with_capacity(rows, 0);
    for _ in 0..rows {
        text.push("");
    }
    (Values::Text(text), Some(vec![false; rows]))
}

/// What a file's writer opens with, known only once the recording's first record has
/// settled `TIME_STAMP`'s kind (L2-WRT-030): so a writer opens at its first row group, or at
/// the finish of a file with none.
struct Header {
    fields: Vec<Field>,
    /// The footer's key-value metadata, in order.
    metadata: Vec<(String, String)>,
    /// Whether `TIME_STAMP` is a timestamp rather than a plain integer.
    timestamp: bool,
}

/// Work for an encoding thread: open the writer, then encode row groups.
enum Job {
    Open(Header),
    Group(Batch),
}

/// Where a [`Sink`]'s row groups are encoded: on the calling thread, or on a thread of the
/// sink's own, which encodes one row group while the calling thread decodes the next.
enum Encoder<'s, W: Write + Send> {
    /// The calling thread's encoder, before its writer has opened.
    Unopened(W),
    /// Boxed: tablekit's writer keeps its conversion scratch inline (since tablekit 0.10.0),
    /// and the enum would otherwise be its size in every state.
    Here(Box<ParquetWriter<W>>),
    Thread {
        /// Jobs for the thread. Bounded at one waiting, so memory stays at about three row
        /// groups: one gathering, one waiting, one being encoded.
        jobs: mpsc::SyncSender<Job>,
        thread: ScopedJoinHandle<'s, Result<ParquetWriter<W>, TableError>>,
    },
}

/// One Parquet output: its encoder, the row group being gathered, and the rows written.
struct Sink<'s, W: Write + Send> {
    /// `None` only after the encoding thread stopped on an error, which was returned.
    encoder: Option<Encoder<'s, W>>,
    rows: Rows,
    /// Rows per row group, at least 1.
    group_rows: usize,
    written: u64,
    destination: String,
    options: ParquetOptions,
    /// The tablekit profile that types the columns (L2-WRT-031).
    profile: &'static Profile,
    /// Threads encoding a row group's columns (L2-WRT-029).
    column_workers: NonZeroUsize,
    /// Whether the writer has been opened (sent its [`Header`]).
    opened: bool,
    /// The opened header's [`Header::timestamp`].
    timestamp: bool,
}

/// tablekit's options for `settings`, the rest left at tablekit's defaults.
fn table_options(settings: &ParquetSettings) -> ParquetOptions {
    ParquetOptions {
        compression: match settings.compression {
            ParquetCompression::Snappy => tablekit_parquet::ParquetCompression::Snappy,
            ParquetCompression::Zstd => tablekit_parquet::ParquetCompression::Zstd,
            ParquetCompression::Gzip => tablekit_parquet::ParquetCompression::Gzip,
            ParquetCompression::None => tablekit_parquet::ParquetCompression::None,
        },
        ..ParquetOptions::default()
    }
}

/// tablekit's built-in profile for `profile`; the `sql` subcommand types its columns with
/// the same one. Both are built in, so the lookup cannot miss;
/// a test pins that, and the default stands in rather than a panic.
pub(crate) fn table_profile(profile: ParquetProfile) -> &'static Profile {
    Profile::lookup(profile.id()).unwrap_or_else(Profile::builtin)
}

/// The column workers a file's encoder uses (L2-WRT-029): `settings.column_workers`, clamped
/// to its range, when the run starts threads; one when it starts none (`--threads 0`,
/// L2-WRT-027).
fn column_workers(settings: &ParquetSettings, threaded: bool) -> NonZeroUsize {
    if !threaded {
        return NonZeroUsize::MIN;
    }
    NonZeroUsize::new(
        settings
            .column_workers
            .clamp(PARQUET_COLUMN_WORKERS_MIN, PARQUET_COLUMN_WORKERS_MAX),
    )
    .unwrap_or(NonZeroUsize::MIN)
}

/// A writer for `out` that opens with `header`, typed by `profile`: field IDs in column
/// order when the profile numbers its fields.
fn open_writer<W: Write + Send>(
    out: W,
    header: Header,
    options: &ParquetOptions,
    profile: &Profile,
    column_workers: NonZeroUsize,
) -> Result<ParquetWriter<W>, TableError> {
    ParquetWriter::new_with_target(
        out,
        header.fields,
        options,
        profile,
        ParquetProfileOptions::default().with_metadata(header.metadata),
    )
    .map(|writer| writer.with_column_workers(column_workers))
}

impl<'s, W: Write + Send + 's> Sink<'s, W> {
    /// A sink writing to `out`, encoding on a thread of its own when `scope` is given.
    fn new<'e>(
        out: W,
        destination: String,
        settings: &ParquetSettings,
        scope: Option<&'s thread::Scope<'s, 'e>>,
    ) -> Self {
        let options = table_options(settings);
        let profile = table_profile(settings.profile);
        let column_workers = column_workers(settings, scope.is_some());
        let encoder = match scope {
            None => Encoder::Unopened(out),
            Some(scope) => {
                let (jobs, received) = mpsc::sync_channel::<Job>(1);
                let thread_options = options.clone();
                let thread = scope.spawn(move || {
                    let mut out = Some(out);
                    let mut writer = None;
                    for job in received {
                        match job {
                            Job::Open(header) => {
                                if let Some(out) = out.take() {
                                    writer = Some(open_writer(
                                        out,
                                        header,
                                        &thread_options,
                                        profile,
                                        column_workers,
                                    )?);
                                }
                            }
                            Job::Group(batch) => {
                                if let Some(writer) = writer.as_mut() {
                                    writer.write(&batch)?;
                                }
                            }
                        }
                    }
                    writer.ok_or_else(|| {
                        TableError::Format("the Parquet writer was never opened".into())
                    })
                });
                Encoder::Thread { jobs, thread }
            }
        };
        Self {
            encoder: Some(encoder),
            rows: Rows::new(),
            group_rows: settings.row_group_rows.max(1),
            written: 0,
            destination,
            options,
            profile,
            column_workers,
            opened: false,
            timestamp: false,
        }
    }

    fn push(&mut self, msg: &MieMessage, time: i64, clock: &Clock<'_>) -> MieResult<()> {
        self.rows.push(msg, time);
        if self.rows.len == self.group_rows {
            self.write_row_group(clock)?;
        }
        Ok(())
    }

    /// The error that stopped the encoding thread, or the generic one.
    fn failure(&mut self) -> MieError {
        self.take_writer()
            .err()
            .unwrap_or_else(|| stopped(&self.destination))
    }

    /// Open the writer with `clock`'s header, once.
    fn open(&mut self, clock: &Clock<'_>) -> MieResult<()> {
        if self.opened {
            return Ok(());
        }
        self.opened = true;
        let header = header(clock, self.profile);
        self.timestamp = header.timestamp;
        match self.encoder.take() {
            Some(Encoder::Unopened(out)) => {
                let writer = open_writer(
                    out,
                    header,
                    &self.options,
                    self.profile,
                    self.column_workers,
                )
                .map_err(|e| table_error(&self.destination, e))?;
                self.encoder = Some(Encoder::Here(Box::new(writer)));
            }
            Some(Encoder::Thread { jobs, thread }) => {
                let sent = jobs.send(Job::Open(header)).is_ok();
                self.encoder = Some(Encoder::Thread { jobs, thread });
                if !sent {
                    return Err(self.failure());
                }
            }
            other => {
                self.encoder = other;
                return Err(self.failure());
            }
        }
        Ok(())
    }

    /// Hand the rows gathered so far to the encoder as one row group.
    fn write_row_group(&mut self, clock: &Clock<'_>) -> MieResult<()> {
        if self.rows.len == 0 {
            return Ok(());
        }
        self.open(clock)?;
        let batch = self
            .rows
            .take_batch(self.timestamp)
            .map_err(|e| table_error(&self.destination, e))?;
        let rows = batch.rows() as u64;
        match &mut self.encoder {
            Some(Encoder::Here(writer)) => writer
                .write(&batch)
                .map_err(|e| table_error(&self.destination, e))?,
            Some(Encoder::Thread { jobs, .. }) => {
                if jobs.send(Job::Group(batch)).is_err() {
                    // The thread stopped on an error: report it.
                    return Err(self.failure());
                }
            }
            _ => return Err(self.failure()),
        }
        self.written += rows;
        Ok(())
    }

    /// The writer, every row group handed to it encoded: from the thread, once it has
    /// encoded the last one, or the error that stopped it.
    fn take_writer(&mut self) -> MieResult<ParquetWriter<W>> {
        match self.encoder.take() {
            Some(Encoder::Here(writer)) => Ok(*writer),
            Some(Encoder::Thread { jobs, thread }) => {
                drop(jobs);
                match thread.join() {
                    Ok(done) => done.map_err(|e| table_error(&self.destination, e)),
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            }
            Some(Encoder::Unopened(_)) | None => Err(stopped(&self.destination)),
        }
    }

    /// Write the last row group and the footer; the caller commits the file.
    fn finish(mut self, clock: &Clock<'_>) -> MieResult<u64> {
        self.write_row_group(clock)?;
        self.open(clock)?;
        self.take_writer()?
            .finish()
            .map_err(|e| table_error(&self.destination, e))?;
        Ok(self.written)
    }
}

/// The error of a sink used after its encoder failed, which the decoder's writers never do.
#[cold]
fn stopped(destination: &str) -> MieError {
    table_error(
        destination,
        TableError::Format("the Parquet encoder had already stopped".into()),
    )
}

/// A tablekit error as the writer error the CLI classifies (L2-WRT-024). An I/O error keeps
/// its kind -- a full disk is still a full disk; anything else is the Parquet writer refusing
/// the data, which the decoder's fixed schema never causes.
#[cold]
fn table_error(destination: &str, e: TableError) -> MieError {
    let source = match e {
        TableError::Io(io) => io,
        other => io::Error::other(other.to_string()),
    };
    MieError::WriterError {
        destination: destination.to_owned(),
        source,
    }
}

/// Stream `messages` to a Parquet file at `output`, every record in one file with its
/// `ERROR` / `ERROR_CODE` populated (the inline error mode).
///
/// The safety rules are [`super::write_csv`]'s: the same pre-flight (L2-WRT-014,
/// L2-WRT-017), a temp file committed only on success (no-replace under `no_clobber`,
/// L2-WRT-023), and `<output>.partial` under `allow_partial` (L2-WRT-016). Parquet has no
/// standard-output form: it is written to a file or not at all.
///
/// Row groups are encoded on a thread of their own while the next is decoded, with
/// [`super::default_threads`] as the thread count (`0` encodes on this thread); the file is
/// the same either way.
///
/// # Errors
///
/// As [`super::write_csv`] with a path.
pub fn write_parquet<I>(
    messages: I,
    output: &Path,
    opts: WriteOptions,
    parquet: ParquetSettings,
) -> MieResult<WriteOutcome>
where
    I: IntoIterator<Item = MieResult<MieMessage>>,
{
    write_parquet_threaded(
        messages,
        output,
        opts,
        &parquet,
        super::default_threads(),
        None,
    )
}

/// [`write_parquet`] with the CLI's thread count (`--threads`, L2-WRT-027): `0` encodes on the
/// calling thread, any other count on one thread per output file. The file is identical at
/// every count. `start` is the recording's first timestamp, which the CLI's reader sets before
/// any filter sees it ([`Clock`]).
pub(crate) fn write_parquet_threaded<I>(
    messages: I,
    output: &Path,
    opts: WriteOptions,
    parquet: &ParquetSettings,
    threads: usize,
    start: Option<&crate::timebase::RecordingTime>,
) -> MieResult<WriteOutcome>
where
    I: IntoIterator<Item = MieResult<MieMessage>>,
{
    preflight_output(output, false, &opts)?;
    let mut atomic = AtomicCsvFile::create(output.to_path_buf())?.no_clobber(opts.no_clobber);
    let (count, partial_info) = thread::scope(|scope| {
        let scope = (threads > 0).then_some(scope);
        let mut sink = Sink::new(&mut atomic, output.display().to_string(), parquet, scope);
        let mut clock = Clock::new(&parquet.time, start);
        let streamed = messages.into_iter().try_for_each(|m| {
            let m = m?;
            let time = time_value(&mut clock, &m)?;
            sink.push(&m, time, &clock)
        });
        let streamed = streamed.and_then(|()| settle(&mut clock));
        clock.report();
        let partial_info = partial_or_fail(streamed, opts.allow_partial)?;
        MieResult::Ok((sink.finish(&clock)?, partial_info))
    })?;
    commit_single_output(atomic, output, count, partial_info)
}

/// Stream `messages` to two Parquet files: clean records to `output`, errored and spurious
/// ones to `<stem>_errors<suffix>` (the separate error mode), committed main first
/// (L2-WRT-019).
///
/// The errors file is committed only if an error row was written, as the CSV's is; its temp
/// file exists for the run and is removed otherwise.
///
/// # Errors
///
/// As [`super::write_csv_split`].
pub fn write_parquet_split<I>(
    messages: I,
    output: &Path,
    opts: WriteOptions,
    parquet: ParquetSettings,
) -> MieResult<WriteOutcome>
where
    I: IntoIterator<Item = MieResult<MieMessage>>,
{
    write_parquet_split_threaded(
        messages,
        output,
        opts,
        &parquet,
        super::default_threads(),
        None,
    )
}

/// [`write_parquet_split`] with the CLI's thread count; see [`write_parquet_threaded`].
pub(crate) fn write_parquet_split_threaded<I>(
    messages: I,
    output: &Path,
    opts: WriteOptions,
    parquet: &ParquetSettings,
    threads: usize,
    start: Option<&crate::timebase::RecordingTime>,
) -> MieResult<WriteOutcome>
where
    I: IntoIterator<Item = MieResult<MieMessage>>,
{
    preflight_output(output, true, &opts)?;
    let error_path = error_path_for(output);
    let mut main_atomic = AtomicCsvFile::create(output.to_path_buf())?.no_clobber(opts.no_clobber);
    let mut errors_atomic = AtomicCsvFile::create(error_path.clone())?.no_clobber(opts.no_clobber);
    let (normal_count, error_count, partial_info) = thread::scope(|scope| {
        let scope = (threads > 0).then_some(scope);
        let mut main = Sink::new(
            &mut main_atomic,
            output.display().to_string(),
            parquet,
            scope,
        );
        let mut errors = Sink::new(
            &mut errors_atomic,
            error_path.display().to_string(),
            parquet,
            scope,
        );
        // One clock for both files, so they hold the same kind of value.
        let mut clock = Clock::new(&parquet.time, start);
        let streamed = messages.into_iter().try_for_each(|m| {
            let m = m?;
            let time = time_value(&mut clock, &m)?;
            if m.error_label().is_empty() {
                main.push(&m, time, &clock)
            } else {
                errors.push(&m, time, &clock)
            }
        });
        let streamed = streamed.and_then(|()| settle(&mut clock));
        clock.report();
        let partial_info = partial_or_fail(streamed, opts.allow_partial)?;
        let error_rows = errors.written + errors.rows.len as u64;
        let n_errors = if error_rows > 0 {
            errors.finish(&clock)?
        } else {
            0
        };
        MieResult::Ok((main.finish(&clock)?, n_errors, partial_info))
    })?;
    commit_split_outputs(
        SplitCommit {
            main_atomic,
            // No error row: the temp is dropped, and removed, uncommitted.
            errors_atomic: (error_count > 0).then_some(errors_atomic),
            output,
            error_path: &error_path,
            normal_count,
            error_count,
        },
        partial_info,
    )
}

#[cfg(test)]
mod tests {
    use super::super::tests::{error_msg, sample_msg};
    use super::*;
    use crate::models::{DeltaSeconds, IrigTimestamp, Timestamp};
    use crate::timebase::TimeSettings;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tablekit::Value;

    /// A threaded run's encoder uses the configured column workers, clamped to
    /// `[1, 16]`; a run that starts no threads uses one, whatever is configured. The
    /// default is the host's, between 1 and 8.
    /// Requirements: L2-WRT-029, L2-WRT-027
    #[test]
    fn column_workers_follow_the_setting_only_when_threaded() {
        let with = |n: usize| ParquetSettings {
            column_workers: n,
            ..ParquetSettings::default()
        };
        for (n, want) in [(1, 1), (3, 3), (16, 16), (0, 1), (99, 16)] {
            assert_eq!(column_workers(&with(n), true).get(), want, "{n}");
            assert_eq!(column_workers(&with(n), false).get(), 1, "{n} unthreaded");
        }
        let default = ParquetSettings::default().column_workers;
        assert!((1..=8).contains(&default), "{default}");
        assert_eq!(default, super::super::default_parquet_column_workers());
    }

    /// A fresh, empty directory for one test, so what it leaves can be listed.
    fn scratch() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "aero1553-parquet-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The names in `dir`, sorted.
    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn opts() -> WriteOptions {
        WriteOptions::default()
    }

    /// Records of every shape a cell can take: words from none to 32, a record without a
    /// Command Word, errored rows, a `MUX` and none, an uncalibrated `DELTA`.
    fn varied(n: u32) -> Vec<MieMessage> {
        let mux = Arc::new("aa".to_string());
        (0..n)
            .map(|i| {
                let mut m = if i % 7 == 3 {
                    error_msg()
                } else {
                    sample_msg()
                };
                let words: Vec<u16> = (0..i % 33)
                    .map(|w| {
                        u16::try_from(w).unwrap().wrapping_mul(0x1F3D)
                            ^ u16::try_from(i % 0x1_0000).unwrap()
                    })
                    .collect();
                m.data_words = crate::models::DataWords::from_slice(&words);
                if let Timestamp::Irig(t) = &mut m.timestamp {
                    t.microsecond = i * 37 % 1_000_000;
                    t.day = 1 + (i % 366) as u16;
                }
                m.delta = if i % 5 == 0 {
                    DeltaSeconds::NONE
                } else {
                    DeltaSeconds::new(f64::from(i) * 1.000_000_5e-6)
                };
                if i % 11 == 0 {
                    m.command_word = None;
                }
                if i % 2 == 0 {
                    m.mux = Some(Arc::clone(&mux));
                }
                m
            })
            .collect()
    }

    /// A batch cell as the CSV writes it: the words in four hexadecimal digits, `DELTA` to
    /// six decimals, a null as an empty cell.
    fn as_csv(name: &str, value: Value<'_>) -> String {
        match value {
            Value::Missing => String::new(),
            Value::U16(v) => format!("{v:04X}"),
            Value::U8(v) => v.to_string(),
            Value::I64(v) => {
                assert_eq!(name, "TIME_STAMP");
                v.to_string()
            }
            Value::F64(v) => {
                assert_eq!(name, "DELTA");
                format!("{v:.6}")
            }
            Value::Text(t) => {
                assert!(!t.is_empty(), "{name}: an empty string, not a null");
                t.to_string()
            }
            other => panic!("{name}: unexpected {other:?}"),
        }
    }

    /// Every cell of a row group is the CSV's cell for the same record, typed, and null
    /// exactly where the CSV's is empty -- over every cell shape, and through a row group
    /// boundary (`take_batch` leaves the columns empty for the next).
    /// Requirements: L1-OUT-005, L2-WRT-029
    #[test]
    fn row_group_cells_are_the_csv_cells() {
        let msgs = varied(2_000);
        let mut rows = Rows::new();
        for chunk in msgs.chunks(700) {
            for (r, m) in chunk.iter().enumerate() {
                rows.push(m, i64::try_from(r).unwrap() * 3 - 7);
            }
            let batch = rows.take_batch(false).unwrap();
            assert_eq!(rows.len, 0);
            assert_eq!(batch.rows(), chunk.len());
            let names: Vec<_> = batch.columns().iter().map(Column::name).collect();
            assert_eq!(names.join(","), super::super::CSV_HEADER.trim_end());
            for (r, m) in chunk.iter().enumerate() {
                let mut csv = Vec::new();
                super::super::render_message(
                    &mut csv,
                    m,
                    crate::models::TimeRender::doy(),
                    None,
                    None,
                )
                .unwrap();
                let csv = String::from_utf8(csv).unwrap();
                let mut want: Vec<String> = csv.trim_end().split(',').map(str::to_string).collect();
                // TIME_STAMP is the value pushed; [`Clock`]'s tests check what it holds.
                want[0] = (i64::try_from(r).unwrap() * 3 - 7).to_string();
                let got: Vec<String> = batch
                    .columns()
                    .iter()
                    .map(|c| as_csv(c.name(), c.value(r)))
                    .collect();
                assert_eq!(got, want, "row {r}");
            }
        }
    }

    /// The clock resolves the kind from the recording's start when the caller noted one, and
    /// from the first record written otherwise; both files of a split share it.
    /// Requirements: L2-WRT-030
    #[test]
    fn the_clock_starts_at_the_recording_start() {
        use crate::timebase::{TimeAnchor, TimeStampKind};
        let m = sample_msg(); // calendar-locked IRIG
        let Timestamp::Irig(t) = m.timestamp else {
            panic!("sample_msg is IRIG")
        };
        let us = (i64::from(t.day) - 1) * 86_400_000_000
            + (i64::from(t.hour) * 3_600 + i64::from(t.minute) * 60 + i64::from(t.second))
                * 1_000_000
            + i64::from(t.microsecond % 1_000_000);

        let none = TimeSettings::default();
        let mut clock = Clock::new(&none, None);
        assert_eq!(time_value(&mut clock, &m).unwrap(), us);
        assert_eq!(clock.kind(), Some(TimeStampKind::IrigUsOfYear));

        // 2024-01-01T00:00:00Z is 19723 days after the epoch.
        let year = TimeSettings {
            year: Some(2024),
            ..TimeSettings::default()
        };
        let mut clock = Clock::new(&year, None);
        assert_eq!(
            time_value(&mut clock, &m).unwrap(),
            19_723 * 86_400_000_000 + us
        );

        // A freerun start, noted by the reader before a filter dropped it, makes the file
        // anchored at that record, and the record written is measured from it.
        let mut early = t;
        early.freerun = true;
        early.second = early.second.saturating_sub(1);
        let mut written = m.clone();
        let mut late = t;
        late.freerun = true;
        written.timestamp = Timestamp::Irig(late);
        let anchored = TimeSettings {
            anchor: Some(TimeAnchor::parse("2026-07-11T15:00:00Z").unwrap()),
            ..TimeSettings::default()
        };
        let start = crate::timebase::RecordingTime::default();
        let mut first = m.clone();
        first.timestamp = Timestamp::Irig(early);
        start.note(&first);
        let mut clock = Clock::new(&anchored, Some(&start));
        let anchor = TimeAnchor::parse("2026-07-11T15:00:00Z")
            .unwrap()
            .utc_micros();
        let gap = if t.second == 0 { 0 } else { 1_000_000 };
        assert_eq!(time_value(&mut clock, &written).unwrap(), anchor + gap);
        // An empty cell -- the caller noted nothing -- falls back to the first written.
        let empty = crate::timebase::RecordingTime::default();
        let mut clock = Clock::new(&anchored, Some(&empty));
        assert_eq!(time_value(&mut clock, &written).unwrap(), anchor);
    }

    /// A record the year cannot place fails the decode, which commits nothing and leaves
    /// no temp; so does an anchor on a calendar-locked recording.
    /// Requirements: L2-WRT-030, L2-WRT-026
    #[test]
    fn time_failure_commits_nothing() {
        let mut bad = sample_msg();
        if let Timestamp::Irig(t) = &mut bad.timestamp {
            *t = IrigTimestamp { day: 366, ..*t };
        }
        let dir = scratch();
        let dest = dir.join("out.parquet");
        let settings = ParquetSettings {
            time: TimeSettings {
                year: Some(2023),
                ..TimeSettings::default()
            },
            ..ParquetSettings::default()
        };
        let msgs = vec![Ok(sample_msg()), Ok(bad)];
        let e = write_parquet(msgs, &dest, opts(), settings).unwrap_err();
        assert!(matches!(e, MieError::TimeStampUnavailable { .. }), "{e:?}");
        assert_eq!(listing(&dir), Vec::<String>::new());

        let settings = ParquetSettings {
            time: TimeSettings {
                anchor: Some(crate::timebase::TimeAnchor::parse("2026-07-11T15:00:00Z").unwrap()),
                ..TimeSettings::default()
            },
            ..ParquetSettings::default()
        };
        let e = write_parquet(vec![Ok(sample_msg())], &dest, opts(), settings).unwrap_err();
        let MieError::TimeStampUnavailable { detail } = e else {
            panic!("{e:?}")
        };
        assert!(detail.contains("calendar-locked"), "{detail}");
        assert_eq!(listing(&dir), Vec::<String>::new());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The file is the same, byte for byte, at every thread count, over several row
    /// groups and a short last one; it is a Parquet file, header and footer.
    /// Requirements: L2-WRT-029, L2-WRT-027, L3-RS-022
    #[test]
    fn identical_at_every_thread_count() {
        let rows = super::super::DEFAULT_PARQUET_ROW_GROUP_ROWS * 2 + 123;
        let msgs = varied(u32::try_from(rows).unwrap());
        let dir = scratch();
        let mut files = Vec::new();
        for threads in [0, 1, 3] {
            let dest = dir.join(format!("t{threads}.parquet"));
            let outcome = write_parquet_threaded(
                msgs.iter().cloned().map(Ok),
                &dest,
                opts(),
                &ParquetSettings::default(),
                threads,
                None,
            )
            .unwrap();
            assert_eq!(outcome.normal_count, rows as u64);
            files.push(std::fs::read(&dest).unwrap());
        }
        assert!(files[0].starts_with(b"PAR1") && files[0].ends_with(b"PAR1"));
        assert!(
            files.iter().all(|f| *f == files[0]),
            "files differ by thread count"
        );
        assert_eq!(listing(&dir), ["t0.parquet", "t1.parquet", "t3.parquet"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--separate-errors`: the clean rows to the destination, the errored ones to
    /// `_errors`, which exists only when it has a row.
    /// Requirements: L2-WRT-029, L2-WRT-019
    #[test]
    fn split_writes_the_errors_file_only_with_error_rows() {
        for threads in [0, 2] {
            let dir = scratch();
            let dest = dir.join("out.parquet");
            let msgs = vec![Ok(sample_msg()), Ok(error_msg()), Ok(sample_msg())];
            let outcome = write_parquet_split_threaded(
                msgs,
                &dest,
                opts(),
                &ParquetSettings::default(),
                threads,
                None,
            )
            .unwrap();
            assert_eq!((outcome.normal_count, outcome.error_count), (2, 1));
            assert_eq!(listing(&dir), ["out.parquet", "out_errors.parquet"]);

            let dir = scratch();
            let dest = dir.join("out.parquet");
            let outcome = write_parquet_split_threaded(
                vec![Ok(sample_msg())],
                &dest,
                opts(),
                &ParquetSettings::default(),
                threads,
                None,
            )
            .unwrap();
            assert_eq!((outcome.normal_count, outcome.error_count), (1, 0));
            assert_eq!(listing(&dir), ["out.parquet"], "threads={threads}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// `--allow-partial`: an unrecoverable sync loss commits the rows before it as a
    /// complete Parquet file at `<destination>.partial`, and touches nothing else.
    /// Requirements: L2-WRT-029, L2-WRT-016
    #[test]
    fn partial_is_a_complete_file() {
        for threads in [0, 2] {
            let dir = scratch();
            let dest = dir.join("out.parquet");
            let msgs = vec![
                Ok(sample_msg()),
                Ok(error_msg()),
                Err(MieError::UnrecoverableSyncLoss {
                    offset: 0x40,
                    sync_losses: 1,
                }),
            ];
            let opts = WriteOptions {
                allow_partial: true,
                ..opts()
            };
            let outcome = write_parquet_threaded(
                msgs,
                &dest,
                opts,
                &ParquetSettings::default(),
                threads,
                None,
            )
            .unwrap();
            let partial = outcome.partial.unwrap();
            assert_eq!(partial.main_path, dir.join("out.parquet.partial"));
            assert_eq!(outcome.normal_count, 2);
            let bytes = std::fs::read(&partial.main_path).unwrap();
            assert!(bytes.starts_with(b"PAR1") && bytes.ends_with(b"PAR1"));
            assert_eq!(listing(&dir), ["out.parquet.partial"]);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Without `--allow-partial` the same stream fails and commits nothing; under
    /// `--no-clobber` an existing destination is refused and left as it was.
    /// Requirements: L2-WRT-029, L2-WRT-017
    #[test]
    fn failures_commit_nothing() {
        let dir = scratch();
        let dest = dir.join("out.parquet");
        let msgs = vec![
            Ok(sample_msg()),
            Err(MieError::UnrecoverableSyncLoss {
                offset: 0x40,
                sync_losses: 1,
            }),
        ];
        assert!(write_parquet(msgs, &dest, opts(), ParquetSettings::default()).is_err());
        assert_eq!(listing(&dir), Vec::<String>::new());

        std::fs::write(&dest, b"keep").unwrap();
        let opts = WriteOptions {
            no_clobber: true,
            ..opts()
        };
        let e = write_parquet(
            vec![Ok(sample_msg())],
            &dest,
            opts,
            ParquetSettings::default(),
        )
        .unwrap_err();
        assert!(matches!(e, MieError::ClobberRefused { .. }), "{e:?}");
        assert_eq!(std::fs::read(&dest).unwrap(), b"keep");
        assert_eq!(listing(&dir), ["out.parquet"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A row group holds `row_group_rows` records: the sink hands one to the encoder each
    /// time that many are gathered, and the last, short one at the finish.
    /// Requirements: L2-WRT-029
    #[test]
    fn row_groups_hold_the_configured_rows() {
        for threads in [0, 1] {
            thread::scope(|scope| {
                let settings = ParquetSettings {
                    row_group_rows: 10,
                    ..ParquetSettings::default()
                };
                let scope = (threads > 0).then_some(scope);
                let time = TimeSettings::default();
                let clock = Clock::new(&time, None);
                let mut sink = Sink::new(Vec::new(), "mem".into(), &settings, scope);
                for (i, m) in varied(25).iter().enumerate() {
                    sink.push(m, 0, &clock).unwrap();
                    assert_eq!(sink.written, (i as u64 + 1) / 10 * 10, "after row {i}");
                }
                assert_eq!(sink.rows.len, 5);
                assert_eq!(sink.finish(&clock).unwrap(), 25);
            });
        }
        // 0 is refused by the configuration; a caller passing it gets one-row groups.
        let settings = ParquetSettings {
            row_group_rows: 0,
            ..ParquetSettings::default()
        };
        let sink = Sink::<Vec<u8>>::new(Vec::new(), "mem".into(), &settings, None);
        assert_eq!(sink.group_rows, 1);
    }

    /// Every compression writes a whole file, identical at every thread count, and each
    /// writes different bytes -- the choice reaches the encoder.
    /// Requirements: L2-WRT-029
    #[test]
    fn every_compression_writes_a_file() {
        let msgs = varied(3_000);
        let dir = scratch();
        let mut by_codec = Vec::new();
        for compression in ParquetCompression::ALL {
            let settings = ParquetSettings {
                compression,
                row_group_rows: 1_000,
                ..ParquetSettings::default()
            };
            let mut files = Vec::new();
            for threads in [0, 2] {
                let dest = dir.join(format!("{}-{threads}.parquet", compression.as_str()));
                let outcome = write_parquet_threaded(
                    msgs.iter().cloned().map(Ok),
                    &dest,
                    opts(),
                    &settings,
                    threads,
                    None,
                )
                .unwrap();
                assert_eq!(outcome.normal_count, 3_000);
                files.push(std::fs::read(&dest).unwrap());
            }
            assert!(files[0].starts_with(b"PAR1") && files[0].ends_with(b"PAR1"));
            assert!(
                files[0] == files[1],
                "{compression:?} differs by thread count"
            );
            by_codec.push(files.swap_remove(0));
        }
        for (i, a) in by_codec.iter().enumerate() {
            for b in &by_codec[i + 1..] {
                assert!(a != b, "two compressions wrote the same bytes");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
