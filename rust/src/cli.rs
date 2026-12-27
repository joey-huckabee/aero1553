//! Hand-rolled argument parser and CLI dispatch.
//!
//! Surface:
//!
//! ```text
//! aero1553 [--log-level L] [--config PATH] <command> [opts...]
//! ```
//!
//! Commands: `decode`, `count`, `dump`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::config::{ConfigOverrides, DecoderConfig, load_config, parse_bus_name, parse_type_name};
use crate::dump::{hex_dump_raw_to_stdout, hex_dump_records_to_stdout};
use crate::error::MieError;
use crate::filter::FilterIterExt;
use crate::log::{self, Level};
use crate::models::{
    ErrorMode, OutputTimeFormat, TimeRender, TimestampFormat, YEAR_MAX, YEAR_MIN, check_year,
};
use crate::order::OrderIterExt;
use crate::reader::{MieFileReader, ReaderOptions};
use crate::text::{escape_bytes, quote};
use crate::writer::{WriteOptions, write_csv_split_threaded, write_csv_threaded};
use crate::{log_error, log_info, log_warn};

/// Write one line to stderr by the L2-CLI-025 rule: every line the CLI writes
/// there itself -- `Error:`, the usage hint, `count`'s status -- goes out as
/// printable ASCII, whatever file name or OS message it carries. Log lines
/// get the same treatment in `log::deliver`.
macro_rules! eprint_line {
    ($($arg:tt)*) => {
        eprintln!("{}", $crate::text::escape_text(&format!($($arg)*)))
    };
}

const VERSION: &str = env!("CARGO_PKG_VERSION");

const HELP: &str = "\
aero1553 -- DDC MIL-STD-1553 MIE binary decoder

USAGE:
  aero1553 [--log-level L] [--config PATH] <command> [options]

COMMANDS:
  decode <INPUT>... Decode MIE file(s) to CSV (2+ inputs -> time-sorted merge)
  count  <INPUT>    Print message count (no CSV)
  dump   <INPUT>    Hex dump (raw or record-aware)
  sql               Print the CREATE TABLE for decode's Parquet files

  An INPUT of - reads the recording from standard input (decode and count;
  the only input). After --, - is a file named -.

GLOBAL OPTIONS:
  --log-level LEVEL                     DEBUG|INFO|WARNING|WARN|ERROR|
                                        CRITICAL|OFF (default WARNING;
                                        case-insensitive; CRITICAL/OFF silence)
  --config PATH                         TOML configuration file
  --no-irig-day-advisory                Never emit the one-time IRIG
                                        day-of-year advisory. It is logged at
                                        INFO, so it is already silent at the
                                        default level; this suppresses it at
                                        INFO/DEBUG too (L2-LOG-001)
  -V, -v, --version                     Print version and exit
  -h, --help                            Print this help and exit

DECODE OPTIONS:
  -o, --output PATH                     Output CSV (default stdout)
  --manifest PATH                       Read input paths from a file (one per
                                        line; blank/#-comment lines ignored).
                                        Mutually exclusive with positionals /
                                        --glob (L2-MRG-001)
  --glob PATTERN                        Expand a single-directory *|? filename
                                        glob (no recursion). Mutually exclusive
                                        with positionals / --manifest
  --separate-errors                     Route errored/spurious records to a
                                        separate <stem>_errors.csv. Default:
                                        every record inline in the main CSV
                                        with ERROR/ERROR_CODE populated
  --no-clobber                          Refuse to overwrite an existing
                                        output file (L2-WRT-017)
  --allow-partial                       On unrecoverable mid-file sync
                                        loss, write a <output>.partial
                                        file and exit 0 instead of 3
                                        (L1-EXIT-004)
  --input-time-format auto|irig|standard
                                        How timestamps are PARSED from the
                                        file. Default auto (case-insensitive)
  --output-time-format doy|iso|dom      How TIME_STAMP is WRITTEN to the CSV.
                                        doy (default) DAY:HH:MM:SS.uuuuuu, the
                                        vendor rendering; iso
                                        YYYY-MM-DDTHH:MM:SS.uuuuuu plus zone;
                                        dom DD:HH:MM:SS.uuuuuu. iso and dom
                                        need a year, or --time-anchor.
                                        L2-WRT-025
  --year YYYY                           Calendar year used to resolve the IRIG
                                        day-of-year field (range 1..=9999). An
                                        MIE file carries no year, so iso and
                                        dom require one; doy ignores it.
                                        L2-WRT-026
  --utc-offset Z|+HH:MM|-HH:MM          Zone designator for the iso rendering
                                        (default Z, meaning UTC). IRIG-B
                                        carries no timezone, so this states
                                        what the recording could not. L2-WRT-025
  --time-anchor YYYY-MM-DDTHH:MM:SS[.ffffff](Z|+HH:MM|-HH:MM)
                                        Real time of the recording's first
                                        record, for a freerun IRIG or Standard
                                        (with --standard-tick-rate-hz)
                                        recording: dates its iso and dom CSV
                                        text, shown at --utc-offset, and makes
                                        its Parquet TIME_STAMP a timestamp.
                                        Single input only. L2-WRT-030
  --detect-records N                    Records probed by timestamp-
                                        format auto-detection (1..=32,
                                        default 8). L2-DEC-015.
  --lookahead-records N                 Total records checked by sync
                                        validation per call (1 candidate
                                        + N-1 look-ahead, range 1..=32,
                                        default 2). L2-SYN-026.
  --standard-tick-rate-hz HZ            Standard-counter frequency in Hz.
                                        When set, Standard timestamps are
                                        converted to microseconds and join
                                        DELTA tracking. Must be > 0
                                        (default: unset -> empty DELTA for
                                        Standard). L2-DEC-017.
  --strict                              Raise on invalid records
  --format csv|parquet                  Output format (default csv). parquet
                                        writes the same columns, typed, and
                                        needs -o (L2-WRT-029)
  --parquet-compression NAME            zstd (default), snappy, gzip or none.
                                        Parquet only. L2-WRT-029.
  --parquet-row-group-rows N            Records per Parquet row group (default
                                        65536, at least 1, no upper limit).
                                        Memory grows with N. L2-WRT-029.
  --parquet-profile impala|iceberg      The table the Parquet file is typed
                                        for (default impala); see the sql
                                        subcommand. L2-WRT-031.
  --parquet-column-workers N            Threads encoding a row group's
                                        columns, per Parquet file (range
                                        1..=16; default: the CPU cores, at
                                        most 8). Unused with --threads 0. The
                                        file is identical at any count.
                                        L2-WRT-029.
  --no-mux                              Leave the MUX column empty
                                        (vendor-exact). Default: MUX is
                                        derived from the file name (L2-WRT-020)
  --mux-delimiter D                     MUX field separator (default '.')
  --mux-field N                         0-based MUX field index; negative
                                        counts from the end (default 4)
  --mux-value TEXT                      Fixed MUX value for every row, in
                                        place of the file name's field (not
                                        with --no-mux, or with 2+ inputs)
  --collapse-duplicates                 Collapse the same bus transaction seen
                                        by multiple recorders into one row
                                        (multi-file merge only). Default: off
  --collapse-window-us N                Timestamp tolerance in microseconds for
                                        collapsing (default 0 = exact match)
  --delta-scope per-file|global         Scope DELTA is measured over in a
                                        multi-file merge (default per-file:
                                        each gap is to the previous same-key
                                        record from its OWN file, matching a
                                        single-file decode). global measures
                                        across the merged timeline. No effect
                                        on a single input. L2-MRG-005.
  --max-sort-group N                    Max consecutive same-TIME_STAMP records
                                        buffered to order rows by RT then MSG
                                        (range 1..=1048576, default 65536). Use 1
                                        to disable reordering and emit raw
                                        capture order. L2-WRT-022.
  --max-collapse-survivors N            Max records the --collapse-duplicates
                                        window retains at once (range
                                        1..=1048576, default 4096). Bounds the
                                        set by COUNT where the window bounds it
                                        by TIME. Past the cap collapsing is
                                        best-effort, with one WARN. L2-MRG-008.
  --threads N                           Worker threads rendering CSV rows
                                        (range 0..=16; 0 renders on the
                                        decoding thread). Default: one fewer
                                        than the CPU cores, at most 2. Output
                                        is identical at any count. L2-WRT-027.
  --exclude-types VAL                   Comma-separated names or 0xNN
  --exclude-rts VAL                     Comma-separated RT addresses
  --exclude-buses VAL                   Comma-separated A|B
  --exclude-subaddresses VAL            Comma-separated subaddresses
  --include-types VAL                   (same syntax as --exclude-types)
  --include-rts VAL
  --include-buses VAL
  --include-subaddresses VAL

  Filter flags accept ONE value (comma-separable). Repeat the flag to
  accumulate. `--include-rts 15,31` and `--include-rts 15 --include-rts 31`
  are equivalent. Appending `=value` (e.g. `--include-rts=15`) also works.

DUMP OPTIONS:
  --raw                                 Raw hex dump (no record parsing)
  --offset N                            Start offset (decimal or 0xHEX)
  --length N                            Bytes to dump, raw mode (decimal or 0xHEX)
  --records N                           Max records, record mode (decimal or 0xHEX)

SQL OPTIONS:
  --time-stamp timestamp|count          Required: the TIME_STAMP the table
                                        holds -- timestamp for files decoded
                                        with --year or --time-anchor, count
                                        for the others. L2-CLI-026.
  --profile impala|iceberg              The table's dialect: Impala/Hive, or
                                        Trino over Iceberg (default:
                                        output.parquet_profile, else impala)
  --table NAME                          Table name (default records)
  --schema NAME                         Database / schema (default mil1553)
  --catalog NAME                        Trino catalog, iceberg only (default
                                        iceberg)
  --location URI                        Where the table's files are; default:
                                        the engine's own
  -o, --output FILE                     Write to FILE (atomically) instead of
                                        standard output
  --no-clobber                          Refuse to replace an existing FILE

EXAMPLES:
  aero1553 decode rec.mie -o out.csv
  aero1553 decode rec.mie --separate-errors --include-rts 15
  aero1553 decode a.mie b.mie c.mie -o merged.csv   # time-sorted merge
  aero1553 decode --glob 'recordings/*.mie' -o merged.csv
  aero1553 count rec.mie
  aero1553 dump rec.mie --records 10
  aero1553 sql --profile iceberg --time-stamp timestamp
";

#[derive(Debug)]
enum Command {
    // Boxed because DecodeArgs is much larger than the other variants
    // (clippy::large_enum_variant). Heap-allocating the rare path keeps
    // the common variants cheap.
    Decode(Box<DecodeArgs>),
    Count(InputArg),
    Dump(Box<DumpArgs>),
    Sql(Box<SqlArgs>),
}

/// A subcommand's input: a path, or standard input, spelled as a lone `-`
/// before any `--` (L2-CLI-023). After `--`, `-` is a file of that name.
#[derive(Debug, Clone, PartialEq, Eq)]
enum InputArg {
    Path(PathBuf),
    Stdin,
}

#[derive(Debug, Default)]
struct DecodeArgs {
    /// One or more positional input paths. Mutually exclusive with
    /// `manifest` / `glob` (L2-MRG-001). More than one resolved input ⇒ merge.
    inputs: Vec<PathBuf>,
    /// A lone `-` among the positionals: read standard input (L2-CLI-023).
    /// It is also in `inputs`, so it counts as an input -- and a second input
    /// alongside it is refused, since a stream cannot join a merge.
    stdin: bool,
    /// `--manifest <file>`: read input paths from a file (one per line).
    manifest: Option<PathBuf>,
    /// `--glob <pattern>`: expand a single-directory `*`/`?` filename glob.
    glob: Option<String>,
    output: Option<PathBuf>,
    separate_errors: bool,
    no_clobber: bool,
    allow_partial: bool,
    input_time_format: Option<TimestampFormat>,
    /// L2-CLI-018: which rendering the `TIME_STAMP` column uses.
    output_time_format: Option<OutputTimeFormat>,
    /// L2-WRT-026: calendar year for the `iso` / `dom` renderings.
    year: Option<u16>,
    /// L2-WRT-025: UTC offset in minutes for the `iso` zone designator.
    utc_offset_minutes: Option<i16>,
    /// L2-WRT-030: the real time of the recording's first record.
    time_anchor: Option<crate::timebase::TimeAnchor>,
    detect_records: Option<usize>,
    lookahead_records: Option<usize>,
    standard_tick_rate_hz: Option<f64>,
    strict: Option<bool>,
    output_format: Option<String>,
    /// `--parquet-compression <NAME>` (L2-WRT-029).
    parquet_compression: Option<crate::writer::ParquetCompression>,
    /// `--parquet-row-group-rows <N>` (L2-WRT-029): at least 1, no upper limit.
    parquet_row_group_rows: Option<usize>,
    /// `--parquet-column-workers <N>` (L2-WRT-029): range-checked at parse time.
    parquet_column_workers: Option<usize>,
    /// `--parquet-profile <NAME>` (L2-WRT-031).
    parquet_profile: Option<crate::writer::ParquetProfile>,
    /// `--no-mux`: disable MUX-from-filename population (vendor-exact output).
    no_mux: bool,
    /// `--mux-delimiter <D>`: field separator for MUX extraction.
    mux_delimiter: Option<String>,
    /// `--mux-field <N>`: 0-based field index (negative = from end) for MUX.
    mux_field: Option<i64>,
    /// `--mux-value <TEXT>`: a fixed MUX value for every row (L2-WRT-028).
    mux_value: Option<String>,
    /// `--collapse-duplicates`: collapse cross-recorder duplicate messages.
    collapse_duplicates: bool,
    /// `--collapse-window-us <N>`: timestamp tolerance (µs) for collapsing.
    collapse_window_us: Option<i64>,
    /// `--delta-scope <SCOPE>`: DELTA measurement scope in a merge (L2-MRG-005).
    delta_scope: Option<crate::models::DeltaScope>,
    /// `--max-sort-group <N>`: cap on one buffered equal-timestamp run
    /// (L2-WRT-022); `1` disables canonical reordering.
    max_sort_group: Option<usize>,
    /// `--max-collapse-survivors <N>`: cap on the de-duplication survivor set
    /// (L2-MRG-008).
    max_collapse_survivors: Option<usize>,
    /// `--threads <N>`: CSV rendering threads (L2-WRT-027).
    threads: Option<usize>,

    exclude_types: Vec<u8>,
    exclude_rts: Vec<u8>,
    exclude_buses: Vec<crate::models::Bus>,
    exclude_subaddresses: Vec<u8>,

    include_types: Vec<u8>,
    include_rts: Vec<u8>,
    include_buses: Vec<crate::models::Bus>,
    include_subaddresses: Vec<u8>,
}

#[derive(Debug, Default)]
struct DumpArgs {
    input: PathBuf,
    raw: bool,
    offset: usize,
    length: Option<usize>,
    records: Option<u64>,
}

/// `sql`'s arguments (L2-CLI-026).
#[derive(Debug, Default)]
struct SqlArgs {
    profile: Option<crate::writer::ParquetProfile>,
    time_stamp: Option<String>,
    table: Option<String>,
    schema: Option<String>,
    catalog: Option<String>,
    location: Option<String>,
    output: Option<PathBuf>,
    no_clobber: bool,
}

#[derive(Debug, Default)]
struct GlobalArgs {
    log_level: Option<String>,
    config: Option<PathBuf>,
    /// `--no-irig-day-advisory`. `Some(false)` when passed; `None` leaves the
    /// config-file value (or the default) in place, per L2-CFG-003 precedence.
    irig_day_advisory: Option<bool>,
}

/// Process exit codes, the normative contract pinned by L2-CLI-011 /
/// L1-EXIT-002..008. Kept as named constants so every exit site is
/// self-documenting and the taxonomy lives in one place.
mod exit_code {
    /// Success, including a completed `--allow-partial` decode (L1-EXIT-004).
    pub(crate) const SUCCESS: u8 = 0;
    /// Runtime / decode error: input I/O (incl. file-not-found), writer
    /// failure, strict-mode record & structural-invariant failures.
    pub(crate) const RUNTIME: u8 = 1;
    /// No valid records — the input is not an MIE recording.
    pub(crate) const NO_RECORDS: u8 = 2;
    /// Unrecoverable mid-file sync loss without `--allow-partial`.
    pub(crate) const SYNC_LOSS: u8 = 3;
    /// CLI usage error: unknown/missing/invalid flag or argument,
    /// unknown subcommand, bad flag value.
    pub(crate) const USAGE: u8 = 4;
    /// Configuration error: config file not found, malformed TOML, or an
    /// invalid configuration value.
    pub(crate) const CONFIG: u8 = 5;
    /// Merge-incompatible inputs: a multi-file merge whose inputs cannot be
    /// ordered on a common absolute timeline (L1-EXIT-009 / L2-MRG-003).
    pub(crate) const MERGE_INCOMPATIBLE: u8 = 6;
}

/// A subcommand failure carrying the exit code it should map to. Lets the
/// runners distinguish a configuration error (`CONFIG`) from a generic
/// runtime/decode error (`RUNTIME`) without flattening both to exit 1.
struct CliError {
    code: u8,
    message: String,
}

impl CliError {
    fn runtime(message: impl Into<String>) -> Self {
        Self {
            code: exit_code::RUNTIME,
            message: message.into(),
        }
    }
    fn config(message: impl Into<String>) -> Self {
        Self {
            code: exit_code::CONFIG,
            message: message.into(),
        }
    }
    fn usage(message: impl Into<String>) -> Self {
        Self {
            code: exit_code::USAGE,
            message: message.into(),
        }
    }
    /// Map a decode-time `MieError` surfaced by the reader to the CLI exit
    /// class, mirroring `classify_decode_exit`'s error arms so `count` and
    /// `decode` agree: a "wrong file type" rejection (`NoValidRecords`,
    /// `HomogeneousPayload`, or a strict-mode `TimestampFormatMismatch`)
    /// maps to `NO_RECORDS` (exit 2); everything else stays `RUNTIME`
    /// (exit 1). (Previously `count` flattened all reader errors to exit 1.)
    fn from_decode_error(e: MieError) -> Self {
        let code = match e.kind() {
            crate::error::MieErrorKind::NoValidRecords
            | crate::error::MieErrorKind::HomogeneousPayload
            | crate::error::MieErrorKind::TimestampFormatMismatch
            | crate::error::MieErrorKind::CalendarUnavailable
            | crate::error::MieErrorKind::TimeStampUnavailable => exit_code::NO_RECORDS,
            _ => exit_code::RUNTIME,
        };
        Self {
            code,
            message: format_mie_error(e),
        }
    }
}

// ── Top-level entry ───────────────────────────────────────────────────

// ── Arguments that are not UTF-8 ───────────────────────────────────────

thread_local! {
    /// The arguments of the current run that were not valid UTF-8, keyed by the
    /// ASCII stand-in the parser sees in their place (see [`stand_in_args`]).
    /// Set and cleared by [`run_os_to_code`]; empty for [`run`], whose
    /// arguments are `String`s already.
    static NON_UTF8_ARGS: RefCell<HashMap<String, OsString>> = RefCell::new(HashMap::new());
}

/// Split `--flag=<value>` whose value is not UTF-8 into the ASCII `--flag=`
/// and the value's own OS string. `None` when the token is not of that shape.
fn split_inline_os(os: &OsStr) -> Option<(String, OsString)> {
    let lossy = os.to_string_lossy();
    let at = lossy.find('=')?;
    let name = &lossy[..at];
    if !lossy.starts_with("--") || !name.is_ascii() {
        return None;
    }
    // `--flag=` is ASCII, so it is `at + 1` bytes (or UTF-16 units) in the
    // platform's own encoding too: the split falls on a character boundary.
    #[cfg(unix)]
    let value = {
        use std::os::unix::ffi::OsStrExt;
        OsStr::from_bytes(&os.as_bytes()[at + 1..]).to_os_string()
    };
    #[cfg(windows)]
    let value = {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let wide: Vec<u16> = os.encode_wide().collect();
        OsString::from_wide(&wide[at + 1..])
    };
    Some((format!("{name}="), value))
}

/// Stand in for every non-UTF-8 argument with an ASCII string the parser can
/// handle, and return the table that maps each stand-in back to the original.
///
/// Flag names are ASCII, so the parser itself never needs the original bytes:
/// only a PATH value does (an input, `--output`, `--config`, `--manifest`),
/// and [`path_arg`] looks those up. A stand-in that reaches any other value is
/// refused by [`Arg::value`] as not UTF-8. Before this, `main` collected
/// `std::env::args()`, which panics on the first such argument (exit 101) --
/// on Linux, where a file name is any byte string, a perfectly good recording
/// could not be named on the command line at all.
fn stand_in_args(argv: Vec<OsString>) -> (Vec<String>, HashMap<String, OsString>) {
    let mut table: HashMap<String, OsString> = HashMap::new();
    let mut out: Vec<String> = Vec::with_capacity(argv.len());
    let valid: Vec<String> = argv
        .iter()
        .filter_map(|a| a.to_str().map(str::to_string))
        .collect();
    let stand_in_for = |os: OsString, table: &mut HashMap<String, OsString>| -> String {
        // The escaped form is what a message shows. In the absurd case that a
        // valid argument spells the same text, or two different originals
        // escape alike, a suffix keeps every stand-in unique.
        let mut key = crate::text::escape_os(&os);
        while valid.contains(&key) || table.get(&key).is_some_and(|o| *o != os) {
            key.push('~');
        }
        table.insert(key.clone(), os);
        key
    };
    for arg in argv {
        match arg.into_string() {
            Ok(s) => out.push(s),
            Err(os) => match split_inline_os(&os) {
                Some((prefix, value)) => match value.into_string() {
                    Ok(v) => out.push(format!("{prefix}{v}")),
                    Err(value) => {
                        let key = stand_in_for(value, &mut table);
                        out.push(format!("{prefix}{key}"));
                    }
                },
                None => out.push(stand_in_for(os, &mut table)),
            },
        }
    }
    (out, table)
}

/// The path a command-line value names: the original OS string when the value
/// is a stand-in for a non-UTF-8 argument, otherwise the value itself.
fn path_arg(value: String) -> PathBuf {
    NON_UTF8_ARGS
        .with(|t| t.borrow().get(&value).cloned())
        .map_or_else(|| PathBuf::from(value), PathBuf::from)
}

/// True when `value` stands in for an argument that was not UTF-8.
fn is_non_utf8_stand_in(value: &str) -> bool {
    NON_UTF8_ARGS.with(|t| t.borrow().contains_key(value))
}

/// Run the CLI over OS-native arguments, which need not be UTF-8.
///
/// What `main` calls, with `std::env::args_os()`. A path argument -- an input,
/// `--output`, `--config`, `--manifest` -- may be any string the platform can
/// name a file with; every other value must be UTF-8 and is a usage error
/// (exit `4`) when it is not. [`run`] is this function for arguments that are
/// already `String`s.
pub fn run_os(argv: Vec<OsString>) -> ExitCode {
    ExitCode::from(run_os_to_code(argv))
}

/// [`run_os`], returning the exit status as a number -- what the Python
/// package's `aero1553.cli.main()` calls.
#[must_use]
pub fn run_os_to_code(argv: Vec<OsString>) -> u8 {
    let (args, table) = stand_in_args(argv);
    NON_UTF8_ARGS.with(|t| *t.borrow_mut() = table);
    let code = run_to_code(args);
    NON_UTF8_ARGS.with(|t| t.borrow_mut().clear());
    code
}

/// Run the CLI and return the process exit status.
///
/// `argv[0]` is the program name and is skipped, as in `std::env::args()`.
/// The status is the L2-CLI-011 taxonomy (`0` success, `1` runtime, `2` no
/// records, `3` sync loss, `4` usage, `5` config, `6` merge-incompatible).
pub fn run(argv: Vec<String>) -> ExitCode {
    ExitCode::from(run_to_code(argv))
}

/// [`run`], returning the exit status as a number.
///
/// `std::process::ExitCode` is opaque -- nothing can read the status back out
/// of it -- which is right for a `main` and wrong for an embedder. The Python
/// package's `aero1553.cli.main()` returns this value as an `int`.
///
/// Diagnostics go to stderr exactly as the binary writes them, even when an
/// embedder has installed a [`log::set_sink`] for the library's log lines:
/// the command line's output is its contract, and it does not change with
/// the host it runs in. The run's `--log-level` and advisory switch are its
/// own and end with it ([`log::with_cli_scope`], L2-LOG-003): library code in
/// the same process neither inherits them nor changes them.
#[must_use]
pub fn run_to_code(argv: Vec<String>) -> u8 {
    log::with_cli_scope(|| run_command(argv))
}

fn run_command(argv: Vec<String>) -> u8 {
    let mut iter = argv.into_iter().skip(1).peekable();

    // Pull global flags + --help / --version that may appear before the command.
    let mut globals = GlobalArgs::default();
    let cmd_token = match parse_global_flags(&mut iter, &mut globals) {
        Ok(token) => token,
        Err(code) => return code,
    };

    // Parse subcommand-specific args. Process control (printing help,
    // selecting an exit code) is decided inside `parse_subcommand`.
    let command = match parse_subcommand(&cmd_token, &mut iter) {
        Ok(c) => c,
        Err(code) => return code,
    };

    // Apply log level early so the version banner respects it. Without
    // `--log-level` the run keeps the level its scope started at,
    // `log::DEFAULT_LEVEL`. An invalid CLI value (e.g. `--log-level NOPE`)
    // fails fast here via `die` (exit 4, the usage class) instead of being
    // silently ignored. The config file's level is layered on top later
    // inside resolve_config.
    if let Some(s) = globals.log_level.as_deref()
        && let Err(msg) = apply_log_level("--log-level", s)
    {
        return die(&msg);
    }

    log_info!("aero1553 v{VERSION}");

    // Decode returns a Result<u8, CliError> so it can choose exit
    // codes 2 (no-records) and 3 (partial-unrecoverable) directly. The
    // CliError on the failure path carries its own code so a config
    // error (5) is distinguished from a generic runtime error (1).
    // Count/Dump use the simpler Result<(), CliError> contract and map
    // Ok to exit 0.
    let result: Result<u8, CliError> = match command {
        Command::Decode(args) => run_decode(globals, *args),
        Command::Count(input) => run_count(globals, input).map(|()| exit_code::SUCCESS),
        Command::Dump(args) => run_dump(globals, *args).map(|()| exit_code::SUCCESS),
        Command::Sql(args) => run_sql(globals, *args).map(|()| exit_code::SUCCESS),
    };

    match result {
        Ok(code) => code,
        Err(e) if e.code == exit_code::USAGE => die(&e.message),
        Err(e) => {
            log_error!("{}", e.message);
            eprint_line!("Error: {}", e.message);
            e.code
        }
    }
}

/// The line every usage error ends with (L2-CLI-022).
///
/// It replaced the whole help text, which a usage error used to be followed by
/// -- 130 lines, so the one line that said what was wrong had scrolled off the
/// top of the terminal before the operator looked. Help is one flag away, and
/// this says which.
const USAGE_HINT: &str = "Run 'aero1553 --help' for usage.";

/// Report a usage error and return its exit code (`4`).
///
/// Every usage error, whenever it is found -- while parsing, or by a runner
/// that validates a combination after parsing -- reads the same way: the
/// `ERROR` log line and `Error:` line every other failure prints, then
/// [`USAGE_HINT`]. Rust once printed help after errors found while parsing and
/// not after the rest, and C++ printed it after all of them.
fn die(msg: &str) -> u8 {
    log_error!("{msg}");
    eprint_line!("Error: {msg}");
    eprint_line!("{USAGE_HINT}");
    exit_code::USAGE
}

/// An option the subcommand does not have, as typed -- `--no-mux=true`
/// reports itself in full -- with any byte outside printable ASCII escaped
/// (L2-CLI-014).
fn unknown_option(command: &str, token: &str) -> String {
    format!(
        "unknown {command} option: {}",
        escape_bytes(token.as_bytes())
    )
}

/// What a command line that names no command is told, once it has arguments.
const NO_COMMAND: &str = "no command given; expected decode, count, dump or sql";

/// True for any accepted spelling of the version flag: the short `-V` / `-v`,
/// or a `--version` long flag in any letter case (`--version`, `--VERSION`,
/// `--Version`, …). Kept lenient on purpose so the two CLIs agree on every
/// spelling a user might reach for.
fn is_version_flag(arg: &str) -> bool {
    arg == "-V"
        || arg == "-v"
        || arg
            .strip_prefix("--")
            .is_some_and(|word| word.eq_ignore_ascii_case("version"))
}

/// Consume leading global flags (`--log-level`, `--config`,
/// `--no-irig-day-advisory`) and `-h`/`-V`.
///
/// Returns `Ok(token)` with the first non-flag token (the subcommand), or
/// `Err(code)` when the caller (`run`) should return that exit code
/// immediately — help or version was printed, or the command line was a usage
/// error (including no subcommand at all).
fn parse_global_flags(iter: &mut ArgIter<'_>, globals: &mut GlobalArgs) -> Result<String, u8> {
    let mut first = true;
    loop {
        // Peek, because the first non-flag token is the SUBCOMMAND and belongs
        // to the caller. Split a clone so the joined and separated spellings
        // resolve here exactly as they do for subcommand flags -- globals are
        // parsed in this separate loop, so before the cursor each spelling had
        // a second, independent implementation.
        let Some(peeked) = iter.peek().cloned() else {
            // No arguments at all is a request for orientation, and gets the
            // help -- on stderr, with exit 4, because a script that runs the
            // tool with nothing has a bug that exit 0 would hide. Arguments
            // that never reach a command are an ordinary usage error.
            if first {
                eprint!("{HELP}");
                return Err(exit_code::USAGE);
            }
            return Err(die(NO_COMMAND));
        };
        first = false;
        let a = Arg::split(peeked);
        match a.name.as_str() {
            "-h" | "--help" if a.bare() => {
                return Err(print_info(HELP));
            }
            // `--version=1` is not a version request: it declines here and is
            // returned below as the subcommand token, reporting itself as an
            // unknown command.
            s if a.bare() && is_version_flag(s) => {
                return Err(print_info(&format!("aero1553 {VERSION}\n")));
            }
            // POSIX end-of-options. Scoped to THIS parser: the subcommand
            // gets a fresh scan, so `-- decode rec.mie --no-mux` still honours
            // `--no-mux`. The next token becomes the subcommand verbatim, so
            // `-- --version` is an unknown command rather than a version
            // request -- which is what argparse does, `--` having turned it
            // into a positional.
            "--" if a.bare() => {
                iter.next(); // the separator itself
                return match iter.next() {
                    Some(token) => Ok(token),
                    None => Err(die(NO_COMMAND)),
                };
            }
            "--log-level" => {
                iter.next(); // the flag token itself
                match a.value("--log-level", iter) {
                    Ok(v) => globals.log_level = Some(v),
                    Err(message) => return Err(die(&message)),
                }
            }
            // Value-less, so `bare()` declines the `=value` spelling rather
            // than silently discarding it (same rule as `--no-mux`).
            "--no-irig-day-advisory" if a.bare() => {
                iter.next();
                globals.irig_day_advisory = Some(false);
            }
            "--config" => {
                iter.next();
                match a.path_value("--config", iter) {
                    Ok(v) => globals.config = Some(v),
                    // The message every value-taking flag gives (L2-CLI-022);
                    // `--config` once had its own, "requires a path".
                    Err(message) => return Err(die(&message)),
                }
            }
            _ => {
                // `peek` just returned `Some`, so `next` cannot be `None`.
                // `unwrap_or_default` keeps the function total rather than
                // introducing a panic site (L1-ROB-001); an empty token would
                // fall through to the unknown-command arm, which is safe.
                return Ok(iter.next().unwrap_or_default());
            }
        }
    }
}

/// Turn a subcommand parse result into `Command`, or an `Err(code)` for `run`
/// to return: `HelpRequested` prints help and exits `0`; `Other` dies (usage).
/// Is a help request still pending in the unconsumed arguments?
///
/// An operator whose command line is wrong is the one most likely to have
/// asked for help, so help outranks a *deferred* diagnostic: an unknown
/// option, or a value this CLI validates after parsing. Python and C++ both
/// answer help for `decode --nonsense --help`; Rust reported the unknown
/// option and was the odd one out.
///
/// It does NOT outrank a failed value *consumption* -- see `next_value`, which
/// drains the iterator precisely so this returns `false` there. That split is
/// `argparse`'s: it raises immediately when it cannot structurally take a
/// value, and defers everything else until after the help action has had its
/// chance.
///
/// Bounded by `--`, because after the end-of-options separator a `-h` is a
/// path and not a request (L2-CLI-016).
fn help_pending(iter: &mut ArgIter<'_>) -> bool {
    for token in iter.by_ref() {
        if token == "--" {
            return false;
        }
        if token == "-h" || token == "--help" {
            return true;
        }
    }
    false
}

fn parse_or_help<T>(result: Result<T, ParseError>, iter: &mut ArgIter<'_>) -> Result<T, u8> {
    match result {
        Ok(c) => Ok(c),
        Err(ParseError::HelpRequested) => Err(print_info(HELP)),
        Err(ParseError::Other(e)) => {
            // A pending `-h` outranks a deferred diagnostic; see `help_pending`.
            if help_pending(iter) {
                return Err(print_info(HELP));
            }
            Err(die(&e))
        }
    }
}

/// Dispatch `cmd_token` to its argument parser, wrapping the parsed args in a
/// `Command`. `Err(code)` means `run` should return that exit code.
fn parse_subcommand(cmd_token: &str, iter: &mut ArgIter<'_>) -> Result<Command, u8> {
    match cmd_token {
        "decode" => Ok(Command::Decode(Box::new(parse_or_help(
            parse_decode(iter),
            iter,
        )?))),
        "count" => Ok(Command::Count(parse_or_help(parse_count(iter), iter)?)),
        "dump" => Ok(Command::Dump(Box::new(parse_or_help(
            parse_dump(iter),
            iter,
        )?))),
        "sql" => Ok(Command::Sql(Box::new(parse_or_help(
            parse_sql(iter),
            iter,
        )?))),
        // No `-h`/`--help` arm: `parse_global_flags` intercepts both before a
        // subcommand token is ever produced, so one here was unreachable — until
        // `--` made it reachable, and then wrong. After the end-of-options
        // separator the next token is a subcommand NAME, so `-- -h` must report
        // an unknown command rather than print help, which is what `argparse`
        // does (there `-h` becomes a positional and fails the choice check).
        // An unrecognised command is a deferred diagnostic like any other, so a
        // pending `-h` outranks it: `--nonsense --help` prints help, matching
        // both of the other implementations.
        other => {
            if help_pending(iter) {
                return Err(print_info(HELP));
            }
            Err(die(&format!(
                "unknown command {}; expected decode, count, dump or sql",
                crate::text::quote(other)
            )))
        }
    }
}

// ── Subcommand parsing ────────────────────────────────────────────────

type ArgIter<'a> = std::iter::Peekable<std::iter::Skip<std::vec::IntoIter<String>>>;

/// Outcome of parsing subcommand arguments.
///
/// `HelpRequested` is a control-flow signal, not a failure: the user
/// passed `-h`/`--help` and the caller (`run`) is responsible for
/// printing help text and returning the appropriate exit code. Library
/// helpers MUST NOT call `std::process::exit` directly; that decision
/// belongs to the binary entry point.
#[derive(Debug)]
pub enum ParseError {
    HelpRequested,
    Other(String),
}

impl From<String> for ParseError {
    fn from(s: String) -> Self {
        Self::Other(s)
    }
}

/// Does this token look like an option rather than a value?
///
/// Used to decide whether the **separated** form may consume the next token.
/// Without this, `--mux-delimiter --no-mux` set the delimiter to the string
/// `"--no-mux"` and the `--no-mux` flag silently never ran — a wrong decode
/// that exited 0. Refusing turns that into a usage error, which is the whole
/// value of the check: the failure was silent, not merely inconsistent.
///
/// The rule is `argparse`'s, deliberately, because Python behaves this way and
/// the alternative was to make two implementations agree with each other and
/// disagree with the third. Its three exemptions are not quirks to be tidied
/// away — each keeps a real invocation working:
///
/// * **A lone `-`** is a value. `-o -` writes a file named `-` (L2-CLI-005).
/// * **Anything beginning like a number** is a value; see
///   [`starts_like_a_number`], which is also where the one version-dependent
///   corner of `argparse` is documented. `--mux-field -1` is a documented
///   feature — negative indices count from the end — and
///   `--collapse-window-us -5` must still reach its own validator to be
///   refused for being negative, rather than being refused here for looking
///   like a flag.
/// * **A token containing a space** is a value, since no option is spelled
///   that way.
///
/// Note what this does NOT cover: the joined form. `--mux-delimiter=--no-mux`
/// is unambiguous and stays legal in all three implementations, which is why
/// it is the documented way to pass a value that looks like a flag.
fn looks_like_option(token: &str) -> bool {
    if !token.starts_with('-') || token.chars().count() < 2 || token.contains(' ') {
        return false;
    }
    !starts_like_a_number(token)
}

/// Does this token begin like a number? `argparse`'s `-\.?\d`, applied as a
/// **prefix** test the way `re.match` applies it — a dash, an optional decimal
/// point, then a digit. Hand-rolled because this crate has no regex dependency
/// and is not going to acquire one for three lines.
///
/// This deliberately accepts more than "is a number": `-5e3`, `-0x5` and `-1a`
/// all begin like one and are therefore values. That is the point. Such a
/// token is far likelier to be a mistyped number than a flag, and letting it
/// through means the flag's **own** validator reports it, naming the bad
/// value — `--mux-field -1a` gives `invalid --mux-field: "-1a"` instead of the
/// much less helpful "the next argument is an option".
///
/// **This rule is version-dependent in Python and we pin the newer one.**
/// Through 3.13 `argparse` used an anchored full match,
/// `^-\d+$|^-\d*\.\d+$`, so only plain decimals were exempt; 3.14 replaced
/// it with the prefix test above. Since this project supports Python 3.10
/// through 3.14, `argparse` does not agree with *itself* across the supported
/// range, and no choice here can match all of them. We follow 3.14: it is
/// simpler, it is where Python is going, and it is the more permissive of the
/// two, so adopting it cannot newly reject an invocation that used to work.
///
/// The shapes this disagrees with Python 3.10-3.13 about — dash, digit, then
/// junk — are consequently **outside** the specified contract (L2-CLI-015) and
/// are kept out of the conformance suite. What every version agrees on, and
/// what the contract does cover, is that a token spelled like an option name
/// (`-x`, `-o`, `--foo`) is refused and a plain decimal is not.
fn starts_like_a_number(token: &str) -> bool {
    let Some(rest) = token.strip_prefix('-') else {
        return false;
    };
    // The decimal point is optional; a digit after it is not.
    let rest = rest.strip_prefix('.').unwrap_or(rest);
    rest.bytes().next().is_some_and(|b| b.is_ascii_digit())
}

fn next_value(name: &str, iter: &mut ArgIter<'_>) -> Result<String, String> {
    // A flag that cannot get its value is a HARD stop, and the error arms
    // below drain the iterator to say so. Everything after such a flag is
    // uninterpretable -- we do not know which tokens were meant to be its
    // value -- so nothing in it may be honoured, including a `-h`.
    //
    // That is the line `argparse` draws too: it raises immediately when it
    // cannot structurally take a value, so `--log-level -h` and
    // `--config --help` are usage errors there, while a DEFERRED diagnostic
    // (an unknown option, or a value validated after parsing) lets a later
    // help request win. Draining is what makes `help_pending` answer `false`
    // here, without adding a variant to the public `ParseError`.
    let failure = match iter.peek() {
        None => format!("{name} requires a value"),
        Some(token) if looks_like_option(token) => {
            let token = escape_bytes(token.as_bytes());
            format!(
                "{name} requires a value, but the next argument is an option: {token}; \
                 to pass it as a value, write {name}={token}"
            )
        }
        // `peek` returned `Some`, so `next` cannot be `None`.
        Some(_) => return Ok(iter.next().unwrap_or_default()),
    };
    while iter.next().is_some() {}
    Err(failure)
}

/// One argument token, split at the first `=`.
///
/// `--flag=value` and `--flag value` are the same invocation, and every flag
/// that takes a value accepts both. Doing that split *once*, here, is what lets
/// a flag be handled by a single match arm: before this the two spellings were
/// two arms apiece — an exact-name arm and a `starts_with("--flag=")` arm that
/// re-sliced the token by a hard-coded prefix length — repeated at 26 sites. A
/// flag added with only the first arm would silently reject the joined form,
/// and no gate would have noticed: `cli-surface-parity` compares flag *names*.
///
/// Three rules, each load-bearing and each pinned by a test:
///
/// * **Only `--` tokens split.** A positional path may contain `=`
///   (`a=b.mie`), and `-o=out.csv` is not a spelling this CLI accepts — both
///   must survive untouched.
/// * **Only the first `=` separates**, so `--mux-delimiter==` sets the
///   delimiter to `=`.
/// * **`--flag=` is an empty value, not a missing one.** The flag's own
///   validator then decides: an empty filter list is fine, an empty delimiter
///   is not. C++ got this wrong in the other direction and reported an unknown
///   option where Rust and Python decoded normally.
///
/// `raw` is kept because the unknown-option message quotes the token as the
/// user typed it, and a flag that takes no value rejects `--flag=x` by falling
/// through to exactly that message.
struct Arg {
    /// The token exactly as it arrived.
    raw: String,
    /// The flag name: everything before the first `=`, or the whole token.
    name: String,
    /// The value that was joined with `=`, if any. `Some("")` for `--flag=`.
    inline: Option<String>,
}

impl Arg {
    fn split(raw: String) -> Self {
        // Single-dash and bare tokens are never split; see the type docs.
        if raw.starts_with("--")
            && let Some(at) = raw.find('=')
        {
            return Self {
                name: raw[..at].to_string(),
                inline: Some(raw[at + 1..].to_string()),
                raw,
            };
        }
        Self {
            name: raw.clone(),
            inline: None,
            raw,
        }
    }

    /// The value for a flag that requires one: the joined value if there was
    /// one, otherwise the next token.
    ///
    /// `name` is passed rather than read from `self.name` so the "requires a
    /// value" message names the long form even when the short one was used
    /// (`-o` reports `--output`), which is what the message did before.
    fn value(&self, name: &str, iter: &mut ArgIter<'_>) -> Result<String, String> {
        let value = self.raw_value(name, iter)?;
        if is_non_utf8_stand_in(&value) {
            return Err(format!("{name} requires a UTF-8 value, got {value}"));
        }
        Ok(value)
    }

    /// The value for a flag that names a FILE: as [`Self::value`], except that
    /// it need not be UTF-8 -- a path is whatever the platform allows.
    fn path_value(&self, name: &str, iter: &mut ArgIter<'_>) -> Result<PathBuf, String> {
        self.raw_value(name, iter).map(path_arg)
    }

    fn raw_value(&self, name: &str, iter: &mut ArgIter<'_>) -> Result<String, String> {
        match &self.inline {
            Some(v) => Ok(v.clone()),
            None => next_value(name, iter),
        }
    }

    /// True when this token carried no `=`, which is the guard a value-less
    /// flag needs: `--no-mux=true` must not quietly set the flag and discard
    /// the value, so the arm declines and the token falls through to the
    /// unknown-option message carrying `raw`.
    fn bare(&self) -> bool {
        self.inline.is_none()
    }
}

/// A non-negative integer flag value, in decimal or as `0x` / `0X` followed by
/// hex digits (L2-CLI-020).
///
/// The digits are checked before `from_str_radix`, which also accepts a sign
/// after the prefix: `0x+1` parsed as 1 here, and nowhere else.
fn parse_int_value(s: &str, name: &str) -> Result<usize, String> {
    let t = s.trim_ascii();
    let parsed = if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        if hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            usize::from_str_radix(hex, 16).ok()
        } else {
            None
        }
    } else {
        t.parse::<usize>().ok()
    };
    match parsed {
        Some(n) => Ok(n),
        // A negative number is a number: say what is wrong with it.
        None => match t.parse::<i64>() {
            Ok(n) if n < 0 => Err(format!(
                "invalid {name}: {n}; must be a non-negative integer"
            )),
            _ => Err(not_an_integer(name, s)),
        },
    }
}

/// What a flag says when its value is not an integer at all (L2-CLI-022).
fn not_an_integer(name: &str, value: &str) -> String {
    format!("invalid {name}: {}; must be an integer", quote(value))
}

/// A decimal integer flag value within `[lo, hi]`.
///
/// One routine for every bounded integer flag, so the "not a number" and "out
/// of range" messages read the same for each. Parsed as `i64`, so `-1` reports
/// the range rather than failing to parse, as it did in the former C++ CLI.
fn parse_ranged(s: &str, name: &str, lo: i64, hi: i64) -> Result<i64, String> {
    let n: i64 = s
        .trim_ascii()
        .parse()
        .map_err(|_| not_an_integer(name, s))?;
    if !(lo..=hi).contains(&n) {
        return Err(format!("invalid {name}: {n}; valid range: [{lo}, {hi}]"));
    }
    Ok(n)
}

/// Parse a MIL-STD-1553 RT address or subaddress filter value: [0, 31].
///
/// Checking only that the value fit a `u8` let `--include-rts 40` through to
/// a filter no record can match, so the decode exited `0` with an empty CSV.
/// The config loader (`parse_int_rt_sa`) and the C++ CLI already rejected it.
fn parse_rt_sa_value(s: &str, name: &str) -> Result<u8, String> {
    parse_int_value(s, name).and_then(|n| match u8::try_from(n) {
        Ok(v) if v <= 31 => Ok(v),
        _ => Err(format!("invalid {name}: {n}; valid range: [0, 31]")),
    })
}

/// Split a single value on commas (trimmed, empties dropped).
///
/// Replaces the old greedy "consume tokens until next flag" helper, which
/// produced surprising behavior when a positional argument followed a
/// filter flag (`--include-rts 15 file.mie` ate `file.mie` as another RT).
/// Filter flags now take one value; pass multiple with commas
/// (`--include-rts 15,31`) or by repeating the flag
/// (`--include-rts 15 --include-rts 31`).
fn split_csv(s: &str) -> Vec<String> {
    s.split(',')
        .map(|t| t.trim_ascii().to_string())
        .filter(|t| !t.is_empty())
        .collect()
}

/// Parse a comma-separated filter value and push each parsed item into `target`.
/// Shared by all `--exclude-*` / `--include-*` flags so their per-value loop
/// lives in one place.
fn push_filter<T>(
    csv: &str,
    target: &mut Vec<T>,
    parse: impl Fn(&str) -> Result<T, ParseError>,
) -> Result<(), ParseError> {
    for v in split_csv(csv) {
        target.push(parse(&v)?);
    }
    Ok(())
}

/// One `--exclude-types` / `--include-types` element → a message-type code.
///
/// The message is the config loader's, prefixed with the flag: the same words
/// reach the operator from a config file, where there is no flag to name.
fn parse_type_filter(v: &str, flag: &str) -> Result<u8, ParseError> {
    parse_type_name(v).map_err(|e| format!("{flag}: {}", e.0).into())
}

/// One `--exclude-buses` / `--include-buses` element → a `Bus`.
fn parse_bus_filter(v: &str, flag: &str) -> Result<crate::models::Bus, ParseError> {
    parse_bus_name(v).map_err(|e| format!("{flag}: {}", e.0).into())
}

fn parse_decode(iter: &mut ArgIter<'_>) -> Result<DecodeArgs, ParseError> {
    let mut args = DecodeArgs::default();
    // POSIX end-of-options: the FIRST `--` is dropped and everything after it
    // is a path, however it is spelled. A later `--` is an ordinary
    // positional, which is the only way to name a file called `--`.
    let mut end_of_options = false;

    while let Some(token) = iter.next() {
        if end_of_options {
            args.inputs.push(path_arg(token));
            continue;
        }
        if token == "--" {
            end_of_options = true;
            continue;
        }
        // One arm per flag: `Arg::split` has already resolved `--flag=value`
        // against `--flag value`, so neither spelling appears below.
        let a = Arg::split(token);
        match a.name.as_str() {
            "-o" | "--output" => {
                args.output = Some(a.path_value("--output", iter)?);
            }
            // Value-less flags decline a joined value rather than discard it;
            // `--no-mux=true` falls through to the unknown-option arm.
            "--separate-errors" if a.bare() => args.separate_errors = true,
            "--no-clobber" if a.bare() => args.no_clobber = true,
            "--allow-partial" if a.bare() => args.allow_partial = true,
            "--strict" if a.bare() => args.strict = Some(true),
            "--no-mux" if a.bare() => args.no_mux = true,
            "--collapse-duplicates" if a.bare() => args.collapse_duplicates = true,
            "--input-time-format" => {
                args.input_time_format = Some(parse_input_time_format_arg(
                    &a.value("--input-time-format", iter)?,
                )?);
            }
            "--output-time-format" => {
                args.output_time_format = Some(parse_output_time_format_arg(
                    &a.value("--output-time-format", iter)?,
                )?);
            }
            "--year" => {
                args.year = Some(parse_year_arg(&a.value("--year", iter)?)?);
            }
            "--utc-offset" => {
                args.utc_offset_minutes =
                    Some(parse_utc_offset_arg(&a.value("--utc-offset", iter)?)?);
            }
            "--time-anchor" => {
                let text = a.value("--time-anchor", iter)?;
                args.time_anchor = Some(
                    crate::timebase::TimeAnchor::parse(&text)
                        .map_err(|e| format!("invalid --time-anchor: {e}"))?,
                );
            }
            // L2-CLI-019: `--time-format` was split in v3.0.0. This arm exists
            // so the diagnostic can name both replacements -- the generic
            // unknown-option path below would report only that the flag is
            // unrecognised, which is the one thing an operator hitting this
            // already knows. Matched with no `a.bare()` guard so the joined
            // form (`--time-format=irig`) lands here too.
            "--time-format" => {
                return Err(ParseError::Other(RETIRED_TIME_FORMAT_MESSAGE.to_string()));
            }
            "--detect-records" => {
                args.detect_records =
                    Some(parse_detect_records(&a.value("--detect-records", iter)?)?);
            }
            "--lookahead-records" => {
                args.lookahead_records = Some(parse_lookahead_records(
                    &a.value("--lookahead-records", iter)?,
                )?);
            }
            "--standard-tick-rate-hz" => {
                args.standard_tick_rate_hz = Some(parse_standard_tick_rate_hz(
                    &a.value("--standard-tick-rate-hz", iter)?,
                )?);
            }
            "--format" => {
                args.output_format = Some(parse_output_format_arg(&a.value("--format", iter)?)?);
            }
            "--parquet-compression" => {
                args.parquet_compression = Some(parse_parquet_compression(
                    &a.value("--parquet-compression", iter)?,
                )?);
            }
            "--parquet-row-group-rows" => {
                args.parquet_row_group_rows = Some(parse_parquet_row_group_rows(
                    &a.value("--parquet-row-group-rows", iter)?,
                )?);
            }
            "--parquet-column-workers" => {
                args.parquet_column_workers = Some(parse_parquet_column_workers(
                    &a.value("--parquet-column-workers", iter)?,
                )?);
            }
            "--parquet-profile" => {
                args.parquet_profile = Some(parse_parquet_profile(
                    "--parquet-profile",
                    &a.value("--parquet-profile", iter)?,
                )?);
            }
            "--mux-delimiter" => {
                args.mux_delimiter = Some(parse_mux_delimiter(&a.value("--mux-delimiter", iter)?)?);
            }
            "--mux-field" => {
                args.mux_field = Some(parse_mux_field(&a.value("--mux-field", iter)?)?);
            }
            "--mux-value" => {
                args.mux_value = Some(parse_mux_value(&a.value("--mux-value", iter)?)?);
            }
            "--max-sort-group" => {
                args.max_sort_group =
                    Some(parse_max_sort_group(&a.value("--max-sort-group", iter)?)?);
            }
            "--threads" => {
                args.threads = Some(parse_threads(&a.value("--threads", iter)?)?);
            }
            "--delta-scope" => {
                args.delta_scope = Some(parse_delta_scope(&a.value("--delta-scope", iter)?)?);
            }
            "--collapse-window-us" => {
                args.collapse_window_us = Some(parse_collapse_window_us(
                    &a.value("--collapse-window-us", iter)?,
                )?);
            }
            "--max-collapse-survivors" => {
                args.max_collapse_survivors = Some(parse_max_collapse_survivors(
                    &a.value("--max-collapse-survivors", iter)?,
                )?);
            }
            "--manifest" => {
                args.manifest = Some(a.path_value("--manifest", iter)?);
            }
            "--glob" => args.glob = Some(a.value("--glob", iter)?),
            // Filter flags: each takes ONE value. Multiple values either
            // repeat the flag or comma-separate within one value:
            //   --include-rts 15
            //   --include-rts 15,20,31
            //   --include-rts 15 --include-rts 31
            // Any of those leaves trailing positionals like `file.mie`
            // free to bind to `args.inputs`.
            "--exclude-types" => push_filter(
                &a.value("--exclude-types", iter)?,
                &mut args.exclude_types,
                |v| parse_type_filter(v, "--exclude-types"),
            )?,
            "--include-types" => push_filter(
                &a.value("--include-types", iter)?,
                &mut args.include_types,
                |v| parse_type_filter(v, "--include-types"),
            )?,
            "--exclude-rts" => push_filter(
                &a.value("--exclude-rts", iter)?,
                &mut args.exclude_rts,
                |v| parse_rt_sa_value(v, "--exclude-rts").map_err(Into::into),
            )?,
            "--include-rts" => push_filter(
                &a.value("--include-rts", iter)?,
                &mut args.include_rts,
                |v| parse_rt_sa_value(v, "--include-rts").map_err(Into::into),
            )?,
            "--exclude-buses" => push_filter(
                &a.value("--exclude-buses", iter)?,
                &mut args.exclude_buses,
                |v| parse_bus_filter(v, "--exclude-buses"),
            )?,
            "--include-buses" => push_filter(
                &a.value("--include-buses", iter)?,
                &mut args.include_buses,
                |v| parse_bus_filter(v, "--include-buses"),
            )?,
            "--exclude-subaddresses" => push_filter(
                &a.value("--exclude-subaddresses", iter)?,
                &mut args.exclude_subaddresses,
                |v| parse_rt_sa_value(v, "--exclude-subaddresses").map_err(Into::into),
            )?,
            "--include-subaddresses" => push_filter(
                &a.value("--include-subaddresses", iter)?,
                &mut args.include_subaddresses,
                |v| parse_rt_sa_value(v, "--include-subaddresses").map_err(Into::into),
            )?,
            "-h" | "--help" if a.bare() => return Err(ParseError::HelpRequested),
            "-" => {
                args.stdin = true;
                args.inputs.push(PathBuf::from("-"));
            }
            // `raw`, not `name`: the message quotes what was typed, so
            // `--no-mux=true` reports itself in full.
            _ if a.name.starts_with('-') => {
                return Err(unknown_option("decode", &a.raw).into());
            }
            // Positional input path(s). One or more is accepted; more than one
            // resolved input triggers the time-sorted merge (L2-MRG-001).
            _ => args.inputs.push(path_arg(a.raw)),
        }
    }

    // Exactly one input *method* (positionals XOR --manifest XOR --glob).
    let methods = usize::from(!args.inputs.is_empty())
        + usize::from(args.manifest.is_some())
        + usize::from(args.glob.is_some());
    if methods == 0 {
        return Err(
            "decode requires an input file (positional, --manifest, or --glob)"
                .to_string()
                .into(),
        );
    }
    if methods > 1 {
        return Err(
            "decode accepts only one input method: positional paths, --manifest, or --glob -- not a combination"
                .to_string()
                .into(),
        );
    }
    // L2-WRT-028: a fixed MUX value and an empty MUX column contradict.
    if args.no_mux && args.mux_value.is_some() {
        return Err(
            "--mux-value and --no-mux contradict each other: one sets MUX, the other \
             leaves it empty"
                .to_string()
                .into(),
        );
    }
    Ok(args)
}

fn parse_count(iter: &mut ArgIter<'_>) -> Result<InputArg, ParseError> {
    let mut path: Option<InputArg> = None;
    let mut end_of_options = false;
    for token in iter.by_ref() {
        if !end_of_options && token == "--" {
            end_of_options = true;
            continue;
        }
        if end_of_options {
            if path.is_some() {
                return Err(format!("unexpected positional argument: {token}").into());
            }
            path = Some(InputArg::Path(path_arg(token)));
            continue;
        }
        // `count` has no value-taking flag today, but it goes through the same
        // cursor so that adding one cannot reintroduce a per-flag `=` arm.
        let a = Arg::split(token);
        match a.name.as_str() {
            "-h" | "--help" if a.bare() => return Err(ParseError::HelpRequested),
            "-" if path.is_none() => path = Some(InputArg::Stdin),
            _ if a.name.starts_with('-') && a.name != "-" => {
                return Err(unknown_option("count", &a.raw).into());
            }
            _ => {
                if path.is_some() {
                    return Err(format!("unexpected positional argument: {}", a.raw).into());
                }
                path = Some(InputArg::Path(path_arg(a.raw)));
            }
        }
    }
    path.ok_or_else(|| ParseError::Other("count requires an input file".to_string()))
}

fn parse_dump(iter: &mut ArgIter<'_>) -> Result<DumpArgs, ParseError> {
    let mut args = DumpArgs::default();
    let mut input_seen = false;
    let mut end_of_options = false;

    while let Some(token) = iter.next() {
        if !end_of_options && token == "--" {
            end_of_options = true;
            continue;
        }
        if end_of_options {
            if input_seen {
                return Err(format!("unexpected positional argument: {token}").into());
            }
            args.input = path_arg(token);
            input_seen = true;
            continue;
        }
        let a = Arg::split(token);
        match a.name.as_str() {
            "--raw" if a.bare() => args.raw = true,
            "--offset" => {
                args.offset = parse_int_value(&a.value("--offset", iter)?, "--offset")?;
            }
            "--length" => {
                args.length = Some(parse_int_value(&a.value("--length", iter)?, "--length")?);
            }
            "--records" => {
                args.records =
                    Some(parse_int_value(&a.value("--records", iter)?, "--records")? as u64);
            }
            "-h" | "--help" if a.bare() => return Err(ParseError::HelpRequested),
            // L2-CLI-023: `dump` prints the input's size before its first
            // line, which a stream does not know until it ends.
            "-" => {
                return Err("dump cannot read standard input (-): it reports the \
                            input's size first; save the input to a file and dump that"
                    .to_string()
                    .into());
            }
            _ if a.name.starts_with('-') => {
                return Err(unknown_option("dump", &a.raw).into());
            }
            _ => {
                if input_seen {
                    return Err(format!("unexpected positional argument: {}", a.raw).into());
                }
                args.input = path_arg(a.raw);
                input_seen = true;
            }
        }
    }

    if !input_seen {
        return Err("dump requires an input file".to_string().into());
    }
    Ok(args)
}

/// `sql`'s arguments (L2-CLI-026). It takes no input; every value is checked when the
/// statement is built, where the profile's identifier rules are known.
fn parse_sql(iter: &mut ArgIter<'_>) -> Result<SqlArgs, ParseError> {
    let mut args = SqlArgs::default();
    while let Some(token) = iter.next() {
        let a = Arg::split(token);
        match a.name.as_str() {
            "--profile" => {
                args.profile = Some(parse_parquet_profile(
                    "--profile",
                    &a.value("--profile", iter)?,
                )?);
            }
            "--time-stamp" => args.time_stamp = Some(a.value("--time-stamp", iter)?),
            "--table" => args.table = Some(a.value("--table", iter)?),
            "--schema" => args.schema = Some(a.value("--schema", iter)?),
            "--catalog" => args.catalog = Some(a.value("--catalog", iter)?),
            "--location" => args.location = Some(a.value("--location", iter)?),
            "-o" | "--output" => args.output = Some(path_arg(a.value("--output", iter)?)),
            "--no-clobber" if a.bare() => args.no_clobber = true,
            "-h" | "--help" if a.bare() => return Err(ParseError::HelpRequested),
            _ if a.name.starts_with('-') => return Err(unknown_option("sql", &a.raw).into()),
            _ => {
                return Err(format!(
                    "unexpected positional argument: {}; sql takes no input",
                    crate::text::quote(&a.raw)
                )
                .into());
            }
        }
    }
    Ok(args)
}

fn parse_input_time_format_arg(s: &str) -> Result<TimestampFormat, String> {
    TimestampFormat::from_name_ci(s).ok_or_else(|| {
        format!(
            "invalid --input-time-format: {}; valid: auto, irig, standard",
            quote(s)
        )
    })
}

fn parse_output_time_format_arg(s: &str) -> Result<OutputTimeFormat, String> {
    OutputTimeFormat::from_name_ci(s).ok_or_else(|| {
        format!(
            "invalid --output-time-format: {}; valid: doy, iso, dom",
            quote(s)
        )
    })
}

/// L2-CLI-018: `--year YYYY`, range-checked at parse time so a bad value is a
/// usage error rather than a malformed cell a hundred thousand rows later.
fn parse_year_arg(s: &str) -> Result<u16, String> {
    // Parsed as `i64` so that any integer -- negative, or four-plus digits --
    // reports the range rather than a parse failure; the range itself is the
    // one shared check.
    let n: i64 = s
        .trim_ascii()
        .parse()
        .map_err(|_| not_an_integer("--year", s))?;
    check_year(n).map_err(|_| format!("invalid --year: {n}; valid range: [{YEAR_MIN}, {YEAR_MAX}]"))
}

/// L2-CLI-018: `--utc-offset Z|+HH:MM|-HH:MM`, shared with the config loader's
/// grammar so the two spellings cannot drift.
fn parse_utc_offset_arg(s: &str) -> Result<i16, String> {
    crate::config::parse_utc_offset(s).map_err(|_| {
        format!(
            "invalid --utc-offset: {}; valid: Z, or +HH:MM / -HH:MM \
             with HH in [0, 23] and MM in [0, 59]",
            quote(s)
        )
    })
}

/// L2-CLI-019: what `--time-format` says now that it has been split in two.
///
/// The message names both replacements and states which concern each covers,
/// because the operator's intent is still expressible and the only open
/// question is which of the two they meant -- exactly what a generic "unknown
/// option" cannot answer.
const RETIRED_TIME_FORMAT_MESSAGE: &str = "\
--time-format was split in v3.0.0 and is no longer accepted. Use \
--input-time-format auto|irig|standard to choose how timestamps are PARSED \
from the file, or --output-time-format doy|iso|dom to choose how they are \
WRITTEN to the CSV.";

/// L1-EXIT-007: validate `--format` where every other flag value is validated
/// -- at parse time, so an unsupported value is a **usage** error (exit `4`).
///
/// This used to be checked after the config layer had merged CLI overrides,
/// which made `--format json` a *runtime* error (exit `1`) and put the CLI in
/// direct contradiction with L1-EXIT-007's "invalid flag value SHALL exit 4".
/// The three exit codes for one mistake were: `4` for a bad `--input-time-format`,
/// `1` for a bad `--format`, and `5` for the same value in a config file.
/// Only the middle one was wrong.
///
/// The config-file spelling stays a **load-time** error (exit `5`, L2-CFG-010)
/// -- a bad value in a file is a configuration error, not a mistyped command.
fn parse_output_format_arg(s: &str) -> Result<String, String> {
    if crate::config::OUTPUT_FORMATS.contains(&s) {
        return Ok(s.to_string());
    }
    Err(format!(
        "invalid --format: {}; valid: {}",
        quote(s),
        crate::config::output_formats_valid()
    ))
}

/// `--parquet-profile` / `sql --profile` (L2-WRT-031, L2-CLI-026): one of the names
/// `output.parquet_profile` takes. `flag` names the flag in the diagnostic.
fn parse_parquet_profile(flag: &str, s: &str) -> Result<crate::writer::ParquetProfile, String> {
    crate::writer::ParquetProfile::from_name(s).ok_or_else(|| {
        format!(
            "invalid {flag}: {}; valid: {}",
            quote(s),
            crate::writer::ParquetProfile::names()
        )
    })
}

/// `--parquet-compression` (L2-WRT-029): one of the names `output.parquet_compression` takes.
fn parse_parquet_compression(s: &str) -> Result<crate::writer::ParquetCompression, String> {
    crate::writer::ParquetCompression::from_name(s).ok_or_else(|| {
        format!(
            "invalid --parquet-compression: {}; valid: {}",
            quote(s),
            crate::writer::ParquetCompression::names()
        )
    })
}

/// `--parquet-row-group-rows` (L2-WRT-029): records per row group, at least 1. There is
/// deliberately no upper limit -- memory grows with the value, and the operator chooses it.
fn parse_parquet_row_group_rows(s: &str) -> Result<usize, String> {
    let n: i64 = s
        .trim_ascii()
        .parse()
        .map_err(|_| not_an_integer("--parquet-row-group-rows", s))?;
    usize::try_from(n)
        .ok()
        .filter(|&rows| rows >= 1)
        .ok_or_else(|| format!("invalid --parquet-row-group-rows: {n}; must be at least 1"))
}

/// L2-DEC-015: validate the `--detect-records` argument against the
/// `[1, 32]` range pinned by `DETECT_RECORDS_MIN` / `DETECT_RECORDS_MAX`.
/// The same range is checked at config-load time for the TOML form;
/// duplicating the validation here surfaces malformed CLI input with a
/// clear error before the config layer is even consulted.
fn parse_detect_records(s: &str) -> Result<usize, String> {
    ranged_usize(
        s,
        "--detect-records",
        crate::config::DETECT_RECORDS_MIN,
        crate::config::DETECT_RECORDS_MAX,
    )
}

/// [`parse_ranged`] over `usize` bounds, for the flags that size something.
fn ranged_usize(s: &str, name: &str, lo: usize, hi: usize) -> Result<usize, String> {
    let wide = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    let n = parse_ranged(s, name, wide(lo), wide(hi))?;
    // In range, so non-negative and no larger than `hi`.
    Ok(usize::try_from(n).unwrap_or(hi))
}

/// L2-SYN-026: validate the `--lookahead-records` argument against
/// `[1, 32]`. Same shape as `parse_detect_records`.
fn parse_lookahead_records(s: &str) -> Result<usize, String> {
    ranged_usize(
        s,
        "--lookahead-records",
        crate::config::LOOKAHEAD_RECORDS_MIN,
        crate::config::LOOKAHEAD_RECORDS_MAX,
    )
}

/// L2-DEC-017 / L2-CLI-012: validate the `--standard-tick-rate-hz`
/// argument. Mirrors the config-load validation in
/// `config::parse_into_config` so the CLI and TOML paths reject the same
/// inputs with the same shape of message: the rate must be a finite,
/// strictly-positive frequency.
fn parse_standard_tick_rate_hz(s: &str) -> Result<f64, String> {
    let written = s.trim_ascii();
    let hz: f64 = written.parse().map_err(|_| {
        format!(
            "invalid --standard-tick-rate-hz: {}; must be a number",
            quote(s)
        )
    })?;
    // Repeated as written, as the config loader does: `1e400` was reported as
    // `inf`, which is not what the operator typed (L2-CLI-022).
    if !hz.is_finite() || hz <= 0.0 {
        return Err(format!(
            "invalid --standard-tick-rate-hz: {written}; must be a finite value greater than 0"
        ));
    }
    Ok(hz)
}

fn parse_mux_delimiter(s: &str) -> Result<String, String> {
    if s.is_empty() {
        return Err("invalid --mux-delimiter: must be a non-empty string".to_string());
    }
    Ok(s.to_string())
}

fn parse_mux_value(s: &str) -> Result<String, String> {
    if s.is_empty() {
        return Err("invalid --mux-value: must be a non-empty string \
                    (use --no-mux to leave MUX empty)"
            .to_string());
    }
    Ok(s.to_string())
}

fn parse_mux_field(s: &str) -> Result<i64, String> {
    s.trim_ascii()
        .parse::<i64>()
        .map_err(|_| not_an_integer("--mux-field", s))
}

/// `--max-sort-group` (L2-WRT-022): cap on one buffered equal-timestamp run.
/// Range-checked here so a bad value is a usage error (exit 4) rather than a
/// silent clamp, mirroring `--detect-records`.
fn parse_max_sort_group(s: &str) -> Result<usize, String> {
    ranged_usize(
        s,
        "--max-sort-group",
        crate::order::MAX_SORT_GROUP_MIN,
        crate::order::MAX_SORT_GROUP_MAX,
    )
}

/// `--threads` (L2-WRT-027): CSV rendering threads. Range-checked here so a bad
/// value is a usage error (exit 4) rather than a silent clamp, mirroring
/// `--max-sort-group`.
fn parse_threads(s: &str) -> Result<usize, String> {
    ranged_usize(
        s,
        "--threads",
        crate::writer::THREADS_MIN,
        crate::writer::THREADS_MAX,
    )
}

/// `--parquet-column-workers` (L2-WRT-029): threads encoding a row group's columns, per
/// Parquet file. Range-checked here, like `--threads`, so a bad value is a usage error
/// (exit 4) rather than a silent clamp.
fn parse_parquet_column_workers(s: &str) -> Result<usize, String> {
    ranged_usize(
        s,
        "--parquet-column-workers",
        crate::writer::PARQUET_COLUMN_WORKERS_MIN,
        crate::writer::PARQUET_COLUMN_WORKERS_MAX,
    )
}

/// `--max-collapse-survivors` (L2-MRG-008): cap on the de-duplication survivor
/// set. Range-checked here so a bad value is a usage error (exit 4) rather than
/// a silent clamp, mirroring `--max-sort-group`.
fn parse_max_collapse_survivors(s: &str) -> Result<usize, String> {
    ranged_usize(
        s,
        "--max-collapse-survivors",
        crate::merge::MAX_COLLAPSE_SURVIVORS_MIN,
        crate::merge::MAX_COLLAPSE_SURVIVORS_MAX,
    )
}

/// `--delta-scope` (L2-MRG-005). Shares `DeltaScope::from_name_ci` with the
/// config loader so the CLI and TOML accept exactly the same spellings.
fn parse_delta_scope(s: &str) -> Result<crate::models::DeltaScope, String> {
    // Not trimmed, like every other name: Rust alone trimmed this one, with
    // Unicode `str::trim`, so `" global"` was accepted here and refused in C++.
    crate::models::DeltaScope::from_name_ci(s).ok_or_else(|| {
        format!(
            "invalid --delta-scope: {}; valid: per-file, global",
            quote(s)
        )
    })
}

fn parse_collapse_window_us(s: &str) -> Result<i64, String> {
    match s.trim_ascii().parse::<i64>() {
        Ok(n) if n >= 0 => Ok(n),
        Ok(n) => Err(format!(
            "invalid --collapse-window-us: {n}; must be a non-negative integer"
        )),
        Err(_) => Err(not_an_integer("--collapse-window-us", s)),
    }
}

// ── Subcommand runners ────────────────────────────────────────────────

/// Apply a log-level string. Returns Err on an unrecognized name so the
/// caller can surface the failure instead of silently no-op'ing.
///
/// `source` is included in the error for diagnosability (it'll be
/// `--log-level` for CLI-supplied values, `[logging].level` for config
/// file values). Validated names are [`log::LEVEL_NAMES`] (CRITICAL maps to
/// OFF).
fn apply_log_level(source: &str, value: &str) -> Result<(), String> {
    match Level::parse(value) {
        Some(lvl) => {
            log::set_level(lvl);
            Ok(())
        }
        None => Err(format!(
            "invalid {source}: {}; valid: {}",
            quote(value),
            log::LEVEL_NAMES
        )),
    }
}

/// Load `--config` (or the built-in defaults if none was specified) and
/// apply log-level precedence: config overrides the `run()` default; CLI
/// overrides config. Used by every subcommand so a malformed config
/// file is rejected uniformly regardless of whether you ran `decode`,
/// `count`, or `dump`.
fn resolve_config(globals: &GlobalArgs) -> Result<DecoderConfig, CliError> {
    let cfg = load_config(globals.config.as_deref()).map_err(|e| CliError::config(e.0))?;

    // The config file's log_level is validated at load time (see
    // config::parse_into_config), so apply_log_level cannot fail here
    // unless someone constructed a DecoderConfig manually with a bogus
    // string — treat that as a configuration error.
    apply_log_level("[logging].level (in config)", &cfg.log_level).map_err(CliError::config)?;

    // An invalid `--log-level` is a CLI usage error. In practice run()
    // validates it earlier (and exits via die()), so this is defensive.
    if let Some(s) = &globals.log_level {
        apply_log_level("--log-level", s).map_err(CliError::usage)?;
    }

    // L2-LOG-001, same precedence as the level above: config file first, CLI
    // on top. Applied here rather than threaded through `ReaderOptions` so it
    // covers `decode`, `count` and `dump` from one place -- every subcommand
    // reaches the reader through this function.
    log::set_irig_day_advisory(globals.irig_day_advisory.unwrap_or(cfg.irig_day_advisory));

    Ok(cfg)
}

/// Open the input file and configure the reader from `cfg`. The
/// String-flavored error type is what every subcommand runner returns,
/// so the conversion is folded in here.
/// Resolve the merged configuration into a [`TimeRender`], enforcing the
/// L2-WRT-026 clause 1 precondition.
///
/// The check lives here rather than in either loader because neither can answer
/// it alone: a config file may set the rendering and the CLI supply the year,
/// or the reverse. It runs before the output is opened, so a run that cannot
/// produce the requested dates writes nothing at all.
fn resolve_time_render(cfg: &DecoderConfig) -> Result<TimeRender, CliError> {
    // L2-WRT-030: an anchor names a whole instant, year included, so a calendar
    // rendering of an anchored recording needs no --year.
    if cfg.output_time_format.needs_calendar() && cfg.year.is_none() && cfg.time_anchor.is_none() {
        return Err(CliError::usage(format!(
            "--output-time-format {} needs a calendar year, and an MIE recording \
             does not carry one: IRIG-B encodes day-of-year but not the year. \
             Set [output] year = YYYY in a config file or pass --year YYYY. \
             (--output-time-format doy needs no year.)",
            cfg.output_time_format.as_str()
        )));
    }
    if let Some(anchor) = &cfg.time_anchor
        && cfg.output_format != "parquet"
        && !cfg.output_time_format.needs_calendar()
    {
        crate::log_warn!(
            "the time anchor {} has no effect on --output-time-format doy, which writes \
             the recording's own clock as the vendor does; use iso or dom, or --format \
             parquet, to place the recording on the calendar",
            quote(anchor.as_str())
        );
    }
    // Both values were range-checked as they were parsed; building through the
    // checked constructor keeps that true of a configuration assembled in code.
    TimeRender::new(
        cfg.output_time_format,
        cfg.year.map(i64::from),
        i64::from(cfg.utc_offset_minutes),
    )
    .map_err(|err| CliError::usage(err.to_string()))
}

fn open_reader(path: &Path, cfg: &DecoderConfig) -> Result<MieFileReader, CliError> {
    MieFileReader::with_options(path, reader_options(cfg))
        .map(|r| with_fixed_mux(r, cfg))
        .map_err(|e| CliError::runtime(format_mie_error(e)))
}

/// L2-WRT-028: a configured fixed MUX value replaces the file name's.
fn with_fixed_mux(reader: MieFileReader, cfg: &DecoderConfig) -> MieFileReader {
    match (&cfg.mux_value, cfg.mux_enabled) {
        (Some(value), true) => reader.with_mux_value(value.as_str()),
        _ => reader,
    }
}

/// A reader over standard input (L2-CLI-023). A terminal is refused rather
/// than waited on: an operator who typed `decode -` without a pipe would see a
/// hang, and a recording cannot be typed in.
fn open_stdin_reader(cfg: &DecoderConfig) -> Result<MieFileReader, CliError> {
    use std::io::IsTerminal as _;
    if std::io::stdin().is_terminal() {
        return Err(CliError::usage(
            "standard input (-) is a terminal; pipe or redirect a recording into it, \
             e.g. aero1553 decode - < rec.mie"
                .to_string(),
        ));
    }
    MieFileReader::from_stdin(&reader_options(cfg))
        .map(|r| with_fixed_mux(r, cfg))
        .map_err(|e| CliError::runtime(format_mie_error(e)))
}

fn reader_options(cfg: &DecoderConfig) -> ReaderOptions {
    ReaderOptions {
        strict: cfg.strict,
        input_time_format: cfg.input_time_format,
        detect_records: cfg.detect_records,
        lookahead_records: cfg.lookahead_records,
        standard_tick_rate_hz: cfg.standard_tick_rate_hz,
        mux_enabled: cfg.mux_enabled,
        mux_delimiter: cfg.mux_delimiter.clone(),
        mux_field: cfg.mux_field,
        // `Some(_)` only when a calendar rendering, or a Parquet TIME_STAMP made a
        // timestamp by the year (L2-WRT-030), is actually in force, so
        // a `year` left in a site config does not change the reader's
        // diagnostics for a `doy` run (L2-WRT-026 clause 5).
        calendar_year: if cfg.output_time_format.needs_calendar()
            || (cfg.output_format == "parquet" && cfg.year.is_some())
        {
            cfg.year
        } else {
            None
        },
    }
}

/// Assemble the CLI `ConfigOverrides` from parsed decode args (CLI > config >
/// default). The filter vectors are moved out of `args` (leaving them empty),
/// so `args.output` stays usable afterward.
fn build_config_overrides(
    args: &mut DecodeArgs,
    log_level: Option<String>,
    irig_day_advisory: Option<bool>,
) -> ConfigOverrides {
    ConfigOverrides {
        irig_day_advisory,
        input_time_format: args.input_time_format,
        strict: args.strict,
        // `--separate-errors` opts into the split-file mode; its absence leaves
        // the config value intact (the built-in default is now Inline).
        error_mode: if args.separate_errors {
            Some(ErrorMode::Separate)
        } else {
            None
        },
        output_format: args.output_format.clone(),
        parquet_compression: args.parquet_compression,
        parquet_row_group_rows: args.parquet_row_group_rows,
        parquet_column_workers: args.parquet_column_workers,
        parquet_profile: args.parquet_profile,
        output_time_format: args.output_time_format,
        year: args.year,
        utc_offset_minutes: args.utc_offset_minutes,
        time_anchor: args.time_anchor.clone(),
        // A CLI flag flips the option on; absence leaves the config value intact
        // (Some(false) would clobber a `true` from the config).
        no_clobber: if args.no_clobber { Some(true) } else { None },
        allow_partial: if args.allow_partial { Some(true) } else { None },
        detect_records: args.detect_records,
        lookahead_records: args.lookahead_records,
        standard_tick_rate_hz: args.standard_tick_rate_hz,
        // --no-mux disables MUX population; absence leaves the config value.
        mux_enabled: if args.no_mux { Some(false) } else { None },
        mux_delimiter: args.mux_delimiter.clone(),
        mux_field: args.mux_field,
        mux_value: args.mux_value.clone(),
        collapse_duplicates: if args.collapse_duplicates {
            Some(true)
        } else {
            None
        },
        collapse_window_us: args.collapse_window_us,
        max_sort_group: args.max_sort_group,
        max_collapse_survivors: args.max_collapse_survivors,
        threads: args.threads,
        delta_scope: args.delta_scope,
        exclude_types: std::mem::take(&mut args.exclude_types),
        exclude_rts: std::mem::take(&mut args.exclude_rts),
        exclude_buses: std::mem::take(&mut args.exclude_buses),
        exclude_subaddresses: std::mem::take(&mut args.exclude_subaddresses),
        include_types: std::mem::take(&mut args.include_types),
        include_rts: std::mem::take(&mut args.include_rts),
        include_buses: std::mem::take(&mut args.include_buses),
        include_subaddresses: std::mem::take(&mut args.include_subaddresses),
        log_level,
    }
}

/// The inputs that opened, with their positions in the resolved input list,
/// and -- under `--allow-partial` on a merge -- the inputs that did not.
struct OpenedInputs {
    readers: Vec<MieFileReader>,
    /// `positions[i]` is the input-list position of `readers[i]`.
    positions: Vec<usize>,
    /// The first input that could not be opened, with its position.
    first_failure: Option<(usize, CliError)>,
    /// How many inputs could not be opened.
    left_out: usize,
}

/// Open a reader per resolved input (L2-MRG-001). Under `--allow-partial` a
/// *merge* tolerates a per-file open failure -- it drops that input with a WARN
/// and the merge, told how many were left out, commits a `.partial`
/// (L2-MRG-004). A single-input decode propagates the open error.
fn open_all_readers(
    input_paths: &[PathBuf],
    cfg: &DecoderConfig,
    merge_requested: bool,
) -> Result<OpenedInputs, CliError> {
    let mut opened = OpenedInputs {
        readers: Vec::with_capacity(input_paths.len()),
        positions: Vec::with_capacity(input_paths.len()),
        first_failure: None,
        left_out: 0,
    };
    for (i, p) in input_paths.iter().enumerate() {
        match open_reader(p, cfg) {
            Ok(r) => {
                opened.readers.push(r);
                opened.positions.push(i);
            }
            Err(e) if merge_requested && cfg.allow_partial => {
                log_warn!(
                    "merge: input {} could not be opened; truncating it from the \
                     merge (--allow-partial): {}",
                    crate::text::show(&p),
                    e.message
                );
                opened.left_out += 1;
                opened.first_failure.get_or_insert((i, e));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(opened)
}

/// Why `execute_decode_or_merge` ended before the writer ran.
enum EarlyExit {
    /// The exit code, the error already reported.
    Code(u8),
    /// An input that could not be opened, to be reported by the caller.
    Cli(CliError),
}

/// Run the decode (single input) or k-way merge (two or more) and return the
/// writer result. `Err(code)` is an early exit: an incompatible-merge or
/// prime-time failure (L2-MRG-003) whose exit code is chosen here.
fn execute_decode_or_merge(
    opened: &mut OpenedInputs,
    cfg: &DecoderConfig,
    output: Option<&Path>,
    write_opts: WriteOptions,
    merge_requested: bool,
) -> Result<crate::error::MieResult<crate::writer::WriteOutcome>, EarlyExit> {
    // L2-WRT-027: an unset count takes the host-derived default.
    let threads = cfg.threads.unwrap_or_else(crate::writer::default_threads);
    let readers = &opened.readers;
    // L2-WRT-030: the recording's time, noted before any filter can drop a record, so a
    // typed TIME_STAMP's kind and anchor come from the record that started it and a
    // Standard counter's wraps are counted over every record; `pass` carries the wraps to
    // the records the filters keep, ahead of the reorder stage.
    //
    // Only Parquet and a calendar CSV (`iso` / `dom`) read it. Any other CSV is
    // decoded without the two stages: from 5.13.0 they cost the calling thread -- the
    // one a decode waits on -- 50 million instructions on the 460,575-record golden
    // recording (1,370 M against 1,321 M, `perf stat`; a two-file merge 2,584 M against
    // 2,499 M), most of it in carrying each record through two more stages. A check
    // inside the stages that skipped the work saved only 6 M. Measure before putting
    // them back on that path. The timed chains are kept as they were: moving them
    // into a shared function cost an `iso` decode 1.6-2.3% more instructions.
    let timed = cfg.output_format == "parquet" || write_opts.time_render.format.needs_calendar();
    let start = crate::timebase::RecordingTime::default();
    let note_start = |m: &crate::error::MieResult<crate::models::MieMessage>| {
        if let Ok(m) = m {
            start.note(m);
        }
    };
    let pass = |m: &crate::error::MieResult<crate::models::MieMessage>| {
        if let Ok(m) = m {
            start.pass(m);
        }
    };
    if !merge_requested && !timed {
        // L2-WRT-021: canonical row order is the LAST stage before the writer, so
        // the guarantee holds over exactly the rows that reach the CSV.
        let messages = readers[0]
            .iter()
            .filter_messages(cfg.filters.clone())
            .order_rows(cfg.max_sort_group);
        return Ok(write_messages(
            messages, output, cfg, write_opts, threads, None,
        ));
    }
    if !merge_requested {
        // L2-WRT-021, as above.
        let messages = readers[0]
            .iter()
            .inspect(note_start)
            .filter_messages(cfg.filters.clone())
            .inspect(pass)
            .order_rows(cfg.max_sort_group);
        return Ok(write_messages(
            messages,
            output,
            cfg,
            write_opts,
            threads,
            Some(&start),
        ));
    }

    match crate::merge::MergedRecordIter::new(
        readers,
        cfg.standard_tick_rate_hz,
        cfg.allow_partial,
        cfg.strict,
    ) {
        Ok(merged) => {
            // Inputs dropped at open time are counted into the merge, which ends
            // its stream with one terminal naming every input left out or
            // truncated, so the writer commits a `.partial` (L2-MRG-004).
            let merged = merged
                .collapse(cfg.collapse_duplicates, cfg.collapse_window_us)
                .max_collapse_survivors(cfg.max_collapse_survivors)
                .delta_scope(cfg.delta_scope)
                .inputs_left_out_at_open(opened.left_out);
            // Clone the suppressed-duplicate counter before the writer consumes
            // the iterator, then report it after (L2-MRG-007).
            let collapsed = merged.collapsed_handle();
            // L2-WRT-021: order_rows sits after the merge and the filters. The
            // merge's terminal error flushes the reorder stage's buffered run
            // before it propagates, so no row is held behind it.
            let result = if timed {
                write_messages(
                    merged
                        .inspect(note_start)
                        .filter_messages(cfg.filters.clone())
                        .inspect(pass)
                        .order_rows(cfg.max_sort_group),
                    output,
                    cfg,
                    write_opts,
                    threads,
                    Some(&start),
                )
            } else {
                write_messages(
                    merged
                        .filter_messages(cfg.filters.clone())
                        .order_rows(cfg.max_sort_group),
                    output,
                    cfg,
                    write_opts,
                    threads,
                    None,
                )
            };
            let n = collapsed.load(std::sync::atomic::Ordering::Relaxed);
            if n > 0 {
                log_info!("merge: collapsed {n} duplicate message(s) across recorders");
            }
            Ok(result)
        }
        // Incompatible inputs (L2-MRG-003) and prime-time file failures surface
        // here, before any output — route through the same exit classifier.
        //
        // Under --allow-partial a prime-time failure reaches here only when
        // every opened input failed (L2-MRG-004). If an input that failed to
        // OPEN came earlier in the input list, every input has failed and that
        // one is the first: report it, exactly as without the flag.
        Err(e) => {
            let open_failure_first = cfg.allow_partial
                && !matches!(e, crate::error::MieError::IncompatibleMergeInputs { .. })
                && opened
                    .first_failure
                    .as_ref()
                    .is_some_and(|(at, _)| opened.positions.first().is_some_and(|p| at < p));
            if open_failure_first && let Some((_, open_err)) = opened.first_failure.take() {
                return Err(EarlyExit::Cli(open_err));
            }
            Err(EarlyExit::Code(classify_decode_exit(Err(e), 0, false)))
        }
    }
}

fn run_decode(globals: GlobalArgs, mut args: DecodeArgs) -> Result<u8, CliError> {
    let cfg = resolve_config(&globals)?;

    // Resolve the input set before `build_config_overrides` moves the filter
    // fields out of `args` (so we can still read inputs/manifest/glob).
    let input_paths = resolve_inputs(&args)?;

    let overrides = build_config_overrides(
        &mut args,
        globals.log_level.clone(),
        globals.irig_day_advisory,
    );
    let cfg = cfg.with_overrides(overrides);

    // No post-load `output_format` check: both ways of setting it are now
    // rejected before this point -- the CLI value at parse time (exit `4`,
    // `parse_output_format_arg`) and the config-file value at load time
    // (exit `5`, L2-CFG-010). A third check here would be unreachable.

    // Open a reader per resolved input file (L2-MRG-001). `input_paths` was
    // resolved above, before `with_overrides` consumed the filter fields.
    // Under --allow-partial a *merge* tolerates a per-file OPEN failure (an
    // empty / unreadable / missing input): it drops that input with a WARN and
    // commits the batch as `.partial` (L2-MRG-004), mirroring how a priming-time
    // or mid-file failure is handled. A single-input decode is unaffected.
    let merge_requested = input_paths.len() > 1;
    // L2-WRT-028: one fixed value on every row of a merge would hide which
    // recorder each row came from, which is what MUX tells a merge apart by.
    if merge_requested && cfg.mux_enabled && cfg.mux_value.is_some() {
        let source = if args.mux_value.is_some() {
            "--mux-value".to_string()
        } else {
            "[mux] value in the config file".to_string()
        };
        return Err(CliError::usage(format!(
            "{source} gives every row the same MUX, which a merge of {} inputs \
             cannot use: MUX is how its rows tell their recorders apart. Decode \
             the inputs one at a time, or take MUX from the file names \
             (no fixed value) or leave it empty (--no-mux)",
            input_paths.len()
        )));
    }
    // L2-WRT-030: an anchor names when ONE recording started. A merge's inputs are all
    // calendar-locked IRIG (L2-MRG-003), whose clocks are already real time.
    if merge_requested && let Some(anchor) = &cfg.time_anchor {
        return Err(CliError::usage(format!(
            "a time anchor ({}) names when one recording started, and a merge of {} \
             inputs is calendar-locked IRIG, whose own clock is real time. Remove the \
             anchor, or decode the recording it belongs to on its own",
            quote(anchor.as_str()),
            input_paths.len()
        )));
    }
    // L2-WRT-029: Parquet is a file format, written whole and committed like the CSV; it is
    // never written to standard output. Asked here, once the config file's `output.format`
    // has been merged with `--format`, and before any input is opened.
    if cfg.output_format == "parquet" && args.output.is_none() {
        return Err(CliError::usage(
            "Parquet output is written to a file, not to standard output: give -o PATH",
        ));
    }
    let mut opened = if args.stdin {
        OpenedInputs {
            readers: vec![open_stdin_reader(&cfg)?],
            positions: vec![0],
            first_failure: None,
            left_out: 0,
        }
    } else {
        open_all_readers(&input_paths, &cfg, merge_requested)?
    };
    // L2-MRG-004: when NO input could be opened there is nothing to keep, so
    // --allow-partial does not apply -- report the first input's own error.
    if opened.readers.is_empty()
        && let Some((_, e)) = opened.first_failure.take()
    {
        return Err(e);
    }
    for r in &opened.readers {
        if r.is_stream() {
            log_info!("opened {} (standard input)", crate::text::show(&r.path()));
        } else {
            log_info!(
                "opened {} ({} bytes)",
                crate::text::show(&r.path()),
                r.file_size()
            );
        }
    }

    // WriteOptions: file-output safety checks (collision per L2-WRT-014,
    // no-clobber per L2-WRT-017) and L1-EXIT-004 allow_partial. For a single
    // input the writer performs its own input/output collision check; for a
    // merge we check the output against *every* input here and disable the
    // writer's single-path check.
    if merge_requested && let Some(out) = args.output.as_deref() {
        check_output_collision(
            out,
            &input_paths,
            cfg.error_mode == ErrorMode::Separate,
            cfg.allow_partial,
        )?;
    }
    // L2-WRT-026 clause 1: a calendar rendering needs a year, and whether one
    // was supplied is a question about the *resolved* pair -- either source may
    // have provided it -- so it is asked here, after the merge, and before the
    // output is opened.
    let time_render = resolve_time_render(&cfg)?;

    let write_opts = WriteOptions {
        // A stream has no path for an output to collide with (L2-WRT-014).
        input_path: if merge_requested || args.stdin {
            None
        } else {
            input_paths.first().cloned()
        },
        no_clobber: cfg.no_clobber,
        allow_partial: cfg.allow_partial,
        time_render,
        time_anchor: cfg.time_anchor.clone(),
        standard_tick_rate_hz: cfg.standard_tick_rate_hz,
    };

    // One input → the single-file path; two or more → the time-sorted k-way
    // merge. DELTA is per-file on both paths unless `--delta-scope global` is
    // given (L2-MRG-005). Both feed the same writer. An incompatible-merge /
    // prime-time failure returns its exit code directly.
    let write_result = match execute_decode_or_merge(
        &mut opened,
        &cfg,
        args.output.as_deref(),
        write_opts,
        merge_requested,
    ) {
        Ok(r) => r,
        Err(EarlyExit::Code(code)) => return Ok(code),
        Err(EarlyExit::Cli(e)) => return Err(e),
    };
    let readers = &opened.readers;

    // Cumulative sync-loss count across all inputs drives the L1-EXIT-005
    // exit-class summary. Safe to query after the iterator(s) are consumed.
    let sync_losses: u64 = readers.iter().map(MieFileReader::sync_losses).sum();

    // L1-EXIT-010: report the empty-recording class only when *every* opened
    // input was a valid empty recording (so a merge that also drew rows from a
    // non-empty input stays `complete`). A single-file empty decode is the
    // common case; the writer has already produced a header-only CSV.
    let empty_recording = !readers.is_empty() && readers.iter().all(MieFileReader::empty_recording);

    Ok(classify_decode_exit(
        write_result,
        sync_losses,
        empty_recording,
    ))
}

/// Resolve the `decode` input set from exactly one method (positionals,
/// `--manifest`, or `--glob`; mutual exclusivity already enforced at parse
/// time), enforcing the `MAX_MERGE_FILES` cap (L2-MRG-001).
fn resolve_inputs(args: &DecodeArgs) -> Result<Vec<PathBuf>, CliError> {
    let paths = if let Some(manifest) = &args.manifest {
        crate::merge::read_manifest(manifest).map_err(|e| {
            CliError::runtime(format!(
                "failed to read manifest {}: {e}",
                crate::text::show(&manifest)
            ))
        })?
    } else if let Some(pattern) = &args.glob {
        crate::merge::expand_glob(pattern).map_err(|e| {
            // A wildcard in the directory part is a malformed pattern, refused
            // before any I/O: the command line is wrong, so exit 4, not 1.
            // The pattern is a path, repeated as typed (L2-CLI-022): `{:?}`
            // doubled every backslash of a Windows path.
            if e.kind() == std::io::ErrorKind::InvalidInput {
                CliError::usage(format!("--glob \"{pattern}\": {e}"))
            } else {
                CliError::runtime(format!("failed to expand --glob \"{pattern}\": {e}"))
            }
        })?
    } else {
        args.inputs.clone()
    };

    // L2-CLI-023: a stream is read once, in order, so it cannot be one of a
    // merge's inputs -- which also covers `-` given twice.
    if args.stdin && paths.len() > 1 {
        return Err(CliError::usage(
            "standard input (-) must be the only input; a merge reads files".to_string(),
        ));
    }

    if paths.is_empty() {
        return Err(CliError::usage(match (&args.manifest, &args.glob) {
            (Some(m), _) => format!("manifest {} contains no input paths", crate::text::show(&m)),
            (_, Some(g)) => format!("--glob \"{g}\" matched no files"),
            _ => "decode requires at least one input file".to_string(),
        }));
    }
    if paths.len() > crate::merge::MAX_MERGE_FILES {
        return Err(CliError::usage(format!(
            "too many input files: {} (maximum is {}); split the set into smaller batches",
            paths.len(),
            crate::merge::MAX_MERGE_FILES
        )));
    }
    Ok(paths)
}

/// Reject a merge that could commit over one of its inputs (L2-WRT-014
/// extended across the input set). Best-effort canonicalization; falls back to
/// a literal path comparison when a path cannot be canonicalized (e.g. the
/// output does not exist yet).
///
/// Checks **every** path the run could commit, not just the destination the
/// operator named: `crate::writer::commit_targets` enumerates the derived
/// errors file and the `.partial` variants alongside it. The writer runs the
/// same enumeration for a single-input decode, where it knows the one input;
/// on the merge path it is given `input_path: None` and this is the only guard
/// that sees the input set at all.
fn check_output_collision(
    output: &Path,
    inputs: &[PathBuf],
    split_errors: bool,
    allow_partial: bool,
) -> Result<(), CliError> {
    for target in crate::writer::commit_targets(output, split_errors, allow_partial) {
        let target_canon = std::fs::canonicalize(&target).ok();
        for inp in inputs {
            let collides = match (&target_canon, std::fs::canonicalize(inp).ok()) {
                (Some(o), Some(i)) => *o == i,
                _ => target == *inp,
            };
            if collides {
                // Naming which target collided matters: told only that the
                // output collides, an operator looks at `-o` and sees a name
                // that is plainly different from every input.
                let role = if target == output {
                    "output path"
                } else {
                    "derived output path"
                };
                return Err(CliError::runtime(format!(
                    "{role} {} resolves to merge input {}; choose a different output path",
                    crate::text::show(&target),
                    crate::text::show(&inp)
                )));
            }
        }
    }
    Ok(())
}

/// Route a message stream to the CSV or Parquet writer per the configured
/// format and error mode. Generic over the iterator so both the single-file
/// reader and the merge iterator are monomorphized (no dynamic dispatch on the
/// hot path).
fn write_messages<I>(
    messages: I,
    output: Option<&Path>,
    cfg: &DecoderConfig,
    write_opts: WriteOptions,
    threads: usize,
    start: Option<&crate::timebase::RecordingTime>,
) -> crate::error::MieResult<crate::writer::WriteOutcome>
where
    I: Iterator<Item = crate::error::MieResult<crate::models::MieMessage>>,
{
    let error_mode = cfg.error_mode;
    // L2-WRT-029: Parquet. Its rows are gathered on this thread; `--threads`
    // above 0 encodes each file's row groups on a thread of its own. `decode`
    // refused a Parquet run without `-o` before opening any input.
    #[cfg(feature = "parquet")]
    if cfg.output_format == "parquet"
        && let Some(out) = output
    {
        let parquet = crate::writer::ParquetSettings {
            compression: cfg.parquet_compression,
            row_group_rows: cfg.parquet_row_group_rows,
            profile: cfg.parquet_profile,
            column_workers: cfg
                .parquet_column_workers
                .unwrap_or_else(crate::writer::default_parquet_column_workers),
            time: crate::timebase::TimeSettings {
                year: cfg.year,
                utc_offset_minutes: cfg.utc_offset_minutes,
                anchor: cfg.time_anchor.clone(),
                standard_tick_rate_hz: cfg.standard_tick_rate_hz,
            },
        };
        return if error_mode == ErrorMode::Separate {
            crate::writer::write_parquet_split_threaded(
                messages, out, write_opts, &parquet, threads, start,
            )
            .inspect(|outcome| {
                log_info!(
                    "wrote {} messages + {} errors to {}",
                    outcome.normal_count,
                    outcome.error_count,
                    crate::text::show(&out)
                );
            })
        } else {
            crate::writer::write_parquet_threaded(
                messages, out, write_opts, &parquet, threads, start,
            )
        };
    }
    // Separate mode requires a file path; stdout in that case forces inline
    // behavior with a WARN (you cannot split stdout) per L3-RS-009.
    if error_mode == ErrorMode::Separate {
        match output {
            None => {
                crate::log_warn!("stdout output forces inline error mode");
                // The whole options struct is forwarded, not a fresh default.
                // Only the rendering actually applies to a stream -- `write_csv`
                // ignores the path-safety fields on its stdout branch -- but
                // rebuilding a default here silently dropped `time_render`, and
                // would silently drop the next option added too.
                write_csv_threaded(messages, None, write_opts, threads, start)
            }
            Some(out) => write_csv_split_threaded(messages, out, write_opts, threads, start)
                .inspect(|outcome| {
                    log_info!(
                        "wrote {} messages + {} errors to {}",
                        outcome.normal_count,
                        outcome.error_count,
                        crate::text::show(&out)
                    );
                }),
        }
    } else {
        write_csv_threaded(messages, output, write_opts, threads, start)
    }
}

/// Map a writer-side result + the reader's sync-loss count to an
/// exit status per L1-EXIT-002 through L1-EXIT-005 and L2-CLI-011. Emits the
/// one-line exit-class summary required by L1-EXIT-005 in every branch.
fn classify_decode_exit(
    r: crate::error::MieResult<crate::writer::WriteOutcome>,
    sync_losses: u64,
    empty_recording: bool,
) -> u8 {
    match r {
        Ok(outcome) => {
            // L1-EXIT-010: a valid but empty recording (opened on the
            // end-of-records terminator) is a successful decode that produces a
            // header-only CSV. Distinguish it from an ordinary complete decode
            // so operators can tell "captured nothing" apart from "captured and
            // wrote rows" by the exit-class line alone.
            let empty = empty_recording
                && outcome.partial.is_none()
                && outcome.normal_count == 0
                && outcome.error_count == 0;
            let class = if outcome.partial.is_some() {
                "partial-unrecoverable"
            } else if empty {
                "empty-recording"
            } else if sync_losses > 0 {
                "partial-recovered"
            } else {
                "complete"
            };
            log_info!("decode exit class: {class} (sync_losses={sync_losses})");
            exit_code::SUCCESS
        }
        Err(e) if e.is_broken_pipe() => {
            log_info!("decode exit class: complete (broken-pipe on stdout)");
            exit_code::SUCCESS
        }
        Err(e @ MieError::NoValidRecords { .. }) => {
            log_error!("{e}");
            eprint_line!("Error: {e}");
            log_info!("decode exit class: no-records");
            exit_code::NO_RECORDS
        }
        Err(e @ MieError::HomogeneousPayload { .. }) => {
            // L2-SYN-018 + L1-EXIT-002: semantically a "wrong file
            // type" rejection (the input is a single-byte pad rather
            // than an MIE recording), same exit-code class as
            // NoValidRecords.
            log_error!("{e}");
            eprint_line!("Error: {e}");
            log_info!("decode exit class: no-records");
            exit_code::NO_RECORDS
        }
        Err(e @ MieError::TimestampFormatMismatch { .. }) => {
            // L2-DEC-016 + L1-EXIT-002: ambiguous timestamp format is
            // semantically another "wrong file type" rejection — the
            // probe could not confidently distinguish IRIG from
            // Standard, so we treat the file the same way we'd treat
            // an unrecognized stream. Same exit class (2) as
            // NoValidRecords / HomogeneousPayload.
            log_error!("{e}");
            eprint_line!("Error: {e}");
            log_info!("decode exit class: no-records (timestamp-format-mismatch)");
            exit_code::NO_RECORDS
        }
        Err(e @ (MieError::CalendarUnavailable { .. } | MieError::TimeStampUnavailable { .. })) => {
            // L2-WRT-026 + L1-EXIT-002: the operator asked for a rendering the
            // recording cannot supply. Same class as TimestampFormatMismatch
            // and for the same reason -- the flag and the file disagree, and
            // the file wins. Day 366 against a common year lands here too: it
            // says the configured year is wrong, which makes every date in the
            // run suspect, not just the one record.
            log_error!("{e}");
            eprint_line!("Error: {e}");
            log_info!("decode exit class: no-records (calendar-unavailable)");
            // L2-WRT-030 puts a Parquet TIME_STAMP the settings cannot type in this
            // class for the same reason.
            exit_code::NO_RECORDS
        }
        Err(e @ MieError::UnrecoverableSyncLoss { .. }) => {
            log_error!("{e}");
            eprint_line!("Error: {e}");
            log_info!(
                "decode exit class: partial-unrecoverable (sync_losses={sync_losses}); \
                 pass --allow-partial with an output file (-o) to preserve the rows decoded so far"
            );
            exit_code::SYNC_LOSS
        }
        Err(e @ MieError::MergeInputsDropped { .. }) => {
            // L2-MRG-004: a merge under --allow-partial left inputs out. With a
            // file destination the writer commits a `.partial` and this arm is
            // never reached; it is reached on stdout, which cannot hold one --
            // the same exit class a sync loss gets there.
            log_error!("{e}");
            eprint_line!("Error: {e}");
            log_info!(
                "decode exit class: partial-unrecoverable (merge inputs left out); \
                 write to a file with -o to keep the rows as a .partial"
            );
            exit_code::SYNC_LOSS
        }
        Err(e @ MieError::IncompatibleMergeInputs { .. }) => {
            // L1-EXIT-009 / L2-MRG-003: inputs cannot be ordered on a common
            // absolute timeline. Rejected before any output was written.
            log_error!("{e}");
            eprint_line!("Error: {e}");
            log_info!("decode exit class: merge-incompatible");
            exit_code::MERGE_INCOMPATIBLE
        }
        Err(e @ MieError::NonMonotonicInput { .. }) => {
            // L2-MRG-006: a strict-mode merge hit an input whose records are
            // not in chronological capture order. Same record-error class as
            // other strict-mode record failures (exit 1).
            log_error!("{e}");
            eprint_line!("Error: {e}");
            log_info!("decode exit class: non-monotonic-input (strict)");
            exit_code::RUNTIME
        }
        Err(e) => {
            log_error!("{e}");
            eprint_line!("Error: {e}");
            exit_code::RUNTIME
        }
    }
}

fn run_count(globals: GlobalArgs, input: InputArg) -> Result<(), CliError> {
    let cfg = resolve_config(&globals)?;
    let reader = match &input {
        InputArg::Path(path) => open_reader(path, &cfg)?,
        InputArg::Stdin => open_stdin_reader(&cfg)?,
    };

    // Apply config's filters to the count, matching decode's behavior.
    // A user who wants raw counts can omit [filter] from their config.
    let filter_cfg = cfg.filters.clone();
    let mut count: u64 = 0;
    for item in reader.iter().filter_messages(filter_cfg) {
        match item {
            Ok(_) => count += 1,
            // Align with `decode`: a wrong-file rejection maps to exit 2, not 1
            // (L2-CLI-011). An empty recording surfaces no error at all — the
            // iterator simply yields zero records — so `count` prints 0 and
            // exits 0 (L1-EXIT-010).
            Err(e) => return Err(CliError::from_decode_error(e)),
        }
    }
    // L3-RS-008: integer count to stdout (the machine-readable data),
    // human-friendly status with path context to stderr (always emitted,
    // not gated by --log-level so an interactive operator sees it
    // without having to opt into INFO logging).
    finish_stdout(write_stdout(&format!("{count}\n")), "count")?;
    if reader.empty_recording() {
        eprint_line!(
            "no records in {} (empty recording -- opens on the end-of-records terminator)",
            crate::text::show(&reader.path())
        );
    } else {
        eprint_line!(
            "counted {count} messages in {}",
            crate::text::show(&reader.path())
        );
    }
    Ok(())
}

fn run_dump(globals: GlobalArgs, args: DumpArgs) -> Result<(), CliError> {
    // dump only consumes log_level from config; input_time_format / strict /
    // filters don't apply to a hex view. We still call resolve_config
    // so a malformed config errors out consistently with the other
    // subcommands.
    let _cfg = resolve_config(&globals)?;

    let result = if args.raw {
        hex_dump_raw_to_stdout(&args.input, args.offset, args.length)
    } else {
        hex_dump_records_to_stdout(&args.input, args.records, args.offset)
    };
    finish_dump(result)
}

/// `sql` (L2-CLI-026): the `CREATE TABLE` for the Parquet files `decode` writes, to standard
/// output or atomically to `-o`. A build without Parquet support refuses it as a usage error.
fn run_sql(globals: GlobalArgs, args: SqlArgs) -> Result<(), CliError> {
    let cfg = resolve_config(&globals)?;
    #[cfg(not(feature = "parquet"))]
    {
        let _ = (cfg, args);
        Err(CliError::usage(
            "sql describes Parquet files, and this build has no Parquet support",
        ))
    }
    #[cfg(feature = "parquet")]
    {
        use crate::sql::{
            DEFAULT_CATALOG, DEFAULT_SCHEMA, DEFAULT_TABLE, SqlRequest, TimeStampColumn,
        };
        let names = || TimeStampColumn::ALL.map(TimeStampColumn::as_str).join(", ");
        let time_stamp = match args.time_stamp.as_deref() {
            None => {
                return Err(CliError::usage(format!(
                    "sql requires --time-stamp: {}",
                    names()
                )));
            }
            Some(s) => TimeStampColumn::from_name(s).ok_or_else(|| {
                CliError::usage(format!(
                    "invalid --time-stamp: {}; valid: {}",
                    quote(s),
                    names()
                ))
            })?,
        };
        let profile = args.profile.unwrap_or(cfg.parquet_profile);
        if args.catalog.is_some() && profile != crate::writer::ParquetProfile::Iceberg {
            return Err(CliError::usage(
                "--catalog names a Trino catalog, which only --profile iceberg has",
            ));
        }
        let req = SqlRequest {
            profile,
            time_stamp,
            table: args.table.unwrap_or_else(|| DEFAULT_TABLE.into()),
            schema: args.schema.unwrap_or_else(|| DEFAULT_SCHEMA.into()),
            catalog: args.catalog.unwrap_or_else(|| DEFAULT_CATALOG.into()),
            location: args.location,
        };
        let text = crate::sql::create_table(&req).map_err(CliError::usage)?;
        match args.output {
            None => finish_stdout(write_stdout(&text), "sql"),
            Some(path) => {
                write_sql_file(&path, &text, args.no_clobber).map_err(CliError::from_decode_error)
            }
        }
    }
}

/// Write `text` to `path` the way `decode` writes its output: a temp file beside it, renamed
/// into place, never replacing an existing file under `no_clobber` (L2-WRT-017, L2-WRT-023).
#[cfg(feature = "parquet")]
fn write_sql_file(
    path: &std::path::Path,
    text: &str,
    no_clobber: bool,
) -> crate::error::MieResult<()> {
    use std::io::Write as _;
    if no_clobber && path.exists() {
        return Err(MieError::ClobberRefused {
            path: path.to_path_buf(),
        });
    }
    let mut file = crate::writer::AtomicCsvFile::create(path.to_path_buf())?.no_clobber(no_clobber);
    file.write_all(text.as_bytes())
        .map_err(|source| MieError::WriterError {
            destination: path.display().to_string(),
            source,
        })?;
    file.commit()
}

/// Map a dump result to the CLI contract; see [`finish_stdout`].
fn finish_dump(result: crate::error::MieResult<()>) -> Result<(), CliError> {
    finish_stdout(result, "dump")
}

/// Map a write to standard output to the CLI contract. A broken pipe (e.g.
/// `dump | head`, `count | true`) is a clean termination and exits `0` per
/// L2-WRT-018; any other writer error (disk full, permission denied) surfaces
/// as a runtime error.
fn finish_stdout(result: crate::error::MieResult<()>, what: &str) -> Result<(), CliError> {
    match result {
        Ok(()) => Ok(()),
        Err(e) if e.is_broken_pipe() => {
            log_info!("{what}: broken-pipe on stdout, exiting 0");
            Ok(())
        }
        Err(e) => Err(CliError::runtime(format_mie_error(e))),
    }
}

/// Write `text` to standard output and flush it. Unlike `print!`, which
/// panics when the write fails, a closed pipe or a full disk comes back as a
/// [`MieError::WriterError`] for [`finish_stdout`] to classify (L2-WRT-018).
fn write_stdout(text: &str) -> crate::error::MieResult<()> {
    use std::io::Write as _;
    let mut out = std::io::stdout().lock();
    out.write_all(text.as_bytes())
        .and_then(|()| out.flush())
        .map_err(|source| MieError::WriterError {
            destination: "stdout".to_string(),
            source,
        })
}

/// Print help or the version, and return the exit code: `0`, also when
/// standard output is a closed pipe (L2-WRT-018); `1`, with the error on
/// stderr, when the write fails otherwise.
fn print_info(text: &str) -> u8 {
    match finish_stdout(write_stdout(text), "help") {
        Ok(()) => exit_code::SUCCESS,
        Err(e) => {
            log_error!("{}", e.message);
            eprint_line!("Error: {}", e.message);
            e.code
        }
    }
}

fn format_mie_error(e: MieError) -> String {
    e.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Requirements: L2-WRT-028
    #[test]
    fn mux_value_is_refused_empty_or_with_no_mux() {
        let parsed = parse_decode(&mut args(&["rec.mie", "--mux-value", "R9"])).unwrap();
        assert_eq!(parsed.mux_value.as_deref(), Some("R9"));
        for bad in [
            &["rec.mie", "--mux-value="][..],
            &["rec.mie", "--mux-value", "R9", "--no-mux"][..],
            &["rec.mie", "--no-mux", "--mux-value=R9"][..],
        ] {
            assert!(parse_decode(&mut args(bad)).is_err(), "{bad:?}");
        }
    }

    /// One whitespace rule on every numeric flag (once shared with the C++ CLI):
    /// surrounding ASCII whitespace is trimmed (`str::trim_ascii`); whitespace
    /// inside the number, or a non-ASCII space around it, is refused. `--year`
    /// used to trim nothing, while every other numeric flag trimmed all Unicode
    /// whitespace -- and C++ trimmed only leading blanks.
    /// Requirements: L2-CLI-020
    #[test]
    fn numeric_flags_trim_surrounding_ascii_whitespace() {
        for padded in [" 2026", "2026 ", "\t2026\t", "\r\n2026"] {
            assert_eq!(parse_year_arg(padded), Ok(2026), "{padded:?}");
            assert_eq!(parse_mux_field(padded), Ok(2026), "{padded:?}");
            assert_eq!(parse_int_value(padded, "--offset"), Ok(2026), "{padded:?}");
        }
        // The non-ASCII spaces are built at run time: a source literal holding
        // one would trip the shipped-literal ASCII gate (L2-CLI-014).
        let nbsp = char::from_u32(0xA0).unwrap();
        let ideographic = char::from_u32(0x3000).unwrap();
        for bad in [
            "20 26".to_string(),
            format!("{nbsp}2026"),
            format!("2026{ideographic}"),
        ] {
            assert!(parse_year_arg(&bad).is_err(), "{bad:?}");
            assert!(parse_mux_field(&bad).is_err(), "{bad:?}");
            assert!(parse_int_value(&bad, "--offset").is_err(), "{bad:?}");
        }
        assert_eq!(split_csv(" 3 ,\t15\t"), vec!["3", "15"]);
    }

    /// An argument that is not valid Unicode, built per platform: a lone 0xFF
    /// byte on POSIX, an unpaired surrogate on Windows.
    fn not_unicode(prefix: &str) -> OsString {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let mut bytes = prefix.as_bytes().to_vec();
            bytes.push(0xFF);
            OsString::from_vec(bytes)
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let mut wide: Vec<u16> = prefix.encode_utf16().collect();
            wide.push(0xD800);
            OsString::from_wide(&wide)
        }
    }

    /// Each argument that is not UTF-8 is replaced by an ASCII stand-in that
    /// maps back to the original; `--flag=<value>` keeps its flag and stands in
    /// for the value alone; and a stand-in never collides with a real argument.
    /// Requirements: L2-CLI-014, L2-CLI-021
    #[test]
    fn stand_ins_are_ascii_unique_and_reversible() {
        let bad = not_unicode("in");
        let escaped = crate::text::escape_os(&bad);
        assert!(escaped.is_ascii(), "{escaped}");
        assert!(escaped.starts_with("in\\"), "{escaped}");

        let mut joined = OsString::from("--output=");
        joined.push(&bad);
        // A real argument that happens to spell the stand-in's text.
        let (args, table) = stand_in_args(vec![
            OsString::from("aero1553"),
            bad.clone(),
            joined,
            OsString::from(escaped.clone()),
            OsString::from("--year=2026"),
        ]);
        assert_eq!(args[0], "aero1553");
        assert_eq!(args[3], escaped, "the real argument is untouched");
        assert_ne!(args[1], escaped, "the stand-in steps around it");
        assert_eq!(table.get(&args[1]), Some(&bad));
        let value = args[2]
            .strip_prefix("--output=")
            .expect("the flag survives");
        assert_eq!(table.get(value), Some(&bad));
        assert_eq!(args[4], "--year=2026");
        assert!(args.iter().all(|a| a.is_ascii()));

        // A non-UTF-8 flag NAME is not split: the whole token stands in.
        let mut bad_name = not_unicode("--out");
        bad_name.push("=x");
        let (args, table) = stand_in_args(vec![OsString::from("p"), bad_name.clone()]);
        assert_eq!(table.get(&args[1]), Some(&bad_name));
    }

    /// The hexadecimal form taken by the dump offsets and the RT/subaddress
    /// filters: `0x` / `0X` and hex digits, nothing else. `from_str_radix`
    /// also accepts a sign after the prefix, so `0x+1` parsed as 1.
    /// Requirements: L2-CLI-020
    #[test]
    fn hex_flag_values_take_digits_only_after_the_prefix() {
        assert_eq!(parse_int_value("0x10", "--offset"), Ok(16));
        assert_eq!(parse_int_value("0XfF", "--offset"), Ok(255));
        assert_eq!(parse_rt_sa_value("0x1F", "--include-rts"), Ok(31));
        for bad in ["0x", "0x+1", "0x-1", "-0x1", "0xg", "0x10000000000000000"] {
            assert!(parse_int_value(bad, "--offset").is_err(), "{bad:?}");
        }
        assert!(parse_rt_sa_value("0x20", "--include-rts").is_err());
    }

    fn args(values: &[&str]) -> ArgIter<'static> {
        let v: Vec<String> = values.iter().map(|s| (*s).to_string()).collect();
        // skip(0) is required to match the ArgIter alias's
        // Skip<IntoIter<...>> shape; clippy can't see past the alias.
        #[allow(clippy::iter_skip_zero)]
        v.into_iter().skip(0).peekable()
    }

    /// `--help` must propagate as `ParseError::HelpRequested`, never as
    /// `process::exit`. The whole point of the refactor.
    /// Requirements: L2-CLI-001
    #[test]
    fn parse_decode_help_returns_help_requested() {
        let mut it = args(&["--help"]);
        match parse_decode(&mut it) {
            Err(ParseError::HelpRequested) => {}
            other => panic!("expected HelpRequested, got {other:?}"),
        }
    }

    /// `--parquet-compression` takes the four names exactly; `--parquet-row-group-rows` any
    /// whole number from 1 up, with no upper limit.
    /// Requirements: L2-WRT-029, L2-CLI-011
    #[test]
    fn parquet_flags_parse_their_values() {
        use crate::writer::ParquetCompression;
        for c in ParquetCompression::ALL {
            assert_eq!(parse_parquet_compression(c.as_str()).unwrap(), c);
        }
        for bad in ["lz4", "Zstd", "", " snappy"] {
            let err = parse_parquet_compression(bad).unwrap_err();
            assert!(
                err.contains("--parquet-compression") && err.contains("snappy, zstd, gzip, none"),
                "got: {err}"
            );
        }
        assert_eq!(parse_parquet_row_group_rows("1").unwrap(), 1);
        assert_eq!(
            parse_parquet_row_group_rows("9223372036854775807").unwrap() as u64,
            i64::MAX.unsigned_abs()
        );
        for bad in ["0", "-5", "1.5", "lots", ""] {
            let err = parse_parquet_row_group_rows(bad).unwrap_err();
            assert!(err.contains("--parquet-row-group-rows"), "got: {err}");
        }
        assert!(
            parse_parquet_row_group_rows("0")
                .unwrap_err()
                .contains("at least 1")
        );
    }

    /// `--parquet-column-workers` takes `[1, 16]`; anything else is a usage error naming
    /// the flag and its range.
    /// Requirements: L2-WRT-029, L1-EXIT-007
    #[test]
    fn parquet_column_workers_flag_is_range_checked() {
        assert_eq!(parse_parquet_column_workers("1").unwrap(), 1);
        assert_eq!(parse_parquet_column_workers("16").unwrap(), 16);
        for bad in ["0", "17", "-1", "1.5", "lots", ""] {
            let err = parse_parquet_column_workers(bad).unwrap_err();
            assert!(err.contains("--parquet-column-workers"), "got: {err}");
        }
        assert!(
            parse_parquet_column_workers("17")
                .unwrap_err()
                .contains("[1, 16]")
        );
    }

    /// L1-EXIT-007: an unsupported `--format` is an invalid FLAG VALUE, so it
    /// is a usage error (exit `4`) settled at parse time.
    ///
    /// It was a runtime error (exit `1`) through v2.14.0 because the check ran
    /// after the config layer merged CLI overrides. That put one mistake on
    /// three different exit codes depending on where it was written: `4` for a
    /// bad `--input-time-format`, `1` for a bad `--format`, `5` for the same value in
    /// a config file. Only the middle one was wrong; the config-file spelling
    /// is still `5` (L2-CFG-010).
    /// Requirements: L2-CLI-011, L2-WRT-029
    #[test]
    fn output_format_arg_rejects_anything_but_csv_and_parquet() {
        assert_eq!(parse_output_format_arg("csv").unwrap(), "csv");
        // L2-WRT-029 clause 10: `parquet` is a format only where it was built.
        let parquet = parse_output_format_arg("parquet");
        if cfg!(feature = "parquet") {
            assert_eq!(parquet.unwrap(), "parquet");
        } else {
            let err = parquet.unwrap_err();
            assert!(err.contains("no Parquet support"), "got: {err}");
        }
        for bad in ["json", "CSV", "Parquet", "", " csv"] {
            let err = parse_output_format_arg(bad).unwrap_err();
            assert!(err.contains("--format"), "got: {err}");
        }
        // Through the parser, both spellings, since the joined form takes a
        // different path. A usage error here is what maps to exit 4.
        for argv in [
            vec!["--format", "json", "rec.mie"],
            vec!["--format=json", "rec.mie"],
        ] {
            let err = parse_decode(&mut args(&argv)).unwrap_err();
            let ParseError::Other(msg) = err else {
                panic!("{argv:?}: expected a usage error");
            };
            assert!(msg.contains("--format"), "{argv:?}: got {msg:?}");
        }
        assert!(parse_decode(&mut args(&["--format", "csv", "rec.mie"])).is_ok());
    }

    /// `--input-time-format` accepts any letter case (auto/irig/standard), matching
    /// the config loader; an unrecognized value is a usage error.
    /// Requirements: L2-CLI-001
    #[test]
    fn input_time_format_arg_is_case_insensitive() {
        assert_eq!(
            parse_input_time_format_arg("IRIG").unwrap(),
            TimestampFormat::Irig
        );
        assert_eq!(
            parse_input_time_format_arg("Irig").unwrap(),
            TimestampFormat::Irig
        );
        assert_eq!(
            parse_input_time_format_arg("AUTO").unwrap(),
            TimestampFormat::Auto
        );
        assert_eq!(
            parse_input_time_format_arg("Standard").unwrap(),
            TimestampFormat::Standard
        );
        assert!(parse_input_time_format_arg("bogus").is_err());
    }

    /// Requirements: L2-CLI-008, L3-RS-008
    #[test]
    fn parse_count_help_returns_help_requested() {
        let mut it = args(&["-h"]);
        match parse_count(&mut it) {
            Err(ParseError::HelpRequested) => {}
            other => panic!("expected HelpRequested, got {other:?}"),
        }
    }

    /// Requirements: L2-CLI-009
    #[test]
    fn parse_dump_help_returns_help_requested() {
        let mut it = args(&["--help"]);
        match parse_dump(&mut it) {
            Err(ParseError::HelpRequested) => {}
            other => panic!("expected HelpRequested, got {other:?}"),
        }
    }

    /// Every numeric `dump` argument accepts decimal and `0x` hex identically,
    /// and rejects a negative value (the parser is unsigned). Mirrors the Python
    /// `_nonneg_int` parity test.
    /// Requirements: L2-CLI-009
    #[test]
    fn parse_dump_numeric_args_accept_hex_and_reject_negative() {
        let d = parse_dump(&mut args(&[
            "f.mie",
            "--offset",
            "0x20",
            "--length",
            "16",
            "--records",
            "0x10",
        ]))
        .unwrap();
        assert_eq!(d.offset, 0x20);
        assert_eq!(d.length, Some(16));
        assert_eq!(d.records, Some(0x10));

        for flag in ["--offset", "--length", "--records"] {
            assert!(
                parse_dump(&mut args(&["f.mie", flag, "-1"])).is_err(),
                "{flag} should reject a negative value"
            );
        }
    }

    /// Parse errors should still surface as `ParseError::Other`, not panics
    /// or exits.
    /// Requirements: L2-CLI-005
    #[test]
    fn parse_decode_unknown_flag_returns_other() {
        let mut it = args(&["--nope"]);
        match parse_decode(&mut it) {
            Err(ParseError::Other(msg)) => assert!(msg.contains("--nope")),
            other => panic!("expected Other, got {other:?}"),
        }
    }

    /// Requirements: L2-CLI-001
    #[test]
    fn parse_decode_missing_input_returns_other() {
        let mut it = args(&[]);
        match parse_decode(&mut it) {
            Err(ParseError::Other(msg)) => assert!(msg.contains("input file")),
            other => panic!("expected Other, got {other:?}"),
        }
    }

    /// Happy path still produces a value.
    /// Requirements: L2-CLI-002
    #[test]
    fn parse_decode_minimal_ok() {
        let mut it = args(&["recording.mie"]);
        let parsed = parse_decode(&mut it).unwrap();
        assert_eq!(parsed.inputs, vec![PathBuf::from("recording.mie")]);
    }

    /// Regression test for the team's exact reproducer:
    /// `decode --include-rts 15 file.mie` previously consumed `file.mie`
    /// as another RT value (greedy multi-value). Now filter flags take
    /// exactly one value, so the positional input binds correctly.
    /// Requirements: L2-CLI-010
    #[test]
    fn filter_flag_does_not_eat_positional_input() {
        let mut it = args(&["--include-rts", "15", "file.mie"]);
        let parsed = parse_decode(&mut it).unwrap();
        assert_eq!(parsed.inputs, vec![PathBuf::from("file.mie")]);
        assert_eq!(parsed.include_rts, vec![15]);
    }

    /// Comma-separated values within a single flag.
    /// Requirements: L2-CLI-010
    #[test]
    fn filter_flag_accepts_comma_separated_values() {
        let mut it = args(&["--include-rts", "15,20,31", "file.mie"]);
        let parsed = parse_decode(&mut it).unwrap();
        assert_eq!(parsed.inputs, vec![PathBuf::from("file.mie")]);
        assert_eq!(parsed.include_rts, vec![15, 20, 31]);
    }

    /// Repeating a filter flag accumulates values.
    /// Requirements: L2-CLI-010
    #[test]
    fn filter_flag_repeats_accumulate() {
        let mut it = args(&["--include-rts", "15", "--include-rts", "31", "file.mie"]);
        let parsed = parse_decode(&mut it).unwrap();
        assert_eq!(parsed.inputs, vec![PathBuf::from("file.mie")]);
        assert_eq!(parsed.include_rts, vec![15, 31]);
    }

    /// RT and subaddress filter values are MIL-STD-1553 wire fields, so the
    /// CLI holds them to [0, 31] like the config loader does. Anything that
    /// fit a `u8` used to pass, and filtered every record out.
    /// Requirements: L2-CLI-010
    #[test]
    fn rt_and_subaddress_filters_reject_values_above_31() {
        for flag in [
            "--include-rts",
            "--exclude-rts",
            "--include-subaddresses",
            "--exclude-subaddresses",
        ] {
            assert!(parse_decode(&mut args(&[flag, "31", "f.mie"])).is_ok());
            assert!(parse_decode(&mut args(&[flag, "0x1F", "f.mie"])).is_ok());
            for bad in ["32", "255", "256", "0x20"] {
                let err = parse_decode(&mut args(&[flag, bad, "f.mie"])).unwrap_err();
                let ParseError::Other(msg) = err else {
                    panic!("{flag} {bad}: expected a usage error");
                };
                assert!(
                    msg.contains(flag) && msg.contains("[0, 31]"),
                    "{flag} {bad}: got {msg:?}"
                );
            }
        }
    }

    /// `--flag=value` syntax with comma-separation.
    /// Help outranks a **deferred** diagnostic.
    ///
    /// An operator whose command line is wrong is the one most likely to be
    /// asking for help. Python and C++ both answered help here; Rust reported
    /// the unknown option and was the odd one out.
    /// Requirements: L2-CLI-017
    #[test]
    fn help_outranks_a_deferred_diagnostic() {
        // Unrecognised option, then a help request.
        assert!(help_pending(&mut args(&["--help"])));
        assert!(help_pending(&mut args(&["rec.mie", "-h"])));

        // Nothing pending is the ordinary case.
        assert!(!help_pending(&mut args(&["rec.mie"])));
        assert!(!help_pending(&mut args(&[])));
    }

    /// A help flag after `--` is a path, not a request (L2-CLI-016), so it
    /// cannot rescue a broken command line either.
    /// Requirements: L2-CLI-016, L2-CLI-017
    #[test]
    fn help_after_the_end_of_options_marker_is_not_pending() {
        assert!(!help_pending(&mut args(&["--", "--help"])));
        assert!(!help_pending(&mut args(&["--", "-h"])));
        // ...but before it, it still counts.
        assert!(help_pending(&mut args(&["-h", "--", "--help"])));
    }

    /// Help does NOT outrank a failed value **consumption**.
    ///
    /// When a flag cannot take a value the rest of the command line is
    /// uninterpretable — nothing downstream can be attributed to the right
    /// flag — so `next_value` drains the iterator and a later `-h` is not
    /// pending. That is `argparse`'s split too: it raises immediately here and
    /// defers everything else.
    /// Requirements: L2-CLI-015, L2-CLI-017
    #[test]
    fn a_failed_value_consumption_is_not_rescued_by_a_later_help() {
        // The option-like guard fires, and the drain leaves nothing pending.
        let mut it = args(&["-h", "--help", "rec.mie"]);
        let err = next_value("--mux-delimiter", &mut it).unwrap_err();
        assert!(err.contains("--mux-delimiter"), "got {err:?}");
        assert!(
            !help_pending(&mut it),
            "a consumption failure must consume the rest of the line"
        );

        // Same when the arguments simply ran out.
        let mut it = args(&[]);
        assert!(next_value("--output", &mut it).is_err());
        assert!(!help_pending(&mut it));

        // And the success path leaves the iterator exactly where it was.
        let mut it = args(&["value", "--help"]);
        assert_eq!(next_value("--mux-delimiter", &mut it).unwrap(), "value");
        assert!(help_pending(&mut it));
    }

    /// POSIX end-of-options. After `--` every token is a path, however it is
    /// spelled — which is the only way to decode a file whose name begins
    /// with a dash.
    /// Requirements: L2-CLI-016
    #[test]
    fn end_of_options_makes_every_later_token_positional() {
        let parsed = parse_decode(&mut args(&["--", "rec.mie", "--no-mux", "-o", "out.csv"]))
            .expect("everything after -- is an input");
        assert_eq!(
            parsed.inputs,
            vec![
                PathBuf::from("rec.mie"),
                PathBuf::from("--no-mux"),
                PathBuf::from("-o"),
                PathBuf::from("out.csv"),
            ]
        );
        // None of them acted as a flag.
        assert!(!parsed.no_mux);
        assert_eq!(parsed.output, None);
    }

    /// Only the FIRST `--` is a separator; a later one is an ordinary
    /// positional, which is how a file actually named `--` is named.
    /// Requirements: L2-CLI-016
    #[test]
    fn only_the_first_end_of_options_marker_is_consumed() {
        let parsed = parse_decode(&mut args(&["--", "--", "rec.mie"])).unwrap();
        assert_eq!(
            parsed.inputs,
            vec![PathBuf::from("--"), PathBuf::from("rec.mie")]
        );

        // And before it, flags still work normally.
        let parsed = parse_decode(&mut args(&["--no-mux", "--", "rec.mie"])).unwrap();
        assert!(parsed.no_mux);
        assert_eq!(parsed.inputs, vec![PathBuf::from("rec.mie")]);
    }

    /// The separator is scoped to the parser that consumes it. A `--` before
    /// the subcommand means "the next token is the subcommand NAME" — it does
    /// not put the subcommand's own parser into end-of-options mode, so
    /// `-- decode rec.mie --no-mux` still honours `--no-mux`.
    ///
    /// It also suppresses the global flags, so `-- --version` asks for a
    /// subcommand called `--version` and is reported as an unknown command.
    /// Requirements: L2-CLI-016
    #[test]
    fn end_of_options_before_the_subcommand_names_it() {
        let mut globals = GlobalArgs::default();
        let sub = parse_global_flags(&mut args(&["--", "decode", "rec.mie"]), &mut globals)
            .expect("-- then a subcommand");
        assert_eq!(sub, "decode");

        // The subcommand parser gets a fresh scan.
        let parsed = parse_decode(&mut args(&["rec.mie", "--no-mux"])).unwrap();
        assert!(parsed.no_mux);

        for token in ["--version", "-h", "--help", "-V"] {
            let mut globals = GlobalArgs::default();
            let sub = parse_global_flags(&mut args(&["--", token]), &mut globals)
                .expect("-- suppresses the global flags");
            assert_eq!(
                sub, token,
                "{token} should be handed back as a command name"
            );
        }
    }

    /// `count` and `dump` take one positional each, so after `--` a second one
    /// is the same mistake it always was.
    /// Requirements: L2-CLI-016
    #[test]
    fn end_of_options_applies_to_count_and_dump() {
        let path = parse_count(&mut args(&["--", "-weird.mie"])).unwrap();
        assert_eq!(path, InputArg::Path(PathBuf::from("-weird.mie")));

        let err = parse_count(&mut args(&["--", "a.mie", "b.mie"])).unwrap_err();
        let ParseError::Other(msg) = err else {
            panic!("expected a usage error");
        };
        assert!(
            msg.contains("unexpected positional argument"),
            "got {msg:?}"
        );

        let parsed = parse_dump(&mut args(&["--", "-weird.mie"])).unwrap();
        assert_eq!(parsed.input, PathBuf::from("-weird.mie"));

        // After `--`, `--records` is a path, so it lands as a second
        // positional rather than as a flag.
        let err = parse_dump(&mut args(&["--", "a.mie", "--records"])).unwrap_err();
        let ParseError::Other(msg) = err else {
            panic!("expected a usage error");
        };
        assert!(
            msg.contains("unexpected positional argument"),
            "got {msg:?}"
        );
    }

    /// The predicate itself, at the boundary, because the parse-level tests
    /// below cannot reach every shape cheaply.
    ///
    /// These values are Python 3.14's, read out of its `argparse` source
    /// rather than guessed: the matcher is `-\.?\d` applied as a **prefix**
    /// test, so "-5e3", "-0x5" and "-1a" all begin like numbers and are
    /// values. Python 3.10-3.13 used an anchored full match and called those
    /// three options instead. We pin 3.14's; `starts_like_a_number` explains
    /// why, and those shapes are deliberately outside the L2-CLI-015 contract
    /// because `argparse` does not agree with itself about them.
    /// Requirements: L2-CLI-015
    #[test]
    fn looks_like_option_matches_argparse_3_14() {
        // Values — consumed as the argument to a flag.
        for token in [
            "", "-", "-5", "-0", "-5.5", "-.5", "-00.5", "-5.", "- x", "-1 2", "x", "a=b",
            // Begin like a number, so a value; the flag's own validator gets
            // to complain about the rest, which is the more useful message.
            "-5e3", "-0x5", "-1a", "-5.5.5", "-1e-3",
        ] {
            assert!(
                !looks_like_option(token),
                "{token:?} should be treated as a value"
            );
        }
        // Option-like — refused as the argument to a flag.
        for token in [
            "-x",
            "-o",
            "-abc",
            "-.",
            "-..5",
            "-+5",
            "--",
            "--1",
            "--foo",
            "--no-mux",
            "--flag=value",
        ] {
            assert!(
                looks_like_option(token),
                "{token:?} should be treated as an option"
            );
        }
    }

    /// The separated form must not swallow the following flag.
    ///
    /// This was the last cross-implementation divergence in flag parsing:
    /// `--mux-delimiter --no-mux` set the delimiter to the string "--no-mux"
    /// in Rust and C++ -- so `--no-mux` silently never ran and the decode
    /// succeeded with a wrong MUX column -- while Python refused it. A silent
    /// wrong answer is the worst of the three possible behaviours, so both
    /// moved to Python's.
    /// Requirements: L2-CLI-015
    #[test]
    fn a_flag_like_value_is_refused_in_the_separated_form() {
        // Only shapes every supported Python version agrees on; see
        // `looks_like_option_matches_argparse_3_14` for the corner it does not.
        for token in ["--no-mux", "--foo", "-o", "-x"] {
            let err = parse_decode(&mut args(&["--mux-delimiter", token, "rec.mie"])).unwrap_err();
            let ParseError::Other(msg) = err else {
                panic!("{token}: expected a usage error");
            };
            assert!(msg.contains("--mux-delimiter"), "{token}: got {msg:?}");
            // The message has to say how to get what the user probably wanted.
            assert!(
                msg.contains(&format!("--mux-delimiter={token}")),
                "{token}: message should suggest the joined form, got {msg:?}"
            );
        }
    }

    /// The joined form is unambiguous, so it still accepts a flag-like value
    /// -- and is what the refusal message points at.
    /// Requirements: L2-CLI-015
    #[test]
    fn the_joined_form_still_takes_a_flag_like_value() {
        let parsed = parse_decode(&mut args(&["--mux-delimiter=--no-mux", "rec.mie"])).unwrap();
        assert_eq!(parsed.mux_delimiter.as_deref(), Some("--no-mux"));
        // ...and it really is a delimiter, not the flag: `no_mux` stays unset.
        assert!(!parsed.no_mux);
    }

    /// The three exemptions, each of which keeps a real invocation working.
    /// Requirements: L2-CLI-005, L2-CLI-015
    #[test]
    fn the_exemptions_are_still_values() {
        // A lone `-` is a path, not stdout: `-o -` writes a file named `-`.
        let parsed = parse_decode(&mut args(&["-o", "-", "rec.mie"])).unwrap();
        assert_eq!(parsed.output, Some(PathBuf::from("-")));

        // A negative number: `--mux-field -1` counts from the end.
        let parsed = parse_decode(&mut args(&["--mux-field", "-1", "rec.mie"])).unwrap();
        assert_eq!(parsed.mux_field, Some(-1));

        // A negative number still reaches its OWN validator, so a flag that
        // forbids negatives refuses it for that reason and not for looking
        // like an option.
        let err = parse_decode(&mut args(&["--collapse-window-us", "-5", "rec.mie"])).unwrap_err();
        let ParseError::Other(msg) = err else {
            panic!("expected a usage error");
        };
        assert!(
            !msg.contains("is an option"),
            "should be refused by the validator, not the option guard: {msg:?}"
        );

        // A token containing a space is a value; no option is spelled so.
        let parsed = parse_decode(&mut args(&["--mux-delimiter", "- x", "rec.mie"])).unwrap();
        assert_eq!(parsed.mux_delimiter.as_deref(), Some("- x"));
    }

    /// Globals are a separate parse loop and need the guard too. Before it,
    /// `--log-level --config x` made Rust take "--config" as the level, then
    /// read "x" as the subcommand -- exit 4, but for an unrelated reason and
    /// with a message that named neither flag.
    /// Requirements: L2-CLI-015
    #[test]
    fn global_flags_refuse_a_flag_like_value() {
        let mut globals = GlobalArgs::default();
        let err = parse_global_flags(
            &mut args(&["--log-level", "--config", "x", "decode"]),
            &mut globals,
        )
        .unwrap_err();
        assert_eq!(err, exit_code::USAGE);
        assert!(
            globals.log_level.is_none(),
            "must not have consumed a value"
        );
    }

    /// The Python package runs the CLI in-process. Its `--log-level` once
    /// stayed set after the run, so a library iterator already open in the
    /// same process silently lost its WARNINGs to a `--log-level ERROR`.
    /// Requirements: L2-LOG-003
    #[test]
    fn run_to_code_leaves_the_process_log_settings_as_it_found_them() {
        let _serial = log::GLOBAL_SETTINGS_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = (log::current_level(), log::irig_day_advisory());
        let argv: Vec<String> = [
            "aero1553",
            "--log-level",
            "ERROR",
            "--no-irig-day-advisory",
            "count",
            "definitely-missing-input.mie",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(run_to_code(argv), exit_code::RUNTIME);
        assert_eq!((log::current_level(), log::irig_day_advisory()), before);
    }

    /// `run_to_code` hands an embedder the L2-CLI-011 status as a number --
    /// the Python binding returns it from `aero1553.cli.main()` -- so the
    /// number itself is the contract, not just the process exit it becomes.
    /// Requirements: L2-CLI-011
    #[test]
    fn run_to_code_returns_the_exit_taxonomy_as_a_number() {
        let argv = |a: &[&str]| -> Vec<String> {
            std::iter::once("aero1553")
                .chain(a.iter().copied())
                .map(String::from)
                .collect()
        };
        assert_eq!(run_to_code(argv(&["--version"])), exit_code::SUCCESS);
        assert_eq!(run_to_code(argv(&["no-such-command"])), exit_code::USAGE);
        assert_eq!(
            run_to_code(argv(&["count", "definitely-missing-input.mie"])),
            exit_code::RUNTIME
        );
    }

    /// Every valued flag, both spellings, compared structurally rather than by
    /// exit code — a spelling that parsed but dropped its value would still
    /// exit 0. `DecodeArgs` has no `PartialEq` (it is private, and deriving one
    /// only for a test is surface for its own sake), so `Debug` stands in: it
    /// renders every field, which is exactly the comparison wanted.
    ///
    /// This sweep is what the `Arg` cursor buys. Before it each of these flags
    /// carried two match arms, and the test could only have been written as a
    /// list of near-copies.
    /// Requirements: L2-CLI-015
    #[test]
    fn every_valued_flag_accepts_both_spellings() {
        let cases: &[(&str, &str)] = &[
            ("--output", "out.csv"),
            ("--input-time-format", "irig"),
            ("--format", "csv"),
            ("--parquet-compression", "zstd"),
            ("--parquet-row-group-rows", "1000"),
            ("--parquet-profile", "iceberg"),
            ("--detect-records", "4"),
            ("--lookahead-records", "2"),
            ("--standard-tick-rate-hz", "1000000"),
            ("--max-sort-group", "64"),
            ("--threads", "1"),
            ("--mux-delimiter", "_"),
            ("--mux-field", "0"),
            ("--delta-scope", "global"),
            ("--collapse-window-us", "10"),
            ("--manifest", "list.txt"),
            ("--glob", "*.mie"),
            ("--exclude-rts", "31"),
            ("--include-rts", "15"),
            ("--exclude-buses", "B"),
            ("--include-buses", "A"),
            ("--exclude-subaddresses", "30"),
            ("--include-subaddresses", "11"),
            ("--exclude-types", "RT_TO_RT"),
            ("--include-types", "BC_TO_RT"),
        ];

        for (flag, value) in cases {
            // --manifest and --glob are themselves input methods, so adding a
            // positional would fail the parse for an unrelated reason.
            let positional: &[&str] = if matches!(*flag, "--manifest" | "--glob") {
                &[]
            } else {
                &["rec.mie"]
            };

            let mut separated = vec![*flag, *value];
            separated.extend_from_slice(positional);
            let joined_flag = format!("{flag}={value}");
            let mut joined = vec![joined_flag.as_str()];
            joined.extend_from_slice(positional);

            let a = parse_decode(&mut args(&separated))
                .unwrap_or_else(|e| panic!("{flag} separated form failed: {e:?}"));
            let b = parse_decode(&mut args(&joined))
                .unwrap_or_else(|e| panic!("{flag} joined form failed: {e:?}"));
            assert_eq!(
                format!("{a:?}"),
                format!("{b:?}"),
                "{flag} spellings differ"
            );
        }
    }

    /// `--flag=` carries an EMPTY value, which the flag's own validator then
    /// accepts or rejects. It is not a malformed token.
    ///
    /// C++ had this wrong in the opposite direction: it required a character
    /// after the `=`, so `--exclude-rts=` was an "unknown option" (exit 4)
    /// where Rust and Python decoded normally (exit 0).
    /// Requirements: L2-CLI-015
    #[test]
    fn eq_form_with_empty_value_is_an_empty_value() {
        // Accepted: an empty filter excludes nothing, so the parse must match
        // the one that never passed the flag at all.
        let with = parse_decode(&mut args(&["--exclude-rts=", "rec.mie"])).unwrap();
        let without = parse_decode(&mut args(&["rec.mie"])).unwrap();
        assert_eq!(with.exclude_rts, Vec::<u8>::new());
        assert_eq!(format!("{with:?}"), format!("{without:?}"));

        // Rejected: the validator refuses this, not the cursor.
        let err = parse_decode(&mut args(&["--mux-delimiter=", "rec.mie"])).unwrap_err();
        let ParseError::Other(msg) = err else {
            panic!("expected a usage error");
        };
        assert!(
            msg.contains("--mux-delimiter"),
            "message should name the flag, got {msg:?}"
        );
        assert!(
            !msg.contains("unknown"),
            "must reach the validator, not the unknown-option arm: {msg:?}"
        );
    }

    /// Only the first `=` separates; the remainder is the value verbatim.
    /// Requirements: L2-CLI-015
    #[test]
    fn only_the_first_equals_separates() {
        let parsed = parse_decode(&mut args(&["--mux-delimiter==", "rec.mie"])).unwrap();
        assert_eq!(parsed.mux_delimiter.as_deref(), Some("="));

        let parsed = parse_decode(&mut args(&["--glob=a=b*.mie"])).unwrap();
        assert_eq!(parsed.glob.as_deref(), Some("a=b*.mie"));
    }

    /// A flag that takes no value must REJECT a joined one rather than set
    /// itself and silently discard it, and the message quotes the token as it
    /// was typed.
    /// Requirements: L2-CLI-015
    #[test]
    fn a_valueless_flag_rejects_a_joined_value() {
        for token in [
            "--no-mux=true",
            "--no-mux=",
            "--separate-errors=1",
            "--strict=false",
        ] {
            let err = parse_decode(&mut args(&[token, "rec.mie"])).unwrap_err();
            let ParseError::Other(msg) = err else {
                panic!("{token}: expected a usage error");
            };
            assert!(
                msg.contains(token),
                "{token}: message should quote the whole token, got {msg:?}"
            );
        }
    }

    /// Splitting is confined to `--` tokens: a positional path may contain
    /// `=`, and `-o=value` is not a spelling this CLI accepts.
    /// Requirements: L2-CLI-015
    #[test]
    fn only_double_dash_tokens_are_split() {
        let parsed = parse_decode(&mut args(&["a=b.mie"])).unwrap();
        assert_eq!(parsed.inputs, vec![PathBuf::from("a=b.mie")]);

        let err = parse_decode(&mut args(&["-o=out.csv", "rec.mie"])).unwrap_err();
        let ParseError::Other(msg) = err else {
            panic!("expected a usage error");
        };
        assert!(msg.contains("-o=out.csv"), "got {msg:?}");
    }

    /// Globals are parsed in their own loop, so both spellings need proving
    /// there independently. `--version=1` is a value on a flag that takes
    /// none, so it is NOT a version request: it falls through as the
    /// subcommand token and is reported as an unknown command.
    /// Requirements: L2-CLI-015
    #[test]
    fn global_flags_accept_both_spellings() {
        for (argv, expected) in [
            (vec!["--log-level", "ERROR", "decode"], "ERROR"),
            (vec!["--log-level=ERROR", "decode"], "ERROR"),
            (vec!["--log-level=", "decode"], ""),
        ] {
            let mut globals = GlobalArgs::default();
            let sub = parse_global_flags(&mut args(&argv), &mut globals)
                .unwrap_or_else(|_| panic!("{argv:?} should yield a subcommand"));
            assert_eq!(sub, "decode", "{argv:?}");
            assert_eq!(globals.log_level.as_deref(), Some(expected), "{argv:?}");
        }

        for argv in [
            vec!["--config", "site.toml", "decode"],
            vec!["--config=site.toml", "decode"],
        ] {
            let mut globals = GlobalArgs::default();
            let sub = parse_global_flags(&mut args(&argv), &mut globals).unwrap();
            assert_eq!(sub, "decode");
            assert_eq!(globals.config, Some(PathBuf::from("site.toml")));
        }

        // Not a version request: handed back as the subcommand token.
        let mut globals = GlobalArgs::default();
        let sub = parse_global_flags(&mut args(&["--version=1"]), &mut globals).unwrap();
        assert_eq!(sub, "--version=1");
    }

    /// `dump` has its own loop as well.
    /// Requirements: L2-CLI-015
    #[test]
    fn dump_flags_accept_both_spellings() {
        let a = parse_dump(&mut args(&["rec.mie", "--records", "2", "--offset", "8"])).unwrap();
        let b = parse_dump(&mut args(&["rec.mie", "--records=2", "--offset=8"])).unwrap();
        assert_eq!(format!("{a:?}"), format!("{b:?}"));

        let err = parse_dump(&mut args(&["rec.mie", "--raw=true"])).unwrap_err();
        let ParseError::Other(msg) = err else {
            panic!("expected a usage error");
        };
        assert!(msg.contains("--raw=true"), "got {msg:?}");
    }

    /// Requirements: L2-CLI-010
    #[test]
    fn filter_flag_accepts_eq_form() {
        let mut it = args(&["--include-rts=15,20", "file.mie"]);
        let parsed = parse_decode(&mut it).unwrap();
        assert_eq!(parsed.inputs, vec![PathBuf::from("file.mie")]);
        assert_eq!(parsed.include_rts, vec![15, 20]);
    }

    /// Sanity-check the same property for the other filter flags.
    /// Requirements: L2-CLI-010
    #[test]
    fn all_filter_flags_take_single_value() {
        let mut it = args(&[
            "--exclude-types",
            "SPURIOUS_DATA",
            "--include-buses",
            "A",
            "--exclude-subaddresses",
            "0,31",
            "rec.mie",
        ]);
        let parsed = parse_decode(&mut it).unwrap();
        assert_eq!(parsed.inputs, vec![PathBuf::from("rec.mie")]);
        assert_eq!(parsed.exclude_types, vec![0x20]);
        assert_eq!(parsed.include_buses, vec![crate::models::Bus::A]);
        assert_eq!(parsed.exclude_subaddresses, vec![0, 31]);
    }

    /// A single-value filter flag consumes exactly one value; any further
    /// tokens are positional inputs. With multi-file input (L2-MRG-001),
    /// `--include-rts 15 31 file.mie` parses as include-rts=[15] and inputs
    /// `["31", "file.mie"]` — the stray "31" becomes a path (failing later at
    /// open time) rather than being silently absorbed as a second RT value.
    /// Requirements: L2-CLI-010, L2-MRG-001
    #[test]
    fn filter_flag_takes_single_value_rest_are_positional_inputs() {
        let mut it = args(&["--include-rts", "15", "31", "file.mie"]);
        let parsed = parse_decode(&mut it).unwrap();
        assert_eq!(parsed.include_rts, vec![15]);
        assert_eq!(
            parsed.inputs,
            vec![PathBuf::from("31"), PathBuf::from("file.mie")]
        );
    }

    /// Requirements: L2-CLI-012
    #[test]
    fn parse_decode_standard_tick_rate_hz_space_and_eq_forms() {
        let mut it = args(&["--standard-tick-rate-hz", "1000000", "rec.mie"]);
        let parsed = parse_decode(&mut it).unwrap();
        assert_eq!(parsed.inputs, vec![PathBuf::from("rec.mie")]);
        assert_eq!(parsed.standard_tick_rate_hz, Some(1_000_000.0));

        let mut it = args(&["--standard-tick-rate-hz=2.5e6", "rec.mie"]);
        let parsed = parse_decode(&mut it).unwrap();
        assert_eq!(parsed.standard_tick_rate_hz, Some(2_500_000.0));
    }

    /// Requirements: L2-CLI-012
    #[test]
    fn parse_decode_standard_tick_rate_hz_rejects_nonpositive() {
        for bad in ["0", "-1", "0.0"] {
            let mut it = args(&["--standard-tick-rate-hz", bad, "rec.mie"]);
            match parse_decode(&mut it) {
                Err(ParseError::Other(msg)) => {
                    assert!(
                        msg.contains("--standard-tick-rate-hz"),
                        "error should name the flag for {bad:?}: {msg}"
                    );
                }
                other => panic!("expected Other for {bad:?}, got {other:?}"),
            }
        }
    }

    /// Requirements: L2-CLI-012
    #[test]
    fn parse_decode_standard_tick_rate_hz_rejects_non_numeric() {
        let mut it = args(&["--standard-tick-rate-hz", "fast", "rec.mie"]);
        match parse_decode(&mut it) {
            Err(ParseError::Other(msg)) => assert!(msg.contains("--standard-tick-rate-hz")),
            other => panic!("expected Other, got {other:?}"),
        }
    }

    // ── --config plumbing through count/dump ──────────────────────────
    //
    // Regression: before, count and dump ignored --config entirely so a
    // malformed config file passed alongside those subcommands silently
    // succeeded. After the fix, all three subcommands load the config
    // up-front and surface parse errors uniformly.

    fn write_temp_file(suffix: &str, content: &[u8]) -> PathBuf {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};
        static C: AtomicU64 = AtomicU64::new(0);
        let n = C.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let p = std::env::temp_dir().join(format!("mie-cli-test-{pid}-{n}{suffix}"));
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(content).unwrap();
        f.flush().unwrap();
        p
    }

    /// Requirements: L2-CLI-005, L2-CLI-011, L1-EXIT-008
    #[test]
    fn run_count_propagates_config_load_error() {
        let bad = write_temp_file(".toml", b"[decode]\ninput_time_format = \"potato\"\n");
        let globals = GlobalArgs {
            log_level: None,
            irig_day_advisory: None,
            config: Some(bad.clone()),
        };
        // Input doesn't matter: config error fires before the file is opened.
        let result = log::with_cli_scope(|| {
            run_count(
                globals,
                InputArg::Path(PathBuf::from("/no/such/recording.mie")),
            )
        });
        let _ = std::fs::remove_file(&bad);
        match result {
            Err(e) => {
                assert_eq!(e.code, exit_code::CONFIG, "config error should exit 5");
                assert!(
                    e.message.contains("Invalid input_time_format"),
                    "expected config error, got: {}",
                    e.message
                );
            }
            Ok(()) => panic!("expected config error, got Ok"),
        }
    }

    /// Requirements: L2-CLI-005, L2-CLI-011, L1-EXIT-008
    #[test]
    fn run_dump_propagates_config_load_error() {
        let bad = write_temp_file(".toml", b"[decode]\ninput_time_format = \"potato\"\n");
        let globals = GlobalArgs {
            log_level: None,
            irig_day_advisory: None,
            config: Some(bad.clone()),
        };
        let dump_args = DumpArgs {
            input: PathBuf::from("/no/such/recording.mie"),
            ..Default::default()
        };
        let result = log::with_cli_scope(|| run_dump(globals, dump_args));
        let _ = std::fs::remove_file(&bad);
        match result {
            Err(e) => {
                assert_eq!(e.code, exit_code::CONFIG, "config error should exit 5");
                assert!(
                    e.message.contains("Invalid input_time_format"),
                    "expected config error, got: {}",
                    e.message
                );
            }
            Ok(()) => panic!("expected config error, got Ok"),
        }
    }

    /// Requirements: L2-WRT-018
    #[test]
    fn finish_dump_maps_broken_pipe_to_ok() {
        let broken = MieError::WriterError {
            destination: "stdout".to_string(),
            source: std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe closed"),
        };
        assert!(
            finish_dump(Err(broken)).is_ok(),
            "broken pipe on dump stdout should exit 0"
        );
    }

    /// Requirements: L2-WRT-018
    #[test]
    fn finish_dump_propagates_real_write_error() {
        let disk_full = MieError::WriterError {
            destination: "stdout".to_string(),
            source: std::io::Error::other("No space left on device"),
        };
        let err = finish_dump(Err(disk_full)).unwrap_err();
        assert_eq!(err.code, exit_code::RUNTIME, "disk-full dump error exits 1");
    }

    /// Requirements: L2-CFG-005, L2-CLI-011, L1-EXIT-008
    #[test]
    fn run_count_propagates_missing_config_file() {
        let globals = GlobalArgs {
            log_level: None,
            irig_day_advisory: None,
            config: Some(PathBuf::from("/no/such/config.toml")),
        };
        let result = log::with_cli_scope(|| {
            run_count(
                globals,
                InputArg::Path(PathBuf::from("/no/such/recording.mie")),
            )
        });
        match result {
            Err(e) => {
                assert_eq!(
                    e.code,
                    exit_code::CONFIG,
                    "missing config file should exit 5"
                );
                assert!(
                    e.message.contains("Config file not found"),
                    "expected 'Config file not found' error, got: {}",
                    e.message
                );
            }
            Ok(()) => panic!("expected error, got Ok"),
        }
    }

    // ── Log-level validation ─────────────────────────────────────────
    //
    // Regression: --log-level NOPE used to be silently ignored (the
    // code did `if let Some(lvl) = Level::parse(s)` and never bothered
    // with the None branch). Now invalid values fail loudly:
    //   - CLI input fails at run() entry with exit 4 (usage error)
    //   - Config-file value fails at config load time with exit 5
    //     (configuration error)

    /// Requirements: L2-CLI-004
    #[test]
    fn apply_log_level_accepts_known_names() {
        for name in [
            "DEBUG", "INFO", "WARNING", "WARN", "ERROR", "CRITICAL", "off",
        ] {
            log::with_cli_scope(|| apply_log_level("--log-level", name))
                .unwrap_or_else(|e| panic!("expected {name} to parse, got: {e}"));
        }
    }

    /// Requirements: L2-CLI-004
    #[test]
    fn apply_log_level_rejects_unknown_names() {
        match log::with_cli_scope(|| apply_log_level("--log-level", "NOPE")) {
            Err(msg) => {
                assert!(msg.contains("--log-level"));
                assert!(msg.contains("NOPE"));
                assert!(msg.contains("valid:"));
            }
            Ok(()) => panic!("expected error, got Ok"),
        }
    }

    /// Requirements: L2-CLI-004
    #[test]
    fn apply_log_level_includes_source_in_error() {
        let err =
            log::with_cli_scope(|| apply_log_level("[logging].level (in config)", "WHATEVER"))
                .err()
                .unwrap();
        assert!(err.contains("[logging].level"));
        assert!(err.contains("WHATEVER"));
    }

    /// Requirements: L2-CFG-010, L2-CLI-011, L1-EXIT-008
    #[test]
    fn run_count_with_invalid_config_log_level_fails() {
        let bad = write_temp_file(".toml", b"[logging]\nlevel = \"NOPE\"\n");
        let globals = GlobalArgs {
            log_level: None,
            irig_day_advisory: None,
            config: Some(bad.clone()),
        };
        let result = log::with_cli_scope(|| {
            run_count(
                globals,
                InputArg::Path(PathBuf::from("/no/such/recording.mie")),
            )
        });
        let _ = std::fs::remove_file(&bad);
        match result {
            Err(e) => {
                assert_eq!(
                    e.code,
                    exit_code::CONFIG,
                    "config-level error should exit 5"
                );
                assert!(
                    e.message.contains("Invalid logging.level"),
                    "expected config-level error, got: {}",
                    e.message
                );
            }
            Ok(()) => panic!("expected error, got Ok"),
        }
    }

    /// Requirements: L2-CLI-004, L2-CLI-011, L1-EXIT-007
    #[test]
    fn run_count_with_invalid_cli_log_level_fails_via_resolve_config() {
        // The run() entry-point catches bad CLI levels first (exit 4),
        // but resolve_config — which is what the runners use — also
        // re-validates the CLI value. Test that path directly; a bad
        // CLI value is a usage error (exit 4).
        let globals = GlobalArgs {
            log_level: Some("NOPE".to_string()),
            irig_day_advisory: None,
            config: None,
        };
        let result = log::with_cli_scope(|| {
            run_count(
                globals,
                InputArg::Path(PathBuf::from("/no/such/recording.mie")),
            )
        });
        match result {
            Err(e) => {
                assert_eq!(e.code, exit_code::USAGE, "bad --log-level should exit 4");
                assert!(
                    e.message.contains("invalid --log-level"),
                    "expected CLI-level error, got: {}",
                    e.message
                );
            }
            Ok(()) => panic!("expected error, got Ok"),
        }
    }

    /// Combining input methods (positionals + --manifest / --glob) is a usage
    /// error at parse time.
    /// Requirements: L2-MRG-001
    #[test]
    fn decode_rejects_combined_input_methods() {
        for argv in [
            vec!["a.mie", "--manifest", "list.txt"],
            vec!["a.mie", "--glob", "*.mie"],
            vec!["--manifest", "list.txt", "--glob", "*.mie"],
        ] {
            let mut it = args(&argv);
            match parse_decode(&mut it) {
                Err(ParseError::Other(msg)) => {
                    assert!(msg.contains("only one input method"), "got: {msg}");
                }
                other => panic!("expected combined-method usage error, got {other:?}"),
            }
        }
    }

    /// More than `MAX_MERGE_FILES` resolved inputs is a usage error (exit 4),
    /// rejected before any file is opened.
    /// Requirements: L2-MRG-001
    #[test]
    fn resolve_inputs_rejects_over_cap() {
        let a = DecodeArgs {
            inputs: (0..=crate::merge::MAX_MERGE_FILES)
                .map(|i| PathBuf::from(format!("f{i}.mie")))
                .collect(),
            ..Default::default()
        };
        match resolve_inputs(&a) {
            Err(e) => {
                assert_eq!(e.code, exit_code::USAGE);
                assert!(
                    e.message.contains("too many input files"),
                    "got: {}",
                    e.message
                );
            }
            Ok(_) => panic!("expected over-cap usage error"),
        }
    }

    /// A `--glob` wildcard in the directory part is a malformed pattern, so a
    /// usage error (exit 4); a directory that cannot be read stays a runtime
    /// error (exit 1). Both arms of the mapping, since the conformance cases
    /// reach them only through a subprocess.
    /// Requirements: L2-MRG-001, L2-CLI-011
    #[test]
    fn resolve_inputs_maps_a_directory_wildcard_to_usage_and_io_to_runtime() {
        let glob = |pattern: &str| DecodeArgs {
            glob: Some(pattern.to_string()),
            ..Default::default()
        };

        let Err(e) = resolve_inputs(&glob("captures/**/*.mie")) else {
            panic!("expected a usage error");
        };
        assert_eq!(e.code, exit_code::USAGE);
        assert!(e.message.contains("directory part"), "got: {}", e.message);

        let Err(e) = resolve_inputs(&glob("no-such-dir-for-this-test/*.mie")) else {
            panic!("expected a runtime error");
        };
        assert_eq!(e.code, exit_code::RUNTIME);
        assert!(
            e.message.contains("failed to expand --glob"),
            "got: {}",
            e.message
        );
    }

    /// Requirements: L2-CLI-014
    ///
    /// The help banner is prose on a stream, and L2-CLI-014 binds prose to the
    /// same ASCII rule as payload. It did not always: the rule once exempted
    /// stderr prose, and this banner opened with a U+2014 em dash that a
    /// Windows console -- which runs at the OEM code page, not UTF-8 -- drew
    /// as three unrelated glyphs. Operators reported it as memory corruption.
    ///
    /// `scripts/assert-ascii-output.py` enforces this across the source trees at
    /// the source level. This test is the runtime half, on the string that is
    /// actually written.
    ///
    /// Written as a computed value plus one assertion rather than a `panic!`
    /// arm: a failure branch is by definition never taken while the property
    /// holds, so it reads as uncovered new code on every release that does not
    /// break it.
    #[test]
    fn help_text_is_pure_ascii() {
        let offenders: Vec<(usize, char)> = HELP
            .char_indices()
            .filter(|(_, c)| !c.is_ascii())
            .map(|(i, c)| (HELP[..i].lines().count(), c))
            .collect();
        assert!(
            offenders.is_empty(),
            "HELP carries non-ASCII at (line, char): {offenders:?}"
        );
    }

    /// Requirements: L2-CLI-014
    ///
    /// The same rule, on the other kind of prose: a diagnostic an operator sees
    /// on stderr. Both were mojibake on a stock Windows console.
    #[test]
    fn error_messages_are_pure_ascii() {
        let messages = [
            MieError::FirstRecordTruncated {
                offset: 0x40,
                record_bytes: 80,
                available_bytes: 12,
            }
            .to_string(),
            MieError::NoValidRecords {
                path: PathBuf::from("rec.mie"),
                scan_bytes: 4096,
            }
            .to_string(),
        ];
        for message in &messages {
            assert!(message.is_ascii(), "diagnostic is not ASCII: {message}");
        }
    }
}
