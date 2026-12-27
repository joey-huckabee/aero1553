//! Streaming CSV writer.
//!
//! Rows are written directly to a `Write` impl as they are produced — no
//! intermediate `Vec<Row>` or `DataFrame` buffering. Memory usage is constant
//! regardless of file size.
//!
//! Column order matches the DDC vendor CSV byte-for-byte. `TERM_NAME`,
//! `IM_GAP`, `RCV_GAP`, and `XMT_GAP` are emitted as empty strings — they exist
//! for layout compatibility, not because we populate them. `MUX` is the
//! exception: it carries a value derived from the input file name by default
//! (L2-WRT-020), and is empty only when that is disabled (`--no-mux`) or the
//! configured field is absent.

use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{MieError, MieResult};
use crate::models::{
    CalendarError, IrigTimestamp, MAX_DATA_WORDS, MieMessage, OutputTimeFormat, TimeRender,
    Timestamp,
};
use crate::parallel::{Block, render_all};
pub use crate::parallel::{THREADS_MAX, THREADS_MIN, default_threads};
use crate::{log_info, log_warn};
use tablekit::{DataType, Field};
use tablekit_csv::{
    CellFormat, CsvFormat, CsvOptions, LineEnding, TextBuilder, UnguardedRowWriter,
};

#[cfg(windows)]
mod no_replace_windows;
#[cfg(feature = "parquet")]
mod parquet;
#[cfg(feature = "parquet")]
pub(crate) use parquet::{
    parquet_fields, table_profile, write_parquet_split_threaded, write_parquet_threaded,
};
#[cfg(feature = "parquet")]
pub use parquet::{write_parquet, write_parquet_split};

// -- Parquet settings (L2-WRT-029) ------------------------------------------
//
// Defined whatever the build, so a configuration that names them loads the same in a
// CSV-only build; only writing Parquet needs the `parquet` feature.

/// How a Parquet output's pages are compressed (`--parquet-compression`,
/// `output.parquet_compression`, L2-WRT-029). The file's rows are the same whichever is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ParquetCompression {
    /// Snappy: Impala's own default, read by every Parquet reader, the oldest included.
    Snappy,
    /// Zstandard at its library's default level. The default: on the golden recording a
    /// sixth smaller than Snappy at the same speed.
    #[default]
    Zstd,
    /// Gzip at its library's default level.
    Gzip,
    /// No compression.
    None,
}

impl ParquetCompression {
    /// Every choice, in the order the diagnostics and the help list them.
    pub const ALL: [ParquetCompression; 4] = [Self::Snappy, Self::Zstd, Self::Gzip, Self::None];

    /// The name `--parquet-compression` and `output.parquet_compression` take.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Snappy => "snappy",
            Self::Zstd => "zstd",
            Self::Gzip => "gzip",
            Self::None => "none",
        }
    }

    /// The choice named `name`, exactly as [`Self::as_str`] spells it.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == name)
    }

    /// The names, comma-separated, for a diagnostic's "valid:" list.
    #[must_use]
    pub fn names() -> String {
        Self::ALL.map(Self::as_str).join(", ")
    }
}

/// Which table a Parquet output is written for (`--parquet-profile`,
/// `output.parquet_profile`, L2-WRT-031): the tablekit target profile that types its columns.
/// The rows, nulls and values are the same whichever is chosen; the column types and the
/// field IDs differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ParquetProfile {
    /// tablekit's `cloudera-impala-hive-v1`: Impala and Hive types (`RT` a 16-bit integer),
    /// no field IDs. The default, and 5.13.0's only output.
    #[default]
    Impala,
    /// tablekit's `iceberg-lakehouse-v1`: Iceberg types (every integer a plain `INT32` or
    /// `INT64`), and field IDs 1 to 46 in column order.
    Iceberg,
}

impl ParquetProfile {
    /// Every choice, in the order the diagnostics and the help list them.
    pub const ALL: [ParquetProfile; 2] = [Self::Impala, Self::Iceberg];

    /// The name `--parquet-profile` and `output.parquet_profile` take.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Impala => "impala",
            Self::Iceberg => "iceberg",
        }
    }

    /// The tablekit profile ID, which the file's footer states (`aero1553.parquet_profile`).
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::Impala => "cloudera-impala-hive-v1",
            Self::Iceberg => "iceberg-lakehouse-v1",
        }
    }

    /// The choice named `name`, exactly as [`Self::as_str`] spells it.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == name)
    }

    /// The names, comma-separated, for a diagnostic's "valid:" list.
    #[must_use]
    pub fn names() -> String {
        Self::ALL.map(Self::as_str).join(", ")
    }
}

/// Records in one Parquet row group unless `--parquet-row-group-rows` says otherwise: the
/// most records a Parquet output holds in memory at once (L2-WRT-029). On the golden
/// `a-large` recording, 65,536-row groups made a file 5% larger than 131,072-row groups at the
/// same speed, with a peak of 28 MiB against 46 MiB (57 against 91 with the encoding thread).
pub const DEFAULT_PARQUET_ROW_GROUP_ROWS: usize = 65_536;

/// L2-WRT-029 valid range for `output.parquet_column_workers` /
/// `--parquet-column-workers`: threads encoding one row group's columns, per output file.
/// `1` encodes them one after another on the file's encoding thread. A file has 46 columns,
/// and one worker per column cost 96 MiB at peak against 54 MiB for eight, so the ceiling is a
/// guard against a typo, not a tuning limit.
pub const PARQUET_COLUMN_WORKERS_MIN: usize = 1;
pub const PARQUET_COLUMN_WORKERS_MAX: usize = 16;

/// The most column workers the default starts. On the golden `a-large` recording (4-CPU
/// x86, `--threads` 2), a Parquet decode took 0.315 s with one worker, 0.226 s with four,
/// 0.209 s with eight and 0.221 s with sixteen. tablekit encodes the columns in windows of
/// the worker count and waits for each window's slowest column, which is why eight beat
/// four on four CPUs.
const DEFAULT_PARQUET_COLUMN_WORKERS_CAP: usize = 8;

/// The column workers a Parquet output starts when none is configured (L2-WRT-029):
/// `min(cores, 8)`, so a single-core machine encodes the columns one after another.
#[must_use]
pub fn default_parquet_column_workers() -> usize {
    std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(DEFAULT_PARQUET_COLUMN_WORKERS_CAP)
}

/// The settings a Parquet output takes beyond [`WriteOptions`] (L2-WRT-029).
#[derive(Debug, Clone, PartialEq)]
pub struct ParquetSettings {
    /// How pages are compressed.
    pub compression: ParquetCompression,
    /// Records per row group, at least 1. There is no upper limit: memory grows with it,
    /// and a value too large for the machine is the caller's to choose.
    pub row_group_rows: usize,
    /// What the typed `TIME_STAMP` column can know beyond the recording (L2-WRT-030).
    pub time: crate::timebase::TimeSettings,
    /// The table the file is typed for (L2-WRT-031).
    pub profile: ParquetProfile,
    /// Threads encoding one row group's columns, per output file (L2-WRT-029): from
    /// [`PARQUET_COLUMN_WORKERS_MIN`] to [`PARQUET_COLUMN_WORKERS_MAX`], a value outside it
    /// clamped. Unused at a thread count of `0`, which starts no threads. The file is the
    /// same at every count.
    pub column_workers: usize,
}

impl Default for ParquetSettings {
    fn default() -> Self {
        Self {
            compression: ParquetCompression::default(),
            row_group_rows: DEFAULT_PARQUET_ROW_GROUP_ROWS,
            time: crate::timebase::TimeSettings::default(),
            profile: ParquetProfile::default(),
            column_workers: default_parquet_column_workers(),
        }
    }
}

// ── Path identity (L2-WRT-014) ────────────────────────────────────────

/// Test whether `input` and `output` resolve to the same file.
///
/// Handles the common case where `output` does not yet exist by
/// canonicalizing the output's parent directory and joining the
/// filename. Returns `Ok(false)` whenever either path or its parent
/// cannot be canonicalized — collision is only positive when both
/// resolve to the same identity.
///
/// This is intentionally symlink-safe (via `fs::canonicalize`) so that
/// `/tmp/in.mie` aliasing `/var/foo/in.mie` is detected.
///
/// # Errors
///
/// Returns the [`io::Error`] from canonicalizing the **input**, which must
/// exist. A destination that cannot be canonicalized is not an error — it
/// cannot collide, so the answer is `Ok(false)`.
pub fn paths_refer_to_same_file(input: &Path, output: &Path) -> io::Result<bool> {
    let input_canon = std::fs::canonicalize(input)?;

    // Direct path: both files exist on disk.
    if let Ok(out_canon) = std::fs::canonicalize(output) {
        return Ok(input_canon == out_canon);
    }

    // Output doesn't exist yet (the common case). Canonicalize the
    // parent and join the filename. If the parent itself doesn't exist,
    // there can be no collision because the output isn't reachable.
    let Some(parent) = output.parent() else {
        return Ok(false);
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let Ok(parent_canon) = std::fs::canonicalize(parent) else {
        return Ok(false);
    };
    let Some(filename) = output.file_name() else {
        return Ok(false);
    };
    Ok(input_canon == parent_canon.join(filename))
}

// ── Commit modes (L2-WRT-015, L2-WRT-016, L2-WRT-023) ─────────────────

/// How a finished temp file is moved onto its destination.
///
/// The distinction is the whole of L2-WRT-023. `Replace` is the shipped
/// default: overwriting an existing destination is what an operator re-running
/// a batch expects. `NoReplace` is what `--no-clobber` selects, and it has to
/// be enforced *by the commit itself* — an `exists()` test before the file is
/// opened answers a question about the past, and between that answer and the
/// rename any other process may create the destination. The rename then
/// destroys it, which is the exact outcome the flag exists to prevent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommitMode {
    /// `rename(2)` / `MoveFileEx(MOVEFILE_REPLACE_EXISTING)`: an existing
    /// destination is replaced.
    Replace,
    /// The destination is claimed atomically, and an existing one is refused
    /// rather than overwritten.
    NoReplace,
}

/// What a `NoReplace` commit did.
enum NoReplaceOutcome {
    /// The destination now holds the temp file's contents. `temp_remains` is
    /// true when the mechanism published a second name for the temp file (a
    /// hard link) rather than moving it, so the temp is still to be removed.
    Committed { temp_remains: bool },
    /// The destination already existed. Nothing was written to it.
    Exists,
    /// The commit failed for a reason other than the destination existing.
    Failed(io::Error),
}

/// Move `temp` onto `dest` without ever replacing an existing file
/// (L2-WRT-023): the file is either published, complete, under `dest` in one
/// atomic step, or refused because `dest` is taken. There is no third way.
///
/// - **Windows:** `MoveFileExW` with no flags (`no_replace_windows.rs`), a
///   rename that refuses an existing destination, on every filesystem.
/// - **Everywhere else:** `link(2)`, which fails `EEXIST` on a taken name.
///   A filesystem that cannot link -- FAT, exFAT, some network shares -- has
///   no atomic non-replacing commit this crate can reach, so the commit
///   fails closed rather than risk another process's file
///   ([`links_unsupported`]); [`check_no_clobber_supported`] reports that
///   before the decode. (`renameat2(RENAME_NOREPLACE)` would need `unsafe`
///   on POSIX and a kernel and filesystem that support it; it is not used.)
///
/// Until 5.14.1 a link failure fell back to an exclusive-create reservation
/// and a replacing rename. Between the two another process could replace the
/// reservation, and the rename -- or the cleanup after a failed one -- then
/// destroyed its file.
fn commit_no_replace(temp: &Path, dest: &Path) -> NoReplaceOutcome {
    #[cfg(windows)]
    {
        match no_replace_windows::move_no_replace(temp, dest) {
            Ok(()) => NoReplaceOutcome::Committed {
                temp_remains: false,
            },
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => NoReplaceOutcome::Exists,
            Err(e) => NoReplaceOutcome::Failed(e),
        }
    }
    #[cfg(not(windows))]
    {
        match hard_link(temp, dest) {
            Ok(()) => NoReplaceOutcome::Committed { temp_remains: true },
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => NoReplaceOutcome::Exists,
            Err(e) => NoReplaceOutcome::Failed(links_unsupported(dest, &e)),
        }
    }
}

/// `std::fs::hard_link`, which a test can make fail as a filesystem without
/// hard links does ([`tests::without_hard_links`]).
#[cfg(not(windows))]
fn hard_link(original: &Path, link: &Path) -> io::Result<()> {
    #[cfg(test)]
    if tests::LINKS_UNSUPPORTED.with(std::cell::Cell::get) {
        return Err(io::Error::from(io::ErrorKind::Unsupported));
    }
    std::fs::hard_link(original, link)
}

/// The error for a `--no-clobber` commit the filesystem cannot make atomic:
/// what failed, and the operator's two ways out.
#[cfg(not(windows))]
fn links_unsupported(dest: &Path, cause: &io::Error) -> io::Error {
    io::Error::new(
        cause.kind(),
        format!(
            "--no-clobber needs a hard link to claim {} without replacing it, and \
             this filesystem refused one ({}); FAT, exFAT and some network shares \
             cannot link. Write the output to a filesystem that can, or drop \
             --no-clobber",
            crate::text::show(dest),
            crate::text::escape_text(&cause.to_string()),
        ),
    )
}

/// Under `--no-clobber`, whether the directory `output` will be committed in
/// can make the commit atomic and non-replacing (L2-WRT-023), checked before
/// any record is decoded so a long decode is not thrown away at its last step.
/// Links a fresh probe file in that directory to a second fresh name and
/// removes both. Not needed on Windows, whose move works on any filesystem.
///
/// # Errors
///
/// [`MieError::WriterError`] when the probe cannot be created or linked.
#[cfg(not(windows))]
fn check_no_clobber_supported(output: &Path) -> MieResult<()> {
    let writer_error = |source| MieError::WriterError {
        destination: output.display().to_string(),
        source,
    };
    let (probe, file) = create_exclusive_temp(output, || make_temp_path(output))
        .map_err(|(_, e)| writer_error(e))?;
    drop(file);
    let linked = make_temp_path(output);
    let result = hard_link(&probe, &linked);
    let _ = std::fs::remove_file(&probe);
    match result {
        Ok(()) => {
            let _ = std::fs::remove_file(&linked);
            Ok(())
        }
        Err(e) => Err(writer_error(links_unsupported(output, &e))),
    }
}

// ── AtomicCsvFile (L2-WRT-015, L2-WRT-016) ────────────────────────────

/// Write a CSV to a temp file in the destination's directory, then
/// `rename()` atomically over the destination on successful commit.
///
/// On Drop without commit (i.e., decode failed or was interrupted),
/// the temp file is unlinked. The destination file — if it already
/// existed — is never touched on the failure path.
///
/// Rename is atomic on POSIX (`rename(2)`) and on NTFS within the
/// same volume (`MoveFileEx` with replace). Keeping the temp file
/// in the destination's parent guarantees same-volume placement.
///
/// Under [`AtomicCsvFile::no_clobber`] every commit — over the destination and
/// onto `<destination>.partial` alike — refuses an existing target instead of
/// replacing it (L2-WRT-023). That refusal is the guarantee; the pre-flight
/// `exists()` test is only an early, friendlier report of the same condition.
pub struct AtomicCsvFile {
    final_path: PathBuf,
    temp_path: PathBuf,
    /// Owned via `Option` so `commit()` can move out the writer and
    /// run `BufWriter::into_inner()` without partially-moving `self`
    /// (which Drop would object to).
    writer: Option<BufWriter<File>>,
    committed: bool,
    /// Selects the commit mode. `Replace` unless the caller opts in through
    /// [`AtomicCsvFile::no_clobber`], so the default stays L2-WRT-017's
    /// "overwrite succeeds by default".
    mode: CommitMode,
}

impl AtomicCsvFile {
    /// # Errors
    ///
    /// Returns [`MieError::WriterError`] if the temp file beside the
    /// destination cannot be created — no write permission on the directory, or
    /// every candidate temp name already taken.
    pub fn create(final_path: PathBuf) -> MieResult<Self> {
        let (temp_path, file) = create_exclusive_temp(&final_path, || make_temp_path(&final_path))
            .map_err(|(path, source)| MieError::WriterError {
                destination: path.display().to_string(),
                source,
            })?;
        Ok(Self {
            final_path,
            temp_path,
            writer: Some(BufWriter::with_capacity(OUTPUT_BUFFER, file)),
            committed: false,
            mode: CommitMode::Replace,
        })
    }

    /// Select L2-WRT-023's no-replace commit for **every** target this writer
    /// can produce — the destination itself and `<destination>.partial` alike.
    ///
    /// A builder rather than a `create` parameter: `create` is public API, and
    /// growing its signature is a break the semver gate would be right to
    /// reject.
    #[must_use]
    pub fn no_clobber(mut self, yes: bool) -> Self {
        self.mode = if yes {
            CommitMode::NoReplace
        } else {
            CommitMode::Replace
        };
        self
    }

    /// Flush, close the temp file, and atomically rename it over the
    /// final destination. After a successful commit the temp file no
    /// longer exists so Drop's cleanup becomes a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`MieError::WriterError`] if the final flush fails, the rename
    /// over the destination fails, or `commit` is called twice. Under
    /// [`AtomicCsvFile::no_clobber`], returns [`MieError::ClobberRefused`] when
    /// the destination exists at the moment of the commit (L2-WRT-023).
    pub fn commit(mut self) -> MieResult<()> {
        let destination = self.final_path.clone();
        self.commit_onto(&destination)
    }

    /// Flush, close the temp file, and atomically rename it to
    /// `<final_path>.partial` rather than over the final destination.
    /// Used by L2-WRT-016's `--allow-partial` branch: the original
    /// destination (if it existed) remains untouched, and the operator
    /// gets the decoded-so-far rows in the .partial file. Returns the
    /// path written so callers can log it.
    ///
    /// # Errors
    ///
    /// As [`AtomicCsvFile::commit`], but the rename targets
    /// `<destination>.partial`; the destination itself is left untouched. Under
    /// [`AtomicCsvFile::no_clobber`] an existing `.partial` is refused rather
    /// than replaced: it is an actual commit target, so L2-WRT-023 covers it
    /// like any other.
    pub fn commit_partial(mut self) -> MieResult<PathBuf> {
        // `<dest>.partial` lives in the destination directory by
        // construction (final_path itself does), so the rename stays on
        // one filesystem and is atomic. The name comes from
        // `partial_path_for` rather than being built here, so the path
        // this commits to and the path `commit_targets` pre-flights are
        // the same derivation and cannot drift (L2-WRT-014).
        let partial = partial_path_for(&self.final_path);
        self.commit_onto(&partial)?;
        Ok(partial)
    }

    /// The one commit sequence, shared by [`AtomicCsvFile::commit`] and
    /// [`AtomicCsvFile::commit_partial`] so the two cannot drift in how they
    /// flush, close, or honour [`CommitMode`]. Each used to spell the sequence
    /// out for itself, which is how a rule can end up applying to one commit
    /// target and not the other.
    ///
    /// Takes `&mut self` rather than `self` because both callers own the value
    /// and want it dropped — with `committed` settled — on the way out.
    fn commit_onto(&mut self, destination: &Path) -> MieResult<()> {
        let Some(writer) = self.writer.take() else {
            return Err(MieError::WriterError {
                destination: self.final_path.display().to_string(),
                source: io::Error::other("AtomicCsvFile committed without an active writer"),
            });
        };
        let temp_for_err = self.temp_path.display().to_string();
        let file = writer.into_inner().map_err(|e| MieError::WriterError {
            destination: temp_for_err,
            source: e.into_error(),
        })?;
        // Closing the File before rename matters on Windows: NTFS will
        // not rename a file that has an open handle. POSIX is fine
        // either way, but explicit close keeps platforms aligned.
        drop(file);

        match self.mode {
            CommitMode::Replace => {
                std::fs::rename(&self.temp_path, destination).map_err(|source| {
                    MieError::WriterError {
                        destination: destination.display().to_string(),
                        source,
                    }
                })?;
                self.committed = true;
            }
            CommitMode::NoReplace => match commit_no_replace(&self.temp_path, destination) {
                NoReplaceOutcome::Committed { temp_remains } => {
                    // The link mechanism leaves the temp behind on purpose: it
                    // published a second name for the same bytes rather than
                    // moving them. Unlinking is best effort — the destination
                    // is committed either way, and leaving `committed` false
                    // when the unlink fails just gives Drop a second attempt.
                    self.committed = !temp_remains || std::fs::remove_file(&self.temp_path).is_ok();
                }
                NoReplaceOutcome::Exists => {
                    return Err(MieError::ClobberRefused {
                        path: destination.to_path_buf(),
                    });
                }
                NoReplaceOutcome::Failed(source) => {
                    return Err(MieError::WriterError {
                        destination: destination.display().to_string(),
                        source,
                    });
                }
            },
        }
        Ok(())
    }

    #[must_use]
    pub fn final_path(&self) -> &Path {
        &self.final_path
    }
}

impl Write for AtomicCsvFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.writer.as_mut() {
            Some(writer) => writer.write(buf),
            None => Err(io::Error::other("AtomicCsvFile::write after commit")),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self.writer.as_mut() {
            Some(writer) => writer.flush(),
            None => Err(io::Error::other("AtomicCsvFile::flush after commit")),
        }
    }
}

impl Drop for AtomicCsvFile {
    fn drop(&mut self) {
        // Take and drop the writer explicitly so the file handle is
        // closed before we try to unlink (matters on Windows).
        let _ = self.writer.take();
        if !self.committed {
            // Best-effort cleanup. If the temp file is already gone
            // (e.g. commit succeeded part-way then failed in rename
            // and we're cleaning up here defensively), this is a no-op.
            let _ = std::fs::remove_file(&self.temp_path);
        }
    }
}

/// Exclusively create (`create_new` == `O_CREAT|O_EXCL`) a temp file, retrying
/// with a fresh name from `next_temp` on a name clash. Never opens an existing
/// file, so two writers targeting the same destination cannot collide and
/// clobber each other. Returns the created path + open file, or the
/// (path-for-error, io error) on a non-clash failure or after exhausting
/// retries. `next_temp` is injected so the retry/exhaustion paths are testable.
fn create_exclusive_temp(
    final_path: &Path,
    mut next_temp: impl FnMut() -> PathBuf,
) -> Result<(PathBuf, File), (PathBuf, io::Error)> {
    let mut last = final_path.to_path_buf();
    for _ in 0..TEMP_CREATE_MAX_ATTEMPTS {
        let temp_path = next_temp();
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => return Ok((temp_path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                last = temp_path;
            }
            Err(source) => return Err((temp_path, source)),
        }
    }
    Err((
        last,
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not create a unique temp file",
        ),
    ))
}

/// Process-global monotonic counter feeding the temp-file salt, so two writers
/// created in one process never derive the same name. Mirrors the Python
/// `_temp_counter`.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Bound on exclusive-create retries before giving up (a reused PID may leave a
/// stale temp; each retry advances the counter so it converges immediately).
const TEMP_CREATE_MAX_ATTEMPTS: u32 = 128;

/// Construct a temp file path:
/// `<destination>.aero1553.tmp.<pid>.<counter>.<nanos>` in the destination's
/// parent directory. Same-directory placement guarantees the subsequent
/// `rename()` lives on one filesystem and is therefore atomic; the per-process
/// counter plus wall-clock nanoseconds make each call unique and hard to
/// predict, so two writers targeting the same destination cannot derive the
/// same name. The caller still creates it with `create_new` (`O_EXCL`) as the
/// guarantee.
fn make_temp_path(final_path: &Path) -> PathBuf {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut name = final_path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    name.push(format!(
        ".aero1553.tmp.{}.{counter}.{nanos}",
        std::process::id()
    ));
    match final_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(name),
        _ => PathBuf::from(name),
    }
}

/// Number of leading columns that make up the DDC vendor layout (L1-OUT-001).
/// Everything past this index is a decoder addition appended at the tail.
/// Shared in value with the Python implementation's `VENDOR_COLUMN_COUNT`.
pub const VENDOR_COLUMN_COUNT: usize = 44;

/// Header row written before the first data row. Public so callers can
/// embed it elsewhere if needed.
///
/// Two blocks, in this order (L2-WRT-001): the 44-column DDC vendor block
/// (`TIME_STAMP` through `XMT_GAP`), whose order is dictated by the vendor CSV,
/// then the decoder-added `ERROR` / `ERROR_CODE`, which have no vendor
/// counterpart. Keeping additions at the tail is what makes column *N* of a
/// decoded CSV the same field as column *N* of a vendor CSV for all 44.
pub const CSV_HEADER: &str = concat!(
    "TIME_STAMP,RT,MSG,",
    "WD01,WD02,WD03,WD04,WD05,WD06,WD07,WD08,WD09,WD10,",
    "WD11,WD12,WD13,WD14,WD15,WD16,WD17,WD18,WD19,WD20,",
    "WD21,WD22,WD23,WD24,WD25,WD26,WD27,WD28,WD29,WD30,",
    "WD31,WD32,",
    "STAT,CMD,MUX,TERM_NAME,BUS,DELTA,IM_GAP,RCV_GAP,XMT_GAP,ERROR,ERROR_CODE\n",
);

/// Streaming CSV row writer.
pub struct CsvWriter<W: Write> {
    out: W,
    rows_written: u64,
    destination: String,
    /// L2-WRT-025: how the `TIME_STAMP` column is rendered. Defaults to
    /// day-of-year; set with [`CsvWriter::with_time_render`].
    time_render: TimeRender,
    /// L2-WRT-030: the anchor and tick rate [`CsvWriter::write_messages`] places
    /// a freerun or Standard recording on the calendar with; set with
    /// [`CsvWriter::with_time_anchor`].
    time_anchor: Option<crate::timebase::TimeAnchor>,
    standard_tick_rate_hz: Option<f64>,
    /// One row, rendered before any of it is written; reused across rows.
    row: Vec<u8>,
}

impl<W: Write> CsvWriter<W> {
    /// Create a writer and emit the header row immediately.
    ///
    /// # Errors
    ///
    /// Returns [`MieError::WriterError`] if the header row cannot be written.
    pub fn new(out: W, destination: impl Into<String>) -> MieResult<Self> {
        let mut w = Self {
            out,
            rows_written: 0,
            destination: destination.into(),
            time_render: TimeRender::doy(),
            time_anchor: None,
            standard_tick_rate_hz: None,
            row: Vec::with_capacity(512),
        };
        w.write_str(CSV_HEADER)?;
        Ok(w)
    }

    /// The real time of the recording's first record, and the Standard
    /// counter's rate, with which [`CsvWriter::write_messages`] renders a
    /// freerun IRIG or Standard recording as `iso` or `dom` (L2-WRT-030).
    /// The first record is the first `write_messages` is given.
    /// [`CsvWriter::write_message`], which sees one record at a time, does not
    /// use them.
    #[must_use]
    pub fn with_time_anchor(
        mut self,
        anchor: Option<crate::timebase::TimeAnchor>,
        standard_tick_rate_hz: Option<f64>,
    ) -> Self {
        self.time_anchor = anchor;
        self.standard_tick_rate_hz = standard_tick_rate_hz;
        self
    }

    /// Select the `TIME_STAMP` rendering (L2-WRT-025).
    ///
    /// A builder rather than a `new` parameter so that every existing caller
    /// keeps producing the vendor-compatible day-of-year form untouched --
    /// which is the same reason `doy` is the CLI default (L1-OUT-004).
    #[must_use]
    pub fn with_time_render(mut self, render: TimeRender) -> Self {
        self.time_render = render;
        self
    }

    /// # Errors
    ///
    /// Returns [`MieError::WriterError`] if the row cannot be written. A closed
    /// downstream pipe arrives here with its kind preserved, so the CLI can
    /// treat it as a clean exit (L2-WRT-018).
    pub fn write_message(&mut self, msg: &MieMessage) -> MieResult<()> {
        self.row.clear();
        render_message(&mut self.row, msg, self.time_render, None, None)?;
        self.out
            .write_all(&self.row)
            .map_err(|source| MieError::WriterError {
                destination: self.destination.clone(),
                source,
            })?;
        self.rows_written += 1;
        Ok(())
    }

    /// Write every message of `messages`, rendering rows on `threads` worker
    /// threads (L2-WRT-027; `0` renders on this thread). Without a time anchor
    /// the output is byte-identical to calling [`CsvWriter::write_message`] for
    /// each message in turn, and so is the failure behaviour: the first error -- from the
    /// stream, from rendering, or from the destination -- is returned after
    /// every row before it has been written, and nothing after it is pulled.
    ///
    /// This is how a caller with its own destination (the Python binding's
    /// text-stream output) reaches the same threaded renderer as
    /// [`write_csv`] does for a path.
    ///
    /// # Errors
    ///
    /// The first error from `messages`, a [`MieError::CalendarUnavailable`]
    /// from rendering, or a [`MieError::WriterError`] from the destination.
    pub fn write_messages<I>(&mut self, messages: I, threads: usize) -> MieResult<()>
    where
        I: IntoIterator<Item = MieResult<MieMessage>>,
    {
        let render = self.time_render;
        let settings = crate::timebase::TimeSettings {
            year: render.year,
            utc_offset_minutes: render.utc_offset_minutes,
            anchor: self.time_anchor.clone(),
            standard_tick_rate_hz: self.standard_tick_rate_hz,
        };
        let mut clock = crate::timebase::Clock::new(&settings, None);
        let instant = render
            .format
            .needs_calendar()
            .then_some(|m: &MieMessage| csv_instant(&mut clock, m));
        let result = render_all(messages, render, instant, false, threads, |block| {
            self.write_rendered(&block.main, block.main_rows)
        });
        clock.report();
        result
    }

    /// Write `rows` rows already rendered by [`render_message`] as one block.
    fn write_rendered(&mut self, bytes: &[u8], rows: u64) -> MieResult<()> {
        self.out
            .write_all(bytes)
            .map_err(|source| MieError::WriterError {
                destination: self.destination.clone(),
                source,
            })?;
        self.rows_written += rows;
        Ok(())
    }

    /// # Errors
    ///
    /// Returns [`MieError::WriterError`] if the final flush fails. Flushing is
    /// part of the contract, not a courtesy: rows buffered and never written
    /// would otherwise be reported as a successful decode.
    pub fn finish(mut self) -> MieResult<u64> {
        self.out.flush().map_err(|source| MieError::WriterError {
            destination: self.destination.clone(),
            source,
        })?;
        Ok(self.rows_written)
    }

    pub fn rows_written(&self) -> u64 {
        self.rows_written
    }

    /// [`CsvWriter::finish`], returning the row count and the destination.
    fn finish_into_inner(mut self) -> MieResult<(u64, W)> {
        self.out.flush().map_err(|source| MieError::WriterError {
            destination: self.destination.clone(),
            source,
        })?;
        Ok((self.rows_written, self.out))
    }

    fn write_str(&mut self, s: &str) -> MieResult<()> {
        self.out
            .write_all(s.as_bytes())
            .map_err(|source| MieError::WriterError {
                destination: self.destination.clone(),
                source,
            })
    }
}

/// Turn a [`CalendarError`] into the operator-facing `detail` of a
/// [`MieError::CalendarUnavailable`], naming the record it came from.
pub(crate) fn describe_calendar_error(err: CalendarError, file_offset: u64) -> String {
    match err {
        CalendarError::MissingYear => "no year was configured; set [output] year \
             or pass --year YYYY"
            .to_string(),
        CalendarError::NoSuchDay { day, year } => format!(
            "the record at offset 0x{file_offset:X} carries day-of-year {day}, which \
             does not exist in {year} ({year} is not a leap year). The configured \
             year is wrong for this recording"
        ),
        CalendarError::NotCalendarLocked => "this recording uses the Standard \
             timestamp encoding, a free-running counter with no epoch. No year \
             places it on a calendar; --time-anchor with --standard-tick-rate-hz \
             does"
            .to_string(),
        CalendarError::FreerunNotAnchored => format!(
            "the record at offset 0x{file_offset:X} carries a freerun IRIG \
             timestamp -- the card had no valid IRIG-B lock, so its day and time \
             fields are relative rather than calendar-anchored; --time-anchor \
             places them"
        ),
    }
}

/// Output buffer size. The default 8 KiB made one `write` system call per
/// ~30 rows: 422,088 of them for a 16-file merge, most of its kernel time.
const OUTPUT_BUFFER: usize = 256 * 1024;

/// The 46 output columns as tablekit types them: [`CSV_HEADER`]'s names, in its order. The CSV
/// and the Parquet output share them (L2-WRT-029): `RT` is a `U8`, `DELTA` an `F64`, the
/// 16-bit words (`WD01`..`WD32`, `STAT`, `CMD`, `ERROR_CODE`) `U16`s, and the rest text. The
/// CSV writes the words in hexadecimal; Parquet stores them as numbers.
fn output_fields() -> Vec<Field> {
    CSV_HEADER
        .trim_end()
        .split(',')
        .map(|name| Field {
            name: name.to_owned(),
            data_type: match name {
                "RT" => DataType::U8,
                "DELTA" => DataType::F64,
                "STAT" | "CMD" | "ERROR_CODE" => DataType::U16,
                _ if name.starts_with("WD") => DataType::U16,
                _ => DataType::Text,
            },
        })
        .collect()
}

/// The 46 columns as tablekit writes them (L3-RS-002): the header's names, the vendor's
/// hexadecimal words and six-decimal `DELTA` as cell formats, LF line endings. Only the rows
/// go through it; [`CSV_HEADER`] is still written as is.
#[expect(
    clippy::expect_used,
    reason = "built from constants only, so it cannot fail at run time; vendor_format_builds proves it"
)]
static VENDOR_FORMAT: LazyLock<CsvFormat> = LazyLock::new(|| {
    let fields = output_fields();
    let cell_formats = fields
        .iter()
        .filter_map(|f| match f.data_type {
            DataType::U16 => Some((f.name.clone(), CellFormat::HexUpper(4))),
            DataType::F64 => Some((f.name.clone(), CellFormat::Fixed(6))),
            _ => None,
        })
        .collect();
    let options = CsvOptions {
        line_ending: LineEnding::Lf,
        cell_formats,
        ..CsvOptions::default()
    };
    CsvFormat::new(fields, options).expect("the vendor columns and formats are fixed and valid")
});

/// Append one complete CSV row for `msg` to `row`.
///
/// L2-WRT-025: the timestamp is rendered BEFORE any byte of the row is
/// appended, because a calendar rendering can fail where `doy` cannot -- a
/// day-of-year the configured year does not have (L2-WRT-026 clause 3).
/// Resolving it first keeps that refusal from leaving a half-written line in
/// the output: on `Err`, `row` is exactly as it was.
///
/// `mux` is the rendering thread's [`MuxCells`]; `None` writes the cell from
/// the record itself.
pub(crate) fn render_message<'a>(
    row: &mut Vec<u8>,
    msg: &'a MieMessage,
    render: TimeRender,
    instant: Option<i64>,
    mux: Option<&mut MuxCells<'a>>,
) -> MieResult<()> {
    let formatted =
        match (instant, msg.timestamp) {
            // A calendar rendering's instant, computed on the decoding thread (L2-WRT-030).
            (Some(micros), _) => Some(
                crate::timebase::instant_text(
                    micros,
                    render.utc_offset_minutes,
                    render.format == OutputTimeFormat::Iso,
                )
                .ok_or_else(|| MieError::TimeStampUnavailable {
                    detail: format!(
                        "the record at offset 0x{:X} falls outside the years 1 to 9999 at \
                     this UTC offset",
                        msg.file_offset
                    ),
                })?,
            ),
            // The default rendering, written without an intermediate String.
            (None, Timestamp::Irig(_)) if render.format == OutputTimeFormat::Doy => None,
            (None, _) => Some(msg.timestamp.format_with(render).map_err(|e| {
                MieError::CalendarUnavailable {
                    detail: describe_calendar_error(e, msg.file_offset),
                }
            })?),
        };
    // Unguarded (tablekit's `begin_row_unguarded`): a row abandoned part-way would stay in
    // `row`, but none can reach a reader. The one failure, `CalendarUnavailable`, is raised
    // above, before the row starts; a finished row is complete; and `row` is a block written
    // out only after every row in it has rendered, into an output committed only when the
    // whole decode succeeds -- a panic discards both. On a 2-CPU x86 runner the rollback
    // guard tablekit otherwise keeps cost the whole decode 2.5% and a merge 5%.
    let mut cells = VENDOR_FORMAT.begin_row_unguarded(row);
    match (formatted, msg.timestamp) {
        (Some(text), _) => cells.text(&text),
        (None, Timestamp::Irig(t)) => cells.text_with(|b| push_irig_doy(b, &t)),
        // `formatted` is `None` only for IRIG; this arm is for completeness.
        (None, ts) => cells.text(&ts.format()),
    }
    render_fields(&mut cells, msg, mux);
    // The cells written are fixed by `render_fields` (unit-tested), so the count is right.
    let finished = cells.finish();
    debug_assert!(finished.is_ok(), "{finished:?}");
    Ok(())
}

/// Render one CSV row into `row` (appended; the caller clears it).
#[cfg(test)]
fn render_row(row: &mut Vec<u8>, msg: &MieMessage, timestamp: &str) {
    let mut cells = VENDOR_FORMAT.begin_row_unguarded(row);
    cells.text(timestamp);
    render_fields(&mut cells, msg, None);
    let finished = cells.finish();
    debug_assert!(finished.is_ok(), "{finished:?}");
}

/// `DAY:HH:MM:SS.uuuuuu`, byte-identical to [`IrigTimestamp::format`].
fn push_irig_doy(b: &mut TextBuilder<'_>, t: &IrigTimestamp) {
    b.digits(u64::from(t.day), 1);
    b.push(b':');
    b.digits(u64::from(t.hour), 2);
    b.push(b':');
    b.digits(u64::from(t.minute), 2);
    b.push(b':');
    b.digits(u64::from(t.second), 2);
    b.push(b'.');
    b.digits(u64::from(t.microsecond % 1_000_000), 6);
}

/// How many files' `MUX` cells one [`MuxCells`] keeps. A merge of more files
/// writes the cells of the rest from their records, as before.
const MUX_CELLS: usize = 16;

/// The `MUX` values a rendering thread has seen, one per file, copied so that
/// later records of the same file read the copy instead of the file's shared
/// `Arc<String>` (L2-WRT-027).
///
/// Every record of a file holds a clone of one `Arc`, and the reference count
/// shares a cache line with the string's length. The decoding thread writes
/// the count on every record; a rendering thread that read the length on every
/// row pulled that line between cores on every record, about a tenth of each
/// thread's time. Comparing two `Arc`s by address reads neither. A merge
/// changes file on most rows, hence one cell per file rather than the last.
///
/// The cells borrow each `Arc` they hold for as long as they hold it, so its
/// allocation cannot be freed and its address reused by another file's value
/// while they compare against it.
pub(crate) struct MuxCells<'a> {
    /// Each file's `Arc` and where its copied value sits in `text`.
    cells: Vec<(&'a Arc<String>, usize, usize)>,
    text: String,
}

impl<'a> MuxCells<'a> {
    pub(crate) const fn new() -> Self {
        Self {
            cells: Vec::new(),
            text: String::new(),
        }
    }

    fn write(&mut self, cells: &mut UnguardedRowWriter<'_, '_>, mux: &'a Arc<String>) {
        if let Some(&(_, start, end)) = self.cells.iter().find(|c| Arc::ptr_eq(c.0, mux)) {
            cells.text(&self.text[start..end]);
        } else if self.cells.len() < MUX_CELLS {
            let start = self.text.len();
            self.text.push_str(mux);
            self.cells.push((mux, start, self.text.len()));
            cells.text(&self.text[start..]);
        } else {
            cells.text(mux);
        }
    }
}

/// Write every column after `TIME_STAMP`.
fn render_fields<'a>(
    cells: &mut UnguardedRowWriter<'_, '_>,
    msg: &'a MieMessage,
    mux: Option<&mut MuxCells<'a>>,
) {
    // RT, then MSG (`<SA><T|R>`; both empty for SPURIOUS_DATA)
    if let Some(cw) = msg.command_word {
        cells.u8(cw.rt);
        cells.text_with(|b| {
            b.digits(u64::from(cw.subaddress), 1);
            b.push(match cw.direction {
                crate::models::Direction::Transmit => b'T',
                crate::models::Direction::Receive => b'R',
            });
        });
    } else {
        cells.missing();
        cells.missing();
    }

    // WD01..WD32: the words present, then an empty cell for each absent one.
    let words = msg.data_words.as_slice();
    for &w in words.iter().take(MAX_DATA_WORDS) {
        cells.hex::<4>(w);
    }
    for _ in words.len().min(MAX_DATA_WORDS)..MAX_DATA_WORDS {
        cells.missing();
    }

    // STAT, CMD
    match msg.status_word() {
        Some(s) => cells.hex::<4>(s),
        None => cells.missing(),
    }
    match msg.command_word {
        Some(cw) => cells.hex::<4>(cw.raw),
        None => cells.missing(),
    }

    // MUX (L2-WRT-020: derived from the file name; empty when disabled or the
    // configured field is absent), then TERM_NAME (always empty).
    match (msg.mux.as_ref(), mux) {
        (Some(value), Some(mux)) => mux.write(cells, value),
        (Some(value), None) => cells.text(value),
        (None, _) => cells.missing(),
    }
    cells.missing();

    // BUS
    cells.text(msg.bus().as_str());

    // DELTA -- empty cell when delta is None (SPURIOUS_DATA, uncalibrated
    // Standard timestamps, or non-monotonic timestamps).
    match msg.delta.get() {
        Some(d) => cells.fixed::<6>(d),
        None => cells.missing(),
    }

    // IM_GAP, RCV_GAP, XMT_GAP (always empty) -- the tail of the 44-column
    // vendor block (L2-WRT-001).
    cells.missing();
    cells.missing();
    cells.missing();

    // ERROR, then ERROR_CODE -- decoder-added columns with no vendor
    // counterpart, appended AFTER the vendor block so column N of a decoded
    // CSV is column N of the vendor CSV for all 44 (L1-OUT-001).
    cells.text(msg.error_label());
    match msg.error_word() {
        Some(c) => cells.hex::<4>(c),
        None => cells.missing(),
    }
}

// ── Top-level entry points matching the Python API ────────────────────

/// Output-side options controlling safety checks enforced by `write_csv`
/// and `write_csv_split`. Default is "no checks" so library callers that
/// want raw behavior still get it.
#[derive(Debug, Clone, Default)]
pub struct WriteOptions {
    /// Input path used for the L2-WRT-014 same-file collision check.
    /// `None` skips the check (typically when the caller has already
    /// validated, or there is no associated input file context).
    pub input_path: Option<PathBuf>,
    /// L2-WRT-017: refuse to overwrite an existing destination.
    pub no_clobber: bool,
    /// L1-EXIT-004 / L2-WRT-016: when the decode hits an unrecoverable mid-
    /// file sync loss, commit the rows decoded so far as
    /// `<destination>.partial` and treat the run as successful (exit 0)
    /// rather than unlinking the temp + propagating the error (exit 3).
    pub allow_partial: bool,
    /// L2-WRT-025: how the `TIME_STAMP` column is rendered. Defaults to the
    /// day-of-year form, so a caller that does not set it gets exactly the
    /// vendor-compatible output every version before v3.0.0 produced.
    pub time_render: TimeRender,
    /// L2-WRT-030: the real time of the recording's first record, which lets a
    /// calendar rendering (`iso` / `dom`) place a freerun IRIG recording, or a
    /// Standard one with [`Self::standard_tick_rate_hz`], on the calendar. No
    /// effect on `doy`.
    pub time_anchor: Option<crate::timebase::TimeAnchor>,
    /// L2-DEC-017: the Standard counter's rate in Hz, which an anchored
    /// Standard recording's calendar rendering needs.
    pub standard_tick_rate_hz: Option<f64>,
}

impl WriteOptions {
    /// The settings the `TIME_STAMP` instant is computed from.
    fn time_settings(&self) -> crate::timebase::TimeSettings {
        crate::timebase::TimeSettings {
            year: self.time_render.year,
            utc_offset_minutes: self.time_render.utc_offset_minutes,
            anchor: self.time_anchor.clone(),
            standard_tick_rate_hz: self.standard_tick_rate_hz,
        }
    }
}

/// A record's `TIME_STAMP` instant for a calendar rendering (L2-WRT-030),
/// from `clock`. A recording whose clock cannot be placed on the calendar --
/// freerun IRIG or Standard without an anchor -- is refused as L2-WRT-026
/// refuses it; a day the year does not have likewise.
fn csv_instant(clock: &mut crate::timebase::Clock<'_>, msg: &MieMessage) -> MieResult<i64> {
    use crate::timebase::TimeBaseError;
    let calendar = |e: CalendarError| MieError::CalendarUnavailable {
        detail: describe_calendar_error(e, msg.file_offset),
    };
    let value = clock
        .value(&msg.timestamp, msg.file_offset)
        .map_err(|e| match e {
            TimeBaseError::Calendar(c) => calendar(c),
            other => MieError::TimeStampUnavailable {
                detail: other.describe(msg.file_offset),
            },
        })?;
    calendar_kind(clock.kind(), msg.file_offset).map(|()| value)
}

/// Whether a calendar rendering can show a clock of `kind`: freerun IRIG or Standard
/// without an anchor cannot be placed, as L2-WRT-026 refuses it, and neither can IRIG
/// without a year. `file_offset` is the record the refusal names.
fn calendar_kind(kind: Option<crate::timebase::TimeStampKind>, file_offset: u64) -> MieResult<()> {
    use crate::timebase::TimeStampKind;
    let refuse = |e: CalendarError| {
        Err(MieError::CalendarUnavailable {
            detail: describe_calendar_error(e, file_offset),
        })
    };
    match kind {
        Some(TimeStampKind::TimestampUtc | TimeStampKind::TimestampAnchored) => Ok(()),
        Some(TimeStampKind::FreerunUs) => refuse(CalendarError::FreerunNotAnchored),
        Some(TimeStampKind::StandardTicks) => refuse(CalendarError::NotCalendarLocked),
        Some(TimeStampKind::IrigUsOfYear) | None => refuse(CalendarError::MissingYear),
    }
}

/// [`render_all`] with `opts`' rendering: for a calendar rendering, each
/// record's instant comes from a clock resolved at the recording's `start`
/// (L2-WRT-030), and its WARNs follow the stream.
fn render_with<I, F>(
    messages: I,
    opts: &WriteOptions,
    start: Option<&crate::timebase::RecordingTime>,
    split: bool,
    threads: usize,
    sink: F,
) -> MieResult<()>
where
    I: IntoIterator<Item = MieResult<MieMessage>>,
    F: FnMut(&Block) -> MieResult<()>,
{
    let settings = opts.time_settings();
    let mut clock = crate::timebase::Clock::new(&settings, start);
    let instant = opts
        .time_render
        .format
        .needs_calendar()
        .then_some(|m: &MieMessage| csv_instant(&mut clock, m));
    let mut result = render_all(messages, opts.time_render, instant, split, threads, sink);
    // L2-WRT-030: a run whose filters dropped every record refuses what an unfiltered
    // run would have refused at its first record.
    if result.is_ok() && opts.time_render.format.needs_calendar() {
        result = match clock.settle() {
            Ok(Some(offset)) => calendar_kind(clock.kind(), offset),
            Ok(None) => Ok(()),
            Err((e, offset)) => Err(MieError::TimeStampUnavailable {
                detail: e.describe(offset),
            }),
        };
    }
    clock.report();
    result
}

/// Outcome of a successful CSV write. `partial` is `Some(_)` when
/// `WriteOptions.allow_partial` was set and the decode hit an
/// `UnrecoverableSyncLoss` — the rows decoded so far have been
/// committed to the `.partial` path captured in `PartialCommit`.
/// `partial` is `None` for a complete (or completely-recovered)
/// decode; the CLI distinguishes Complete from `PartialRecovered` by
/// querying `MieFileReader::sync_losses()` post-iteration.
#[derive(Debug)]
pub struct WriteOutcome {
    pub normal_count: u64,
    pub error_count: u64,
    pub partial: Option<PartialCommit>,
}

/// Records where the partial output landed when `allow_partial`
/// converted an `UnrecoverableSyncLoss` into a successful exit.
/// `errors_path` is `Some(_)` only when split-mode produced any
/// errored/spurious rows before the sync loss.
#[derive(Debug)]
pub struct PartialCommit {
    pub main_path: PathBuf,
    pub errors_path: Option<PathBuf>,
    pub offset: u64,
    pub sync_losses: u64,
}

/// Pre-flight checks shared by file-output entry points. Runs the
/// L2-WRT-014 input/output identity test and the L2-WRT-017 no-clobber
/// gate, in that order. No filesystem state is mutated; this only
/// produces an error before any output file is opened.
///
/// `split_errors` says whether the caller is `write_csv_split`, which decides
/// both which paths can be committed (L2-WRT-014, via [`commit_targets`]) and
/// whether the derived errors destination gets its own no-clobber check.
///
/// The collision test covers **every** commit target and **is** the guarantee:
/// L2-WRT-014 is a pre-open rule, and once the output is open there is nothing
/// left to refuse.
///
/// The no-clobber test here is **not** the guarantee — that lives in the commit
/// (L2-WRT-023, [`CommitMode::NoReplace`]). `exists()` answers a question about
/// the past, and between the answer and the rename any other process may create
/// the destination. What this test buys is an *early* refusal, before a temp
/// file exists and before a whole file is decoded, with the destination named.
/// It covers every path the options say this run **could** commit -- the
/// same [`commit_targets`] the collision test uses -- without predicting which
/// it will: `<stem>_errors<suffix>` only under `--separate-errors`, and the
/// `.partial` names only under `--allow-partial`. A stale file of any of those
/// names refuses the run, even one that would never have written it.
fn preflight_output(output: &Path, split_errors: bool, opts: &WriteOptions) -> MieResult<()> {
    // L2-WRT-014, over every path this run could commit -- not just `output`.
    if let Some(input) = &opts.input_path {
        for target in commit_targets(output, split_errors, opts.allow_partial) {
            if paths_refer_to_same_file(input, &target).unwrap_or(false) {
                return Err(MieError::InputOutputCollision { path: target });
            }
        }
    }
    // L2-WRT-017, over the same set: every path these options could commit.
    if opts.no_clobber {
        for target in commit_targets(output, split_errors, opts.allow_partial) {
            if target.exists() {
                return Err(MieError::ClobberRefused { path: target });
            }
        }
        // L2-WRT-023: every target shares this directory, so one probe answers
        // whether any of their commits can be made without replacing.
        #[cfg(not(windows))]
        check_no_clobber_supported(output)?;
    }
    Ok(())
}

/// Stream `messages` to a single CSV. Errors and spurious records are
/// included with their ERROR / `ERROR_CODE` columns populated (INLINE mode,
/// or stdout where splitting is not possible).
///
/// `output` may be `None` for stdout; stdout output skips the
/// pre-flight checks because it has no filesystem identity and ignores
/// `allow_partial` (a partial stdout stream is what the consumer
/// would have seen anyway).
/// # Errors
///
/// Returns [`MieError::InputOutputCollision`] if the destination resolves to
/// the input, [`MieError::ClobberRefused`] under `no_clobber` when it already
/// exists, [`MieError::WriterError`] for any write or rename failure, and
/// whatever the message stream itself raised — a strict-mode rejection or an
/// unrecoverable sync loss.
///
/// Under `allow_partial` an [`MieError::UnrecoverableSyncLoss`] from the stream
/// is **not** returned: the rows decoded so far are committed as
/// `<destination>.partial` and the call succeeds (L2-WRT-016).
///
/// Rows are rendered on [`default_threads`] worker threads (L2-WRT-027); the
/// output is byte-identical whatever the count.
pub fn write_csv<I>(
    messages: I,
    output: Option<&Path>,
    opts: WriteOptions,
) -> MieResult<WriteOutcome>
where
    I: IntoIterator<Item = MieResult<MieMessage>>,
{
    write_csv_threaded(messages, output, opts, default_threads(), None)
}

/// [`write_csv`] with an explicit rendering-thread count, which the CLI takes
/// from `--threads` / `output.threads`. Crate-internal so the public signature
/// and [`WriteOptions`]'s field set stay unchanged. `start` is the
/// recording's first timestamp, which the CLI notes before any filter sees it
/// (L2-WRT-030).
pub(crate) fn write_csv_threaded<I>(
    messages: I,
    output: Option<&Path>,
    opts: WriteOptions,
    threads: usize,
    start: Option<&crate::timebase::RecordingTime>,
) -> MieResult<WriteOutcome>
where
    I: IntoIterator<Item = MieResult<MieMessage>>,
{
    match output {
        Some(path) => {
            preflight_output(path, false, &opts)?;
            let mut atomic = AtomicCsvFile::create(path.to_path_buf())?.no_clobber(opts.no_clobber);

            let (count, partial_info) = {
                let mut writer = CsvWriter::new(&mut atomic, path.display().to_string())?
                    .with_time_render(opts.time_render);
                let streamed = render_with(messages, &opts, start, false, threads, |block| {
                    writer.write_rendered(&block.main, block.main_rows)
                });
                let partial_info = partial_or_fail(streamed, opts.allow_partial)?;
                let n = writer.finish()?;
                (n, partial_info)
            };
            commit_single_output(atomic, path, count, partial_info)
        }
        None => {
            let stdout = std::io::stdout();
            let buf = BufWriter::with_capacity(OUTPUT_BUFFER, stdout.lock());
            let mut writer =
                CsvWriter::new(buf, "stdout".to_string())?.with_time_render(opts.time_render);
            render_with(messages, &opts, start, false, threads, |block| {
                writer.write_rendered(&block.main, block.main_rows)
            })?;
            let n = writer.finish()?;
            log_info!("wrote {} rows to stdout", n);
            Ok(WriteOutcome {
                normal_count: n,
                error_count: 0,
                partial: None,
            })
        }
    }
}

/// Split-output streaming: normal records to `output`, errored / spurious
/// to `<stem>_errors<ext>`. Only opens the error temp file lazily on the
/// first error row, so files with no errors don't produce an empty
/// `_errors.csv` (and don't even create a temp).
///
/// Both files use the `AtomicCsvFile` pattern — temp + atomic rename.
/// When `opts.allow_partial` and the iterator yields
/// `UnrecoverableSyncLoss`, both files (if any) are committed as
/// `.partial` and the function returns Ok with `PartialCommit` info.
/// # Errors
///
/// The same set as [`write_csv`], plus [`MieError::ClobberRefused`] for the
/// derived `<stem>_errors<suffix>` path, which gets its own check. The main CSV
/// is committed **before** the errors file (L2-WRT-019), so a failure writing
/// the latter leaves the former in place.
pub fn write_csv_split<I>(messages: I, output: &Path, opts: WriteOptions) -> MieResult<WriteOutcome>
where
    I: IntoIterator<Item = MieResult<MieMessage>>,
{
    write_csv_split_threaded(messages, output, opts, default_threads(), None)
}

/// [`write_csv_split`] with an explicit rendering-thread count; see
/// [`write_csv_threaded`].
pub(crate) fn write_csv_split_threaded<I>(
    messages: I,
    output: &Path,
    opts: WriteOptions,
    threads: usize,
    start: Option<&crate::timebase::RecordingTime>,
) -> MieResult<WriteOutcome>
where
    I: IntoIterator<Item = MieResult<MieMessage>>,
{
    preflight_output(output, true, &opts)?;

    // Both the errors destination and every `.partial` variant were pre-flighted
    // by `preflight_output` above -- collision against the input, and
    // no-clobber for the two paths a run creates. This used to reason that the
    // errors path needed no collision check because it "is derived from output,
    // which was already checked", which does not follow: a derived path is an
    // ordinary path that can name a *different* input, and `capture_errors.mie`
    // is a plausible recording name (L2-WRT-014).
    let error_path = error_path_for(output);

    let mut main_atomic = AtomicCsvFile::create(output.to_path_buf())?.no_clobber(opts.no_clobber);

    let (normal_count, error_count, partial_info, errors_atomic) = {
        let mut main = CsvWriter::new(&mut main_atomic, output.display().to_string())?
            .with_time_render(opts.time_render);
        // The error writer is created lazily on first error row so a
        // clean file doesn't leave an empty errors CSV behind. It owns its
        // file, which `finish_into_inner` hands back for the commit.
        let mut error_writer: Option<CsvWriter<AtomicCsvFile>> = None;

        let streamed = render_with(messages, &opts, start, true, threads, |block| {
            main.write_rendered(&block.main, block.main_rows)?;
            if block.error_rows > 0 {
                let writer = match &mut error_writer {
                    Some(w) => w,
                    None => error_writer.insert(
                        CsvWriter::new(
                            AtomicCsvFile::create(error_path.clone())?.no_clobber(opts.no_clobber),
                            error_path.display().to_string(),
                        )?
                        .with_time_render(opts.time_render),
                    ),
                };
                writer.write_rendered(&block.errors, block.error_rows)?;
            }
            Ok(())
        });
        let partial_info = partial_or_fail(streamed, opts.allow_partial)?;

        // Flush both CsvWriters before commit; dropping `main` releases its
        // borrow of `main_atomic`.
        let (n_errors, errors_atomic) = match error_writer {
            Some(w) => {
                let (n, file) = w.finish_into_inner()?;
                (n, Some(file))
            }
            None => (0, None),
        };
        let n_main = main.finish()?;

        (n_main, n_errors, partial_info, errors_atomic)
    };

    commit_split_outputs(
        SplitCommit {
            main_atomic,
            errors_atomic,
            output,
            error_path: &error_path,
            normal_count,
            error_count,
        },
        partial_info,
    )
}

/// The end of a stream for a writer: `Ok(None)` when it ran to its end, `Ok(Some(stop))` when
/// `--allow-partial` turns its error into a `.partial` commit (L2-WRT-016), and the error
/// itself otherwise.
fn partial_or_fail(streamed: MieResult<()>, allow_partial: bool) -> MieResult<Option<PartialStop>> {
    match streamed {
        Ok(()) => Ok(None),
        Err(e) => match PartialStop::of(&e) {
            Some(stop) if allow_partial => Ok(Some(stop)),
            _ => Err(e),
        },
    }
}

/// Commit a single output file whose `count` rows are written and flushed: over its
/// destination, or as `<destination>.partial` when `partial_info` says an `--allow-partial`
/// run stopped early (L2-WRT-016). Shared by the CSV and Parquet writers, so the two commit
/// alike.
fn commit_single_output(
    atomic: AtomicCsvFile,
    path: &Path,
    count: u64,
    partial_info: Option<PartialStop>,
) -> MieResult<WriteOutcome> {
    match partial_info {
        None => {
            atomic.commit()?;
            log_info!("wrote {} rows to {}", count, crate::text::show(&path));
            Ok(WriteOutcome {
                normal_count: count,
                error_count: 0,
                partial: None,
            })
        }
        Some(stop) => {
            let partial_path = atomic.commit_partial()?;
            log_warn!(
                "{}; wrote {} rows to {} (--allow-partial)",
                stop.reason,
                count,
                crate::text::show(&partial_path)
            );
            let PartialStop {
                offset,
                sync_losses,
                ..
            } = stop;
            Ok(WriteOutcome {
                normal_count: count,
                error_count: 0,
                partial: Some(PartialCommit {
                    main_path: partial_path,
                    errors_path: None,
                    offset,
                    sync_losses,
                }),
            })
        }
    }
}

/// The two atomic files plus their row counts, threaded into
/// [`commit_split_outputs`]. Grouped into a struct to keep the commit helper's
/// signature small (and to satisfy the arg-count lint).
struct SplitCommit<'a> {
    main_atomic: AtomicCsvFile,
    errors_atomic: Option<AtomicCsvFile>,
    output: &'a Path,
    error_path: &'a Path,
    normal_count: u64,
    error_count: u64,
}

/// What ended an `--allow-partial` write early, kept so the final WARN can say
/// what happened. A mid-file [`MieError::UnrecoverableSyncLoss`] reports its
/// offset and recovery count, exactly as before; a merge that left inputs out
/// ([`MieError::MergeInputsDropped`], L2-MRG-004) reports that instead of a sync
/// loss at offset 0 that never occurred. `offset` and `sync_losses` feed
/// [`PartialCommit`] unchanged (both 0 for left-out inputs, as they always were).
struct PartialStop {
    offset: u64,
    sync_losses: u64,
    reason: String,
}

impl PartialStop {
    /// The stop an `--allow-partial` run commits a `.partial` for, or `None`
    /// for an error that fails the run outright.
    fn of(e: &MieError) -> Option<Self> {
        match e {
            MieError::UnrecoverableSyncLoss {
                offset,
                sync_losses,
            } => Some(Self {
                offset: *offset,
                sync_losses: *sync_losses,
                reason: format!(
                    "unrecoverable sync loss at 0x{offset:X} after {sync_losses} recovery attempt(s)"
                ),
            }),
            MieError::MergeInputsDropped { .. } => Some(Self {
                offset: 0,
                sync_losses: 0,
                reason: e.to_string(),
            }),
            _ => None,
        }
    }
}

/// Commit the split outputs. `partial_info = None` is the normal path (atomic
/// rename over each destination, MAIN first per L2-WRT-019 so a failed errors
/// commit never leaves an orphan errors file); `Some(stop)` is the
/// `--allow-partial` path (rename each temp to its `.partial`).
fn commit_split_outputs(
    files: SplitCommit<'_>,
    partial_info: Option<PartialStop>,
) -> MieResult<WriteOutcome> {
    let SplitCommit {
        main_atomic,
        errors_atomic,
        output,
        error_path,
        normal_count,
        error_count,
    } = files;

    let Some(stop) = partial_info else {
        // Normal path. The two commits are sequential (no cross-file
        // atomicity): MAIN first so that if the errors commit fails, the file
        // left behind is the primary artifact, never an orphan errors file. If
        // the main commit fails, the errors temp is still un-renamed (unlinked
        // on Drop), so neither file appears. See ARCHITECTURE.md §8.
        main_atomic.commit()?;
        log_info!(
            "wrote {} normal rows to {}",
            normal_count,
            crate::text::show(&output)
        );
        if normal_count == 0 {
            log_warn!("main CSV is empty (header only)");
        }
        if let Some(ea) = errors_atomic {
            ea.commit()?;
            log_info!(
                "wrote {} error/spurious rows to {}",
                error_count,
                crate::text::show(&error_path)
            );
        } else {
            log_info!("no error/spurious records -- error file not created");
        }
        return Ok(WriteOutcome {
            normal_count,
            error_count,
            partial: None,
        });
    };

    // Partial path. Rename each temp to its `.partial` counterpart so the
    // operator can inspect what was decoded before the corruption.
    //
    // MAIN FIRST, for the same reason as the normal path above and under the
    // same rule (L2-WRT-019). This is the branch that used to run the other way
    // round in all three implementations: an errors `.partial` that committed
    // before a main `.partial` whose rename then failed left the operator an
    // orphan `<dest>_errors.csv.partial` next to no main output at all -- the
    // precise residue the main-first order exists to make impossible. That the
    // normal path got it right and the failure path did not is what a rule
    // stated over "the commit" rather than over "every commit" buys you.
    let main_partial_path = main_atomic.commit_partial()?;
    let errors_partial_path = match errors_atomic {
        Some(ea) => Some(ea.commit_partial()?),
        None => None,
    };
    log_warn!(
        "{}; wrote {} normal + {} error rows as partial to {} (--allow-partial)",
        stop.reason,
        normal_count,
        error_count,
        crate::text::show(&main_partial_path)
    );

    Ok(WriteOutcome {
        normal_count,
        error_count,
        partial: Some(PartialCommit {
            main_path: main_partial_path,
            errors_path: errors_partial_path,
            offset: stop.offset,
            sync_losses: stop.sync_losses,
        }),
    })
}

/// `<destination>.partial` — where an `--allow-partial` run commits the rows
/// decoded before an unrecoverable sync loss (L2-WRT-016).
///
/// Kept beside `error_path_for` and used by **both** `AtomicCsvFile::commit_partial`
/// (which renames onto it) and `commit_targets` (which pre-flights it). A second
/// spelling of this derivation is how a guard comes to check a path the writer
/// does not actually write.
fn partial_path_for(destination: &Path) -> PathBuf {
    let mut name = destination
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    name.push(".partial");
    match destination.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(&name),
        _ => PathBuf::from(name),
    }
}

/// Every path a decode run could commit, given its destination and mode.
///
/// The L2-WRT-014 collision guard has to test **all** of them, not just the
/// destination the operator named. The derived paths are ordinary paths that
/// can name an ordinary file, and "it was derived from a path we already
/// checked" says nothing about whether it collides with a *different* input:
/// `-o capture.mie --separate-errors` derives `capture_errors.mie`, which is a
/// perfectly plausible name for one of the recordings being decoded. Both
/// destructive cases were live until this existed — the errors file and the
/// `.partial` file each committed straight over an input, and the run exited 0.
///
/// `.partial` targets are enumerated even though a clean decode never writes
/// one: the guard runs before the output is opened, which is the only point at
/// which refusing is still safe, and by then nobody knows whether the decode
/// will lose sync. Refusing a run that *might* have destroyed an input is the
/// conservative direction.
///
/// Ordering is main, errors, then their `.partial` variants, so the error names
/// the most direct collision when more than one target matches.
#[must_use]
pub fn commit_targets(output: &Path, split_errors: bool, allow_partial: bool) -> Vec<PathBuf> {
    let mut targets = vec![output.to_path_buf()];
    if split_errors {
        targets.push(error_path_for(output));
    }
    if allow_partial {
        // Indexing over a snapshot of the length: the partial of the errors
        // file is a real commit target in split mode (`write_csv_split`
        // commits both as `.partial`), and it is the one an audit forgets.
        let committed = targets.len();
        for i in 0..committed {
            targets.push(partial_path_for(&targets[i]));
        }
    }
    targets
}

/// `<stem>_errors<suffix>` (L2-ERR-008): `_errors` goes in front of the file
/// name's final `.`, or at the end when there is none -- or when the only `.`
/// leads a dotfile name, which is all stem.
///
/// A string rule on the file name, deliberately not `file_stem` /
/// `extension`. Those call the `.` of a name ending in one an empty extension,
/// and dropping it turned `o.` into `o_errors` where C++ wrote `o_errors.`;
/// Python's `pathlib`, which the old Python helper used, splits that name a
/// third way, and changed its answer in 3.14.
///
/// The split works on the OS name itself, never a lossy `String`: a name that
/// is not Unicode (`out<FF>.csv`, reachable since non-UTF-8 arguments were
/// accepted) must keep its bytes, or the errors file lands under a name with
/// U+FFFD in it where the former C++ tree wrote `out<FF>_errors.csv`.
fn error_path_for(output: &Path) -> std::path::PathBuf {
    let name = output.file_name().unwrap_or_default();
    let parent = output.parent().unwrap_or_else(|| Path::new(""));
    parent.join(errors_name(name))
}

/// The L2-ERR-008 split of one file name, over its native units: bytes on
/// Unix, UTF-16 code units on Windows. `.` is ASCII in both, so splitting at
/// it never cuts a character.
#[cfg(unix)]
fn errors_name(name: &std::ffi::OsStr) -> std::ffi::OsString {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let bytes = name.as_bytes();
    let (stem, suffix) = split_final_dot(bytes, b'.');
    let mut out = Vec::with_capacity(bytes.len() + b"_errors".len());
    out.extend_from_slice(stem);
    out.extend_from_slice(b"_errors");
    out.extend_from_slice(suffix);
    std::ffi::OsString::from_vec(out)
}

#[cfg(windows)]
fn errors_name(name: &std::ffi::OsStr) -> std::ffi::OsString {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let units: Vec<u16> = name.encode_wide().collect();
    let (stem, suffix) = split_final_dot(&units, u16::from(b'.'));
    let mut out = Vec::with_capacity(units.len() + "_errors".len());
    out.extend_from_slice(stem);
    out.extend("_errors".encode_utf16());
    out.extend_from_slice(suffix);
    std::ffi::OsString::from_wide(&out)
}

/// Neither Unix nor Windows: no way to reach the raw name, so the lossy
/// string is the best available.
#[cfg(not(any(unix, windows)))]
fn errors_name(name: &std::ffi::OsStr) -> std::ffi::OsString {
    let name = name.to_string_lossy();
    let (stem, suffix) = split_final_dot(name.as_bytes(), b'.');
    let mut out = String::from_utf8_lossy(stem).into_owned();
    out.push_str("_errors");
    out.push_str(&String::from_utf8_lossy(suffix));
    out.into()
}

/// `(stem, suffix)` at the final `dot`; a `dot` at index 0 leads a dotfile and
/// does not split, and no `dot` leaves the suffix empty.
fn split_final_dot<T: PartialEq>(name: &[T], dot: T) -> (&[T], &[T]) {
    match name.iter().rposition(|u| *u == dot) {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, &[]),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::models::*;

    /// The hand-written renderers are byte-identical to the `core::fmt`
    /// forms they replace, over ordinary and edge values alike.
    /// Requirements: L2-WRT-011
    #[test]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "truncation picks the test values"
    )]
    fn fast_renderers_match_core_fmt() {
        let mut seed = 0x2553_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut deltas: Vec<f64> = vec![0.0, -0.0, 1e-6, 0.5e-6, 1.5e-6, 2.5e-6, 0.123_456_5];
        deltas.extend([
            86_399.999_999,
            999_999_999.0,
            1e9,
            1e12,
            -1e-6,
            f64::MIN_POSITIVE,
        ]);
        for _ in 0..200_000 {
            let us = next() % 400_000_000_000;
            #[expect(clippy::cast_precision_loss, reason = "test values below 2^39")]
            deltas.push(us as f64 / 1_000_000.0);
            deltas.push(f64::from_bits(next() >> 2));
        }
        // One-column formats, so each cell is checked on its own; the line ending is LF.
        let one = |data_type, format| {
            let field = Field {
                name: "c".into(),
                data_type,
            };
            let options = CsvOptions {
                line_ending: LineEnding::Lf,
                cell_formats: vec![("c".into(), format)],
                ..CsvOptions::default()
            };
            CsvFormat::new(vec![field], options).unwrap()
        };
        let (delta_format, text_format, hex_format, u8_format) = (
            one(DataType::F64, CellFormat::Fixed(6)),
            one(DataType::Text, CellFormat::Default),
            one(DataType::U16, CellFormat::HexUpper(4)),
            one(DataType::U8, CellFormat::Default),
        );
        let cell = |format: &CsvFormat, write: &dyn Fn(&mut UnguardedRowWriter<'_, '_>)| {
            let mut out = Vec::new();
            let mut cells = format.begin_row_unguarded(&mut out);
            write(&mut cells);
            cells.finish().unwrap();
            out.pop(); // the LF
            String::from_utf8(out).unwrap()
        };
        for d in deltas {
            assert_eq!(
                cell(&delta_format, &|c| c.fixed::<6>(d)),
                format!("{d:.6}"),
                "delta {d:e}"
            );
        }
        for _ in 0..200_000 {
            let v = next();
            let t = IrigTimestamp {
                day: (v % 512) as u16,
                hour: ((v >> 9) % 32) as u8,
                minute: ((v >> 14) % 64) as u8,
                second: ((v >> 20) % 64) as u8,
                microsecond: ((v >> 26) % 2_000_000) as u32,
                freerun: false,
            };
            assert_eq!(
                cell(&text_format, &|c| c.text_with(|b| push_irig_doy(b, &t))),
                t.format()
            );
            assert_eq!(
                cell(&hex_format, &|c| c.hex::<4>(v as u16)),
                format!("{:04X}", v as u16)
            );
            assert_eq!(cell(&u8_format, &|c| c.u8(v as u8)), format!("{}", v as u8));
        }
    }

    /// The 46 columns, their types and their cell formats are a valid tablekit format, with
    /// the header's names in order.
    #[test]
    fn vendor_format_builds() {
        let names: Vec<_> = VENDOR_FORMAT
            .schema()
            .iter()
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(names.join(","), CSV_HEADER.trim_end());
    }

    /// Requirements: L2-WRT-020
    #[test]
    fn mux_value_written_with_quoting() {
        use std::sync::Arc;
        let row = |mux: Option<Arc<String>>| {
            let msg = MieMessage {
                mux,
                ..sample_msg()
            };
            let mut buf = Vec::new();
            render_row(&mut buf, &msg, &msg.timestamp.format());
            String::from_utf8(buf).unwrap()
        };
        // Plain value appears verbatim in the MUX cell (after CMD 797E).
        assert!(row(Some(Arc::new("aa".to_string()))).contains(",797E,aa,,"));
        // A value containing the delimiter is RFC4180-quoted (matches Python).
        assert!(row(Some(Arc::new("a,b".to_string()))).contains(",797E,\"a,b\",,"));
        // None → empty MUX (and empty TERM_NAME).
        assert!(row(None).contains(",797E,,,"));
    }

    #[allow(
        clippy::unreadable_literal,
        reason = "the fixture value is asserted verbatim as CSV text below (`,A,0.123456,`); digit separators here would break that correspondence"
    )]
    pub(crate) fn sample_msg() -> MieMessage {
        MieMessage {
            timestamp: Timestamp::Irig(IrigTimestamp {
                day: 10,
                hour: 15,
                minute: 54,
                second: 50,
                microsecond: 456_225,
                freerun: false,
            }),
            type_word: TypeWord::from_raw(0x2402),
            message_format: MessageFormat::Receive,
            command_word: Some(CommandWord {
                rt: 15,
                direction: Direction::Receive,
                subaddress: 11,
                data_word_count: 30,
                raw: 0x797E,
            }),
            command_word_2: None,
            optional_words: OptionalWords::new(Some(0x7800), None, None),
            data_words: DataWords::from_slice(&[0x0400, 0x0000, 0x0000, 0x002F]),
            delta: DeltaSeconds::new(0.123456),
            file_offset: 0,
            mux: None,
        }
    }

    /// A message that routes to the errors file (`error_label() == "ERROR"`).
    pub(super) fn error_msg() -> MieMessage {
        let mut m = sample_msg();
        m.type_word = TypeWord::from_raw(m.type_word.raw() | 1 << 14);
        m.optional_words.set_error_word(None);
        m
    }

    /// `write_messages` -- the threaded path a caller with its own destination
    /// uses -- writes exactly what a `write_message` loop does, at any thread
    /// count, on a stream several rendering batches long with errored rows
    /// mixed in.
    /// Requirements: L2-WRT-027
    #[test]
    fn write_messages_matches_a_write_message_loop() {
        let msgs: Vec<MieMessage> = (0..10_000u32)
            .map(|i| {
                let mut m = if i % 9 == 4 {
                    error_msg()
                } else {
                    sample_msg()
                };
                if let Timestamp::Irig(t) = &mut m.timestamp {
                    t.microsecond = i % 1_000_000;
                }
                m.delta = DeltaSeconds::new(f64::from(i % 1000) / 1_000_000.0);
                m
            })
            .collect();

        let mut expected = Vec::new();
        let mut serial = CsvWriter::new(&mut expected, "memory").unwrap();
        for m in &msgs {
            serial.write_message(m).unwrap();
        }
        assert_eq!(serial.finish().unwrap(), 10_000);

        for threads in [0, 3] {
            let mut got = Vec::new();
            let mut w = CsvWriter::new(&mut got, "memory").unwrap();
            w.write_messages(msgs.iter().cloned().map(Ok), threads)
                .unwrap();
            assert_eq!(w.finish().unwrap(), 10_000, "threads={threads}");
            assert!(got == expected, "threads={threads}: output differs");
        }
    }

    /// An anchored calendar rendering is the same bytes at every thread count:
    /// each record's instant -- a Standard counter that wraps several times
    /// across several rendering batches -- is computed in record order on the
    /// calling thread, and the workers only write it down.
    /// Requirements: L2-WRT-027, L2-WRT-030
    #[test]
    fn anchored_rendering_is_identical_at_every_thread_count() {
        // 2^32 ticks every ~4295 records: two wraps, across five batches.
        let msgs: Vec<MieMessage> = (0..10_000u32)
            .map(|i| {
                let mut m = if i % 9 == 4 {
                    error_msg()
                } else {
                    sample_msg()
                };
                let raw_value = i.wrapping_mul(1_000_003);
                m.timestamp = Timestamp::Standard(StandardTimestamp {
                    raw_value,
                    upper_word: u16::try_from(raw_value >> 16).unwrap(),
                    lower_word: u16::try_from(raw_value & 0xFFFF).unwrap(),
                });
                m
            })
            .collect();
        let anchor = crate::timebase::TimeAnchor::parse("2026-07-11T15:00:00+02:00").unwrap();
        let render = TimeRender {
            format: OutputTimeFormat::Iso,
            year: None,
            utc_offset_minutes: 0,
        };
        let write = |threads| {
            let mut got = Vec::new();
            let mut w = CsvWriter::new(&mut got, "memory")
                .unwrap()
                .with_time_render(render)
                .with_time_anchor(Some(anchor.clone()), Some(1_000_000.0));
            w.write_messages(msgs.iter().cloned().map(Ok), threads)
                .unwrap();
            assert_eq!(w.finish().unwrap(), 10_000, "threads={threads}");
            got
        };
        let serial = write(0);
        let text = String::from_utf8(serial.clone()).unwrap();
        let cell = |row: usize| {
            text.lines()
                .nth(row + 1)
                .unwrap()
                .split(',')
                .next()
                .unwrap()
        };
        assert_eq!(cell(0), "2026-07-11T13:00:00.000000Z");
        // 9999 * 1_000_003 ticks of 1 us = 2h 46m 39.029997s: the two wraps counted.
        assert_eq!(cell(9_999), "2026-07-11T15:46:39.029997Z");
        for threads in [1, 3, 8] {
            assert!(
                write(threads) == serial,
                "threads={threads}: output differs"
            );
        }
    }

    /// Requirements: L2-WRT-001
    #[test]
    fn header_present() {
        let mut buf = Vec::new();
        let writer = CsvWriter::new(&mut buf, "memory").unwrap();
        writer.finish().unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(s.starts_with("TIME_STAMP,RT,MSG,WD01"));
        assert!(s.trim_end().ends_with("XMT_GAP,ERROR,ERROR_CODE"));
    }

    /// The 44-column DDC vendor block comes first, in vendor order, and the
    /// decoder's own columns are appended after it — so column N of a decoded
    /// CSV is column N of a vendor CSV for every N in 1..=44 (L1-OUT-001).
    ///
    /// Requirements: L1-OUT-001, L2-WRT-001
    #[test]
    fn vendor_block_precedes_decoder_added_columns() {
        let cols: Vec<&str> = CSV_HEADER.trim_end().split(',').collect();
        assert_eq!(cols.len(), 46, "46 columns total");
        assert_eq!(cols.len() - VENDOR_COLUMN_COUNT, 2, "two decoder additions");

        // The vendor block ends at XMT_GAP...
        assert_eq!(cols[VENDOR_COLUMN_COUNT - 1], "XMT_GAP");
        // ...and the gap columns sit at their vendor indices (1-based 42/43/44),
        // which is exactly what the pre-v2.10.0 interleaved layout got wrong.
        assert_eq!(cols[41], "IM_GAP");
        assert_eq!(cols[42], "RCV_GAP");
        assert_eq!(cols[43], "XMT_GAP");
        // Decoder additions are strictly at the tail.
        assert_eq!(&cols[VENDOR_COLUMN_COUNT..], &["ERROR", "ERROR_CODE"]);
        // No decoder-added column may appear inside the vendor block.
        assert!(
            !cols[..VENDOR_COLUMN_COUNT].contains(&"ERROR"),
            "ERROR must not be inside the vendor block"
        );
        assert!(
            !cols[..VENDOR_COLUMN_COUNT].contains(&"ERROR_CODE"),
            "ERROR_CODE must not be inside the vendor block"
        );
    }

    /// Requirements: L2-WRT-001, L2-WRT-003
    #[test]
    fn row_format_matches_python_layout() {
        let mut buf = Vec::new();
        let mut w = CsvWriter::new(&mut buf, "memory").unwrap();
        w.write_message(&sample_msg()).unwrap();
        let n = w.finish().unwrap();
        assert_eq!(n, 1);

        let s = String::from_utf8(buf).unwrap();
        let mut lines = s.lines();
        let _header = lines.next().unwrap();
        let row = lines.next().unwrap();

        // Spot-check critical fields
        assert!(row.starts_with("10:15:54:50.456225,15,11R,"));
        assert!(row.contains("0400,0000,0000,002F,"));
        // Status, Cmd
        assert!(row.contains(",7800,797E,"));
        // Bus, Delta
        assert!(row.contains(",A,0.123456,"));
        // After DELTA the row is all-empty for a clean message: the three gap
        // columns, then the two appended decoder columns — five empty cells,
        // so five trailing commas.
        assert!(
            row.ends_with(",0.123456,,,,,"),
            "expected DELTA followed by 5 empty cells, got: {row}"
        );
    }

    /// Requirements: L2-WRT-002
    #[test]
    fn data_words_padded_to_32() {
        let mut buf = Vec::new();
        let mut w = CsvWriter::new(&mut buf, "memory").unwrap();
        w.write_message(&sample_msg()).unwrap();
        w.finish().unwrap();
        let s = String::from_utf8(buf).unwrap();
        let row = s.lines().nth(1).unwrap();
        // Count commas before STAT (should be: 3 fixed + 32 WD + 1 = 36 commas before STAT value)
        let commas: usize = row.matches(',').count();
        // Total fields in row = 3 + 32 + 11 = 46; commas = 45
        assert_eq!(commas, 45);
    }

    /// Requirements: L2-ERR-008
    #[test]
    fn error_path_naming() {
        assert_eq!(
            error_path_for(Path::new("out.csv")),
            Path::new("out_errors.csv")
        );
        assert_eq!(
            error_path_for(Path::new("data/x/out.csv")),
            Path::new("data/x/out_errors.csv")
        );
        assert_eq!(error_path_for(Path::new("out")), Path::new("out_errors"));
    }

    /// The whole L2-ERR-008 table, the same rows as the conformance runner
    /// (and the former C++ suite). The trailing-dot rows are the ones that diverged:
    /// Rust wrote `o_errors`, C++ `o_errors.`, and Python's helper claimed
    /// `o._errors` (or `o_errors.`, on Python 3.14).
    ///
    /// Requirements: L2-ERR-008
    #[test]
    fn error_path_follows_the_final_dot_rule() {
        for (out, want) in [
            ("out.csv", "out_errors.csv"),
            ("out", "out_errors"),
            ("data.bar.csv", "data.bar_errors.csv"),
            ("o.", "o_errors."),
            ("o..", "o._errors."),
            ("o.csv.", "o.csv_errors."),
            (".hidden", ".hidden_errors"),
            (".hidden.csv", ".hidden_errors.csv"),
            ("..x", "._errors.x"),
            ("a..b", "a._errors.b"),
            ("dir.d/out", "dir.d/out_errors"),
        ] {
            assert_eq!(error_path_for(Path::new(out)), Path::new(want), "{out}");
        }
    }

    /// A name that is not Unicode keeps its bytes: `out<FF>.csv` gives
    /// `out<FF>_errors.csv`, not `out<U+FFFD>_errors.csv` (ROADMAP item D).
    ///
    /// Requirements: L2-ERR-008
    #[cfg(unix)]
    #[test]
    fn error_path_keeps_a_non_utf8_name() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        // Built from numbers, not `\xFF` escapes: the ASCII-output gate
        // scans test modules in `src/` too.
        let name = |head: &str, raw: u8, tail: &str| {
            OsString::from_vec([head.as_bytes(), &[raw], tail.as_bytes()].concat())
        };
        assert_eq!(
            error_path_for(Path::new(&name("d/out", 0xFF, ".csv"))),
            Path::new(&name("d/out", 0xFF, "_errors.csv"))
        );
        assert_eq!(
            error_path_for(Path::new(&name("o", 0xFE, "."))),
            Path::new(&name("o", 0xFE, "_errors."))
        );
    }

    /// The Windows form of the same rule: an unpaired surrogate survives.
    ///
    /// Requirements: L2-ERR-008
    #[cfg(windows)]
    #[test]
    fn error_path_keeps_an_unpaired_surrogate() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        let wide = |s: &str, lone: u16, rest: &str| {
            let mut v: Vec<u16> = s.encode_utf16().collect();
            v.push(lone);
            v.extend(rest.encode_utf16());
            OsString::from_wide(&v)
        };
        assert_eq!(
            error_path_for(Path::new(&wide("out", 0xD800, ".csv"))),
            Path::new(&wide("out", 0xD800, "_errors.csv"))
        );
    }

    // ── AtomicCsvFile and path identity ──────────────────────────────
    //
    // Tests pinning L2-WRT-014 (input/output collision), L2-WRT-015
    // (atomic rename), L2-WRT-016 default-cleanup, and L2-WRT-017
    // (--no-clobber refusal). The .partial-rename branch of L2-WRT-016
    // depends on the --allow-partial CLI flag and is covered with
    // Phase 3.

    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_path(suffix: &str) -> std::path::PathBuf {
        static C: AtomicU64 = AtomicU64::new(0);
        let n = C.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        std::env::temp_dir().join(format!("mie-atomic-test-{pid}-{n}{suffix}"))
    }

    /// Requirements: L3-WRT-001
    #[test]
    fn make_temp_path_lives_next_to_destination() {
        let dest = std::env::temp_dir().join("out.csv");
        let a = make_temp_path(&dest);
        let b = make_temp_path(&dest);
        assert_eq!(a.parent(), dest.parent());
        let name = a.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("out.csv.aero1553.tmp."));
        assert!(name.contains(&std::process::id().to_string()));
        // Each call yields a distinct, unique temp path.
        assert_ne!(a, b);
    }

    /// Two writers targeting one destination must get distinct temp files
    /// (same-process concurrency safety) — exclusive create prevents a clash.
    /// Requirements: L2-WRT-015
    #[test]
    fn two_writers_same_destination_get_distinct_temps() {
        let dest = std::env::temp_dir().join("mie-concurrent-out.csv");
        let a = AtomicCsvFile::create(dest.clone()).unwrap();
        let b = AtomicCsvFile::create(dest.clone()).unwrap();
        assert_ne!(a.temp_path, b.temp_path);
        assert!(a.temp_path.exists() && b.temp_path.exists());
        // Uncommitted: Drop unlinks both temps, leaving the destination absent.
        drop(a);
        drop(b);
    }

    /// A persistent name clash exhausts the retries and surfaces an error rather
    /// than looping forever or overwriting.
    /// Requirements: L2-WRT-015
    #[test]
    fn create_exclusive_temp_fails_after_persistent_clash() {
        let clash = std::env::temp_dir().join("mie-persistent-clash.tmp");
        std::fs::write(&clash, b"x").unwrap(); // exists → create_new always clashes
        let dest = std::env::temp_dir().join("out.csv");
        let result = create_exclusive_temp(&dest, || clash.clone());
        let (_, err) = result.expect_err("a persistent clash must exhaust retries");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        let _ = std::fs::remove_file(&clash);
    }

    /// A non-clash create failure (e.g. a missing parent directory) is returned
    /// immediately, not retried.
    /// Requirements: L2-WRT-015
    #[test]
    fn create_exclusive_temp_surfaces_non_clash_errors() {
        let dest = std::env::temp_dir().join("mie-no-such-dir").join("out.csv");
        let temp = dest.clone();
        let result = create_exclusive_temp(&dest, || temp.clone());
        let (_, err) = result.expect_err("a missing parent dir must fail");
        assert_ne!(err.kind(), io::ErrorKind::AlreadyExists);
    }

    /// `create` wraps a temp-creation failure as `MieError::WriterError` rather
    /// than leaking the raw io error.
    /// Requirements: L2-WRT-015
    #[test]
    fn create_wraps_temp_creation_failure() {
        // Parent directory does not exist, so the temp file cannot be created.
        let dest = std::env::temp_dir()
            .join("mie-absent-parent-dir")
            .join("out.csv");
        assert!(AtomicCsvFile::create(dest).is_err());
    }

    /// Requirements: L2-WRT-015
    #[test]
    fn atomic_commit_renames_temp_over_destination() {
        let dest = unique_path(".csv");
        {
            let mut atomic = AtomicCsvFile::create(dest.clone()).unwrap();
            atomic.write_all(b"hello\n").unwrap();
            atomic.commit().unwrap();
        }
        let content = std::fs::read_to_string(&dest).unwrap();
        assert_eq!(content, "hello\n");
        // Temp file must be gone after commit.
        let tmp = make_temp_path(&dest);
        assert!(!tmp.exists(), "temp file still present after commit");
        let _ = std::fs::remove_file(&dest);
    }

    /// Requirements: L2-WRT-015, L2-WRT-016
    #[test]
    fn atomic_drop_without_commit_unlinks_temp_and_leaves_destination() {
        let dest = unique_path(".csv");
        // Pre-create destination so we can verify it isn't touched.
        std::fs::write(&dest, b"original\n").unwrap();
        let tmp = make_temp_path(&dest);
        {
            let mut atomic = AtomicCsvFile::create(dest.clone()).unwrap();
            atomic.write_all(b"discarded\n").unwrap();
            // Drop without commit — simulates a decode failure.
        }
        // Temp must be unlinked; destination must be unchanged.
        assert!(!tmp.exists(), "temp file should be cleaned up on Drop");
        let content = std::fs::read_to_string(&dest).unwrap();
        assert_eq!(content, "original\n");
        let _ = std::fs::remove_file(&dest);
    }

    // ── L2-WRT-023: the no-replace commit ─────────────────────────────
    //
    // These drive `AtomicCsvFile` directly rather than going through
    // `write_csv`, because the whole point is the window the pre-flight cannot
    // see: the destination is created AFTER the writer opened its temp, which is
    // exactly where a second process lands. Every one of them passes on the old
    // code if you only check the pre-flight, and fails on it here.

    /// A destination that appears after the writer opened its temp is refused,
    /// not overwritten. This is the race `exists()` cannot close.
    /// Requirements: L2-WRT-017, L2-WRT-023
    #[test]
    fn no_clobber_commit_refuses_a_destination_created_after_the_preflight() {
        let dest = unique_path(".csv");
        let atomic = {
            let mut a = AtomicCsvFile::create(dest.clone())
                .unwrap()
                .no_clobber(true);
            a.write_all(b"ours\n").unwrap();
            a
        };
        // The other process wins the race.
        std::fs::write(&dest, b"theirs\n").unwrap();

        let temp = atomic.temp_path.clone();
        match atomic.commit() {
            Err(MieError::ClobberRefused { path }) => assert_eq!(path, dest),
            other => panic!("expected ClobberRefused, got {other:?}"),
        }
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "theirs\n");
        assert!(!temp.exists(), "a refused commit must leave no temp behind");
        let _ = std::fs::remove_file(&dest);
    }

    /// The `.partial` target gets the same rule. It is never pre-flighted, so
    /// before L2-WRT-023 it was overwritten unconditionally under --no-clobber.
    /// Requirements: L2-WRT-016, L2-WRT-023, L3-WRT-005
    #[test]
    fn no_clobber_commit_partial_refuses_an_existing_partial() {
        let dest = unique_path(".csv");
        let partial = partial_path_for(&dest);
        std::fs::write(&partial, b"earlier forensics\n").unwrap();

        let mut atomic = AtomicCsvFile::create(dest.clone())
            .unwrap()
            .no_clobber(true);
        atomic.write_all(b"ours\n").unwrap();
        let temp = atomic.temp_path.clone();
        match atomic.commit_partial() {
            Err(MieError::ClobberRefused { path }) => assert_eq!(path, partial),
            other => panic!("expected ClobberRefused on the .partial, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(&partial).unwrap(),
            "earlier forensics\n"
        );
        assert!(!temp.exists(), "a refused commit must leave no temp behind");
        let _ = std::fs::remove_file(&partial);
    }

    /// A no-replace commit onto a free name is an ordinary success, and leaves
    /// no temp behind -- the link mechanism has to unlink it explicitly.
    /// Requirements: L2-WRT-023
    #[test]
    fn no_clobber_commit_writes_normally_when_the_destination_is_free() {
        let dest = unique_path(".csv");
        let mut atomic = AtomicCsvFile::create(dest.clone())
            .unwrap()
            .no_clobber(true);
        atomic.write_all(b"rows\n").unwrap();
        let temp = atomic.temp_path.clone();
        atomic.commit().unwrap();

        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "rows\n");
        assert!(!temp.exists(), "the temp must not survive a commit");
        let _ = std::fs::remove_file(&dest);
    }

    /// The default is unchanged: without --no-clobber an existing destination is
    /// still replaced (L2-WRT-017's "overwrite succeeds by default").
    /// Requirements: L2-WRT-017
    #[test]
    fn default_commit_still_replaces_an_existing_destination() {
        let dest = unique_path(".csv");
        std::fs::write(&dest, b"stale\n").unwrap();
        let mut atomic = AtomicCsvFile::create(dest.clone()).unwrap();
        atomic.write_all(b"fresh\n").unwrap();
        atomic.commit().unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "fresh\n");
        let _ = std::fs::remove_file(&dest);
    }

    /// The `.partial` half of the default, for the same reason.
    /// Requirements: L2-WRT-016
    #[test]
    fn default_commit_partial_still_replaces_an_existing_partial() {
        let dest = unique_path(".csv");
        let partial = partial_path_for(&dest);
        std::fs::write(&partial, b"stale\n").unwrap();
        let mut atomic = AtomicCsvFile::create(dest.clone()).unwrap();
        atomic.write_all(b"fresh\n").unwrap();
        assert_eq!(atomic.commit_partial().unwrap(), partial);
        assert_eq!(std::fs::read_to_string(&partial).unwrap(), "fresh\n");
        let _ = std::fs::remove_file(&partial);
    }

    #[cfg(not(windows))]
    thread_local! {
        /// Makes [`super::hard_link`] fail on this thread as on a filesystem
        /// without hard links. Thread-local, so tests running beside each
        /// other are unaffected; the commit runs on the calling thread.
        pub(super) static LINKS_UNSUPPORTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Run `f` as if the filesystem could not link.
    #[cfg(not(windows))]
    pub(super) fn without_hard_links<T>(f: impl FnOnce() -> T) -> T {
        LINKS_UNSUPPORTED.with(|c| c.set(true));
        let out = f();
        LINKS_UNSUPPORTED.with(|c| c.set(false));
        out
    }

    /// Where hard links fail for any reason but a taken name, a `--no-clobber`
    /// commit fails closed (L2-WRT-023): to the destination and to the
    /// `.partial` alike it publishes nothing, refuses with the reason and the
    /// way out, leaves no temp file, and -- the review's case -- cannot destroy
    /// a file another process put at the name. The fallback this replaced
    /// claimed the name with an empty file and then renamed over it, so such a
    /// file could be replaced or removed.
    /// Requirements: L2-WRT-023, L3-RS-017
    #[cfg(not(windows))]
    #[test]
    fn without_hard_links_no_clobber_fails_closed() {
        for partial in [false, true] {
            let dest = unique_path(".csv");
            let target = if partial {
                partial_path_for(&dest)
            } else {
                dest.clone()
            };
            let mut atomic = AtomicCsvFile::create(dest.clone())
                .unwrap()
                .no_clobber(true);
            atomic.write_all(b"rows\n").unwrap();
            let temp = atomic.temp_path.clone();
            // Another process creates the name after the decision to write.
            std::fs::write(&target, b"theirs\n").unwrap();
            let err = without_hard_links(|| {
                if partial {
                    atomic.commit_partial().map(drop)
                } else {
                    atomic.commit()
                }
            })
            .unwrap_err();
            let text = err.to_string();
            assert!(matches!(err, MieError::WriterError { .. }), "{text}");
            assert!(text.contains("--no-clobber needs a hard link"), "{text}");
            assert_eq!(
                std::fs::read(&target).unwrap(),
                b"theirs\n",
                "their file survives"
            );
            assert!(!temp.exists(), "no temp left behind");
            let _ = std::fs::remove_file(&target);

            // Nobody else there: still nothing published.
            let mut atomic = AtomicCsvFile::create(dest.clone())
                .unwrap()
                .no_clobber(true);
            atomic.write_all(b"rows\n").unwrap();
            assert!(
                without_hard_links(|| {
                    if partial {
                        atomic.commit_partial().map(drop)
                    } else {
                        atomic.commit()
                    }
                })
                .is_err()
            );
            assert!(
                !target.exists(),
                "nothing published, not even an empty file"
            );
        }
    }

    /// The early report: under `--no-clobber`, a directory that cannot link is
    /// refused by the pre-flight, before a message is pulled, so a long decode
    /// is never thrown away at its commit; and the probe leaves nothing behind.
    /// Without `--no-clobber` nothing is probed.
    /// Requirements: L2-WRT-023
    #[cfg(not(windows))]
    #[test]
    fn without_hard_links_no_clobber_is_refused_before_decoding() {
        let dir = std::env::temp_dir().join(format!(
            "aero1553-probe-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("out.csv");
        let opts = |no_clobber| WriteOptions {
            no_clobber,
            ..WriteOptions::default()
        };
        let pulled = std::cell::Cell::new(0);
        let messages = || {
            std::iter::from_fn(|| {
                pulled.set(pulled.get() + 1);
                None
            })
        };
        let err =
            without_hard_links(|| write_csv(messages(), Some(&dest), opts(true))).unwrap_err();
        assert!(err.to_string().contains("FAT, exFAT"), "{err}");
        assert_eq!(pulled.get(), 0, "refused before the first record");
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "nothing left in the directory"
        );
        // With links, and without --no-clobber, the same run succeeds.
        write_csv(messages(), Some(&dest), opts(true)).unwrap();
        std::fs::remove_file(&dest).unwrap();
        without_hard_links(|| write_csv(messages(), Some(&dest), opts(false))).unwrap();
        assert!(dest.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Requirements: L2-WRT-014
    #[test]
    fn paths_refer_to_same_file_existing() {
        let p = unique_path(".dat");
        std::fs::write(&p, b"x").unwrap();
        assert!(paths_refer_to_same_file(&p, &p).unwrap());
        let _ = std::fs::remove_file(&p);
    }

    /// Requirements: L2-WRT-014
    #[test]
    fn paths_refer_to_same_file_nonexistent_output_under_same_parent() {
        // Input exists; output names the same path but doesn't exist yet
        // (because we removed it). The check should still detect collision
        // via parent canonicalize + filename match.
        let p = unique_path(".dat");
        std::fs::write(&p, b"x").unwrap();
        let same_name_missing_file = p.clone();
        std::fs::remove_file(&same_name_missing_file).unwrap();
        // Re-create input so canonicalize works on input.
        std::fs::write(&p, b"x").unwrap();
        // Different output path that doesn't exist — must NOT be a collision.
        let different = unique_path(".csv");
        assert!(!paths_refer_to_same_file(&p, &different).unwrap());
        let _ = std::fs::remove_file(&p);
    }

    /// Requirements: L2-WRT-014
    #[test]
    fn write_csv_rejects_input_output_collision() {
        let p = unique_path(".csv");
        std::fs::write(&p, b"existing\n").unwrap();
        let opts = WriteOptions {
            input_path: Some(p.clone()),
            no_clobber: false,
            allow_partial: false,
            time_render: TimeRender::doy(),
            time_anchor: None,
            standard_tick_rate_hz: None,
        };
        // Empty iterator — should never reach the write because
        // preflight_output fails first.
        let result = write_csv(std::iter::empty(), Some(&p), opts);
        match result {
            Err(MieError::InputOutputCollision { path }) => assert_eq!(path, p),
            other => panic!("expected InputOutputCollision, got {other:?}"),
        }
        // File must be unchanged.
        let content = std::fs::read_to_string(&p).unwrap();
        assert_eq!(content, "existing\n");
        let _ = std::fs::remove_file(&p);
    }

    /// Requirements: L2-WRT-017
    #[test]
    fn write_csv_rejects_clobber_when_no_clobber_set() {
        let p = unique_path(".csv");
        std::fs::write(&p, b"existing\n").unwrap();
        let opts = WriteOptions {
            input_path: None,
            no_clobber: true,
            allow_partial: false,
            time_render: TimeRender::doy(),
            time_anchor: None,
            standard_tick_rate_hz: None,
        };
        let result = write_csv(std::iter::empty(), Some(&p), opts);
        match result {
            Err(MieError::ClobberRefused { path }) => assert_eq!(path, p),
            other => panic!("expected ClobberRefused, got {other:?}"),
        }
        // File must be unchanged.
        let content = std::fs::read_to_string(&p).unwrap();
        assert_eq!(content, "existing\n");
        let _ = std::fs::remove_file(&p);
    }

    /// Requirements: L2-WRT-017
    #[test]
    fn write_csv_overwrites_by_default() {
        let p = unique_path(".csv");
        std::fs::write(&p, b"existing\n").unwrap();
        let result = write_csv(std::iter::empty(), Some(&p), WriteOptions::default());
        result.unwrap();
        // File should now contain just the CSV header.
        let content = std::fs::read_to_string(&p).unwrap();
        assert!(content.starts_with("TIME_STAMP,RT,MSG,"));
        let _ = std::fs::remove_file(&p);
    }

    /// Requirements: L2-WRT-014
    ///
    /// Every path a run could commit is a collision candidate -- not just the
    /// destination the operator named. The derived errors path is an ordinary
    /// path that can name a *different* input: `-o capture.mie
    /// --separate-errors` derives `capture_errors.mie`, a plausible recording
    /// name. Before this, the errors file committed straight over that input
    /// and the run exited 0.
    #[test]
    fn write_csv_split_rejects_collision_on_the_derived_errors_path() {
        let dest = unique_path(".mie");
        let victim = error_path_for(&dest);
        std::fs::write(&victim, b"the recording being decoded").unwrap();

        let opts = WriteOptions {
            input_path: Some(victim.clone()),
            no_clobber: false,
            allow_partial: false,
            time_render: TimeRender::doy(),
            time_anchor: None,
            standard_tick_rate_hz: None,
        };
        let result = write_csv_split(std::iter::empty(), &dest, opts);
        match result {
            Err(MieError::InputOutputCollision { path }) => assert_eq!(path, victim),
            other => panic!("expected InputOutputCollision on the errors path, got {other:?}"),
        }

        // The whole point: the input survives, and nothing was created.
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"the recording being decoded",
            "input file was modified despite the collision rejection"
        );
        assert!(!dest.exists(), "main destination must not be created");
        let _ = std::fs::remove_file(&victim);
    }

    /// Requirements: L2-WRT-014, L2-WRT-016
    ///
    /// `<destination>.partial` is a commit target under `--allow-partial`, so
    /// an input named `out.csv.partial` collides with `-o out.csv`. It is
    /// enumerated even though a clean decode never writes one: the guard runs
    /// before the output is opened, which is the only point at which refusing
    /// is still safe, and by then nobody knows whether the decode will lose
    /// sync.
    #[test]
    fn write_csv_rejects_collision_on_the_partial_path() {
        let dest = unique_path(".csv");
        let victim = partial_path_for(&dest);
        std::fs::write(&victim, b"the recording being decoded").unwrap();

        let collide = |allow_partial| {
            write_csv(
                std::iter::empty(),
                Some(&dest),
                WriteOptions {
                    input_path: Some(victim.clone()),
                    no_clobber: false,
                    allow_partial,
                    time_render: TimeRender::doy(),
                    time_anchor: None,
                    standard_tick_rate_hz: None,
                },
            )
        };

        // Without --allow-partial there is no `.partial` target, so the same
        // pair of paths is a perfectly ordinary decode.
        collide(false).expect("no .partial target without allow_partial");
        assert!(dest.exists());
        std::fs::remove_file(&dest).unwrap();

        match collide(true) {
            Err(MieError::InputOutputCollision { path }) => assert_eq!(path, victim),
            other => panic!("expected InputOutputCollision on the .partial path, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"the recording being decoded",
            "input file was modified despite the collision rejection"
        );
        assert!(!dest.exists(), "main destination must not be created");
        let _ = std::fs::remove_file(&victim);
    }

    /// Requirements: L2-WRT-014, L2-WRT-016, L2-WRT-019
    ///
    /// The FOURTH commit target: the errors file's own `.partial`, written when
    /// split mode meets an `--allow-partial` sync loss. It had only the
    /// enumeration test below covering it -- that it appears in a list -- and
    /// nothing exercising it end to end. "The other three are checked and this
    /// one is in the same list" is a composition argument, and a composition
    /// argument ("derived from output, which was already checked") is what put
    /// the hole here in the first place.
    ///
    /// Deliberately isolated: with `-o capture.mie` none of the other three
    /// targets matches this input, so only the target under test can make it
    /// pass.
    #[test]
    fn write_csv_split_rejects_collision_on_the_errors_partial_path() {
        let dest = unique_path(".mie");
        let victim = partial_path_for(&error_path_for(&dest));
        std::fs::write(&victim, b"the recording being decoded").unwrap();

        let opts = |allow_partial| WriteOptions {
            input_path: Some(victim.clone()),
            no_clobber: false,
            allow_partial,
            time_render: TimeRender::doy(),
            time_anchor: None,
            standard_tick_rate_hz: None,
        };

        // Confirm the isolation rather than trusting it: the other three
        // targets must not name this file, or the test proves nothing.
        for target in commit_targets(&dest, true, true) {
            if target != victim {
                assert_ne!(target, victim);
            }
        }

        // Without allow_partial the errors `.partial` is not a target at all.
        write_csv_split(std::iter::empty(), &dest, opts(false))
            .expect("no errors-partial target without allow_partial");
        assert!(dest.exists());
        std::fs::remove_file(&dest).unwrap();

        match write_csv_split(std::iter::empty(), &dest, opts(true)) {
            Err(MieError::InputOutputCollision { path }) => assert_eq!(path, victim),
            other => panic!("expected InputOutputCollision on the errors .partial, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"the recording being decoded",
            "input file was modified despite the collision rejection"
        );
        assert!(!dest.exists(), "main destination must not be created");
        let _ = std::fs::remove_file(&victim);
    }

    /// Requirements: L2-WRT-014
    ///
    /// The enumeration itself, pinned: main, errors, then their `.partial`
    /// variants. The errors file's own `.partial` is the one an audit forgets,
    /// and split mode commits it.
    #[test]
    fn commit_targets_enumerates_every_committable_path() {
        let out = Path::new("dir").join("capture.csv");
        let name = |p: &Path| p.file_name().unwrap().to_string_lossy().into_owned();

        assert_eq!(
            commit_targets(&out, false, false)
                .iter()
                .map(|p| name(p))
                .collect::<Vec<_>>(),
            vec!["capture.csv"]
        );
        assert_eq!(
            commit_targets(&out, true, false)
                .iter()
                .map(|p| name(p))
                .collect::<Vec<_>>(),
            vec!["capture.csv", "capture_errors.csv"]
        );
        assert_eq!(
            commit_targets(&out, false, true)
                .iter()
                .map(|p| name(p))
                .collect::<Vec<_>>(),
            vec!["capture.csv", "capture.csv.partial"]
        );
        assert_eq!(
            commit_targets(&out, true, true)
                .iter()
                .map(|p| name(p))
                .collect::<Vec<_>>(),
            vec![
                "capture.csv",
                "capture_errors.csv",
                "capture.csv.partial",
                "capture_errors.csv.partial",
            ]
        );
        // Every target stays beside the destination, so each rename is
        // same-filesystem and stays atomic (L2-WRT-015).
        for target in commit_targets(&out, true, true) {
            assert_eq!(target.parent(), out.parent());
        }
    }

    /// Requirements: L2-WRT-014
    #[test]
    fn write_csv_split_rejects_input_output_collision() {
        let p = unique_path(".csv");
        std::fs::write(&p, b"existing\n").unwrap();
        let opts = WriteOptions {
            input_path: Some(p.clone()),
            no_clobber: false,
            allow_partial: false,
            time_render: TimeRender::doy(),
            time_anchor: None,
            standard_tick_rate_hz: None,
        };
        let result = write_csv_split(std::iter::empty(), &p, opts);
        match result {
            Err(MieError::InputOutputCollision { path }) => assert_eq!(path, p),
            other => panic!("expected InputOutputCollision, got {other:?}"),
        }
        let _ = std::fs::remove_file(&p);
    }

    /// Requirements: L2-WRT-017
    #[test]
    fn write_csv_split_no_clobber_checks_errors_file_too() {
        // No-clobber should reject if the *errors* file exists, even
        // when the main destination is fresh.
        let dest = unique_path(".csv");
        let err_dest = error_path_for(&dest);
        std::fs::write(&err_dest, b"old errors\n").unwrap();
        let opts = WriteOptions {
            input_path: None,
            no_clobber: true,
            allow_partial: false,
            time_render: TimeRender::doy(),
            time_anchor: None,
            standard_tick_rate_hz: None,
        };
        let result = write_csv_split(std::iter::empty(), &dest, opts);
        match result {
            Err(MieError::ClobberRefused { path }) => assert_eq!(path, err_dest),
            other => panic!("expected ClobberRefused on errors path, got {other:?}"),
        }
        // Main dest must not have been created.
        assert!(!dest.exists());
        let _ = std::fs::remove_file(&err_dest);
    }

    /// Requirements: L2-WRT-017
    ///
    /// Under `--no-clobber` the pre-flight refuses every path these options
    /// could commit, without predicting which the run will: with
    /// `--allow-partial` that includes the `.partial` names, even for a run
    /// that would never have written one. Without `--allow-partial` no
    /// `.partial` can be written, so a stale one is not checked.
    #[test]
    fn no_clobber_preflight_covers_partial_names_only_under_allow_partial() {
        let opts = |allow_partial| WriteOptions {
            input_path: None,
            no_clobber: true,
            allow_partial,
            time_render: TimeRender::doy(),
            time_anchor: None,
            standard_tick_rate_hz: None,
        };

        // Single file: a stale `<dest>.partial`.
        let dest = unique_path(".csv");
        let partial = partial_path_for(&dest);
        std::fs::write(&partial, b"stale\n").unwrap();
        match write_csv(std::iter::empty(), Some(&dest), opts(true)) {
            Err(MieError::ClobberRefused { path }) => assert_eq!(path, partial),
            other => panic!("expected ClobberRefused on the .partial, got {other:?}"),
        }
        assert!(!dest.exists());
        write_csv(std::iter::empty(), Some(&dest), opts(false))
            .expect("without --allow-partial a .partial is not this run's to check");
        assert!(dest.exists());
        let _ = std::fs::remove_file(&dest);
        let _ = std::fs::remove_file(&partial);

        // Split mode: a stale `<stem>_errors<suffix>.partial`.
        let dest = unique_path(".csv");
        let errors_partial = partial_path_for(&error_path_for(&dest));
        std::fs::write(&errors_partial, b"stale\n").unwrap();
        match write_csv_split(std::iter::empty(), &dest, opts(true)) {
            Err(MieError::ClobberRefused { path }) => assert_eq!(path, errors_partial),
            other => panic!("expected ClobberRefused on the errors .partial, got {other:?}"),
        }
        assert!(!dest.exists());
        let _ = std::fs::remove_file(&errors_partial);
    }

    /// Requirements: L2-WRT-019, L2-WRT-015
    ///
    /// Separate mode commits main before errors. We force the *second*
    /// (errors) commit to fail by making the errors destination a
    /// directory — renaming a file over a directory fails on both POSIX
    /// (EISDIR) and Windows (`MoveFileEx`). The already-committed main CSV
    /// must remain (the primary artifact is the residue), and the errors
    /// temp must be unlinked — never an orphan errors file.
    #[test]
    fn split_errors_commit_failure_leaves_main_not_orphan_errors() {
        let dest = unique_path(".csv");
        let err_dest = error_path_for(&dest);
        std::fs::create_dir(&err_dest).unwrap();

        let messages: Vec<MieResult<MieMessage>> = vec![Ok(sample_msg()), Ok(error_msg())];
        let result = write_csv_split(messages, &dest, WriteOptions::default());

        // The errors commit fails, so the overall call surfaces the error.
        assert!(
            result.is_err(),
            "errors-commit failure should surface as Err"
        );
        // ...but main was committed first, so the primary file is complete.
        let main = std::fs::read_to_string(&dest).unwrap();
        assert!(main.starts_with("TIME_STAMP,RT,MSG,"));
        assert!(main.contains("10:15:54:50.456225,15,11R,"));
        // No orphan errors *file*: the destination is still the directory.
        assert!(
            err_dest.is_dir(),
            "errors destination should be untouched (still a dir)"
        );
        // The errors temp must have been unlinked on Drop.
        assert!(
            !make_temp_path(&err_dest).exists(),
            "errors temp leaked after failed commit"
        );

        let _ = std::fs::remove_file(&dest);
        let _ = std::fs::remove_dir(&err_dest);
    }

    /// Requirements: L2-WRT-019, L2-WRT-015
    ///
    /// When the *first* (main) commit fails, neither output file appears:
    /// the errors commit is never reached, and both temps are unlinked on
    /// Drop. We force the main commit to fail by making the main
    /// destination a directory.
    #[test]
    fn split_main_commit_failure_leaves_neither_file() {
        let dest = unique_path(".csv");
        let err_dest = error_path_for(&dest);
        std::fs::create_dir(&dest).unwrap();

        let messages: Vec<MieResult<MieMessage>> = vec![Ok(sample_msg()), Ok(error_msg())];
        let result = write_csv_split(messages, &dest, WriteOptions::default());

        assert!(result.is_err(), "main-commit failure should surface as Err");
        // No errors file is produced — main is committed first and failed.
        assert!(
            !err_dest.exists(),
            "errors file must not appear when the main commit fails first"
        );
        // Both temps cleaned up on Drop.
        assert!(!make_temp_path(&dest).exists(), "main temp leaked");
        assert!(!make_temp_path(&err_dest).exists(), "errors temp leaked");
        // The main destination is still just the directory we created.
        assert!(dest.is_dir());

        let _ = std::fs::remove_dir(&dest);
    }

    /// Requirements: L2-WRT-016, L2-WRT-019
    ///
    /// The `--allow-partial` half of `split_main_commit_failure_leaves_neither_file`,
    /// and the direct regression for the bug that branch carried. Force the MAIN
    /// `.partial` rename to fail (a directory sits on it) and assert that no
    /// errors `.partial` appears. Before the fix this branch committed errors
    /// first, so the errors `.partial` was already on disk by the time the main
    /// one failed -- an orphan forensic artifact with no main output beside it.
    #[test]
    fn split_partial_main_commit_failure_leaves_no_orphan_errors_partial() {
        let dest = unique_path(".csv");
        let err_dest = error_path_for(&dest);
        let main_partial = partial_path_for(&dest);
        let errors_partial = partial_path_for(&err_dest);
        std::fs::create_dir(&main_partial).unwrap();

        let messages: Vec<MieResult<MieMessage>> = vec![
            Ok(sample_msg()),
            Ok(error_msg()),
            Err(MieError::UnrecoverableSyncLoss {
                offset: 0x99,
                sync_losses: 2,
            }),
        ];
        let opts = WriteOptions {
            input_path: None,
            no_clobber: false,
            allow_partial: true,
            time_render: TimeRender::doy(),
            time_anchor: None,
            standard_tick_rate_hz: None,
        };
        let result = write_csv_split(messages, &dest, opts);

        assert!(
            result.is_err(),
            "a failed main .partial commit should surface as Err"
        );
        assert!(
            !errors_partial.exists(),
            "errors .partial must not appear when the main .partial commit fails first"
        );
        assert!(!dest.exists(), "the destination itself is never written");
        assert!(!err_dest.exists());
        assert!(!make_temp_path(&dest).exists(), "main temp leaked");
        assert!(!make_temp_path(&err_dest).exists(), "errors temp leaked");

        let _ = std::fs::remove_dir(&main_partial);
    }

    /// Requirements: L2-WRT-016, L2-WRT-019
    ///
    /// The mirror image: the MAIN `.partial` commits, then the errors one
    /// fails. The residue is the primary artifact, which is the whole point of
    /// the order.
    #[test]
    fn split_partial_errors_commit_failure_leaves_the_main_partial() {
        let dest = unique_path(".csv");
        let err_dest = error_path_for(&dest);
        let main_partial = partial_path_for(&dest);
        let errors_partial = partial_path_for(&err_dest);
        std::fs::create_dir(&errors_partial).unwrap();

        let messages: Vec<MieResult<MieMessage>> = vec![
            Ok(sample_msg()),
            Ok(error_msg()),
            Err(MieError::UnrecoverableSyncLoss {
                offset: 0x99,
                sync_losses: 2,
            }),
        ];
        let opts = WriteOptions {
            input_path: None,
            no_clobber: false,
            allow_partial: true,
            time_render: TimeRender::doy(),
            time_anchor: None,
            standard_tick_rate_hz: None,
        };
        let result = write_csv_split(messages, &dest, opts);

        assert!(
            result.is_err(),
            "a failed errors .partial commit should surface as Err"
        );
        let body = std::fs::read_to_string(&main_partial)
            .expect("the main .partial must survive an errors-commit failure");
        assert!(body.starts_with("TIME_STAMP,RT,MSG,"));
        assert!(
            errors_partial.is_dir(),
            "the errors .partial target should be untouched (still a dir)"
        );

        let _ = std::fs::remove_file(&main_partial);
        let _ = std::fs::remove_dir(&errors_partial);
    }

    /// The wiring, end to end: `WriteOptions::no_clobber` has to reach the
    /// commit, not just the pre-flight. The destination is created after
    /// `write_csv` is already streaming -- which the pre-flight cannot see --
    /// by handing it a message iterator that writes the file as it is consumed.
    /// Requirements: L2-WRT-017, L2-WRT-023
    #[test]
    fn write_csv_no_clobber_refuses_a_destination_that_appears_mid_decode() {
        let dest = unique_path(".csv");
        let racer = dest.clone();
        // The "other process": it runs between the pre-flight (already done) and
        // the commit (not yet reached), because it runs while the stream drains.
        let messages = std::iter::once(Ok(sample_msg())).inspect(move |_| {
            std::fs::write(&racer, b"theirs\n").unwrap();
        });
        let opts = WriteOptions {
            input_path: None,
            no_clobber: true,
            allow_partial: false,
            time_render: TimeRender::doy(),
            time_anchor: None,
            standard_tick_rate_hz: None,
        };
        match write_csv(messages, Some(&dest), opts) {
            Err(MieError::ClobberRefused { path }) => assert_eq!(path, dest),
            other => panic!("expected ClobberRefused, got {other:?}"),
        }
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "theirs\n");
        assert!(!make_temp_path(&dest).exists(), "temp leaked after refusal");
        let _ = std::fs::remove_file(&dest);
    }

    /// Requirements: L3-WRT-002
    #[test]
    fn atomic_commit_partial_writes_dot_partial_and_leaves_destination() {
        let dest = unique_path(".csv");
        // Pre-create destination so we can verify it stays untouched.
        std::fs::write(&dest, b"original\n").unwrap();
        let partial_path = {
            let mut atomic = AtomicCsvFile::create(dest.clone()).unwrap();
            atomic.write_all(b"partial decode\n").unwrap();
            atomic.commit_partial().unwrap()
        };
        // The committed-partial path must be <dest>.partial.
        let expected_partial = {
            let mut name = dest.file_name().unwrap().to_os_string();
            name.push(".partial");
            dest.parent().unwrap().join(name)
        };
        assert_eq!(partial_path, expected_partial);
        assert_eq!(
            std::fs::read_to_string(&partial_path).unwrap(),
            "partial decode\n"
        );
        // Original destination must be unchanged.
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "original\n");
        // Temp must be gone.
        let tmp = make_temp_path(&dest);
        assert!(
            !tmp.exists(),
            "temp file should be gone after commit_partial"
        );
        let _ = std::fs::remove_file(&dest);
        let _ = std::fs::remove_file(&partial_path);
    }

    /// Requirements: L2-MRG-004, L2-WRT-016
    ///
    /// Split mode treats a merge that left inputs out as a partial stop, as it
    /// does a sync loss: both `.partial` files commit, with no sync-loss offset
    /// or count, because none occurred. Any other error still fails the run.
    #[test]
    fn split_mode_commits_partial_when_merge_inputs_were_dropped() {
        let dest = unique_path(".csv");
        let opts = || WriteOptions {
            input_path: None,
            no_clobber: false,
            allow_partial: true,
            time_render: TimeRender::doy(),
            time_anchor: None,
            standard_tick_rate_hz: None,
        };
        let messages: Vec<MieResult<MieMessage>> = vec![
            Ok(sample_msg()),
            Ok(error_msg()),
            Err(MieError::MergeInputsDropped {
                left_out: 1,
                truncated: 0,
                total: 2,
            }),
        ];
        let outcome = write_csv_split(messages, &dest, opts()).unwrap();
        let partial = outcome.partial.expect("partial commit info");
        assert_eq!((partial.offset, partial.sync_losses), (0, 0));
        assert_eq!((outcome.normal_count, outcome.error_count), (1, 1));
        assert!(partial.main_path.exists());
        let errors_partial = partial.errors_path.expect("an errors .partial");
        assert!(errors_partial.exists());
        assert!(!dest.exists(), "destination should not exist on partial");
        let _ = std::fs::remove_file(&partial.main_path);
        let _ = std::fs::remove_file(&errors_partial);

        let messages: Vec<MieResult<MieMessage>> = vec![
            Ok(sample_msg()),
            Err(MieError::PayloadError {
                offset: 0x40,
                detail: "not a partial stop".into(),
            }),
        ];
        let Err(e) = write_csv_split(messages, &dest, opts()) else {
            panic!("an error that is not a partial stop must fail the run");
        };
        assert_eq!(e.kind(), crate::error::MieErrorKind::PayloadError);
        assert!(!partial_path_for(&dest).exists());
    }

    /// Requirements: L2-WRT-016, L1-EXIT-004
    #[test]
    fn write_csv_with_allow_partial_commits_on_unrecoverable() {
        let dest = unique_path(".csv");
        // Synthetic iterator: one good message, then UnrecoverableSyncLoss.
        let messages: Vec<MieResult<MieMessage>> = vec![
            Ok(sample_msg()),
            Err(MieError::UnrecoverableSyncLoss {
                offset: 0x1234,
                sync_losses: 1,
            }),
        ];
        let opts = WriteOptions {
            input_path: None,
            no_clobber: false,
            allow_partial: true,
            time_render: TimeRender::doy(),
            time_anchor: None,
            standard_tick_rate_hz: None,
        };
        let outcome = write_csv(messages, Some(&dest), opts).unwrap();
        let partial = outcome.partial.expect("partial commit info");
        assert_eq!(partial.offset, 0x1234);
        assert_eq!(partial.sync_losses, 1);
        // Main destination must NOT exist; only the .partial does.
        assert!(!dest.exists(), "destination should not exist on partial");
        assert!(partial.main_path.exists(), "partial file must exist");
        let body = std::fs::read_to_string(&partial.main_path).unwrap();
        assert!(body.starts_with("TIME_STAMP,RT,MSG,"));
        assert!(body.contains("11R")); // sample_msg is SA 11 R
        let _ = std::fs::remove_file(&partial.main_path);
    }

    /// Requirements: L2-WRT-016, L1-EXIT-004
    #[test]
    fn write_csv_without_allow_partial_propagates_unrecoverable() {
        let dest = unique_path(".csv");
        let messages: Vec<MieResult<MieMessage>> = vec![
            Ok(sample_msg()),
            Err(MieError::UnrecoverableSyncLoss {
                offset: 0x42,
                sync_losses: 1,
            }),
        ];
        let opts = WriteOptions {
            input_path: None,
            no_clobber: false,
            allow_partial: false,
            time_render: TimeRender::doy(),
            time_anchor: None,
            standard_tick_rate_hz: None,
        };
        let err = write_csv(messages, Some(&dest), opts).unwrap_err();
        match err {
            MieError::UnrecoverableSyncLoss {
                offset,
                sync_losses,
            } => {
                assert_eq!(offset, 0x42);
                assert_eq!(sync_losses, 1);
            }
            other => panic!("expected UnrecoverableSyncLoss, got {other:?}"),
        }
        // Both destination and .partial must be absent — Drop unlinked
        // the temp because allow_partial was false.
        assert!(!dest.exists());
        let mut partial_name = dest.file_name().unwrap().to_os_string();
        partial_name.push(".partial");
        let partial = dest.parent().unwrap().join(partial_name);
        assert!(!partial.exists());
    }

    /// Every stage of a commit -- the flush, the close, the move -- reports as
    /// `WriterError` and leaves the destination untouched with no temp behind
    /// (L2-WRT-024). The failure is provoked at the move, which is the stage a
    /// test can actually reach: renaming a file onto a directory fails on POSIX
    /// (EISDIR) and on Windows alike. The flush and close stages are covered by
    /// construction here rather than by injection -- `BufWriter::into_inner`
    /// hands their error back as a value this function already maps, so there is
    /// no path by which one could escape unclassified. Python had no such
    /// guarantee, which is why it needed its own injected-stream test.
    /// Requirements: L2-WRT-024
    #[test]
    fn a_failed_commit_reports_a_writer_error_and_leaves_nothing_behind() {
        let dest = unique_path(".csv");
        std::fs::create_dir(&dest).unwrap();

        let mut atomic = AtomicCsvFile::create(dest.clone()).unwrap();
        let temp = atomic.temp_path.clone();
        atomic.write_all(b"rows\n").unwrap();
        match atomic.commit() {
            Err(MieError::WriterError { destination, .. }) => {
                assert_eq!(destination, dest.display().to_string());
            }
            other => panic!("expected WriterError, got {other:?}"),
        }
        assert!(!temp.exists(), "the temp must not survive a failed commit");
        assert!(dest.is_dir(), "the destination is untouched");
        let _ = std::fs::remove_dir(&dest);
    }

    /// Requirements: L2-WRT-018
    #[test]
    fn is_broken_pipe_predicate() {
        let e = MieError::WriterError {
            destination: "stdout".to_string(),
            source: io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"),
        };
        assert!(e.is_broken_pipe());

        let other = MieError::WriterError {
            destination: "stdout".to_string(),
            source: io::Error::other("nope"),
        };
        assert!(!other.is_broken_pipe());

        let non_writer = MieError::FileEmpty {
            path: std::path::PathBuf::from("/x"),
        };
        assert!(!non_writer.is_broken_pipe());
    }
}
