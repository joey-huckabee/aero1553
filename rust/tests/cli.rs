//! CLI acceptance tests: spawn the actual built `aero1553` binary
//! as a subprocess and assert on exit code, stdout, stderr, and
//! filesystem effects.
//!
//! Sits one level above the cross-implementation conformance suite
//! (`tests/conformance/`). Conformance proves the Rust and Python
//! CLIs produce byte-identical CSV; this file covers Rust-only CLI
//! behaviors that conformance can't assert (`--no-clobber`,
//! input/output collision rejection, exit-class taxonomy, `--help` /
//! `--version`) plus a smoke-level happy-path decode to confirm the
//! binary is wired together end-to-end.
//!
//! Runs on every platform `cargo test --all-targets` runs on — Cargo
//! exposes the built binary path via `env!("CARGO_BIN_EXE_<name>")`
//! and appends `.exe` on Windows automatically, so no per-OS code
//! paths are needed here.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_aero1553");

// ── Fixtures ─────────────────────────────────────────────────────────

/// One valid 72-byte RT15 SA11 receive record. Byte-exact with the
/// `record_rt15_sa11_rcv` fixture in `rust/tests/integration.rs` —
/// duplicated here so the CLI suite has no link-time dependency on
/// the integration suite.
fn one_valid_record() -> Vec<u8> {
    let mut s = String::new();
    s.push_str("02240F1826DB21F6"); // Type + IRIG TS
    s.push_str("7E79"); // Cmd 0x797E (RT15 R SA11 30dw)
    s.push_str("0004");
    s.push_str("0000");
    s.push_str("0000");
    s.push_str("2F00");
    s.push_str("22CA");
    s.push_str("2F00");
    s.push_str("22CA");
    for _ in 0..22 {
        s.push_str("0000");
    }
    s.push_str("71C7");
    s.push_str("0078"); // Status 0x7800
    hex(&s)
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

/// One errored RT15 SA11 record: Type Word with bit 14 set (error),
/// IRIG timestamp byte-identical with `one_valid_record`, Cmd Word
/// 0x797E, two zero data words, and a trailing Error Word of 0x011E
/// (Manchester/Parity). 16 bytes total. Mirrors the
/// `errored_record_rt15_sa11_us(...)` builder in
/// `python/tests/conftest.py`.
fn errored_record() -> Vec<u8> {
    let mut s = String::new();
    s.push_str("02480F1826DB21F6"); // Type 0x4802 (err bit, wc=8) + IRIG TS
    s.push_str("7E79"); // Cmd Word 0x797E
    s.push_str("00000000"); // 2 zero data words
    s.push_str("1E01"); // Error Word 0x011E
    hex(&s)
}

/// `one_valid_record` with the IRIG freerun bit (bit 15 of the upper
/// timestamp word) set — a record with no calendar anchor. A merge rejects a
/// freerun-leading input because it can't share an absolute timeline.
fn freerun_record() -> Vec<u8> {
    let mut r = one_valid_record();
    r[3] |= 0x80; // set bit 15 of the little-endian upper timestamp word
    r
}

// ── Scratch directory helper ─────────────────────────────────────────

/// Per-test scratch directory, removed on drop. Tests work inside one
/// of these instead of inventing unique names per artifact — paths
/// can be plain `dir/input.mie`, `dir/output.csv`.
struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        static C: AtomicU64 = AtomicU64::new(0);
        let n = C.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let p = std::env::temp_dir().join(format!("mie-cli-{pid}-{n}"));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let p = self.0.join(name);
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(bytes).unwrap();
        f.flush().unwrap();
        p
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ── Subprocess helper ────────────────────────────────────────────────

fn run<I, S>(args: I) -> Output
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let out = Command::new(BIN)
        .args(args)
        .output()
        .expect("failed to spawn aero1553 binary");
    if !out.stderr.is_empty() {
        // Surface stderr in test output so a Windows CI failure can
        // be triaged from the runner logs without re-running locally.
        eprintln!(
            "--- aero1553 stderr ---\n{}\n--------------------------",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    out
}

fn exit_code(o: &Output) -> i32 {
    o.status
        .code()
        .expect("process exited via signal, not a code")
}

// ── Tests ────────────────────────────────────────────────────────────

/// Requirements: L2-CLI-001, L2-CLI-008, L2-CLI-009
#[test]
fn help_exits_zero_and_lists_all_subcommands() {
    let out = run(["--help"]);
    assert_eq!(exit_code(&out), 0, "--help must exit 0");
    let stdout = String::from_utf8_lossy(&out.stdout);
    for sub in ["decode", "count", "dump"] {
        assert!(
            stdout.contains(sub),
            "--help output missing subcommand '{sub}'\n--- stdout ---\n{stdout}"
        );
    }
}

/// Requirements: L2-CLI-005
#[test]
fn version_prints_crate_version() {
    let out = run(["--version"]);
    assert_eq!(exit_code(&out), 0, "--version must exit 0");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let expected = env!("CARGO_PKG_VERSION");
    assert!(
        stdout.contains(expected),
        "--version output missing crate version '{expected}'\n--- stdout ---\n{stdout}"
    );
}

/// Every accepted spelling of the version flag — both short forms (`-V`/`-v`)
/// and the long form in any letter case — prints the version and exits 0, so
/// the Rust and Python CLIs agree on every spelling a user might type.
/// Requirements: L2-CLI-005
#[test]
fn version_flag_accepts_all_spellings() {
    let expected = env!("CARGO_PKG_VERSION");
    for flag in [
        "-V",
        "-v",
        "--version",
        "--VERSION",
        "--Version",
        "--vErSiOn",
    ] {
        let out = run([flag]);
        assert_eq!(exit_code(&out), 0, "{flag} must exit 0");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(expected),
            "{flag} output missing crate version '{expected}'\n--- stdout ---\n{stdout}"
        );
    }
}

/// Requirements: L2-CLI-002
#[test]
fn output_dash_is_a_filename_not_stdout() {
    // `-o -` writes a file CALLED `-`. stdout is selected by omitting the flag,
    // and that is the only way to select it.
    //
    // Pinned in all three implementations because this is a rule they once
    // disagreed on: the C++ build treated `-` as stdout for a while, and the
    // CLI-surface-parity gate could not see it -- that gate compares flag
    // names, not what their values mean.
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let dash = tmp.path().join("-");

    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("-o"),
        dash.as_os_str(),
    ]);
    assert_eq!(
        exit_code(&out),
        0,
        "writing to a file named `-` must succeed"
    );
    assert!(
        out.stdout.is_empty(),
        "`-o -` must not write to stdout; got {} bytes",
        out.stdout.len()
    );

    let csv = std::fs::read_to_string(&dash).expect("no file named `-` was created");
    assert!(
        csv.contains("MSG"),
        "the file named `-` should hold the CSV"
    );
}

/// Requirements: L2-CLI-001, L2-CLI-002, L2-WRT-001
#[test]
fn decode_happy_path_writes_csv_with_header_and_one_row() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let output = tmp.path().join("out.csv");

    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 0, "decode happy path must exit 0");

    let csv = std::fs::read_to_string(&output).expect("output CSV not created");
    // Don't assert the full header byte-for-byte — that's the
    // conformance suite's job. Just confirm the writer ran and
    // produced a header line plus the one data row.
    assert!(
        csv.contains("MSG"),
        "CSV missing MSG header column\n--- csv ---\n{csv}"
    );
    assert!(
        csv.lines().count() >= 2,
        "CSV has fewer than 2 lines (header + data)\n--- csv ---\n{csv}"
    );
}

/// L1-EXIT-010: decoding a valid but empty recording (the record stream is
/// just the `00 00` end-of-records terminator) SHALL exit 0, write a
/// header-only CSV, and report the `empty-recording` exit class — NOT the
/// `NoValidRecords` wrong-file rejection (exit 2). Models an unused
/// MIL-STD-1553 channel that captured no traffic.
/// Requirements: L1-EXIT-010, L2-RDR-021
#[test]
fn decode_empty_recording_exits_0_with_header_only_csv() {
    let tmp = TempDir::new();
    let input = tmp.write("empty.mie", &[0x00, 0x00]);
    let output = tmp.path().join("out.csv");

    let out = run([
        std::ffi::OsStr::new("--log-level"),
        std::ffi::OsStr::new("info"),
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 0, "empty recording must exit 0");
    let csv = std::fs::read_to_string(&output).expect("header-only CSV must be created");
    assert_eq!(
        csv.lines().count(),
        1,
        "empty recording produces a header-only CSV (no data rows)\n--- csv ---\n{csv}"
    );
    assert!(csv.contains("MSG"), "header row must be present");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("empty-recording"),
        "stderr must name the empty-recording exit class\n--- stderr ---\n{stderr}"
    );
}

/// L1-EXIT-010: `count` on an empty recording prints `0` and exits 0.
/// Requirements: L1-EXIT-010
#[test]
fn count_empty_recording_prints_zero_exits_0() {
    let tmp = TempDir::new();
    let input = tmp.write("empty.mie", &[0x00, 0x00]);
    let out = run([std::ffi::OsStr::new("count"), input.as_os_str()]);
    assert_eq!(
        exit_code(&out),
        0,
        "count of an empty recording must exit 0"
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "0",
        "count must print 0 for an empty recording"
    );
}

/// L2-CLI-011: `count` on a wrong-file (no valid records) input SHALL exit 2,
/// matching `decode`. Regression: `count` previously flattened the
/// `NoValidRecords` error to the generic runtime exit 1.
/// Requirements: L2-CLI-011, L1-EXIT-002
#[test]
fn count_no_valid_records_exits_2() {
    let tmp = TempDir::new();
    let input = tmp.write("junk.mie", &vec![0xFFu8; 256]);
    let out = run([std::ffi::OsStr::new("count"), input.as_os_str()]);
    assert_eq!(
        exit_code(&out),
        2,
        "count on a wrong-file input must exit 2 (aligned with decode)"
    );
}

/// A multi-file merge whose inputs can't share an absolute timeline (a
/// freerun-leading file here) is rejected before any output, exit 6.
/// Requirements: L1-EXIT-009, L2-MRG-003, L2-CLI-011
#[test]
fn merge_incompatible_inputs_exit_6() {
    let tmp = TempDir::new();
    let mut good = one_valid_record();
    good.extend(one_valid_record());
    let mut freerun = freerun_record();
    freerun.extend(freerun_record());
    let g = tmp.write("good.mie", &good);
    let f = tmp.write("freerun.mie", &freerun);
    let output = tmp.path().join("merged.csv");

    let out = run([
        std::ffi::OsStr::new("decode"),
        g.as_os_str(),
        f.as_os_str(),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_eq!(
        exit_code(&out),
        6,
        "incompatible (freerun) merge inputs must exit 6"
    );
    assert!(
        !output.exists(),
        "no output file should be created when the merge is rejected"
    );
}

/// Requirements: L2-MRG-004
///
/// A merge `decode` where one input fails at *priming* (a non-MIE first record)
/// under `--allow-partial` writes the combined output as `<out>.partial`, leaves
/// the plain `<out>` absent, and exits 0. Regression for the reported symptom
/// (pre-fix: a plain `out.csv` + exit 0, no `.partial`).
#[test]
fn merge_allow_partial_priming_writes_dot_partial() {
    let tmp = TempDir::new();
    let mut good = one_valid_record();
    good.extend(one_valid_record());
    let g = tmp.write("good.mie", &good);
    let b = tmp.write("bad.mie", &vec![0xFFu8; 4096]); // non-MIE first record
    let output = tmp.path().join("merged.csv");

    let out = run([
        std::ffi::OsStr::new("decode"),
        g.as_os_str(),
        b.as_os_str(),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
        std::ffi::OsStr::new("--allow-partial"),
    ]);
    assert_eq!(
        exit_code(&out),
        0,
        "--allow-partial downgrades the priming failure to exit 0"
    );
    let partial = PathBuf::from(format!("{}.partial", output.display()));
    assert!(
        partial.exists(),
        "the combined output must be committed as .partial"
    );
    assert!(!output.exists(), "the plain output must NOT be written");
}

/// Requirements: L2-MRG-004
///
/// Under `--strict --allow-partial`, a strict record failure in one merge input
/// fails the batch wherever the bad record sits. `--allow-partial` covers an
/// input that cannot be read or is not a recording, and a sync loss -- not a
/// record strict mode rejects. When the bad record came first, the input used
/// to be left out at priming and the run exited 0 with a `.partial`; second,
/// the same record failed the run with exit 1.
#[test]
fn merge_strict_record_failure_fails_wherever_it_sits() {
    let mut bad_record = errored_record();
    bad_record[14..16].copy_from_slice(&0x0199u16.to_le_bytes()); // no such DDC code
    for first in [true, false] {
        let tmp = TempDir::new();
        let mut good = one_valid_record();
        good.extend(one_valid_record());
        let g = tmp.write("good.mie", &good);
        let mut bad = if first {
            bad_record.clone()
        } else {
            one_valid_record()
        };
        bad.extend(if first {
            one_valid_record()
        } else {
            bad_record.clone()
        });
        let b = tmp.write("bad.mie", &bad);
        let output = tmp.path().join("merged.csv");

        let out = run([
            std::ffi::OsStr::new("decode"),
            g.as_os_str(),
            b.as_os_str(),
            std::ffi::OsStr::new("-o"),
            output.as_os_str(),
            std::ffi::OsStr::new("--strict"),
            std::ffi::OsStr::new("--allow-partial"),
        ]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(exit_code(&out), 1, "bad record first={first}: {stderr}");
        assert!(stderr.contains("0x0199"), "first={first}: {stderr}");
        let partial = PathBuf::from(format!("{}.partial", output.display()));
        assert!(!partial.exists(), "first={first}: no .partial");
        assert!(!output.exists(), "first={first}: no output");
    }
}

/// Requirements: L2-MRG-004
///
/// A merge where one input fails at *open* (an empty 0-byte file) under
/// `--allow-partial` likewise writes a `.partial` and exits 0 — the per-file
/// failure is tolerated whether it occurs at open, priming, or mid-file.
#[test]
fn merge_allow_partial_open_failure_writes_dot_partial() {
    let tmp = TempDir::new();
    let mut good = one_valid_record();
    good.extend(one_valid_record());
    let g = tmp.write("good.mie", &good);
    let e = tmp.write("empty.mie", b""); // 0-byte → fails at open
    let output = tmp.path().join("merged.csv");

    let out = run([
        std::ffi::OsStr::new("decode"),
        g.as_os_str(),
        e.as_os_str(),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
        std::ffi::OsStr::new("--allow-partial"),
    ]);
    assert_eq!(exit_code(&out), 0);
    let partial = PathBuf::from(format!("{}.partial", output.display()));
    assert!(
        partial.exists(),
        "an open-failure merge must commit a .partial"
    );
    assert!(!output.exists());
    // L2-MRG-004: the WARN names what happened -- not a sync loss at offset 0.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("1 of 2 merge inputs could not be read and was left out"),
        "{stderr}"
    );
    assert!(!stderr.contains("sync loss"), "{stderr}");
}

/// Requirements: L2-MRG-004
///
/// When every merge input fails, `--allow-partial` has nothing to keep: the run
/// fails with the FIRST input's own error and writes nothing -- whether the
/// inputs fail at open (missing, exit 1) or a missing input precedes one that
/// opens but is not a recording (still exit 1, the first input's code).
#[test]
fn merge_allow_partial_every_input_failing_reports_the_first() {
    let tmp = TempDir::new();
    let junk = tmp.write("junk.mie", &vec![0xFFu8; 4096]);
    let missing = tmp.path().join("missing.mie");
    let output = tmp.path().join("merged.csv");
    let partial = PathBuf::from(format!("{}.partial", output.display()));

    for inputs in [[&missing, &missing], [&missing, &junk]] {
        let out = run([
            std::ffi::OsStr::new("decode"),
            inputs[0].as_os_str(),
            inputs[1].as_os_str(),
            std::ffi::OsStr::new("-o"),
            output.as_os_str(),
            std::ffi::OsStr::new("--allow-partial"),
        ]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(exit_code(&out), 1, "{stderr}");
        assert!(stderr.contains("MIE file not found"), "{stderr}");
        assert!(!output.exists() && !partial.exists());
    }
}

/// Requirements: L2-MRG-004
///
/// On stdout a partial merge cannot commit a `.partial`, so a left-out input
/// fails the run with the sync-loss exit class -- naming what happened.
#[test]
fn merge_allow_partial_to_stdout_with_a_left_out_input_exits_3() {
    let tmp = TempDir::new();
    let mut good = one_valid_record();
    good.extend(one_valid_record());
    let g = tmp.write("good.mie", &good);
    let missing = tmp.path().join("missing.mie");

    let out = run([
        std::ffi::OsStr::new("decode"),
        missing.as_os_str(),
        g.as_os_str(),
        std::ffi::OsStr::new("--allow-partial"),
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(exit_code(&out), 3, "{stderr}");
    assert!(
        stderr.contains("Error: 1 of 2 merge inputs could not be read and was left out"),
        "{stderr}"
    );
}

/// Requirements: L1-EXIT-004
///
/// Stdout cannot hold a `.partial`, so a sync loss there exits 3 with the rows
/// before it printed, `--allow-partial` or not -- and the advice must not tell
/// the operator to pass the flag they already passed: it names the output file
/// that was missing.
#[test]
fn sync_loss_to_stdout_with_allow_partial_exits_3_and_asks_for_a_file() {
    let tmp = TempDir::new();
    let mut bytes = one_valid_record();
    bytes.extend(one_valid_record());
    bytes.extend(vec![0xFFu8; 70_000]); // >64 KB that never resyncs -> unrecoverable
    let input = tmp.write("cut.mie", &bytes);

    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--allow-partial"),
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(exit_code(&out), 3, "{stderr}");
    assert_eq!(
        out.stdout
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .count(),
        3
    );
    assert!(
        stderr.contains("Pass --allow-partial with an output file (-o) to keep what was decoded"),
        "{stderr}"
    );
}

/// Requirements: L2-WRT-014
#[test]
fn no_clobber_refuses_to_overwrite_existing_output() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let sentinel = b"SENTINEL CONTENT FROM PREVIOUS RUN\n";
    let output = tmp.write("out.csv", sentinel);

    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--no-clobber"),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_ne!(
        exit_code(&out),
        0,
        "--no-clobber must NOT exit 0 when target already exists"
    );

    let preserved = std::fs::read(&output).expect("output file disappeared");
    assert_eq!(
        preserved, sentinel,
        "--no-clobber must not modify the existing file"
    );
}

/// Requirements: L2-WRT-017
///
/// `--no-clobber` checks the files the options could write, not the ones this
/// run will: with `--allow-partial` a stale `out.csv.partial` refuses a clean
/// run before it decodes, and without `--allow-partial` it is not looked at.
#[test]
fn no_clobber_with_allow_partial_refuses_a_stale_partial() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let partial = tmp.write("out.csv.partial", b"STALE");
    let output = tmp.path().join("out.csv");

    let refused = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--no-clobber"),
        std::ffi::OsStr::new("--allow-partial"),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(exit_code(&refused), 1, "{stderr}");
    assert!(stderr.contains("out.csv.partial"), "{stderr}");
    assert!(!output.exists());
    assert_eq!(std::fs::read(&partial).unwrap(), b"STALE");

    let accepted = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--no-clobber"),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_eq!(exit_code(&accepted), 0);
    assert!(output.exists());
}

/// Requirements: L2-WRT-016
#[test]
fn rejects_input_equal_to_output_path() {
    let tmp = TempDir::new();
    let original = one_valid_record();
    let same = tmp.write("rec.mie", &original);

    let out = run([
        std::ffi::OsStr::new("decode"),
        same.as_os_str(),
        std::ffi::OsStr::new("-o"),
        same.as_os_str(),
    ]);
    assert_ne!(
        exit_code(&out),
        0,
        "decode must reject identical input and output paths"
    );

    // Belt-and-braces: even if the collision check were to fail
    // open, the input file must still be intact. Operator data
    // doesn't get destroyed by a CLI typo.
    let preserved = std::fs::read(&same).expect("input file disappeared");
    assert_eq!(
        preserved, original,
        "input file was modified despite the collision rejection"
    );
}

/// Requirements: L2-WRT-014, L2-MRG-001
///
/// A MERGE must check every path it could commit against every input, not just
/// the destination against the destination. The writer cannot do this one: on
/// the merge path it is handed `input_path: None` precisely because it is given
/// one stream and never learns how many files fed it, so the CLI guard is the
/// only thing standing between `capture_errors.mie` and being overwritten by
/// the errors file derived from `-o capture.mie`.
///
/// Asserted on the artifact, not the message: exit non-zero, every input byte
/// identical, and no output file created at all.
#[test]
fn merge_rejects_an_input_that_a_derived_output_path_would_overwrite() {
    let tmp = TempDir::new();
    let original = one_valid_record();
    let first = tmp.write("recording.mie", &original);
    // Plausible name for a second recorder's file -- and exactly what
    // `-o capture.mie --separate-errors` derives.
    let victim = tmp.write("capture_errors.mie", &original);

    let out = run([
        std::ffi::OsStr::new("decode"),
        first.as_os_str(),
        victim.as_os_str(),
        std::ffi::OsStr::new("-o"),
        tmp.0.join("capture.mie").as_os_str(),
        std::ffi::OsStr::new("--separate-errors"),
    ]);
    assert_ne!(
        exit_code(&out),
        0,
        "a merge whose errors file would land on an input must be rejected"
    );

    assert_eq!(
        std::fs::read(&victim).expect("input file disappeared"),
        original,
        "input file was modified despite the collision rejection"
    );
    assert!(
        !tmp.0.join("capture.mie").exists(),
        "no output may be created once the run is refused"
    );
}

/// Requirements: L2-CLI-008, L3-RS-008
///
/// Two-channel output contract:
/// - stdout: ONLY the integer record count (machine-parseable for
///   pipelines: `n=$(aero1553 count rec.mie)`).
/// - stderr: human-readable status line including the input path
///   so an interactive operator still sees context. Always emitted
///   (not gated by --log-level).
#[test]
fn count_subcommand_emits_integer_to_stdout_and_status_to_stderr() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());

    let out = run([std::ffi::OsStr::new("count"), input.as_os_str()]);
    assert_eq!(exit_code(&out), 0, "count must exit 0 on valid input");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout.trim(),
        "1",
        "stdout must contain only the integer count (got: {stdout:?})"
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("counted 1 messages"),
        "stderr must include the human-readable status line (got: {stderr:?})"
    );
}

/// Requirements: L2-CLI-005, L1-EXIT-007
#[test]
fn no_args_invocation_is_usage_error_exit_4() {
    // No subcommand is a usage error (L1-EXIT-007), not a no-valid-records
    // condition (L1-EXIT-002) — it must exit with the usage code 4, not
    // merely some non-zero code.
    let out = run(Vec::<&str>::new());
    assert_eq!(
        exit_code(&out),
        4,
        "invoking the binary with no subcommand must be a usage error (exit 4)"
    );
}

// ── Filter behavior (Rust-only include side per L3-RS-010) ───────────

/// Helper: count data rows in a CSV (lines minus the one-line header).
fn data_row_count(csv: &str) -> usize {
    csv.lines().count().saturating_sub(1)
}

/// Requirements: L2-FLT-001, L3-RS-010
#[test]
fn include_rts_filter_keeps_only_matching_records() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());

    // `--include-rts 15` matches the fixture's RT15: row retained.
    let kept_out = tmp.path().join("kept.csv");
    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--include-rts"),
        std::ffi::OsStr::new("15"),
        std::ffi::OsStr::new("-o"),
        kept_out.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 0);
    let csv = std::fs::read_to_string(&kept_out).unwrap();
    assert_eq!(
        data_row_count(&csv),
        1,
        "RT15 record should be kept by --include-rts 15\n--- csv ---\n{csv}"
    );

    // `--include-rts 7` excludes RT15 (no match): zero data rows.
    let dropped_out = tmp.path().join("dropped.csv");
    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--include-rts"),
        std::ffi::OsStr::new("7"),
        std::ffi::OsStr::new("-o"),
        dropped_out.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 0);
    let csv = std::fs::read_to_string(&dropped_out).unwrap();
    assert_eq!(
        data_row_count(&csv),
        0,
        "RT15 record should NOT pass --include-rts 7\n--- csv ---\n{csv}"
    );
}

/// Requirements: L2-FLT-001
#[test]
fn exclude_rts_filter_drops_matching_records() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let output = tmp.path().join("out.csv");

    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--exclude-rts"),
        std::ffi::OsStr::new("15"),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 0);
    let csv = std::fs::read_to_string(&output).unwrap();
    assert_eq!(
        data_row_count(&csv),
        0,
        "RT15 record should be dropped by --exclude-rts 15\n--- csv ---\n{csv}"
    );
}

// ── Exit-class summary line (L1-EXIT-005) ────────────────────────────

/// Requirements: L1-EXIT-005, L2-CLI-006
///
/// The exit-class summary line is emitted via `log_info!` so it
/// only surfaces at INFO level or below. Default is WARN, so the
/// test explicitly raises the level. This exercises both the
/// log-level CLI flag and the summary-line format.
///
/// L2-CLI-006 cited because the summary line satisfies the
/// "human-readable diagnostics on stderr" obligation; tagging it
/// here lets the trace matrix attribute the test (the matrix's L1
/// section displays only L2 children + rolled-up status, not
/// direct L1 test markers, so the L1-EXIT-005 tag alone is
/// invisible in the rendered matrix).
#[test]
fn decode_emits_exit_class_summary_at_info_level() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let output = tmp.path().join("out.csv");

    let out = run([
        std::ffi::OsStr::new("--log-level"),
        std::ffi::OsStr::new("info"),
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 0);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("decode exit class: complete"),
        "stderr must include the L1-EXIT-005 summary line on clean decode\n--- stderr ---\n{stderr}"
    );
}

/// The non-monotonic WARN reads exactly as L2-RDR-017 pins it (as the former
/// C++ one did).
///
/// Checked as a whole line, not a keyword: through v4.0.0 the Rust literal had
/// lost its `\` line continuations in a refactor, so the message carried two
/// runs of 18 spaces, and every test that looked for "non-monotonic" passed.
/// Same two records as `tests/conformance/inputs/single-file-non-monotonic.hex`:
/// RT15 SA11 R at 50.500000, then at 50.250000.
///
/// Requirements: L2-RDR-017
#[test]
fn non_monotonic_warn_is_one_well_formed_line() {
    let mut data = one_valid_record();
    data[4..8].copy_from_slice(&hex("27DB20A1"));
    let mut earlier = one_valid_record();
    earlier[4..8].copy_from_slice(&hex("23DB90D0"));
    data.extend(earlier);

    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &data);
    let output = tmp.path().join("out.csv");
    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 0);

    let stderr = String::from_utf8_lossy(&out.stderr);
    let expected = "non-monotonic timestamp at 0x48 for RT/MSG key 0x000F0B00: \
                    prev_us=16646090500000 curr_us=16646090250000 \
                    (further out-of-order occurrences for this key suppressed)";
    let line = stderr
        .lines()
        .find(|l| l.contains("non-monotonic timestamp"))
        .unwrap_or_else(|| panic!("no non-monotonic WARN\n--- stderr ---\n{stderr}"));
    assert!(
        line.ends_with(expected),
        "WARN text drifted\n  got:  {line}\n  want: ...{expected}"
    );
    assert_eq!(stderr.matches("non-monotonic timestamp").count(), 1);
}

// ── dump subcommand (L2-CLI-009) ─────────────────────────────────────

/// Requirements: L2-CLI-009
#[test]
fn dump_records_outputs_hex_to_stdout() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());

    let out = run([
        std::ffi::OsStr::new("dump"),
        input.as_os_str(),
        std::ffi::OsStr::new("--records"),
        std::ffi::OsStr::new("1"),
    ]);
    assert_eq!(exit_code(&out), 0, "dump --records 1 must exit 0");

    let stdout = String::from_utf8_lossy(&out.stdout);
    // dump output includes a Cmd Word and at least one hex word from
    // the fixture's payload. Check coarse invariants only — the exact
    // dump format is not part of the cross-impl contract.
    assert!(
        stdout.contains("797E") || stdout.contains("7e79") || stdout.contains("0x797E"),
        "dump output should include the fixture's Cmd Word 0x797E in some form\n--- stdout ---\n{stdout}"
    );
}

// ── Inline error output (L2-ERR-010, L2-ERR-011) ─────────────────────

/// Requirements: L2-ERR-010, L2-ERR-011, L3-RS-009
///
/// Inline is the default: with no flag, errored records stay in the main CSV
/// with the ERROR and `ERROR_CODE` columns populated and no `_errors.csv` is
/// produced. Routing them to a separate file is now the opt-in
/// (`--separate-errors`).
/// Requirements: L2-ERR-010, L2-ERR-011, L3-RS-009
#[test]
fn inline_is_default_and_populates_error_code_column() {
    let tmp = TempDir::new();
    let mut bytes = one_valid_record();
    bytes.extend(errored_record());
    let input = tmp.write("rec.mie", &bytes);
    let output = tmp.path().join("out.csv");

    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 0);

    let csv = std::fs::read_to_string(&output).expect("output CSV not created");
    assert!(
        data_row_count(&csv) >= 2,
        "inline mode should keep both records in one file (got {} data rows)\n--- csv ---\n{csv}",
        data_row_count(&csv)
    );
    assert!(
        csv.contains("011E"),
        "the default (inline) must populate ERROR_CODE with the DDC code (0x011E)\n--- csv ---\n{csv}"
    );

    // The separate `_errors.csv` file must NOT have been created
    // when inline mode is active (L2-ERR-011).
    let errors_csv = tmp.path().join("out_errors.csv");
    assert!(
        !errors_csv.exists(),
        "the default (inline) must not produce a separate _errors.csv (found: {})",
        errors_csv.display()
    );
}

/// `--separate-errors` opts back into the split layout: clean records in the
/// main CSV, errored/spurious in `<stem>_errors.csv`.
/// Requirements: L2-ERR-008, L3-RS-009
#[test]
fn separate_errors_flag_opts_into_split_output() {
    let tmp = TempDir::new();
    let mut bytes = one_valid_record();
    bytes.extend(errored_record());
    let input = tmp.write("rec.mie", &bytes);
    let output = tmp.path().join("out.csv");

    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
        std::ffi::OsStr::new("--separate-errors"),
    ]);
    assert_eq!(exit_code(&out), 0);

    let main_csv = std::fs::read_to_string(&output).expect("main CSV not created");
    let errors_path = tmp.path().join("out_errors.csv");
    let errors_csv = std::fs::read_to_string(&errors_path).expect("errors CSV not created");

    assert_eq!(
        data_row_count(&main_csv),
        1,
        "the clean record belongs in the main CSV\n--- csv ---\n{main_csv}"
    );
    assert!(
        !main_csv.contains("011E"),
        "the errored record must not remain in the main CSV\n--- csv ---\n{main_csv}"
    );
    assert!(
        errors_csv.contains("011E"),
        "the errored record belongs in the errors CSV\n--- csv ---\n{errors_csv}"
    );
}

/// `--inline-errors` was removed when inline became the default. It must fail
/// loudly as a usage error (exit 4) rather than be quietly accepted, so a script
/// still carrying it gets corrected instead of silently relying on behaviour
/// that is now the default anyway.
/// Requirements: L2-CLI-011, L3-RS-009
#[test]
fn removed_inline_errors_flag_is_a_usage_error() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let output = tmp.path().join("out.csv");

    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
        std::ffi::OsStr::new("--inline-errors"),
    ]);
    assert_eq!(exit_code(&out), 4, "the removed flag must be a usage error");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--inline-errors"),
        "the error should name the offending flag\n--- stderr ---\n{stderr}"
    );
    assert!(
        !output.exists(),
        "no output should be written on a usage error"
    );
}

/// Requirements: L2-ERR-011, L3-RS-009
#[test]
fn stdout_output_forces_inline_error_mode() {
    let tmp = TempDir::new();
    let mut bytes = one_valid_record();
    bytes.extend(errored_record());
    let input = tmp.write("rec.mie", &bytes);

    let out = run([std::ffi::OsStr::new("decode"), input.as_os_str()]);
    assert_eq!(exit_code(&out), 0);

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("011E"),
        "stdout output must inline errored records\n--- stdout ---\n{stdout}"
    );
}

/// L2-SYN-012 had no Rust verification at all — the trace matrix listed only a
/// Python test, and that test asserted against `find_first_record` rather than
/// the reader that actually emits the line. The Rust reader has always logged
/// it; this pins the behavior on this side too.
/// Filter diagnostics match the Python implementation: an INFO summary of the
/// active sets on construction and an INFO passed/excluded tally when the
/// stream finishes. The sets render sorted so the line is stable regardless of
/// the order values were parsed in (Python holds them as unordered sets).
/// Requirements: L2-FLT-001
#[test]
fn active_filters_and_tally_are_logged_at_info() {
    let tmp = TempDir::new();
    let mut bytes = one_valid_record();
    bytes.extend(one_valid_record());
    let input = tmp.write("rec.mie", &bytes);
    let output = tmp.path().join("out.csv");

    let out = run([
        std::ffi::OsStr::new("--log-level"),
        std::ffi::OsStr::new("info"),
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
        std::ffi::OsStr::new("--exclude-rts"),
        std::ffi::OsStr::new("31,15,0"),
    ]);
    assert_eq!(exit_code(&out), 0);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Filtering active:") && stderr.contains("exclude_rts=[0, 15, 31]"),
        "expected a sorted active-filter summary
--- stderr ---
{stderr}"
    );
    assert!(
        stderr.contains("Filter results: 0 passed, 2 excluded"),
        "expected the passed/excluded tally
--- stderr ---
{stderr}"
    );
}

/// Requirements: L2-SYN-012
#[test]
fn header_detection_logs_size_at_info() {
    let tmp = TempDir::new();
    let mut bytes = b"DDC-HEADER-1234\n".to_vec(); // 16-byte proprietary header
    bytes.extend(one_valid_record());
    bytes.extend(one_valid_record());
    let input = tmp.write("headered.mie", &bytes);
    let output = tmp.path().join("out.csv");

    let out = run([
        std::ffi::OsStr::new("--log-level"),
        std::ffi::OsStr::new("info"),
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 0);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("file header detected") && stderr.contains("16 bytes"),
        "header detection must report the skipped byte count at INFO\
         \n--- stderr ---\n{stderr}"
    );
}

/// Requirements: L2-SYN-013
#[test]
fn debug_sync_failure_includes_bounded_validation_context() {
    let tmp = TempDir::new();
    let mut bytes = one_valid_record();
    bytes.extend(one_valid_record());
    bytes.extend([0x03, 0x00].repeat(5));
    let input = tmp.write("corrupt.mie", &bytes);
    let output = tmp.path().join("out.csv");

    let out = run([
        std::ffi::OsStr::new("--log-level"),
        std::ffi::OsStr::new("debug"),
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--strict"),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_ne!(exit_code(&out), 0);

    let stderr = String::from_utf8_lossy(&out.stderr);
    // The precise reason names the *offending* position. Before v2.12.0 this
    // read "look-ahead message type is unknown", because the last good record
    // was rejected on account of its corrupt successor — which also discarded
    // that valid record. Continuous validation no longer looks ahead, so the
    // garbage is reported where it actually is, and the good record is kept.
    assert!(
        stderr.contains("Unknown message type"),
        "strict failure should name the precise validation reason\n--- stderr ---\n{stderr}"
    );
    assert!(
        stderr.contains("validation context") && stderr.contains("max 32"),
        "DEBUG failure should include a bounded context dump\n--- stderr ---\n{stderr}"
    );
}

/// Requirements: L2-SYN-004, L2-SYN-016
#[test]
fn strict_irig_failure_names_precise_validation_reason() {
    let tmp = TempDir::new();
    let mut bytes = one_valid_record();
    let mut invalid_day = one_valid_record();
    invalid_day[2..4].copy_from_slice(&0x000Fu16.to_le_bytes());
    bytes.extend(invalid_day);
    let input = tmp.write("bad-irig.mie", &bytes);
    let output = tmp.path().join("out.csv");

    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--strict"),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_ne!(exit_code(&out), 0);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("IRIG day-of-year is out of range"),
        "strict failure should name the precise IRIG field\n--- stderr ---\n{stderr}"
    );
}

// -- IRIG day-of-year advisory (L2-LOG-001) --------------------------

/// Requirements: L2-LOG-001
///
/// The advisory is a standing disclaimer about card firmware, not an
/// observation about this recording, so it is logged at INFO and the default
/// WARNING level never shows it. Before v2.18.0 it was a WARN and appeared in
/// the default output of every decode of a calendar-locked IRIG file.
#[test]
fn irig_day_advisory_is_silent_at_the_default_level() {
    let d = TempDir::new();
    let input = d.write("in.mie", &one_valid_record());
    let out = d.path().join("out.csv");
    let o = run([
        "decode",
        input.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
    ]);
    assert_eq!(exit_code(&o), 0);
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(
        !stderr.contains("day-of-year"),
        "the advisory must not appear at the default level
--- stderr ---
{stderr}"
    );
}

/// Requirements: L2-LOG-001
///
/// It is still emitted -- once per decode, not once per record -- for anyone
/// who asks for INFO. Two records in, one line out.
#[test]
fn irig_day_advisory_fires_once_at_info() {
    let d = TempDir::new();
    let bytes = [one_valid_record(), one_valid_record()].concat();
    let input = d.write("in.mie", &bytes);
    let out = d.path().join("out.csv");
    let o = run([
        "--log-level",
        "INFO",
        "decode",
        input.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
    ]);
    assert_eq!(exit_code(&o), 0);
    let stderr = String::from_utf8_lossy(&o.stderr);
    // Count LINES, not substring hits: the message itself says "day-of-year"
    // twice in one sentence, so `matches()` would report two for one emission.
    assert_eq!(
        stderr.lines().filter(|l| l.contains("day-of-year")).count(),
        1,
        "the advisory fires once per decode
--- stderr ---
{stderr}"
    );
}

/// Requirements: L2-LOG-001, L2-CFG-003
///
/// `--no-irig-day-advisory` suppresses it even at INFO -- the case for a site
/// that has diffed its card model against vendor CSV and wants a verbose
/// troubleshooting run without the known-noise line. The config key does the
/// same thing, and the CLI flag wins over a config that leaves it enabled.
#[test]
fn irig_day_advisory_can_be_disabled() {
    let d = TempDir::new();
    let input = d.write("in.mie", &one_valid_record());

    let out1 = d.path().join("out1.csv");
    let o1 = run([
        "--log-level",
        "INFO",
        "--no-irig-day-advisory",
        "decode",
        input.to_str().unwrap(),
        "-o",
        out1.to_str().unwrap(),
    ]);
    assert_eq!(exit_code(&o1), 0);
    let e1 = String::from_utf8_lossy(&o1.stderr);
    assert!(
        !e1.contains("day-of-year"),
        "--no-irig-day-advisory should suppress it at INFO
--- stderr ---
{e1}"
    );

    let cfg = d.write(
        "cfg.toml",
        b"[logging]
irig_day_advisory = false
",
    );
    let out2 = d.path().join("out2.csv");
    let o2 = run([
        "--log-level",
        "INFO",
        "--config",
        cfg.to_str().unwrap(),
        "decode",
        input.to_str().unwrap(),
        "-o",
        out2.to_str().unwrap(),
    ]);
    assert_eq!(exit_code(&o2), 0);
    let e2 = String::from_utf8_lossy(&o2.stderr);
    assert!(
        !e2.contains("day-of-year"),
        "[logging] irig_day_advisory = false should suppress it
--- stderr ---
{e2}"
    );
}

/// Requirements: L2-LOG-001, L2-CLI-002
///
/// A value-less flag must decline the `=value` spelling rather than accept it
/// and discard the value -- the same rule `--no-mux` follows.
#[test]
fn irig_day_advisory_flag_rejects_a_joined_value() {
    let d = TempDir::new();
    let input = d.write("in.mie", &one_valid_record());
    let o = run([
        "--no-irig-day-advisory=true",
        "decode",
        input.to_str().unwrap(),
    ]);
    assert_ne!(
        exit_code(&o),
        0,
        "--no-irig-day-advisory=true should be a usage error"
    );
}

// ── Timestamp-format auto-detect (L2-DEC-015) ────────────────────────

/// Requirements: L2-DEC-015
///
/// `--detect-records N` is accepted and the decode completes
/// normally. The probe at N=2 sees the single-record fixture as a
/// 1-record probe (the second record doesn't exist), scores it
/// decisively IRIG, and decodes. No strict-mode assertion here —
/// that path needs an ambiguous fixture, which is task #104's
/// territory.
#[test]
fn detect_records_flag_accepts_valid_size() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let output = tmp.path().join("out.csv");

    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--detect-records"),
        std::ffi::OsStr::new("2"),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_eq!(
        exit_code(&out),
        0,
        "decode with --detect-records 2 must exit 0 on a valid fixture"
    );
    assert!(output.exists(), "output CSV must be created");
}

/// Requirements: L2-SYN-026
///
/// `--lookahead-records N` is accepted in range and the decode
/// completes normally. Default N=2 (`DEFAULT_LOOKAHEAD_RECORDS`)
/// preserves historical behavior; any value in [1, 32] is valid.
#[test]
fn lookahead_records_flag_accepts_valid_size() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let output = tmp.path().join("out.csv");

    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--lookahead-records"),
        std::ffi::OsStr::new("4"),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_eq!(
        exit_code(&out),
        0,
        "decode with --lookahead-records 4 must exit 0 on a valid fixture"
    );
    assert!(output.exists(), "output CSV must be created");
}

/// Requirements: L2-SYN-026
#[test]
fn lookahead_records_flag_rejects_out_of_range() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let output = tmp.path().join("out.csv");

    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--lookahead-records"),
        std::ffi::OsStr::new("999"),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_ne!(
        exit_code(&out),
        0,
        "--lookahead-records 999 must fail (above the max of 32)"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--lookahead-records") && stderr.contains("999"),
        "stderr should name the offending flag and value (got: {stderr:?})"
    );
}

/// Requirements: L2-DEC-015
///
/// Out-of-range `--detect-records` is rejected at parse time with a
/// non-zero exit and the valid range in the error message.
#[test]
fn detect_records_flag_rejects_out_of_range() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let output = tmp.path().join("out.csv");

    // Above the max of 32.
    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--detect-records"),
        std::ffi::OsStr::new("999"),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_ne!(
        exit_code(&out),
        0,
        "--detect-records 999 must fail (above the max of 32)"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--detect-records") && stderr.contains("999"),
        "stderr should name the offending flag and value (got: {stderr:?})"
    );
}

// ── L1-OUT-003 / L2-WRT-021 / L2-WRT-022: canonical row order via the CLI ───

/// A valid receive record (Type 0x02, RT/SA patched) placed at `micro` within a
/// fixed day 192 15:54:50, so several records can share one `TIME_STAMP`. Keeps
/// the fixture's 30-data-word count so the record layout is untouched.
#[allow(
    clippy::decimal_bitwise_operands,
    reason = "packs wire fields whose values are semantic, not masks: `192` is the day-of-year, `15` the hour of 15:54:50, `30` the documented data-word count. Hex would obscure them, and the lint is inconsistent here anyway -- it flags the hour but not the minute and second in the same expression, because those sit inside shifts."
)]
fn record_at(rt: u8, sa: u8, micro: u32) -> Vec<u8> {
    let mut rec = one_valid_record();
    let upper: u16 = ((192u16 & 0x1FF) << 5) | 15;
    let middle: u16 = (54u16 << 10) | (50u16 << 4) | ((micro >> 16) as u16 & 0xF);
    let lower: u16 = (micro & 0xFFFF) as u16;
    rec[2..4].copy_from_slice(&upper.to_le_bytes());
    rec[4..6].copy_from_slice(&middle.to_le_bytes());
    rec[6..8].copy_from_slice(&lower.to_le_bytes());
    let cmd: u16 = (u16::from(rt & 0x1F) << 11) | (u16::from(sa & 0x1F) << 5) | 30;
    rec[8..10].copy_from_slice(&cmd.to_le_bytes());
    rec
}

/// `(RT, MSG)` columns of each data row of a decoded CSV.
fn csv_rt_msg(text: &str) -> Vec<(String, String)> {
    text.lines()
        .skip(1)
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let c: Vec<&str> = l.split(',').collect();
            (c[1].to_string(), c[2].to_string())
        })
        .collect()
}

/// Requirements: L1-OUT-003, L2-WRT-021
#[test]
fn decode_writes_rows_in_canonical_order() {
    let d = TempDir::new();
    // Three records at one instant, RTs deliberately descending on input.
    let bytes = [
        record_at(21, 3, 500),
        record_at(15, 7, 500),
        record_at(3, 11, 500),
    ]
    .concat();
    let input = d.write("in.mie", &bytes);
    let out = d.path().join("out.csv");
    let o = run([
        "decode",
        input.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
    ]);
    assert_eq!(exit_code(&o), 0);
    let text = std::fs::read_to_string(&out).unwrap();
    assert_eq!(
        csv_rt_msg(&text),
        vec![
            ("3".to_string(), "11R".to_string()),
            ("15".to_string(), "7R".to_string()),
            ("21".to_string(), "3R".to_string()),
        ],
        "decode must write equal-timestamp rows in ascending RT order"
    );
}

/// `--max-sort-group 1` is the documented escape hatch back to raw DDC capture
/// order for a vendor-CSV diff.
///
/// Requirements: L2-WRT-022, L3-WRT-003
#[test]
fn max_sort_group_one_restores_capture_order() {
    let d = TempDir::new();
    let bytes = [record_at(21, 3, 500), record_at(3, 11, 500)].concat();
    let input = d.write("in.mie", &bytes);
    let out = d.path().join("out.csv");
    let o = run([
        "decode",
        input.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--max-sort-group",
        "1",
    ]);
    assert_eq!(exit_code(&o), 0);
    let text = std::fs::read_to_string(&out).unwrap();
    assert_eq!(
        csv_rt_msg(&text),
        vec![
            ("21".to_string(), "3R".to_string()),
            ("3".to_string(), "11R".to_string()),
        ],
        "--max-sort-group 1 must leave capture order untouched"
    );
}

/// The `--flag=value` spelling is accepted, like every other valued flag.
///
/// Requirements: L3-WRT-003
#[test]
fn max_sort_group_accepts_equals_spelling() {
    let d = TempDir::new();
    let bytes = [record_at(21, 3, 500), record_at(3, 11, 500)].concat();
    let input = d.write("in.mie", &bytes);
    let out = d.path().join("out.csv");
    let o = run([
        "decode",
        input.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--max-sort-group=1",
    ]);
    assert_eq!(exit_code(&o), 0);
    let text = std::fs::read_to_string(&out).unwrap();
    assert_eq!(csv_rt_msg(&text).len(), 2);
}

/// Out-of-range and non-integer values are usage errors (exit 4), matching
/// `--detect-records`.
///
/// Requirements: L2-WRT-022, L3-WRT-003
#[test]
fn max_sort_group_rejects_invalid_values() {
    let d = TempDir::new();
    let input = d.write("in.mie", &one_valid_record());
    for bad in ["0", "1048577", "abc", "-1"] {
        let out = d.path().join(format!("out-{bad}.csv"));
        let o = run([
            "decode",
            input.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--max-sort-group",
            bad,
        ]);
        assert_eq!(
            exit_code(&o),
            4,
            "--max-sort-group {bad} must be a usage error"
        );
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert!(
            stderr.contains("max-sort-group"),
            "error text must name the flag, got: {stderr}"
        );
    }
}

/// The `[output] max_sort_group` TOML key drives the same behavior, and a CLI
/// flag overrides it (CLI > config > default).
///
/// Requirements: L2-WRT-022, L3-WRT-003, L1-CFG-001
#[test]
fn max_sort_group_config_key_and_cli_precedence() {
    let d = TempDir::new();
    let bytes = [record_at(21, 3, 500), record_at(3, 11, 500)].concat();
    let input = d.write("in.mie", &bytes);
    let cfg = d.write("cfg.toml", b"[output]\nmax_sort_group = 1\n");

    // Config alone: reordering disabled, so capture order survives.
    let out1 = d.path().join("out1.csv");
    let o1 = run([
        "--config",
        cfg.to_str().unwrap(),
        "decode",
        input.to_str().unwrap(),
        "-o",
        out1.to_str().unwrap(),
    ]);
    assert_eq!(exit_code(&o1), 0);
    assert_eq!(
        csv_rt_msg(&std::fs::read_to_string(&out1).unwrap())[0].0,
        "21",
        "config max_sort_group = 1 must disable reordering"
    );

    // CLI overrides the config back to a real cap, restoring canonical order.
    let out2 = d.path().join("out2.csv");
    let o2 = run([
        "--config",
        cfg.to_str().unwrap(),
        "decode",
        input.to_str().unwrap(),
        "-o",
        out2.to_str().unwrap(),
        "--max-sort-group",
        "4096",
    ]);
    assert_eq!(exit_code(&o2), 0);
    assert_eq!(
        csv_rt_msg(&std::fs::read_to_string(&out2).unwrap())[0].0,
        "3",
        "--max-sort-group must override the config value"
    );
}

/// An out-of-range value in TOML is a config error, not a silent clamp.
///
/// Requirements: L2-WRT-022, L3-WRT-003
#[test]
fn max_sort_group_toml_out_of_range_is_a_config_error() {
    let d = TempDir::new();
    let input = d.write("in.mie", &one_valid_record());
    let cfg = d.write("cfg.toml", b"[output]\nmax_sort_group = 0\n");
    let out = d.path().join("out.csv");
    let o = run([
        "--config",
        cfg.to_str().unwrap(),
        "decode",
        input.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
    ]);
    assert_ne!(exit_code(&o), 0, "an invalid config value must not succeed");
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(
        stderr.contains("max_sort_group"),
        "error text must name the key, got: {stderr}"
    );
}

/// A capped run degrades to arrival order with one WARN, rather than failing or
/// dropping rows.
///
/// Requirements: L2-WRT-022
#[test]
fn capped_run_warns_and_keeps_every_row() {
    let d = TempDir::new();
    // Four records at one instant with a cap of 2.
    let bytes = [
        record_at(21, 3, 500),
        record_at(15, 3, 500),
        record_at(9, 3, 500),
        record_at(3, 3, 500),
    ]
    .concat();
    let input = d.write("in.mie", &bytes);
    let out = d.path().join("out.csv");
    let o = run([
        "decode",
        input.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--max-sort-group",
        "2",
    ]);
    assert_eq!(exit_code(&o), 0);
    let text = std::fs::read_to_string(&out).unwrap();
    assert_eq!(
        csv_rt_msg(&text).len(),
        4,
        "no row may be dropped at the cap"
    );
    // Two cap-sized chunks of one run: one WARN each, naming the cap.
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert_eq!(
        stderr.matches("max_sort_group cap").count(),
        2,
        "one WARN per chunk that reached the cap, got: {stderr}"
    );

    // A cap of 1 is the "off" switch, not an overflow: rows in capture order,
    // and no WARN at all.
    let o = run([
        "decode",
        input.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--max-sort-group",
        "1",
    ]);
    assert_eq!(exit_code(&o), 0);
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(
        !stderr.contains("max_sort_group"),
        "a cap of 1 must not WARN, got: {stderr}"
    );
}

/// In separate error mode each output file is independently in canonical order.
///
/// Requirements: L1-OUT-003, L2-WRT-021
#[test]
fn canonical_order_holds_in_both_separate_mode_files() {
    let d = TempDir::new();
    // Clean rows out of order, plus an errored row, all at one instant.
    let bytes = [
        record_at(21, 3, 500),
        record_at(3, 11, 500),
        errored_record(),
    ]
    .concat();
    let input = d.write("in.mie", &bytes);
    let out = d.path().join("out.csv");
    let o = run([
        "decode",
        input.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--separate-errors",
    ]);
    assert_eq!(exit_code(&o), 0);
    let main = std::fs::read_to_string(&out).unwrap();
    assert_eq!(
        csv_rt_msg(&main),
        vec![
            ("3".to_string(), "11R".to_string()),
            ("21".to_string(), "3R".to_string()),
        ],
        "the main CSV must be in canonical order"
    );
}

/// `--help` advertises the flag, which is what the conformance suite's
/// `check_cli_surface` gate reads to compare the two CLIs' flag sets.
///
/// Requirements: L3-WRT-003
#[test]
fn decode_help_advertises_max_sort_group() {
    let out = run(["decode", "--help"]);
    assert_eq!(exit_code(&out), 0);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("--max-sort-group"),
        "decode --help must advertise --max-sort-group\n{stdout}"
    );
}

/// Requirements: L2-MRG-005, L3-WRT-004
#[test]
fn delta_scope_flag_and_config_key() {
    let d = TempDir::new();
    // Two files sharing RT20/SA5; A also holds RT15/SA11.
    let a = [
        record_at(15, 11, 100_000),
        record_at(20, 5, 100_000),
        record_at(15, 11, 300_000),
        record_at(20, 5, 300_000),
    ]
    .concat();
    let b = [record_at(20, 5, 200_000), record_at(20, 5, 400_000)].concat();
    let fa = d.write("a.mie", &a);
    let fb = d.write("b.mie", &b);

    // DELTA column of each row for the shared key, in output order.
    let shared_deltas = |csv: &str| -> Vec<String> {
        csv.lines()
            .skip(1)
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.split(',').map(str::to_string).collect::<Vec<_>>())
            .filter(|c| c[1] == "20" && c[2] == "5R")
            .map(|c| c[40].clone())
            .collect()
    };

    // Default (per-file): each file keeps its own 0.2s cadence.
    let out = d.path().join("default.csv");
    let o = run([
        "decode",
        fa.to_str().unwrap(),
        fb.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--no-mux",
    ]);
    assert_eq!(exit_code(&o), 0);
    let got = shared_deltas(&std::fs::read_to_string(&out).unwrap());
    assert_eq!(
        got,
        vec!["0.000000", "0.000000", "0.200000", "0.200000"],
        "default must be per-file"
    );

    // --delta-scope global: gaps compress across the merged timeline.
    let out2 = d.path().join("global.csv");
    let o = run([
        "decode",
        fa.to_str().unwrap(),
        fb.to_str().unwrap(),
        "-o",
        out2.to_str().unwrap(),
        "--no-mux",
        "--delta-scope",
        "global",
    ]);
    assert_eq!(exit_code(&o), 0);
    assert_eq!(
        shared_deltas(&std::fs::read_to_string(&out2).unwrap()),
        vec!["0.000000", "0.100000", "0.100000", "0.100000"]
    );

    // The config key drives it, and the CLI flag overrides the config.
    let cfg = d.write("cfg.toml", b"[merge]\ndelta_scope = \"global\"\n");
    let out3 = d.path().join("cfgglobal.csv");
    let o = run([
        "--config",
        cfg.to_str().unwrap(),
        "decode",
        fa.to_str().unwrap(),
        fb.to_str().unwrap(),
        "-o",
        out3.to_str().unwrap(),
        "--no-mux",
    ]);
    assert_eq!(exit_code(&o), 0);
    assert_eq!(
        shared_deltas(&std::fs::read_to_string(&out3).unwrap())[1],
        "0.100000",
        "config delta_scope = global must take effect"
    );

    let out4 = d.path().join("cliwins.csv");
    let o = run([
        "--config",
        cfg.to_str().unwrap(),
        "decode",
        fa.to_str().unwrap(),
        fb.to_str().unwrap(),
        "-o",
        out4.to_str().unwrap(),
        "--no-mux",
        "--delta-scope",
        "per-file",
    ]);
    assert_eq!(exit_code(&o), 0);
    assert_eq!(
        shared_deltas(&std::fs::read_to_string(&out4).unwrap())[1],
        "0.000000",
        "--delta-scope must override the config value"
    );
}

/// An unrecognized scope is a usage error from the CLI and a config error from
/// TOML, matching how the other named-enum options behave.
///
/// Requirements: L2-MRG-005, L3-WRT-004
#[test]
fn delta_scope_rejects_unknown_names() {
    let d = TempDir::new();
    let input = d.write("in.mie", &one_valid_record());
    let out = d.path().join("out.csv");
    let o = run([
        "decode",
        input.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--delta-scope",
        "per_file",
    ]);
    assert_eq!(
        exit_code(&o),
        4,
        "an unknown --delta-scope is a usage error"
    );
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(stderr.contains("delta-scope"), "got: {stderr}");

    let cfg = d.write("bad.toml", b"[merge]\ndelta_scope = \"whole\"\n");
    let out2 = d.path().join("out2.csv");
    let o = run([
        "--config",
        cfg.to_str().unwrap(),
        "decode",
        input.to_str().unwrap(),
        "-o",
        out2.to_str().unwrap(),
    ]);
    assert_ne!(exit_code(&o), 0);
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(stderr.contains("delta_scope"), "got: {stderr}");
}

/// `--help` advertises the flag, which the conformance `check_cli_surface` gate
/// compares against the Python CLI.
///
/// Requirements: L3-WRT-004
#[test]
fn decode_help_advertises_delta_scope() {
    let out = run(["decode", "--help"]);
    assert_eq!(exit_code(&out), 0);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("--delta-scope"), "{stdout}");
}

// -- v3.0.0 timestamp rendering (L2-WRT-025 / L2-WRT-026 / L2-CLI-018/019) --

/// The default decode must be byte-identical to what pre-v3.0.0 emitted --
/// that is the whole point of `doy` being the default (L1-OUT-004), and it is
/// what keeps a no-flag decode diffable against vendor CSV.
///
/// Requirements: L2-WRT-011, L2-WRT-025
#[test]
fn default_rendering_is_unchanged_day_of_year() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let out = run(["decode", input.to_str().unwrap()]);
    assert_eq!(exit_code(&out), 0);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let row = stdout.lines().nth(1).expect("a data row");
    assert!(
        row.starts_with("192:15:54:50.456225,"),
        "default rendering changed: {row}"
    );
}

/// The same instant renders one day apart either side of a leap day, which is
/// the whole reason a calendar rendering needs a year.
///
/// Requirements: L2-WRT-025, L2-WRT-026
#[test]
fn calendar_renderings_resolve_day_of_year_against_the_given_year() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let path = input.to_str().unwrap();

    let cases = [
        ("iso", "2026", None, "2026-07-11T15:54:50.456225Z"),
        ("iso", "2024", None, "2024-07-10T15:54:50.456225Z"),
        ("dom", "2026", None, "11:15:54:50.456225"),
        ("dom", "2024", None, "10:15:54:50.456225"),
        (
            "iso",
            "2026",
            Some("--utc-offset=-05:00"),
            "2026-07-11T15:54:50.456225-05:00",
        ),
        (
            "iso",
            "2026",
            Some("--utc-offset=+05:30"),
            "2026-07-11T15:54:50.456225+05:30",
        ),
    ];

    for (format, year, extra, expected) in cases {
        let mut args = vec![
            "decode",
            path,
            "--output-time-format",
            format,
            "--year",
            year,
        ];
        if let Some(flag) = extra {
            args.push(flag);
        }
        let out = run(&args);
        assert_eq!(exit_code(&out), 0, "{format} {year} {extra:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let row = stdout.lines().nth(1).expect("a data row");
        assert!(
            row.starts_with(&format!("{expected},")),
            "{format} {year} {extra:?} rendered {row}"
        );
    }
}

/// A calendar rendering with no year from either source is refused before the
/// output is opened, and the diagnostic names BOTH ways to supply one
/// (L2-WRT-026 clause 1).
///
/// Requirements: L2-WRT-026, L2-CLI-018
#[test]
fn calendar_rendering_without_a_year_is_a_usage_error() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());

    for format in ["iso", "dom"] {
        let output = tmp.path().join(format!("out-{format}.csv"));
        let out = run([
            std::ffi::OsStr::new("decode"),
            input.as_os_str(),
            std::ffi::OsStr::new("-o"),
            output.as_os_str(),
            std::ffi::OsStr::new("--output-time-format"),
            std::ffi::OsStr::new(format),
        ]);
        assert_eq!(exit_code(&out), 4, "{format} without a year must be usage");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("--year"), "must name the flag\n{stderr}");
        assert!(
            stderr.contains("[output] year"),
            "must name the config key too\n{stderr}"
        );
        assert!(
            !output.exists(),
            "nothing may be written when the year is missing"
        );
    }
}

/// `doy` never needs a year, so nothing an operator runs today starts asking
/// for one, even with a year sitting in a site config (L2-WRT-026 clause 5).
///
/// Requirements: L2-WRT-026
#[test]
fn doy_ignores_year_and_offset_rather_than_rejecting_them() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let out = run([
        "decode",
        input.to_str().unwrap(),
        "--output-time-format",
        "doy",
        "--year",
        "2024",
        "--utc-offset=-05:00",
    ]);
    assert_eq!(exit_code(&out), 0);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let row = stdout.lines().nth(1).expect("a data row");
    assert!(
        row.starts_with("192:15:54:50.456225,"),
        "an inert year/offset must not change doy: {row}"
    );
}

/// Both new value-taking flags are range-checked at parse time, so a bad value
/// is a usage error rather than a malformed cell far into the output.
///
/// Requirements: L2-CLI-018
#[test]
fn new_flag_values_are_validated_at_parse_time() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let path = input.to_str().unwrap();

    let bad = [
        ("--output-time-format", "elapsed"),
        ("--output-time-format", ""),
        ("--year", "0"),
        ("--year", "10000"),
        ("--year", "-1"),
        ("--year", "twenty"),
        ("--utc-offset", "+24:00"),
        ("--utc-offset", "+05:60"),
        ("--utc-offset", "+5:00"),
        ("--utc-offset", "0500"),
        ("--utc-offset", "PST"),
    ];

    for (flag, value) in bad {
        let out = run(["decode", path, flag, value]);
        assert_eq!(exit_code(&out), 4, "{flag} {value:?} should be rejected");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(flag),
            "the diagnostic should name {flag}\n{stderr}"
        );
    }
}

/// `--time-format` was split in v3.0.0. Unlike `--inline-errors` it has a
/// successor -- two of them -- so the diagnostic must say which is which. That
/// is the one question a generic "unknown option" cannot answer (L2-CLI-019).
///
/// Requirements: L2-CLI-019
#[test]
fn retired_time_format_flag_names_both_replacements() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let output = tmp.path().join("out.csv");

    // Both the space-separated and the joined spelling land on the arm.
    for spelling in ["--time-format", "--time-format=irig"] {
        let out = run([
            std::ffi::OsStr::new("decode"),
            input.as_os_str(),
            std::ffi::OsStr::new("-o"),
            output.as_os_str(),
            std::ffi::OsStr::new(spelling),
            std::ffi::OsStr::new("irig"),
        ]);
        assert_eq!(exit_code(&out), 4, "{spelling} must be a usage error");
        let stderr = String::from_utf8_lossy(&out.stderr);
        for expected in [
            "--time-format",
            "--input-time-format",
            "--output-time-format",
        ] {
            assert!(
                stderr.contains(expected),
                "{spelling}: diagnostic should mention {expected}\n{stderr}"
            );
        }
        assert!(!output.exists(), "no output on a retired-flag usage error");
    }
}

/// Every new flag must appear in `decode --help`: the cross-implementation
/// parity gate scrapes help text, so a flag the parser accepts but help does
/// not advertise fails the conformance run.
///
/// Requirements: L2-CLI-018
#[test]
fn decode_help_advertises_the_timestamp_flags() {
    let out = run(["decode", "--help"]);
    assert_eq!(exit_code(&out), 0);
    let stdout = String::from_utf8_lossy(&out.stdout);
    for flag in [
        "--input-time-format",
        "--output-time-format",
        "--year",
        "--utc-offset",
    ] {
        assert!(
            stdout.contains(flag),
            "help must advertise {flag}\n{stdout}"
        );
    }
}

/// The day-of-year advisory follows the rendering: `INFO` under `doy`, where a
/// skewed day is visibly a day number, and `WARNING` under a calendar
/// rendering, where the same skew is resolved into something that reads as a
/// fact. The opt-out silences it either way.
///
/// Requirements: L2-LOG-001, L2-LOG-002
#[test]
fn day_of_year_advisory_escalates_under_a_calendar_rendering() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let path = input.to_str().unwrap();

    // `doy` at the default level: silent (the advisory is INFO).
    let quiet = run(["decode", path]);
    let quiet_err = String::from_utf8_lossy(&quiet.stderr);
    assert!(
        !quiet_err.contains("day-of-year"),
        "the advisory must stay out of a default doy decode\n{quiet_err}"
    );

    // `doy` at INFO: present, and at INFO.
    let info = run(["--log-level", "INFO", "decode", path]);
    let info_err = String::from_utf8_lossy(&info.stderr);
    let advisory = info_err
        .lines()
        .find(|line| line.contains("day-of-year"))
        .unwrap_or_else(|| panic!("expected the advisory at INFO\n{info_err}"));
    assert!(advisory.contains("INFO"), "expected INFO, got: {advisory}");

    // A calendar rendering at the DEFAULT level: present, and at WARN.
    let calendar = run([
        "decode",
        path,
        "--output-time-format",
        "iso",
        "--year",
        "2026",
    ]);
    assert_eq!(exit_code(&calendar), 0);
    let calendar_err = String::from_utf8_lossy(&calendar.stderr);
    let escalated = calendar_err
        .lines()
        .find(|line| line.contains("day-of-year"))
        .unwrap_or_else(|| panic!("expected the advisory at the default level\n{calendar_err}"));
    assert!(
        escalated.contains("WARN"),
        "expected WARN under a calendar rendering, got: {escalated}"
    );

    // The opt-out still wins, under the calendar rendering too.
    let opted_out = run([
        "--no-irig-day-advisory",
        "decode",
        path,
        "--output-time-format",
        "iso",
        "--year",
        "2026",
    ]);
    let opted_out_err = String::from_utf8_lossy(&opted_out.stderr);
    assert!(
        !opted_out_err.contains("day-of-year"),
        "the opt-out must suppress it at every level and rendering\n{opted_out_err}"
    );
}

/// A file name that is not valid Unicode: a lone `0xFF` byte on POSIX, an
/// unpaired surrogate on Windows. Both are legal names on their platform, and
/// neither survives conversion to a Rust `String`.
fn non_utf8_name(stem: &str, ext: &str) -> std::ffi::OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let mut bytes = stem.as_bytes().to_vec();
        bytes.push(0xFF);
        bytes.extend_from_slice(ext.as_bytes());
        std::ffi::OsString::from_vec(bytes)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        let mut wide: Vec<u16> = stem.encode_utf16().collect();
        wide.push(0xD800);
        wide.extend(ext.encode_utf16());
        std::ffi::OsString::from_wide(&wide)
    }
}

/// Requirements: L2-CLI-021
///
/// A recording, an output and a config whose names are not UTF-8 are named
/// on the command line and used as given -- `decode`, `count` and `dump`,
/// with `--output` both space-separated and `=`-joined. `main` used to collect
/// `std::env::args()`, which panics (exit 101) on the first such argument; the
/// C++ CLI decoded the same file.
#[test]
fn non_utf8_path_arguments_are_used_as_given() {
    let tmp = TempDir::new();
    let mut bytes = one_valid_record();
    bytes.extend(one_valid_record());
    let input = tmp.path().join(non_utf8_name("in", ".mie"));
    std::fs::write(&input, &bytes).unwrap();
    let config = tmp.path().join(non_utf8_name("cfg", ".toml"));
    std::fs::write(&config, b"[decode]\nstrict = false\n").unwrap();

    let output = tmp.path().join(non_utf8_name("out", ".csv"));
    let out = run([
        std::ffi::OsStr::new("--config"),
        config.as_os_str(),
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 0);
    let text = std::fs::read_to_string(&output).expect("the output is written under its own name");
    assert_eq!(csv_rt_msg(&text).len(), 2);

    let joined = tmp.path().join(non_utf8_name("joined", ".csv"));
    let mut flag = std::ffi::OsString::from("--output=");
    flag.push(joined.as_os_str());
    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        flag.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 0);
    assert!(
        joined.exists(),
        "the =-joined form keeps the name's bytes too"
    );

    let out = run([std::ffi::OsStr::new("count"), input.as_os_str()]);
    assert_eq!(exit_code(&out), 0);
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "2");

    let out = run([
        std::ffi::OsStr::new("dump"),
        input.as_os_str(),
        std::ffi::OsStr::new("--records"),
        std::ffi::OsStr::new("1"),
    ]);
    assert_eq!(exit_code(&out), 0);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Record #0"),
        "dump reads the file it was given"
    );
}

/// Requirements: L2-CLI-014, L2-CLI-021
///
/// Only a path may be non-UTF-8. Any other value that is not is a usage error
/// -- not a panic, and not the escaped text silently used as a pattern or a
/// delimiter -- and every message that quotes such an argument is ASCII.
#[test]
fn non_utf8_non_path_values_are_usage_errors() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let bad = non_utf8_name("x", "");
    for flag in ["--glob", "--mux-delimiter", "--year", "--log-level"] {
        let out = if flag == "--log-level" {
            run([
                std::ffi::OsStr::new(flag),
                bad.as_os_str(),
                std::ffi::OsStr::new("count"),
                input.as_os_str(),
            ])
        } else {
            run([
                std::ffi::OsStr::new("decode"),
                input.as_os_str(),
                std::ffi::OsStr::new(flag),
                bad.as_os_str(),
            ])
        };
        assert_eq!(exit_code(&out), 4, "{flag}");
        assert!(out.stderr.is_ascii(), "{flag}: stderr must be ASCII");
    }

    // A non-UTF-8 token where a subcommand is expected is quoted in its
    // escaped, ASCII form.
    let out = run([bad.as_os_str()]);
    assert_eq!(exit_code(&out), 4);
    assert!(out.stderr.is_ascii());
    let stderr = String::from_utf8_lossy(&out.stderr);
    #[cfg(unix)]
    assert!(stderr.contains("xFF"), "{stderr}");
    #[cfg(windows)]
    assert!(stderr.contains("u{d800}"), "{stderr}");

    // As a positional it is a path: a missing file is the ordinary runtime
    // failure (exit 1), not a panic.
    let out = run([
        std::ffi::OsStr::new("decode"),
        bad.as_os_str(),
        std::ffi::OsStr::new("-o"),
        tmp.path().join("out.csv").as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 1);
}

/// `--threads` changes how many threads render rows, never the rows: a
/// recording several batches long decodes to byte-identical output at every
/// count, inline to stdout and split into two files alike.
/// Requirements: L2-WRT-027
#[test]
fn threads_never_change_the_output() {
    let tmp = TempDir::new();
    let mut bytes = Vec::new();
    for i in 0..9_000u16 {
        if i % 50 == 7 {
            bytes.extend_from_slice(&errored_record());
        }
        let mut r = one_valid_record();
        r[10..12].copy_from_slice(&i.to_le_bytes());
        bytes.extend_from_slice(&r);
    }
    let input = tmp.write("big.mie", &bytes);

    let mut inline = Vec::new();
    let mut split = Vec::new();
    for threads in ["0", "1", "3", "16"] {
        let out = run([
            std::ffi::OsStr::new("decode"),
            input.as_os_str(),
            std::ffi::OsStr::new("--threads"),
            std::ffi::OsStr::new(threads),
        ]);
        assert_eq!(exit_code(&out), 0, "inline --threads {threads}");
        inline.push(out.stdout);

        let dest = tmp.path().join(format!("t{threads}.csv"));
        let out = run([
            std::ffi::OsStr::new("decode"),
            input.as_os_str(),
            std::ffi::OsStr::new("--separate-errors"),
            std::ffi::OsStr::new("--threads"),
            std::ffi::OsStr::new(threads),
            std::ffi::OsStr::new("-o"),
            dest.as_os_str(),
        ]);
        assert_eq!(exit_code(&out), 0, "split --threads {threads}");
        let errors = tmp.path().join(format!("t{threads}_errors.csv"));
        split.push((
            std::fs::read(&dest).unwrap(),
            std::fs::read(&errors).unwrap(),
        ));
    }
    assert_eq!(data_row_count(&String::from_utf8_lossy(&inline[0])), 9_180);
    assert!(inline.iter().all(|o| *o == inline[0]));
    assert!(split.iter().all(|s| *s == split[0]));
    assert_ne!(split[0].1, Vec::<u8>::new());
}

/// An out-of-range `--threads` is a usage error, not a clamp.
/// Requirements: L2-WRT-027, L2-CLI-015
#[test]
fn threads_out_of_range_is_a_usage_error() {
    let tmp = TempDir::new();
    let input = tmp.write("one.mie", &one_valid_record());
    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--threads"),
        std::ffi::OsStr::new("17"),
    ]);
    assert_eq!(exit_code(&out), 4);
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid --threads: 17"));
}

// ── Standard input (L2-CLI-023) ─────────────────────────────────────

/// Run the binary with `stdin` piped in, from a thread so a large input
/// cannot deadlock against a full stdout pipe.
fn run_with_stdin<I, S>(args: I, stdin: &[u8]) -> Output
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut child = Command::new(BIN)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("failed to spawn aero1553 binary");
    let mut pipe = child.stdin.take().unwrap();
    let bytes = stdin.to_vec();
    let feeder = std::thread::spawn(move || {
        // A child that refuses its input closes the pipe early; that is a
        // result to assert on, not a test failure.
        let _ = pipe.write_all(&bytes);
    });
    let out = child.wait_with_output().unwrap();
    feeder.join().unwrap();
    out
}

/// Records with distinct data, IRIG timestamps rising, and an errored record
/// and a junk gap in the middle -- so the stdin path is exercised through
/// recovery and error rows, not just clean records.
fn varied_recording(n: u32) -> Vec<u8> {
    let mut data = Vec::new();
    for i in 0..n {
        let mut r = one_valid_record();
        r[10..14].copy_from_slice(&i.to_le_bytes());
        data.extend_from_slice(&r);
        if i == n / 2 {
            data.extend_from_slice(&errored_record());
            data.extend(std::iter::repeat_n(0xFF, 64));
        }
    }
    data
}

/// Requirements: L2-CLI-023
#[test]
fn decode_stdin_writes_the_same_csv_as_the_file() {
    let tmp = TempDir::new();
    let data = varied_recording(5_000); // ~360 KB: more than one read window
    let input = tmp.write("rec.mie", &data);
    let from_file = tmp.path().join("file.csv");
    let from_stdin = tmp.path().join("stdin.csv");

    let a = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("-o"),
        from_file.as_os_str(),
    ]);
    let b = run_with_stdin(
        [
            std::ffi::OsStr::new("decode"),
            std::ffi::OsStr::new("-"),
            std::ffi::OsStr::new("-o"),
            from_stdin.as_os_str(),
        ],
        &data,
    );
    assert_eq!(exit_code(&a), exit_code(&b));
    assert_eq!(
        std::fs::read(&from_file).unwrap(),
        std::fs::read(&from_stdin).unwrap()
    );

    // And to stdout, the other destination.
    let c = run_with_stdin(["decode", "-"], &data);
    assert_eq!(exit_code(&c), exit_code(&a));
    assert_eq!(c.stdout, std::fs::read(&from_file).unwrap());
}

/// Requirements: L2-CLI-023
#[test]
fn count_stdin_counts_what_the_file_counts() {
    let tmp = TempDir::new();
    let data = varied_recording(300);
    let input = tmp.write("rec.mie", &data);
    let a = run([std::ffi::OsStr::new("count"), input.as_os_str()]);
    let b = run_with_stdin(["count", "-"], &data);
    assert_eq!(exit_code(&a), 0);
    assert_eq!(exit_code(&b), 0);
    assert_eq!(a.stdout, b.stdout);
    assert!(String::from_utf8_lossy(&b.stderr).contains("<stdin>"));
}

/// Requirements: L2-CLI-023
#[test]
fn stdin_errors_match_the_file_errors() {
    let tmp = TempDir::new();
    // Empty, not a recording, and a lone truncated record (strict).
    for (data, strict) in [
        (Vec::new(), false),
        (b"this is not a recording".to_vec(), false),
        (one_valid_record()[..40].to_vec(), true),
    ] {
        let input = tmp.write("case.mie", &data);
        let mut file_args = vec![std::ffi::OsString::from("decode")];
        let mut stdin_args = file_args.clone();
        file_args.push(input.clone().into_os_string());
        stdin_args.push("-".into());
        if strict {
            file_args.push("--strict".into());
            stdin_args.push("--strict".into());
        }
        let a = run(&file_args);
        let b = run_with_stdin(&stdin_args, &data);
        assert_eq!(exit_code(&a), exit_code(&b), "{data:?}");
        assert_ne!(exit_code(&a), 0);
        let file_err =
            String::from_utf8_lossy(&a.stderr).replace(&input.display().to_string(), "<stdin>");
        assert_eq!(file_err, String::from_utf8_lossy(&b.stderr), "{data:?}");
    }
}

/// Requirements: L2-CLI-023
#[test]
fn stdin_must_be_the_only_input_and_dump_refuses_it() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let rec = one_valid_record();
    for args in [
        vec![
            std::ffi::OsString::from("decode"),
            "-".into(),
            input.clone().into_os_string(),
        ],
        vec!["decode".into(), "-".into(), "-".into()],
        vec!["count".into(), "-".into(), "-".into()],
        vec!["dump".into(), "-".into()],
    ] {
        let out = run_with_stdin(&args, &rec);
        assert_eq!(exit_code(&out), 4, "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
    }
}

/// Requirements: L2-CLI-016, L2-CLI-023
#[test]
fn after_end_of_options_a_dash_is_a_file_named_dash() {
    let tmp = TempDir::new();
    tmp.write("-", &one_valid_record());
    let out = Command::new(BIN)
        .current_dir(tmp.path())
        .args(["count", "--", "-"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(exit_code(&out), 0);
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");
}

/// Requirements: L2-CLI-023, L2-WRT-014
#[test]
fn stdin_is_not_checked_for_an_input_output_collision() {
    // There is no input path; `--no-clobber` still guards the destination.
    let tmp = TempDir::new();
    let dest = tmp.write("out.csv", b"keep me");
    let out = run_with_stdin(
        [
            std::ffi::OsStr::new("decode"),
            std::ffi::OsStr::new("-"),
            std::ffi::OsStr::new("--no-clobber"),
            std::ffi::OsStr::new("-o"),
            dest.as_os_str(),
        ],
        &one_valid_record(),
    );
    assert_ne!(exit_code(&out), 0);
    assert_eq!(std::fs::read(&dest).unwrap(), b"keep me");
}

/// A recording holding 0x1A (Ctrl-Z, an old end-of-file mark on Windows) and
/// CR and LF, so a shell that treats any byte as text fails the comparison.
fn recording_for_shells() -> Vec<u8> {
    let data = varied_recording(400);
    assert!(data.contains(&0x1A) && data.contains(&b'\r') && data.contains(&b'\n'));
    data
}

/// The reference CSV for `data`, decoded from a file.
fn csv_from_file(tmp: &TempDir, data: &[u8]) -> Vec<u8> {
    let input = tmp.write("ref.mie", data);
    let out = run([std::ffi::OsStr::new("decode"), input.as_os_str()]);
    assert_eq!(exit_code(&out), 0);
    out.stdout
}

/// Requirements: L2-CLI-023
#[cfg(unix)]
#[test]
fn shell_pipe_and_redirect_feed_stdin() {
    let tmp = TempDir::new();
    let data = recording_for_shells();
    let want = csv_from_file(&tmp, &data);
    let input = tmp.write("rec.mie", &data);
    for script in [
        format!("cat '{}' | '{BIN}' decode -", input.display()),
        format!("'{BIN}' decode - < '{}'", input.display()),
    ] {
        let out = Command::new("sh").args(["-c", &script]).output().unwrap();
        assert_eq!(exit_code(&out), 0, "{script}");
        assert!(
            out.stdout == want,
            "{script}: output differs from the file decode"
        );
    }
}

/// Requirements: L2-CLI-023
#[cfg(windows)]
#[test]
fn cmd_pipe_and_redirect_feed_stdin() {
    use std::os::windows::process::CommandExt as _;
    let tmp = TempDir::new();
    let data = recording_for_shells();
    let want = csv_from_file(&tmp, &data);
    let input = tmp.write("rec.mie", &data);
    for script in [
        format!("type \"{}\" | \"{BIN}\" decode -", input.display()),
        format!("\"{BIN}\" decode - < \"{}\"", input.display()),
    ] {
        // `/S /C "..."`: cmd strips exactly the outer quotes, so the quoted
        // paths inside survive.
        let out = Command::new("cmd")
            .raw_arg(format!("/S /C \"{script}\""))
            .output()
            .unwrap();
        assert_eq!(exit_code(&out), 0, "{script}");
        assert!(
            out.stdout == want,
            "{script}: output differs from the file decode"
        );
    }
}

/// Requirements: L2-CLI-023
///
/// PowerShell 7.4 and later pass bytes unchanged between two native commands.
/// Windows PowerShell 5.1 re-encodes them as text, which corrupts a recording;
/// the user guide says so, and this test pins the supported case.
#[cfg(windows)]
#[test]
fn powershell_7_pipe_feeds_stdin() {
    let tmp = TempDir::new();
    let data = recording_for_shells();
    let want = csv_from_file(&tmp, &data);
    let input = tmp.write("rec.mie", &data);
    let out_csv = tmp.path().join("out.csv");
    let script = format!(
        "cmd /c type '{}' | & '{BIN}' decode - -o '{}'; exit $LASTEXITCODE",
        input.display(),
        out_csv.display()
    );
    let Ok(out) = Command::new("pwsh")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
    else {
        eprintln!("SKIP powershell_7_pipe_feeds_stdin: pwsh is not installed");
        return;
    };
    assert_eq!(
        exit_code(&out),
        0,
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        std::fs::read(&out_csv).unwrap() == want,
        "output differs from the file decode"
    );
}

// ── Fixed MUX value (L2-WRT-028) ─────────────────────────────────────

/// The MUX column of each data row.
fn mux_column(csv: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(csv);
    let mut lines = text.lines();
    let header: Vec<&str> = lines.next().unwrap().split(',').collect();
    let at = header.iter().position(|h| *h == "MUX").unwrap();
    lines
        .map(|l| l.split(',').nth(at).unwrap_or("").to_string())
        .collect()
}

/// Requirements: L2-WRT-028
#[test]
fn mux_value_labels_every_row_from_a_file_or_stdin() {
    let tmp = TempDir::new();
    let data = varied_recording(20);
    let input = tmp.write("a.b.c.d.R7.mie", &data);
    let by_name = run([std::ffi::OsStr::new("decode"), input.as_os_str()]);
    assert!(mux_column(&by_name.stdout).iter().all(|m| m == "R7"));
    let fixed = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--mux-value"),
        std::ffi::OsStr::new("FIXED"),
    ]);
    assert_eq!(exit_code(&fixed), 0);
    let muxes = mux_column(&fixed.stdout);
    assert!(
        !muxes.is_empty() && muxes.iter().all(|m| m == "FIXED"),
        "{muxes:?}"
    );
    let piped = run_with_stdin(["decode", "-", "--mux-value", "FIXED"], &data);
    assert_eq!(piped.stdout, fixed.stdout);
}

/// Requirements: L2-WRT-028
#[test]
fn mux_value_is_refused_on_a_merge_from_either_source() {
    let tmp = TempDir::new();
    let a = tmp.write("a.mie", &one_valid_record());
    let b = tmp.write("b.mie", &one_valid_record());
    let config = tmp.write("site.toml", b"[mux]\nvalue = \"CFG\"\n");
    let cli = run([
        std::ffi::OsStr::new("decode"),
        a.as_os_str(),
        b.as_os_str(),
        std::ffi::OsStr::new("--mux-value"),
        std::ffi::OsStr::new("X"),
    ]);
    assert_eq!(exit_code(&cli), 4);
    assert!(String::from_utf8_lossy(&cli.stderr).contains("--mux-value"));
    let configured = run([
        std::ffi::OsStr::new("--config"),
        config.as_os_str(),
        std::ffi::OsStr::new("decode"),
        a.as_os_str(),
        b.as_os_str(),
    ]);
    assert_eq!(exit_code(&configured), 4);
    assert!(String::from_utf8_lossy(&configured.stderr).contains("[mux] value"));
    assert!(
        configured.stdout.is_empty(),
        "a refused merge writes nothing"
    );
}

// ── Data after the end-of-records terminator (L2-RDR-022) ───────────

const AFTER_TERMINATOR: &str = "data after the end-of-records terminator";

/// Clean records with distinct data: no errors and no junk, so strict mode
/// passes it.
fn clean_recording(n: u32) -> Vec<u8> {
    let mut data = Vec::new();
    for i in 0..n {
        let mut r = one_valid_record();
        r[10..14].copy_from_slice(&i.to_le_bytes());
        data.extend_from_slice(&r);
    }
    data
}

/// Requirements: L2-RDR-022
#[test]
fn data_after_the_terminator_is_reported_not_silently_dropped() {
    let tmp = TempDir::new();
    let first = clean_recording(10);
    let mut joined = first.clone();
    joined.extend_from_slice(&[0, 0]); // the first recording's terminator
    joined.extend_from_slice(&clean_recording(5)); // a second recording
    let input = tmp.write("joined.mie", &joined);
    let alone = run_with_stdin(["decode", "-"], &first);
    let out = run([std::ffi::OsStr::new("decode"), input.as_os_str()]);
    assert_eq!(exit_code(&out), 0, "a warning, not an error");
    assert_eq!(out.stdout, alone.stdout, "rows are the first recording's");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains(AFTER_TERMINATOR), "{err}");
    assert!(err.contains("pass them as separate inputs"), "{err}");
    // Strict mode warns the same and does not fail.
    let strict = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--strict"),
    ]);
    assert_eq!(exit_code(&strict), 0);
    assert!(String::from_utf8_lossy(&strict.stderr).contains(AFTER_TERMINATOR));
    // And from a pipe, with the same words.
    let piped = run_with_stdin(["decode", "-"], &joined);
    assert!(String::from_utf8_lossy(&piped.stderr).contains(AFTER_TERMINATOR));
}

/// Requirements: L2-RDR-022
#[test]
fn zero_padding_or_data_past_the_scan_limit_is_not_reported() {
    let mut padded = varied_recording(10);
    padded.extend_from_slice(&[0, 0]);
    padded.extend(std::iter::repeat_n(0u8, 5000));
    let out = run_with_stdin(["decode", "-"], &padded);
    assert_eq!(exit_code(&out), 0);
    assert!(!String::from_utf8_lossy(&out.stderr).contains(AFTER_TERMINATOR));
    // A non-zero byte more than 1 MiB of zeros past the terminator is beyond
    // the scan, which is bounded so a padded file does not cost a full read.
    padded.extend(std::iter::repeat_n(0u8, 1 << 20));
    padded.push(0xFF);
    let far = run_with_stdin(["decode", "-"], &padded);
    assert_eq!(exit_code(&far), 0);
    assert!(!String::from_utf8_lossy(&far.stderr).contains(AFTER_TERMINATOR));
}

// ── Printing text from outside (L2-CLI-025) ──────────────────────────

/// `s` with a non-ASCII character built at run time: a source literal holding
/// one would trip the shipped-literal ASCII gate.
fn e_acute() -> String {
    char::from_u32(0xE9).unwrap().to_string()
}

fn all_ascii_printable_lines(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|&b| b == b'\n' || (0x20..=0x7E).contains(&b))
}

/// Requirements: L2-CLI-014, L2-CLI-025
#[test]
fn a_non_ascii_file_name_is_escaped_in_every_message() {
    let tmp = TempDir::new();
    let missing = tmp.path().join(format!("caf{}.mie", e_acute()));
    let out = run([std::ffi::OsStr::new("decode"), missing.as_os_str()]);
    assert_eq!(exit_code(&out), 1);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("caf\\u{e9}.mie"), "{err}");
    assert!(all_ascii_printable_lines(&out.stderr), "{err}");

    // A warning naming the file (data after the terminator, L2-RDR-022).
    let mut joined = one_valid_record();
    joined.extend_from_slice(&[0, 0, 0x41, 0x41]);
    let warned = tmp.write(&format!("joined {}.mie", e_acute()), &joined);
    let out = run([std::ffi::OsStr::new("decode"), warned.as_os_str()]);
    assert_eq!(exit_code(&out), 0);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("joined \\u{e9}.mie: data after"), "{err}");
    assert!(all_ascii_printable_lines(&out.stderr), "{err}");

    // dump's File line is on stdout, which is ASCII too.
    let named = tmp.write(&format!("caf{}.mie", e_acute()), &one_valid_record());
    let out = run([std::ffi::OsStr::new("dump"), named.as_os_str()]);
    assert_eq!(exit_code(&out), 0);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.starts_with("File: caf\\u{e9}.mie ("), "{text}");
    assert!(all_ascii_printable_lines(&out.stdout), "{text}");
}

/// Requirements: L2-CLI-025
#[cfg(unix)]
#[test]
fn a_newline_in_a_file_name_cannot_forge_a_log_line() {
    let tmp = TempDir::new();
    let forged = tmp.path().join("a\nERROR [aero1553::cli] forged line.mie");
    let out = run([std::ffi::OsStr::new("decode"), forged.as_os_str()]);
    assert_eq!(exit_code(&out), 1);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !err.lines()
            .any(|l| l.starts_with("ERROR [aero1553::cli] forged")),
        "a file name started a line of its own:\n{err}"
    );
    assert!(
        err.contains("a\\u{a}ERROR [aero1553::cli] forged line.mie"),
        "{err}"
    );
}

/// Requirements: L2-CLI-025
#[cfg(unix)]
#[test]
fn a_file_name_byte_that_is_not_utf8_is_shown_as_itself() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = TempDir::new();
    let name = std::ffi::OsStr::from_bytes(b"bad\xFFname.mie");
    let path = tmp.path().join(name);
    std::fs::write(&path, one_valid_record()).unwrap();
    let out = run([std::ffi::OsStr::new("dump"), path.as_os_str()]);
    assert_eq!(exit_code(&out), 0);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.starts_with("File: bad\\xFFname.mie ("), "{text}");
}

/// The terminator in the last few bytes, where fewer than a record's worth
/// remain: the short-tail path once stopped there without looking past it.
/// Requirements: L2-RDR-022
#[test]
fn data_after_a_terminator_in_the_short_tail_is_reported() {
    let mut short = clean_recording(3);
    short.extend_from_slice(&[0, 0, 0x41, 0x41]); // terminator, then 2 bytes
    let out = run_with_stdin(["decode", "-"], &short);
    assert_eq!(exit_code(&out), 0);
    assert!(String::from_utf8_lossy(&out.stderr).contains(AFTER_TERMINATOR));

    let mut padded = clean_recording(3);
    padded.extend_from_slice(&[0, 0, 0, 0]); // terminator, then zeros
    let out = run_with_stdin(["decode", "-"], &padded);
    assert!(!String::from_utf8_lossy(&out.stderr).contains(AFTER_TERMINATOR));
}

// ── Parquet output (L2-WRT-029) ──────────────────────────────────────

/// A Parquet file: the magic at both ends, which a reader checks first.
#[cfg(feature = "parquet")]
fn is_parquet(bytes: &[u8]) -> bool {
    bytes.len() > 8 && bytes.starts_with(b"PAR1") && bytes.ends_with(b"PAR1")
}

/// `--format parquet -o` writes a Parquet file, from a file or from standard
/// input, and the config file's `output.format` selects it too.
/// Requirements: L1-OUT-005, L2-WRT-029, L2-CLI-023
#[cfg(feature = "parquet")]
#[test]
fn decode_format_parquet_writes_a_parquet_file() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let output = tmp.path().join("out.parquet");
    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--format"),
        std::ffi::OsStr::new("parquet"),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 0);
    assert!(is_parquet(&std::fs::read(&output).unwrap()));

    // Standard input decodes to a Parquet file as to a CSV.
    let from_stdin = tmp.path().join("stdin.parquet");
    let mut child = Command::new(BIN)
        .args([
            std::ffi::OsStr::new("decode"),
            std::ffi::OsStr::new("-"),
            std::ffi::OsStr::new("--format=parquet"),
            std::ffi::OsStr::new("-o"),
            from_stdin.as_os_str(),
        ])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&one_valid_record())
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(
        std::fs::read(&from_stdin).unwrap(),
        std::fs::read(&output).unwrap()
    );

    // The config file's key selects it as well.
    let config = tmp.write("p.toml", b"[output]\nformat = \"parquet\"\n");
    let from_config = tmp.path().join("config.parquet");
    let out = run([
        std::ffi::OsStr::new("--config"),
        config.as_os_str(),
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("-o"),
        from_config.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 0);
    assert_eq!(
        std::fs::read(&from_config).unwrap(),
        std::fs::read(&output).unwrap()
    );
}

/// Parquet is never written to standard output: without `-o` the run is a
/// usage error, from the flag or from the config file, and writes nothing.
/// Requirements: L2-WRT-029, L1-EXIT-007
#[cfg(feature = "parquet")]
#[test]
fn decode_format_parquet_without_output_is_a_usage_error() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--format"),
        std::ffi::OsStr::new("parquet"),
    ]);
    assert_eq!(exit_code(&out), 4);
    assert_eq!(out.stdout, b"", "nothing on standard output");
    assert!(String::from_utf8_lossy(&out.stderr).contains("-o PATH"));

    let config = tmp.write("p.toml", b"[output]\nformat = \"parquet\"\n");
    let out = run([
        std::ffi::OsStr::new("--config"),
        config.as_os_str(),
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 4);
    assert_eq!(out.stdout, b"");
}

/// `--separate-errors` writes the errored rows to `<stem>_errors.parquet`.
/// Requirements: L2-WRT-029, L2-WRT-019
#[cfg(feature = "parquet")]
#[test]
fn decode_format_parquet_separate_errors_writes_two_files() {
    let tmp = TempDir::new();
    let mut bytes = one_valid_record();
    bytes.extend(errored_record());
    let input = tmp.write("rec.mie", &bytes);
    let output = tmp.path().join("out.parquet");
    let out = run([
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--format"),
        std::ffi::OsStr::new("parquet"),
        std::ffi::OsStr::new("--separate-errors"),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 0);
    assert!(is_parquet(&std::fs::read(&output).unwrap()));
    let errors = tmp.path().join("out_errors.parquet");
    assert!(
        is_parquet(&std::fs::read(&errors).unwrap()),
        "no errors file"
    );
}

/// `--parquet-column-workers` changes how a row group's columns are encoded, never the
/// file: at every worker count, `--threads` 0 or 2, both codecs that differ most, both
/// profiles, and both files of `--separate-errors`, the bytes are those of one worker on the
/// calling thread. Row groups of three records make it many row groups. The config key
/// sets the same count, and a bad value is a usage error (exit 4) on the CLI and a
/// configuration error (exit 5) in the file, with nothing written.
/// Requirements: L2-WRT-029, L2-WRT-027, L2-CLI-011, L2-CFG-010
#[cfg(feature = "parquet")]
#[test]
fn parquet_column_workers_never_change_the_file() {
    let tmp = TempDir::new();
    let mut bytes = clean_recording(17);
    bytes.extend(errored_record());
    bytes.extend(clean_recording(5));
    let input = tmp.write("rec.mie", &bytes);
    let decode = |extra: &[&str], name: &str| {
        let output = tmp.path().join(name);
        let mut argv: Vec<std::ffi::OsString> = vec!["decode".into(), input.clone().into()];
        argv.extend(["--format", "parquet", "--parquet-row-group-rows", "3"].map(Into::into));
        argv.extend(extra.iter().map(Into::into));
        argv.extend(["-o".into(), output.clone().into_os_string()]);
        let errors = tmp.path().join(name.replace(".parquet", "_errors.parquet"));
        // An earlier run's files are not this run's.
        let _ = std::fs::remove_file(&output);
        let _ = std::fs::remove_file(&errors);
        let out = run(argv);
        (
            exit_code(&out),
            std::fs::read(&output).unwrap_or_default(),
            std::fs::read(&errors).unwrap_or_default(),
        )
    };
    for codec in ["zstd", "none"] {
        for profile in ["impala", "iceberg"] {
            for split in [false, true] {
                let mut base = vec!["--parquet-compression", codec, "--parquet-profile", profile];
                if split {
                    base.push("--separate-errors");
                }
                let reference = decode(
                    &[
                        &base[..],
                        &["--threads", "0", "--parquet-column-workers", "1"],
                    ]
                    .concat(),
                    "reference.parquet",
                );
                assert_eq!(reference.0, 0);
                assert!(is_parquet(&reference.1));
                assert_eq!(is_parquet(&reference.2), split, "{codec} {profile}");
                for threads in ["0", "2"] {
                    for workers in ["1", "2", "5", "16"] {
                        let got = decode(
                            &[
                                &base[..],
                                &["--threads", threads, "--parquet-column-workers", workers],
                            ]
                            .concat(),
                            "got.parquet",
                        );
                        assert_eq!(
                            got, reference,
                            "{codec} {profile} split={split} threads={threads} workers={workers}"
                        );
                    }
                }
            }
        }
    }

    let (_, reference, _) = decode(&[], "default.parquet");
    let config = tmp.write("w.toml", b"[output]\nparquet_column_workers = 3\n");
    let output = tmp.path().join("config.parquet");
    let out = run([
        std::ffi::OsStr::new("--config"),
        config.as_os_str(),
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--format"),
        std::ffi::OsStr::new("parquet"),
        std::ffi::OsStr::new("--parquet-row-group-rows"),
        std::ffi::OsStr::new("3"),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 0);
    assert_eq!(std::fs::read(&output).unwrap(), reference);

    for bad in ["0", "17", "x"] {
        let (code, file, _) = decode(&["--parquet-column-workers", bad], "bad.parquet");
        assert_eq!(code, 4, "{bad}");
        assert!(file.is_empty(), "{bad} wrote a file");
    }
    let config = tmp.write("bad.toml", b"[output]\nparquet_column_workers = 17\n");
    let output = tmp.path().join("bad-config.parquet");
    let out = run([
        std::ffi::OsStr::new("--config"),
        config.as_os_str(),
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--format"),
        std::ffi::OsStr::new("parquet"),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 5);
    assert!(!output.exists());
}

/// `--parquet-compression` and `--parquet-row-group-rows`, from the CLI and from the config
/// file: each choice writes a whole file, compression changes the bytes, and a bad value is
/// a usage error (exit 4) on the CLI and a configuration error (exit 5) in the file.
/// Requirements: L2-WRT-029, L2-CLI-011, L2-CFG-010
#[cfg(feature = "parquet")]
#[test]
fn decode_parquet_compression_and_row_group_rows() {
    let tmp = TempDir::new();
    let input = tmp.write("rec.mie", &one_valid_record());
    let decode = |extra: &[&str], name: &str| {
        let output = tmp.path().join(name);
        let mut argv: Vec<std::ffi::OsString> = vec!["decode".into(), input.clone().into()];
        argv.extend(["--format", "parquet"].map(Into::into));
        argv.extend(extra.iter().map(Into::into));
        argv.extend(["-o".into(), output.clone().into_os_string()]);
        let out = run(argv);
        (exit_code(&out), std::fs::read(&output).unwrap_or_default())
    };
    // The default is zstd: files[0].
    let (code, zstd) = decode(&[], "default.parquet");
    assert_eq!(code, 0);
    assert!(is_parquet(&zstd));
    let (_, named) = decode(&["--parquet-compression", "zstd"], "zstd.parquet");
    assert_eq!(named, zstd, "the default is zstd");
    let mut files = vec![zstd];
    for name in ["snappy", "gzip", "none"] {
        let (code, file) = decode(&["--parquet-compression", name], &format!("{name}.parquet"));
        assert_eq!(code, 0, "{name}");
        assert!(is_parquet(&file), "{name}");
        assert!(!files.contains(&file), "{name} wrote another codec's bytes");
        files.push(file);
    }
    let (code, file) = decode(&["--parquet-row-group-rows", "1"], "one.parquet");
    assert_eq!(code, 0);
    assert!(is_parquet(&file));
    let (code, file) = decode(&["--parquet-row-group-rows=100000000"], "big.parquet");
    assert_eq!(code, 0);
    assert!(is_parquet(&file));

    for bad in [
        ["--parquet-compression", "lz4"],
        ["--parquet-row-group-rows", "0"],
    ] {
        let (code, file) = decode(&bad, "bad.parquet");
        assert_eq!(code, 4, "{bad:?}");
        assert!(file.is_empty(), "{bad:?} wrote a file");
    }

    // The config file's keys, and a CLI flag over them.
    let config = tmp.write(
        "p.toml",
        b"[output]\nformat = \"parquet\"\nparquet_compression = \"snappy\"\nparquet_row_group_rows = 1\n",
    );
    let from_config = tmp.path().join("config.parquet");
    let out = run([
        std::ffi::OsStr::new("--config"),
        config.as_os_str(),
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("-o"),
        from_config.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 0);
    assert_eq!(
        std::fs::read(&from_config).unwrap(),
        files[1],
        "snappy from the config"
    );
    let overridden = tmp.path().join("override.parquet");
    let out = run([
        std::ffi::OsStr::new("--config"),
        config.as_os_str(),
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("--parquet-compression"),
        std::ffi::OsStr::new("zstd"),
        std::ffi::OsStr::new("-o"),
        overridden.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 0);
    assert_eq!(
        std::fs::read(&overridden).unwrap(),
        files[0],
        "the CLI wins"
    );

    let config = tmp.write("bad.toml", b"[output]\nparquet_row_group_rows = 0\n");
    let out = run([
        std::ffi::OsStr::new("--config"),
        config.as_os_str(),
        std::ffi::OsStr::new("decode"),
        input.as_os_str(),
        std::ffi::OsStr::new("-o"),
        tmp.path().join("x.parquet").as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 5);
}

/// `--time-anchor` (L2-WRT-030): a malformed anchor is a usage error, a bad one in the
/// config file a config error; an anchor where it cannot apply -- a calendar-locked
/// recording, a Standard one without a tick rate -- fails the decode with exit 2 and
/// commits nothing; and a merge with an anchor is a usage error before any input is read.
/// Where it applies, the decode succeeds.
/// Requirements: L2-WRT-030, L1-EXIT-002, L1-EXIT-007
#[cfg(feature = "parquet")]
#[test]
fn time_anchor_is_refused_where_it_cannot_apply() {
    let tmp = TempDir::new();
    let locked = tmp.write("locked.mie", &one_valid_record());
    let freerun = tmp.write("freerun.mie", &freerun_record());
    let output = tmp.path().join("out.parquet");
    let decode = |input: &Path, extra: &[&str]| {
        let mut args: Vec<std::ffi::OsString> = vec!["decode".into(), input.into()];
        args.extend(["--format", "parquet", "-o"].map(Into::into));
        args.push(output.clone().into());
        args.extend(extra.iter().map(Into::into));
        run(args)
    };
    let stderr = |o: &Output| String::from_utf8_lossy(&o.stderr).into_owned();

    let out = decode(&freerun, &["--time-anchor", "2026-02-30T00:00:00Z"]);
    assert_eq!(exit_code(&out), 4);
    assert!(
        stderr(&out).contains("invalid --time-anchor"),
        "{}",
        stderr(&out)
    );
    assert!(stderr(&out).contains("does not exist"), "{}", stderr(&out));

    let config = tmp.write(
        "a.toml",
        b"[output]\ntime_anchor = \"2026-07-11T15:00:00\"\n",
    );
    let out = run([
        std::ffi::OsStr::new("--config"),
        config.as_os_str(),
        std::ffi::OsStr::new("decode"),
        freerun.as_os_str(),
        std::ffi::OsStr::new("--format"),
        std::ffi::OsStr::new("parquet"),
        std::ffi::OsStr::new("-o"),
        output.as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 5);
    assert!(
        stderr(&out).contains("Invalid output.time_anchor") && stderr(&out).contains("zone"),
        "{}",
        stderr(&out)
    );

    let anchor = ["--time-anchor", "2026-07-11T15:00:00+02:00"];
    let out = decode(&locked, &anchor);
    assert_eq!(exit_code(&out), 2);
    assert!(stderr(&out).contains("calendar-locked"), "{}", stderr(&out));

    // The conformance suite's Standard recording, as its runner writes it.
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/conformance/inputs/standard-timestamps.hex"),
    )
    .unwrap();
    let digits: String = text
        .lines()
        .map(|l| {
            l.split('#')
                .next()
                .unwrap()
                .split_whitespace()
                .collect::<String>()
        })
        .collect();
    let standard_rec = tmp.write("standard.mie", &hex(&digits));
    let standard = [&anchor[..], &["--input-time-format", "standard"]].concat();
    let out = decode(&standard_rec, &standard);
    assert_eq!(exit_code(&out), 2);
    assert!(
        stderr(&out).contains("--standard-tick-rate-hz"),
        "{}",
        stderr(&out)
    );

    let out = run([
        std::ffi::OsStr::new("decode"),
        locked.as_os_str(),
        freerun.as_os_str(),
        std::ffi::OsStr::new("--time-anchor"),
        std::ffi::OsStr::new("2026-07-11T15:00:00Z"),
        std::ffi::OsStr::new("-o"),
        tmp.path().join("merged.csv").as_os_str(),
    ]);
    assert_eq!(exit_code(&out), 4);
    assert!(
        stderr(&out).contains("names when one recording started"),
        "{}",
        stderr(&out)
    );
    let mut left: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(
        left,
        ["a.toml", "freerun.mie", "locked.mie", "standard.mie"],
        "nothing written"
    );

    let out = decode(&freerun, &anchor);
    assert_eq!(exit_code(&out), 0, "{}", stderr(&out));
    assert!(is_parquet(&std::fs::read(&output).unwrap()));
    let out = decode(&locked, &["--year", "2026", "--utc-offset", "-05:00"]);
    assert_eq!(exit_code(&out), 0, "{}", stderr(&out));
    let rate = [&standard[..], &["--standard-tick-rate-hz", "1000000"]].concat();
    let out = decode(&standard_rec, &rate);
    assert_eq!(exit_code(&out), 0, "{}", stderr(&out));
}

/// Run `args` with standard output connected to `stdout`.
fn run_with_stdout(args: &[&std::ffi::OsStr], stdout: impl Into<std::process::Stdio>) -> Output {
    Command::new(BIN)
        .args(args)
        .stdout(stdout)
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("failed to spawn aero1553 binary")
}

/// Every command that writes to standard output treats a closed pipe as a
/// clean end (L2-WRT-018): `count | true`, `--help | head -1`. `count`,
/// `--help` and `--version` once used `println!`, which panics (exit 101)
/// when the write fails.
/// Requirements: L2-WRT-018
#[test]
fn stdout_closed_pipe_is_a_clean_exit_for_count_help_and_version() {
    let tmp = TempDir::new();
    let input = tmp.write("one.mie", &one_valid_record());
    let os = std::ffi::OsStr::new;
    let cases: [&[&std::ffi::OsStr]; 4] = [
        &[os("count"), input.as_os_str()],
        &[os("--help")],
        &[os("--version")],
        &[os("decode"), os("--help")],
    ];
    for args in cases {
        let (reader, writer) = std::io::pipe().expect("create a pipe");
        drop(reader);
        let out = run_with_stdout(args, writer);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(exit_code(&out), 0, "{args:?} into a closed pipe: {stderr}");
        assert!(!stderr.contains("panicked"), "{args:?} panicked: {stderr}");
    }
}

/// Any other failure to write standard output is a runtime error (exit 1),
/// reported, not a panic.
/// Requirements: L2-WRT-018
#[cfg(target_os = "linux")]
#[test]
fn stdout_write_failure_is_a_runtime_error_for_count_and_help() {
    let tmp = TempDir::new();
    let input = tmp.write("one.mie", &one_valid_record());
    let os = std::ffi::OsStr::new;
    let cases: [&[&std::ffi::OsStr]; 2] = [&[os("count"), input.as_os_str()], &[os("--help")]];
    for args in cases {
        let full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .expect("open /dev/full");
        let out = run_with_stdout(args, full);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(exit_code(&out), 1, "{args:?} into /dev/full: {stderr}");
        assert!(stderr.contains("Error:"), "{args:?}: {stderr}");
        assert!(!stderr.contains("panicked"), "{args:?} panicked: {stderr}");
    }
}

/// Requirements: L2-CLI-026, L2-WRT-017, L2-WRT-023
///
/// `sql -o FILE` writes exactly what it prints, through a temp file renamed into place, and
/// `--no-clobber` refuses an existing FILE (exit 1) without touching it. A build without
/// Parquet support refuses `sql` as a usage error, since it has no Parquet file to describe.
#[test]
fn sql_writes_its_file_like_decode_does() {
    let printed = run(["sql", "--time-stamp", "count"]);
    if !cfg!(feature = "parquet") {
        assert_eq!(exit_code(&printed), 4);
        let stderr = String::from_utf8_lossy(&printed.stderr);
        assert!(
            stderr.contains("this build has no Parquet support"),
            "{stderr}"
        );
        return;
    }
    assert_eq!(exit_code(&printed), 0);
    assert!(
        printed
            .stdout
            .starts_with(b"-- The table for Parquet files")
    );
    let tmp = TempDir::new();
    let target = tmp.path().join("records.sql");
    let wrote = run([
        std::ffi::OsStr::new("sql"),
        std::ffi::OsStr::new("--time-stamp"),
        std::ffi::OsStr::new("count"),
        std::ffi::OsStr::new("-o"),
        target.as_os_str(),
    ]);
    assert_eq!(exit_code(&wrote), 0);
    assert_eq!(wrote.stdout, b"");
    assert_eq!(std::fs::read(&target).unwrap(), printed.stdout);
    let refused = run([
        std::ffi::OsStr::new("sql"),
        std::ffi::OsStr::new("--time-stamp"),
        std::ffi::OsStr::new("timestamp"),
        std::ffi::OsStr::new("--output"),
        target.as_os_str(),
        std::ffi::OsStr::new("--no-clobber"),
    ]);
    assert_eq!(exit_code(&refused), 1);
    assert_eq!(std::fs::read(&target).unwrap(), printed.stdout);
    let left: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().collect();
    assert_eq!(left.len(), 1, "a temp file was left behind");
}

/// One valid 70-byte Standard-timestamp record: `one_valid_record`'s layout
/// with a two-word 32-bit counter in place of the three IRIG words, as the
/// conformance suite's `standard-timestamps.hex` has it, and `rt` patched in.
fn standard_record(rt: u8, counter: u32) -> Vec<u8> {
    let mut s = String::from("02230000000000000004000000002F0022CA2F0022CA");
    for _ in 0..22 {
        s.push_str("0000");
    }
    s.push_str("71C70078");
    let mut rec = hex(&s);
    let upper = u16::try_from(counter >> 16).unwrap();
    let lower = u16::try_from(counter & 0xFFFF).unwrap();
    let cmd: u16 = (u16::from(rt & 0x1F) << 11) | (0xB << 5) | 0x1E; // SA 11, 30 data words
    rec[2..4].copy_from_slice(&upper.to_le_bytes());
    rec[4..6].copy_from_slice(&lower.to_le_bytes());
    rec[6..8].copy_from_slice(&cmd.to_le_bytes());
    rec
}

/// A Standard counter's wraps are counted over the whole recording, before
/// the filters (L2-WRT-030): a filter that drops the record where the counter
/// wrapped does not move the records after it back 2^32 ticks. The filtered
/// rows are the unfiltered decode's RT 1 rows, at every thread count, and the
/// one WARN counts the recording's wrap. (The review's case: the counter wraps
/// between two RT 2 records, and only RT 1 is kept.)
/// Requirements: L2-WRT-030, L2-WRT-027
#[test]
fn standard_wraps_are_counted_before_the_filters() {
    let tmp = TempDir::new();
    let input = tmp.write(
        "wrap.mie",
        &[
            standard_record(1, 100),
            standard_record(2, 4_294_967_290),
            standard_record(2, 5),
            standard_record(1, 200),
        ]
        .concat(),
    );
    let decode = |extra: &[&str]| {
        let mut args: Vec<std::ffi::OsString> = vec!["decode".into(), input.clone().into()];
        args.extend(
            [
                "--input-time-format",
                "standard",
                "--time-anchor",
                "2026-07-11T15:00:00Z",
                "--standard-tick-rate-hz",
                "1000000",
                "--output-time-format",
                "iso",
            ]
            .map(Into::into),
        );
        args.extend(extra.iter().map(Into::into));
        run(args)
    };
    let all = decode(&["--threads", "0"]);
    assert_eq!(exit_code(&all), 0);
    let all = String::from_utf8(all.stdout).unwrap();
    let rt1: Vec<&str> = all
        .lines()
        .filter(|l| l.split(',').nth(1) == Some("1"))
        .collect();
    assert_eq!(rt1.len(), 2, "{all}");
    // 200 + 2^32 - 100 ticks at 1 MHz after the anchor.
    assert!(
        rt1[1].starts_with("2026-07-11T16:11:34.967396"),
        "{}",
        rt1[1]
    );
    for threads in ["0", "2"] {
        let kept = decode(&["--include-rts", "1", "--threads", threads]);
        assert_eq!(exit_code(&kept), 0);
        let stderr = String::from_utf8_lossy(&kept.stderr);
        assert_eq!(
            stderr.matches("went backwards 1 time(s)").count(),
            1,
            "{stderr}"
        );
        let text = String::from_utf8(kept.stdout).unwrap();
        let rows: Vec<&str> = text.lines().skip(1).collect();
        // DELTA is the RT/MSG's own, so it agrees as well.
        assert_eq!(rows, rt1, "threads {threads}");
    }
    // The default rendering reads no recording time, so the CLI leaves the
    // stages that note it out of its pipeline; filtered, it is still the
    // unfiltered decode's RT 1 rows.
    let plain = |extra: &[&str]| {
        let mut args: Vec<std::ffi::OsString> = vec!["decode".into(), input.clone().into()];
        args.extend(["--input-time-format", "standard"].map(Into::into));
        args.extend(extra.iter().map(Into::into));
        let out = run(args);
        assert_eq!(exit_code(&out), 0);
        String::from_utf8(out.stdout).unwrap()
    };
    let all = plain(&[]);
    let rt1: Vec<&str> = all
        .lines()
        .filter(|l| l.split(',').nth(1) == Some("1"))
        .collect();
    assert_eq!(rt1.len(), 2, "{all}");
    let kept = plain(&["--include-rts", "1"]);
    assert_eq!(kept.lines().skip(1).collect::<Vec<_>>(), rt1);
}

/// A run whose filters drop every record refuses the time settings an
/// unfiltered run refuses, with the same exit and nothing committed
/// (L2-WRT-030): the kind is settled from the recording's first record, not
/// from the first record written.
/// Requirements: L2-WRT-030, L1-EXIT-002
#[test]
fn time_settings_are_checked_when_every_record_is_filtered() {
    let tmp = TempDir::new();
    let locked = tmp.write("locked.mie", &one_valid_record());
    let freerun = tmp.write("freerun.mie", &freerun_record());
    let standard = tmp.write("standard.mie", &standard_record(1, 100));
    let anchor = ["--time-anchor", "2026-07-11T15:00:00Z"];
    let mut cases: Vec<(&Path, Vec<&str>)> = vec![
        (
            &locked,
            [&anchor[..], &["--output-time-format", "iso"]].concat(),
        ),
        (
            &freerun,
            vec!["--year", "2026", "--output-time-format", "iso"],
        ),
        (
            &standard,
            vec![
                "--input-time-format",
                "standard",
                "--year",
                "2026",
                "--output-time-format",
                "dom",
            ],
        ),
        (
            &standard,
            [
                &anchor[..],
                &[
                    "--input-time-format",
                    "standard",
                    "--output-time-format",
                    "iso",
                ],
            ]
            .concat(),
        ),
    ];
    if cfg!(feature = "parquet") {
        cases.push((&locked, [&anchor[..], &["--format", "parquet"]].concat()));
        cases.push((
            &standard,
            [
                &anchor[..],
                &["--input-time-format", "standard", "--format", "parquet"],
            ]
            .concat(),
        ));
    }
    let output = tmp.path().join("out.data");
    for (input, extra) in &cases {
        let decode = |filter: &[&str]| {
            let mut args: Vec<std::ffi::OsString> =
                vec!["decode".into(), input.into(), "-o".into()];
            args.push(output.clone().into());
            args.extend(extra.iter().chain(filter).map(Into::into));
            run(args)
        };
        let unfiltered = decode(&[]);
        assert_eq!(exit_code(&unfiltered), 2, "{extra:?}");
        assert!(!output.exists(), "{extra:?}: nothing committed");
        let filtered = decode(&["--include-rts", "30"]);
        assert_eq!(exit_code(&filtered), 2, "{extra:?}");
        assert!(!output.exists(), "{extra:?}: nothing committed");
    }
}
