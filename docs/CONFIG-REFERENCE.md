# Aero1553 — Configuration Reference

Complete reference for every TOML key the decoder accepts. Use this when:

- You're writing a site-wide or campaign-wide `aero1553.toml`.
- The CLI rejected your config file and you need to know why.
- You're hunting for the CLI flag that overrides a particular TOML key.

The fully-commented starter file is [`config/default.toml`](../config/default.toml). This doc covers every key in normative form — what's accepted, what's rejected, what each value does, what the CLI override is.

For the underlying requirement IDs (`L2-CFG-*`), see [`docs/L2-REQ.md`](L2-REQ.md). For exit-code behavior driven by config (`allow_partial`, `no_clobber`), see [`docs/ERROR-CATALOG.md`](ERROR-CATALOG.md).

---

## Quick reference

```toml
[logging]
level = "WARNING"                # DEBUG | INFO | WARNING | WARN | ERROR | CRITICAL | OFF
irig_day_advisory = true         # emit the one-time IRIG day-of-year advisory (INFO)

[decode]
input_time_format = "auto"       # auto | irig | standard (how bytes are PARSED)
strict            = false        # true | false
error_mode        = "inline"     # inline | separate
allow_partial     = false        # true | false
detect_records    = 8            # timestamp-format probe size, [1, 32]
lookahead_records = 2            # sync look-ahead depth, [1, 32]
# standard_tick_rate_hz = 1000000.0   # Standard counter Hz (unset = empty DELTA)

[output]
format             = "csv"       # csv | parquet
no_clobber         = false       # true | false
max_sort_group     = 65536       # 1..=1048576 (1 disables row reordering)
output_time_format = "doy"       # doy | iso | dom (how TIME_STAMP is WRITTEN)
# year             = 2026        # 1..=9999; required by iso/dom, ignored by doy
utc_offset         = "+00:00"    # Z | +HH:MM | -HH:MM (iso zone; Parquet clock offset)
# time_anchor      = "2026-07-11T15:00:00Z"   # real time of the first record
# threads          = 2           # 0..=16 row-rendering threads (unset = min(cores-1, 2))
parquet_compression    = "zstd"   # zstd | snappy | gzip | none (Parquet only)
parquet_row_group_rows = 65536    # records per Parquet row group, >= 1, no upper limit
parquet_profile        = "impala" # impala | iceberg: the table the file is typed for
# parquet_column_workers = 4      # 1..=16 Parquet column encoders per file (unset = min(cores, 8))

[mux]
enabled   = true                 # populate MUX from the file name (--no-mux disables)
delimiter = "."                  # field separator (non-empty)
field     = 4                    # 0-based field index (negative = from end)
# value   = "R7"                 # fixed MUX for every row, in place of the name

[merge]
delta_scope         = "per-file" # per-file | global (multi-file DELTA scope)
collapse_duplicates = false      # collapse cross-recorder duplicate rows
collapse_window_us  = 0          # timestamp tolerance for collapsing (µs)
max_collapse_survivors = 4096    # cap on the collapse survivor set

[filter]
exclude_types        = []        # array of names or hex codes
exclude_rts          = []        # array of integers in [0, 31]
exclude_buses        = []        # array of "A" / "B"
exclude_subaddresses = []        # array of integers in [0, 31]
```

| Key | Type | Default | CLI override | Pinned by |
|-----|------|---------|--------------|-----------|
| `logging.level` | string | `"WARNING"` | `--log-level` | L2-CFG-001, L1-LOG-001 |
| `logging.irig_day_advisory` | bool | `true` | `--no-irig-day-advisory` | L2-LOG-001 |
| `decode.input_time_format` | string | `"auto"` | `--input-time-format` | L2-CFG-001, L2-DEC-013 |
| `decode.strict` | bool | `false` | `--strict` | L2-CFG-001, L1-MODE-001 |
| `decode.error_mode` | string | `"inline"` | `--separate-errors` (sets `separate`) | L2-CFG-001, L1-ERR-001 |
| `decode.allow_partial` | bool | `false` | `--allow-partial` | L2-CFG-001, L1-EXIT-004 |
| `decode.detect_records` | int | `8` | `--detect-records` | L2-CFG-001, L2-DEC-015 |
| `decode.lookahead_records` | int | `2` | `--lookahead-records` | L2-CFG-001, L2-SYN-026 |
| `decode.standard_tick_rate_hz` | float | unset | `--standard-tick-rate-hz` | L2-CFG-011, L2-DEC-017 |
| `output.format` | string | `"csv"` | `--format` | L2-CFG-001, L2-WRT-029 |
| `output.no_clobber` | bool | `false` | `--no-clobber` | L2-CFG-001, L2-WRT-017 |
| `output.max_sort_group` | int | `65536` | `--max-sort-group` | L2-WRT-022, L1-OUT-003 |
| `output.output_time_format` | string | `"doy"` | `--output-time-format` | L2-CFG-012, L2-WRT-025 |
| `output.year` | int | unset | `--year` | L2-CFG-012, L2-WRT-026 |
| `output.utc_offset` | string | `"+00:00"` | `--utc-offset` | L2-CFG-012, L2-WRT-025, L2-WRT-030 |
| `output.time_anchor` | string | unset | `--time-anchor` | L2-WRT-030 |
| `output.threads` | int | unset (`min(cores - 1, 2)`) | `--threads` | L2-WRT-027 |
| `output.parquet_compression` | string | `"zstd"` | `--parquet-compression` | L2-WRT-029 |
| `output.parquet_row_group_rows` | int | `65536` | `--parquet-row-group-rows` | L2-WRT-029 |
| `output.parquet_profile` | string | `"impala"` | `--parquet-profile` (and `sql --profile`) | L2-WRT-031 |
| `output.parquet_column_workers` | int | unset (`min(cores, 8)`) | `--parquet-column-workers` | L2-WRT-029 |
| `mux.enabled` | bool | `true` | `--no-mux` (sets `false`) | L2-WRT-020 |
| `mux.delimiter` | string | `"."` | `--mux-delimiter` | L2-WRT-020 |
| `mux.field` | int | `4` | `--mux-field` | L2-WRT-020 |
| `mux.value` | string | *(unset)* | `--mux-value` | L2-WRT-028 |
| `merge.delta_scope` | string | `"per-file"` | `--delta-scope` | L2-MRG-005, L3-WRT-004 |
| `merge.collapse_duplicates` | bool | `false` | `--collapse-duplicates` | L2-MRG-007 |
| `merge.collapse_window_us` | int | `0` | `--collapse-window-us` | L2-MRG-007 |
| `merge.max_collapse_survivors` | int | `4096` | `--max-collapse-survivors` | L2-MRG-008 |
| `filter.exclude_types` | array | `[]` | `--exclude-types` (additive) | L2-CFG-006, L2-CFG-007 |
| `filter.exclude_rts` | array | `[]` | `--exclude-rts` (additive) | L2-CFG-006 |
| `filter.exclude_buses` | array | `[]` | `--exclude-buses` (additive) | L2-CFG-006 |
| `filter.exclude_subaddresses` | array | `[]` | `--exclude-subaddresses` (additive) | L2-CFG-006 |

---

## Precedence

CLI argument values override configuration file values, which override built-in defaults (L2-CFG-003). The precedence is per-key — a `--log-level INFO` flag overrides only the logging level; other keys still come from the config file (or their built-in defaults if absent).

For filter arrays specifically, CLI values **merge** with config-file values rather than replace them (L2-CFG-004). Example:

```toml
# my-config.toml
[filter]
exclude_types = ["SPURIOUS_DATA"]
```

```bash
aero1553 --config my-config.toml decode rec.mie --exclude-types BC_TO_RT
# Effective filter: exclude_types = ["SPURIOUS_DATA", "BC_TO_RT"]
```

This matches the operator expectation that CLI filters add to a base set defined in site config, rather than silently replacing them.

---

## Trust boundary

`--config` names a file the decoder **reads**, with the permissions of whoever ran the command. What that means in practice:

| Property | Behavior |
|---|---|
| **Privileges** | The decoder runs as the invoking user and never elevates. It can read exactly what that user could already read with `cat`. |
| **File type** | The path must resolve to a **regular file**. A directory, FIFO, or character device is rejected before any read — so `--config <dir>` reports a clear error instead of an `IsADirectoryError` traceback, and `--config /dev/zero` cannot hang the process on an endless read. |
| **Missing file** | Reported as a configuration error, exit `5`. Never silently ignored, and never falls back to defaults. |
| **Interpretation** | The contents are parsed as TOML **data** and nothing else. There is no `include` directive, no shell interpolation, no code execution, and no network access. An unparseable file is a configuration error (exit `5`), not a partial load. |
| **Location** | **Deliberately unrestricted.** Any readable path is accepted — `/etc/aero1553/site.toml`, a mounted share, a path relative to the working directory. See [Site-wide config + per-invocation tweak](#site-wide-config--per-invocation-tweak). |

Both implementations enforce this identically, with the same message text (`Config path is not a regular file: …`), pinned across the two CLIs by `tests/conformance/config_path_parity.py`.

**Why location is not restricted.** Static analysis flags the `--config` path as a possible path-injection vector (SonarCloud `pythonsecurity:S8707`, "Agentic workflows should not be vulnerable to path injection"). That rule assumes a program confined to some root that an attacker-supplied path could escape. Aero1553 is an operator-run CLI with no such confinement: the config path *is* the interface, and a caller who can pass `--config` can already read the same file directly. Constraining configs to an allowlist of roots would therefore add no protection while breaking the site-config deployments the tool is built for.

That finding is suppressed for `python/src/aero1553/config.py` — scoped to that one rule in that one file, so any other finding there, and that rule anywhere else, still fails the build. The rationale is recorded next to the exclusion in `.github/workflows/sonarcloud.yml`; keep the two in step if either changes.

**The same reasoning covers `--manifest`, for a different path.** SonarCloud also reports `pythonsecurity:S2083` and `pythonsecurity:S8707` against the input-file `open()` in `reader.py`. That flow does **not** start at a command-line argument: it starts at the *contents* of a `--manifest` file, whose lines become input paths (`merge.py` → `cli.py` → `reader.py`). The claim there is narrower than the one above — not "the path is the interface", but that a manifest's contents are exactly as trusted as the operator who chose that manifest. Reading the files it lists is what `--manifest` is for (`L2-MRG-001`), and anyone able to write the manifest can already invoke the decoder with any argument they like, so the flow confers no capability. Both rules are suppressed for `reader.py` on the same scoped basis.

**What this does not cover.** If you run the decoder somewhere the invoking user is *not* the trust boundary — a setuid wrapper, a shared service account, a job runner that accepts a config path from an untrusted submitter — then `--config` is as privileged as that context, and restricting the path is the caller's responsibility, not the decoder's.

---

## `[logging]`

### `level`

**Type:** string · **Default:** `"WARNING"` · **CLI:** `--log-level <name>`

Diagnostic logging verbosity. Accepted values (case-insensitive):

| Value | What it emits |
|-------|---------------|
| `DEBUG` | Per-record decode details, CLI parsed arguments, truncation events. Verbose. |
| `INFO` | File open/close, decode start/complete with counts, auto-detected timestamp format, exit-class summary (L1-EXIT-005), header detection size (L2-SYN-012), sync-recovery successes (L2-SYN-013), the one-time IRIG day-of-year advisory (L2-LOG-001). |
| `WARNING` / `WARN` | Invalid records (lenient skip), freerun timestamps, unknown DDC error codes (lenient), non-monotonic timestamps (L2-RDR-017), sync loss (L2-SYN-013), structural-invariant violations (lenient), L2-SYN anomalies (L2-SYN-024/025). The two spellings are equivalent. |
| `ERROR` | File not found, empty file, write failures, NoValidRecords, HomogeneousPayload, UnrecoverableSyncLoss. |
| `CRITICAL` | Nothing — the decoder emits no CRITICAL-level messages, so selecting `CRITICAL` suppresses all output (it does **not** behave like `ERROR`). |
| `OFF` | Nothing — explicit "silence all output". Equivalent to `CRITICAL` for this decoder; both map to the Rust logger's `Level::Off`. |

**Validation:** rejected at load time if not one of the above. Case is normalized internally to the canonical uppercase form.

### `irig_day_advisory`

**Type:** bool · **Default:** `true` · **CLI:** `--no-irig-day-advisory`

Whether to emit the one-time IRIG day-of-year advisory (L2-LOG-001). The IRIG
day-of-year field has a known firmware-dependent discrepancy on some DDC card
models; hour, minute, second and microsecond are unaffected. See
[`VENDOR-CSV-DIFFS.md`](VENDOR-CSV-DIFFS.md) section 5.

The advisory is **not a finding about your file**. The decoder never compares
the decoded day-of-year against anything -- it cannot, since the card model is
not recorded in the recording -- so it fires once per decode on every
calendar-locked (non-freerun) IRIG file from every card, affected or not.

Because it is a standing disclaimer rather than an observation, it is logged at
`INFO` and is therefore already silent at the default `WARNING` level. Set this
key to `false` to suppress it at `INFO` and `DEBUG` as well. That is the right
setting for a site that has diffed its card model's day-of-year against vendor
CSV and found it correct, and still wants a readable `--log-level INFO`
troubleshooting run.

Note what this key is *not* for: raising `level` to `ERROR` would also silence
the advisory, but it discards sync-recovery, non-monotonic-DELTA, sort-cap and
invalid-record warnings along with it -- and those are observations about the
recording actually in front of you.

**Validation:** must be a TOML boolean; a string or integer is rejected at load
time (`"false"` and `0` are both errors, not `false`).

---

## `[decode]`

### `input_time_format`

**Type:** string · **Default:** `"auto"` · **CLI:** `--input-time-format <auto|irig|standard>`

> **Renamed in v3.0.0.** This key was `decode.time_format`. The old name is
> **rejected** at load time (exit `5`) rather than passed over with the usual
> unknown-key WARN: warn-and-continue is right for a key from a newer version,
> but for a *renamed* one it would discard the operator's explicit choice while
> reporting success -- a forced format would silently revert to auto-detection,
> which is right often enough that the loss would not be noticed until it wasn't
> (L2-CFG-012).

This key governs **parsing** only. How the `TIME_STAMP` column is *written* is a
separate choice -- see [`output_time_format`](#output_time_format).

Selects the timestamp format used by the binary file. DDC recording cards support two formats, configured at recording time. All records in a single file use the same format (L2-DEC-011).

| Value | Behavior |
|-------|----------|
| `"auto"` | Auto-detect by probing up to the first `decode.detect_records` records (default 8; L2-DEC-015). The decoder probes the Command Word at both candidate offsets and scores which produces a valid MIL-STD-1553 command, aggregating the scores across the probe set. Recommended for most workflows. |
| `"irig"` | Force the 48-bit IRIG-B format (3 × 16-bit words = day, hour, minute, second, microsecond, freerun flag). Provides absolute wall-clock time. |
| `"standard"` | Force the 32-bit free-running counter format (2 × 16-bit words). Provides relative timing only; tick rate is card-dependent and not encoded in the file. `DELTA` is empty for Standard records unless you supply [`standard_tick_rate_hz`](#standard_tick_rate_hz) (L2-RDR-019). |

**Tie-break (L2-DEC-012):** When `"auto"` and both formats score equally, IRIG is selected. Flight-test recordings overwhelmingly use IRIG; this tie-break preserves the most common path.

**Validation:** rejected at load time if not one of the three values. The name is matched case-insensitively (`IRIG`, `Auto`, and `standard` are all accepted), identically on the CLI and in the config file. An explicit `irig` or `standard` is still sanity-checked against the L2-DEC-015 detection probe — pointing the decoder at an IRIG file with `--input-time-format standard` surfaces a distinct error class in strict mode when the probe is decisive for the other format (L2-DEC-013).

### `strict`

**Type:** bool · **Default:** `false` · **CLI:** `--strict`

Enables strict decoding mode (L1-MODE-001). In strict mode:

- Invalid records (bad Type Word, IRIG range failure, look-ahead failure) surface as exceptions instead of being skipped with a `WARN`.
- L2-SYN structural invariant violations (L2-SYN-020 through L2-SYN-023) abort decoding.
- Unknown DDC error codes (L2-ERR-004) raise instead of being passed through as `UNKNOWN`.
- Truncated records raise `MieRecordTruncatedError` / `MieError::RecordTruncated`.

Lenient mode (the default) preserves the maximum number of valid records by logging diagnostics and continuing. Use strict for triage and CI; use lenient for field analysis.

**Validation:** TOML boolean only — `true` or `false`. Strings like `"true"` are rejected at load time.

### `error_mode`

**Type:** string · **Default:** `"inline"` · **CLI:** `--separate-errors` (sets `separate`)

Controls how errored records (Type Word bit 14 set) and SPURIOUS_DATA records appear in CSV output (L1-ERR-001, L2-ERR-008, L2-ERR-011).

| Value | Behavior |
|-------|----------|
| `"separate"` | Errored and spurious messages are written to a separate file named `<output_stem>_errors<output_suffix>`. The main CSV contains only clean messages. Stem/suffix rules per L2-ERR-008 -- `_errors` goes before the file name's final `.`: `out.csv` → `out_errors.csv`; `out` → `out_errors`; `data.bar.csv` → `data.bar_errors.csv`; `o.` → `o_errors.`; a dotfile is all stem, `.hidden` → `.hidden_errors`. The errors file is not created if there are no error rows. |
| `"inline"` | Errored, spurious, and normal messages all go to one CSV. The `ERROR` column contains `ERROR` or `SPURIOUS` (or empty for clean); `ERROR_CODE` contains the 4-character uppercase hex code. |

**Stdout output forces `inline` mode** in both implementations (you can't split stdout into two streams), so `--separate-errors` is ignored there with a WARN.

> **Changed in v2.8.0:** the default flipped from `"separate"` to `"inline"`, and the CLI override changed from `--inline-errors` to `--separate-errors`. The old flag was removed, so passing it is a usage error (exit 4). A config file that sets `error_mode` explicitly is unaffected.

**Validation:** rejected at load time if not one of the two values.

### `allow_partial`

**Type:** bool · **Default:** `false` · **CLI:** `--allow-partial`

Controls the behavior on unrecoverable mid-file sync loss (L1-EXIT-004 / L2-WRT-016).

| Value | Behavior |
|-------|----------|
| `false` | Default. `MieError::UnrecoverableSyncLoss` / `MieUnrecoverableSyncLossError` exits 3. The temporary CSV file is unlinked; the destination is not touched. |
| `true` | The decoded rows up to the sync-loss point are renamed from the temp file to `<destination>.partial`. The original `<destination>` is not touched. The CLI exits 0 with a WARN summary. |

Use `true` when investigating a recording that's known to be corrupt and you want to inspect what was decodable. Use `false` (the default) in pipelines where any unrecoverable corruption should abort with a distinct exit code.

**Validation:** TOML boolean only.

### `standard_tick_rate_hz`

**Type:** float · **Default:** unset · **CLI:** `--standard-tick-rate-hz <HZ>`

Calibrates the Standard (free-running counter) timestamp format so its records can carry a `DELTA` (L2-DEC-017, L2-RDR-019). The Standard counter's tick rate is card-dependent and is *not* stored in the recording, so by default the decoder cannot express a Standard timestamp as elapsed time and leaves `DELTA` empty.

When you set this key to your card's counter frequency in Hz, the decoder converts each raw counter value to microseconds —

```
microseconds = round(raw_ticks × 1_000_000 / standard_tick_rate_hz)
```

— and Standard records then participate in per-RT/MSG `DELTA` tracking on exactly the same terms as IRIG records (first occurrence `0.000000`, subsequent gaps in seconds, empty on a non-monotonic step). Rounding is half-away-from-zero and is identical across both implementations.

This setting has no effect on IRIG recordings (IRIG already carries absolute time) and no effect when `input_time_format` resolves to anything other than `standard`.

**Example.** Two consecutive records of the same RT/MSG 16 ticks apart, decoded with a 1 MHz rate, yield a `DELTA` of `0.000016`:

```bash
aero1553 decode rec.mie -o out.csv --input-time-format standard --standard-tick-rate-hz 1000000
```

**Validation:** must be a finite number strictly greater than `0`. A non-positive or non-finite value is rejected — at load time for the TOML key (L2-CFG-011) and at parse time for the CLI flag (L2-CLI-012) — so a bad rate can never silently produce meaningless timing.

---

## `[output]`

### `format`

**Type:** string · **Default:** `"csv"` · **CLI:** `--format <name>`

Output file format: `csv` (the default) or `parquet`. `parquet` writes the same rows and columns as the CSV, typed, to an Apache Parquet file, and needs `-o` -- it is never written to standard output (`L2-WRT-029`; [`USER-GUIDE.md`](USER-GUIDE.md#why-parquet-needs--o) explains why). A build without the `parquet` Cargo feature accepts only `csv`, and says so. Its compression and row-group size are [`parquet_compression`](#parquet_compression) and [`parquet_row_group_rows`](#parquet_row_group_rows).

A config-file value is validated at load time (exit `5`); a `--format` value on the CLI is validated at **parse** time and an unsupported value is a usage error (exit `4`), like any other invalid flag value.

Through v2.14.0 the CLI form surfaced as a runtime error (exit `1`) because the check ran after the config layer had merged the override. That put one mistake on three different exit codes depending on where it was written — `4` for a bad `--input-time-format`, `1` for a bad `--format`, `5` for the same value in a config file — and contradicted L1-EXIT-007. Only the middle one was wrong; the config-file spelling is unchanged.

**Validation:** rejected at load time if not `csv` (config file, exit `5`) or at parse time (CLI flag, exit `4`).

### `no_clobber`

**Type:** bool · **Default:** `false` · **CLI:** `--no-clobber`

Controls whether the writer is allowed to overwrite an existing destination (L2-WRT-017).

| Value | Behavior |
|-------|----------|
| `false` | Default. Overwriting an existing destination succeeds. Matches operator expectations for batch reruns. |
| `true` | Refuses to overwrite. Surfaces `MieClobberRefusedError` / `MieError::ClobberRefused` and exits 1. Set this in pipelines where overwriting a possibly-newer result is unacceptable. |

**What is checked before the decode starts.** Every path the options could commit: the `-o` destination always; `<stem>_errors<suffix>` only with `--separate-errors`; and, only with `--allow-partial`, the `.partial` of each. Any of them existing refuses the run, whether or not this run would have written it — the decoder does not predict whether there will be error rows or an early stop. Without `no_clobber`, a file of one of those names that this run does not write (an earlier run's `_errors.csv`, say) is left alone, with no message.

**Where the refusal happens (L2-WRT-023).** At the **commit**, not at a pre-flight existence test. The distinction is observable in two ways:

- **A destination created while the decode is running is still refused.** An `exists()` check before the output is opened answers a question about the past; between that answer and the rename, another process can create the file. Two concurrent runs of the same command would both pass such a check, and the second would silently overwrite the first's output. Under `no_clobber` the move itself is atomic and non-replacing, so the loser is told the name is taken.
- **`<destination>.partial` is covered too.** Under `--allow-partial`, the `.partial` targets are commit targets like any other, and an existing one is refused rather than replaced — by the pre-flight when it was already there, and by the commit when it appears while the decode runs.

Both cases surface the same `ClobberRefused` class as the pre-flight, naming the target that was taken, and leave that target's contents untouched. The pre-flight is kept purely as an *early* report: it fails before a temp file exists and before a whole recording is decoded.

**Validation:** TOML boolean only.

### `max_sort_group`

**Type:** int · **Default:** `65536` · **Range:** `[1, 1048576]` · **CLI:** `--max-sort-group`

Caps how many **consecutive records sharing one `TIME_STAMP`** the canonical row-order stage buffers at once (L2-WRT-022).

Rows are always written in canonical order (L1-OUT-003): ascending `TIME_STAMP`, then ascending `RT`, then `MSG` (subaddress ascending, `R` before `T`). Producing that order requires holding one run of equal-timestamp records long enough to sort it — the only buffer in the pipeline whose size depends on the data rather than on the input count. This key bounds it.

| Value | Behavior |
|-------|----------|
| `1` | **Disables reordering**, silently (no WARN). Every record is its own run, so output is raw DDC capture order. This is the supported way to get byte-for-byte row parity with vendor CSV — see [`VENDOR-CSV-DIFFS.md`](VENDOR-CSV-DIFFS.md) §3a. |
| `65536` | Default. Far above any real tie: a 1553 bus carries one transaction at a time, so genuine ties come only from the two concurrent buses or from overlapping recorders in a merge — single digits in practice (the longest in the large golden merge is 7). Worst-case buffering is about 10 MB (152 bytes a record). |
| up to `1048576` | Raise it only if you have a legitimate reason to expect enormous equal-timestamp runs. Worst-case buffering scales with this value. |

**On overflow** the stage writes the records buffered so far in **arrival order**, emits one WARN naming the timestamp and the cap, and gathers the rest of the run afresh — sorting it, and WARNing again if it too reaches the cap. A run longer than the cap therefore WARNs once per cap-sized chunk. No record is dropped and the decode does not fail — the ordering guarantee is simply suspended for that run. The motivating case is a corrupt or misconfigured recording whose timestamps all decode to the same value, which would otherwise buffer the entire file.

**Validation:** TOML integer only (a bool or string is rejected); out-of-range values are rejected at load time (exit `5`). An out-of-range `--max-sort-group` is a usage error (exit `4`), matching `--detect-records`.

### `output_time_format`

**Type:** string · **Default:** `"doy"` · **CLI:** `--output-time-format <doy|iso|dom>`

Selects how the `TIME_STAMP` column is **written** (L2-WRT-025). This is the output half of what was one `time_format` key before v3.0.0: [`input_time_format`](#input_time_format) decides how the bytes on disk are parsed, this decides how the resulting instant is written down. The two are independent.

| Value | Rendering | Example | Needs a year? |
|-------|-----------|---------|---------------|
| `"doy"` | `DAY:HH:MM:SS.uuuuuu` | `192:15:54:50.456225` | No |
| `"iso"` | `YYYY-MM-DDTHH:MM:SS.uuuuuu` + zone | `2026-07-11T15:54:50.456225Z` | Yes, or an anchor |
| `"dom"` | `DD:HH:MM:SS.uuuuuu` | `11:15:54:50.456225` | Yes, or an anchor |

`doy` is the DDC vendor rendering and the default, which is what keeps a decode that selects nothing **vendor-diffable** (L1-OUT-004). The other two are opt-in and depart from that deliberately; see [`VENDOR-CSV-DIFFS.md`](VENDOR-CSV-DIFFS.md).

> **`dom` does not identify a date on its own.** The month is deliberately not in the cell — the value is a day number you match against a calendar, and the month comes from the recording campaign. That trade buys a column the same width and shape as `doy`; if you need the date to be recoverable from the CSV alone, use `iso`.

Standard-format (free-running counter) recordings render as raw hex under `doy` and are **refused** under `iso` / `dom` without a [`time_anchor`](#time_anchor) and `decode.standard_tick_rate_hz`; freerun IRIG recordings are refused without a `time_anchor`. A recording that began calendar-locked and later lost IRIG-B lock is rendered as it reads, with one WARN counting its freerun records.

All three renderings emit exactly six microsecond digits; the wider ISO cell does not relax L2-DEC-014.

**Validation:** rejected at load time if not one of the three values, matched case-insensitively.

### `year`

**Type:** int · **Default:** unset · **CLI:** `--year <YYYY>` · **Range:** `[1, 9999]`

The calendar year used to resolve the IRIG day-of-year field for the `iso` and `dom` renderings (L2-WRT-026). Ignored entirely by `doy`, which prints the day-of-year field verbatim.

**An IRIG-B timestamp carries day-of-year, hour, minute, second and microsecond — but not the year.** Day 192 is **July 10 in a leap year** and **July 11 in a common year**, so a calendar rendering genuinely cannot resolve a date without being told which year the recording is from. This is arithmetic, not policy.

There is no year the decoder could default to that would be right — the system clock would date a 2019 archive with the year you happened to decode it, and a file's modification time does not survive a copy — so the key is left unset and selecting a calendar rendering without one is a **usage error (exit `4`)** naming both this key and the CLI flag.

**Day 366 against a common year** is refused for the whole run (exit `2`) rather than rolled into January: that condition does not mean one bad record, it means the configured year is wrong, which makes every date in the output suspect.

**Year rollover.** A recording that crosses midnight on 31 December has its day-of-year wrap while the whole decode uses one year, so rows after the wrap are dated a year early. The decoder emits one WARN per input naming the configured year and carries on; it deliberately does **not** auto-increment, because sync-loss corruption produces the same backward step and advancing the year on corrupt data would be the worse error. Split the recording at the boundary and decode each part with its own year.

**Parquet.** The year also makes a calendar-locked recording's Parquet `TIME_STAMP` a UTC timestamp (L2-WRT-030), whatever `output_time_format` says; day 366 against a common year fails that decode too.

**Validation:** rejected at load time if not an integer, or outside `[1, 9999]`. The upper bound is four digits because `iso` formats the year as exactly `YYYY`; a five-digit year would widen column 1 without warning.

### `utc_offset`

**Type:** string · **Default:** `"+00:00"` (UTC) · **CLI:** `--utc-offset <Z|+HH:MM|-HH:MM>`

The zone designator appended by the `iso` rendering (L2-WRT-025). Ignored by `doy`.

**IRIG-B carries no timezone.** This key states what the recording could not, so set it to whatever your site's IRIG source is disciplined to. For a calendar-locked recording it is applied as a **designator only** — the time fields are never shifted, and `dom` ignores it. An offset of `+00:00` renders as `Z`.

**Anchored renderings.** With [`time_anchor`](#time_anchor), a record's time is an instant, and `iso` and `dom` show it at this offset: the offset converts it, and can move the date (L2-WRT-030).

> **The default asserts UTC.** Most IRIG installations are UTC-disciplined, which is why that is the default — but a site running local time and leaving this unset gets an ISO stamp that is confidently wrong by a fixed offset on every row, with nothing in the CSV to say so. Set it explicitly if your site is not UTC.

**Parquet.** With `year`, the offset turns the recording's local day and time into UTC for the Parquet `TIME_STAMP` (L2-WRT-030): the stored value is always UTC, so here the offset *does* shift the value. Unset means the clock was on UTC.

**Validation:** rejected at load time unless it is `Z` (case-insensitive) or a signed `+HH:MM` / `-HH:MM` with `HH` in `[0, 23]` and `MM` in `[0, 59]`. The shape is checked exactly: `+5:00`, `+0500` and a trailing-space variant are all rejected, because a zone that parsed loosely would silently shift every ISO timestamp in the file.

### `time_anchor`

**Type:** string · **Default:** unset · **CLI:** `--time-anchor <TIME>`

The real time of the recording's first record (L2-WRT-030). A freerun IRIG clock counts from wherever it started and a Standard counter has no epoch; the anchor says when the first record happened, and every record is then the anchor plus its distance from the first on the card's clock. A Standard recording also needs `decode.standard_tick_rate_hz`, to turn ticks into time; each backward step of its counter is counted as one 32-bit wrap, with a WARN.

**CSV:** the `iso` and `dom` renderings show each record's instant at [`utc_offset`](#utc_offset). `doy` ignores the anchor, with a WARN. **Parquet:** `TIME_STAMP` is a UTC timestamp (`timestamp-anchored`).

The format is `YYYY-MM-DDTHH:MM:SS`, an optional `.` and one to six fraction digits, and a zone, `Z` or `+HH:MM` / `-HH:MM`: `"2026-07-11T15:00:00Z"`, `"2026-07-11T10:00:00.25-05:00"`. The zone is required, because a time without one is not an instant. "The first record" is the recording's first, before any filter.

An anchor on a calendar-locked recording fails the decode (exit `2`): its clock is already real time, so give `year` instead. With two or more inputs it is a usage error (exit `4`). A site config should not normally set this key, since an anchor belongs to one recording; pass `--time-anchor` per decode.

**Validation:** rejected at load time unless it matches the format exactly, with a year in `[1, 9999]`, a date that exists, a time below `24:00:00` (no leap second) and a zone offset within `23:59`.

### `threads`

**Type:** int · **Default:** unset (`min(cores - 1, 2)`) · **Range:** `[0, 16]` · **CLI:** `--threads`

How many worker threads render CSV rows (L2-WRT-027). Everything stateful — reading, sync, filtering, canonical ordering, the merge, `DELTA`, every log message and every byte written — stays on the decoding thread; the workers only turn records into text. **The output is byte-identical at every value**, so this is a speed setting and nothing else.

| Value | Behavior |
|-------|----------|
| `0` | Render on the decoding thread; no threads are started. |
| unset | Default: one fewer than the machine's cores, at most `2` — so `2` on most machines, `1` on a two-core machine and `0` on a single core. |
| up to `16` | Measured on an 8-core machine, `4` was 2–8% faster than `2` and `8` no faster than `4`: from two workers on, decoding and writing on the main thread are the bottleneck. |

At the default, a decode measured 1.27x–1.49x faster than without threads (a 21 MB recording, a 1 GiB recording, a 16-file merge, and a corrupt recording with `--separate-errors`). Memory stays constant: records go to the workers in batches of 2048 with at most two batches per worker in flight, and a recording shorter than one batch starts no threads at all.

**Validation:** TOML integer only; out-of-range values are rejected at load time (exit `5`). An out-of-range `--threads` is a usage error (exit `4`), matching `--max-sort-group`.

### `parquet_compression`

**Type:** string · **Default:** `"zstd"` · **Values:** `zstd`, `snappy`, `gzip`, `none` · **CLI:** `--parquet-compression`

How a Parquet output's pages are compressed (`L2-WRT-029`). The rows are the same whichever is chosen; only the file's size and the time to write it change. No effect on CSV output. Measured on the 460,575-record golden recording: `snappy` 7.7 MB, `zstd` 6.1 MB at the same speed, `gzip` 6.2 MB at about twice the time, `none` 9.3 MB. `zstd` is the default; choose `snappy` for a reader that refuses it (old Impala), since every Parquet reader reads Snappy. See [`USER-GUIDE.md`](USER-GUIDE.md#parquet-output).

**Validation:** exact spelling, lower case; anything else is rejected at load time (exit `5`), and on the CLI is a usage error (exit `4`). Accepted, and inert, in a build without Parquet support.

### `parquet_row_group_rows`

**Type:** int · **Default:** `65536` · **Range:** `1` and up, **no upper limit** · **CLI:** `--parquet-row-group-rows`

Records per Parquet row group (`L2-WRT-029`). A row group is the most a Parquet decode holds in memory at once, so memory grows with this value and not with the recording: about 280 bytes a record, twice that while one group is encoded and the next gathered (29 MiB / 57 MiB at the default, 81 MiB / 123 MiB at 262,144). Larger groups make a slightly smaller file. No effect on CSV output.

There is deliberately no upper limit. A value too large for the machine's memory fails the way any out-of-memory process does, part-way through the decode, and -- the output being committed only on success -- leaves no file behind.

**Validation:** TOML integer only; `0`, a negative number or a non-integer is rejected at load time (exit `5`), and on the CLI is a usage error (exit `4`).

### `parquet_profile`

**Type:** string · **Default:** `"impala"` · **Values:** `impala`, `iceberg` · **CLI:** `--parquet-profile`

The table a Parquet output is typed for (`L2-WRT-031`), one of tablekit's built-in profiles. `impala` (`cloudera-impala-hive-v1`) writes Impala and Hive types, `RT` an `INT32` annotated as a 16-bit integer, and no field IDs -- 5.13.0's only output. `iceberg` (`iceberg-lakehouse-v1`) writes every integer as a plain `INT32` or `INT64` and gives each column the Parquet field ID of its position, 1 to 46, which is how Iceberg matches a file's columns to a table's. The rows and values are the same under either; the file's footer key `aero1553.parquet_profile` names the profile. It is also the profile `aero1553 sql` describes when `--profile` is not given. No effect on CSV output.

**Validation:** exact spelling, lower case; anything else is rejected at load time (exit `5`), and on the CLI is a usage error (exit `4`). Accepted, and inert, in a build without Parquet support.

### `parquet_column_workers`

**Type:** int · **Default:** unset (`min(cores, 8)`) · **Range:** `1`–`16` · **CLI:** `--parquet-column-workers`

Threads encoding one row group's columns, per Parquet output file (`L2-WRT-029`). A Parquet decode waits on its encoder rather than on the decode, so this sets its speed: on the 460,575-record golden recording (4-CPU x86) a decode took 0.315 s with 1 worker, 0.226 s with 4 and 0.209 s with 8. Unset, it is the machine's CPU count, at most 8. **The file is byte-identical at every count.** `threads = 0` starts no threads at all, so the columns are then encoded one after another whatever this says. With `--separate-errors` each of the two files has its own workers. Memory grows a little with it, and with the row group: at the default row group, 49 MiB at peak with 1 worker, 57 MiB with 4 and 54 MiB with 8; with the whole recording in one group, 116 MiB with 1 and 145 MiB with 4. No effect on CSV output.

**Validation:** TOML integer only; outside `1`–`16`, or not an integer, is rejected at load time (exit `5`), and on the CLI is a usage error (exit `4`). Accepted, and inert, in a build without Parquet support.

---

## `[mux]`

Populate the `MUX` CSV column from a field of each input's **file name** (L2-WRT-020). Useful when recordings are named so a field encodes the source / recorder, e.g. `full_loadout.draw.data.1553.aa.unused.mie_irig` → `MUX = aa`. In a multi-file merge each row carries the MUX of the file it was decoded from.

> **Vendor compatibility:** this is **on by default**, so default output is *not* byte-for-byte identical to the DDC vendor CSV when the input name has the field. Set `enabled = false` (or pass `--no-mux`) for a vendor-exact diff. See [`VENDOR-CSV-DIFFS.md`](VENDOR-CSV-DIFFS.md).

### `enabled`

**Type:** bool · **Default:** `true` · **CLI:** `--no-mux` (sets `false`)

When `true`, the MUX column is derived from the file name; when `false`, MUX is left empty. **Validation:** TOML boolean only.

### `delimiter`

**Type:** string · **Default:** `"."` · **CLI:** `--mux-delimiter`

Separator the file's basename is split on. **Validation:** must be a non-empty string (rejected at load time otherwise).

### `field`

**Type:** int · **Default:** `4` · **CLI:** `--mux-field`

0-based index of the field used as the MUX value; a **negative** index counts from the end (e.g. `-1` is the last field). An out-of-range index, an empty selected field, or a `false` `enabled` leaves MUX empty. **Validation:** TOML integer only, within the signed 64-bit range (a literal outside it is rejected at load time, never clamped); any index in that range is accepted, and one past either end of the file name simply yields empty MUX.

### `value`

**Type:** string · **Default:** *(unset)* · **CLI:** `--mux-value`

A fixed MUX value for every row, in place of the file name's field (L2-WRT-028) -- for a file whose name does not encode its recorder, and for standard input (`decode -`), which has no name. `delimiter` and `field` have no effect while it is set. `--mux-value` on the command line overrides it, and also overrides `enabled = false`.

A fixed value is **refused on a decode of two or more inputs** (exit `4`): MUX is how a merge's rows tell their recorders apart, and one value on every row would erase that. Decode such inputs one at a time, or pass `--no-mux` to leave MUX empty for that run.

**Validation:** a non-empty string; an empty one, or `value` with `enabled = false` in the same file, is a config error (exit `5`).

---

## `[merge]`

Multi-file merge behavior: DELTA scope (L2-MRG-005) and cross-recorder duplicate collapsing (L2-MRG-007). Every key here applies only to a multi-file merge; a single-file decode is unaffected by all of them.

### `delta_scope`

**Type:** string · **Default:** `"per-file"` · **Values:** `per-file`, `global` (case-insensitive) · **CLI:** `--delta-scope`

Selects the scope over which the `DELTA` column is measured when more than one input is decoded.

| Value | Meaning |
|-------|---------|
| `"per-file"` | **Default.** A record's gap is to the previous same-RT/MSG record **from its own file**. The value is identical to what that record gets when its file is decoded alone — and to what the DDC vendor tool reports, since the vendor has no merge feature. |
| `"global"` | A record's gap is to the previous same-RT/MSG record from **any** input, measured across the merged timeline. Answers "how long since *any* recorder last saw this key". |

The two differ **only for RT/MSG keys that appear in more than one input file.** A key present in just one file gets the same DELTA under either scope, because only that file's records can advance its tracker.

`global` compresses inter-arrival gaps whenever a key is shared: two recorders each seeing a 0.2 s cadence produce an apparent 0.1 s under `global`. For fully overlapping recorders it degenerates further, to alternating `0.000000` values — one per duplicate pair — unless `collapse_duplicates` is also on.

> **Changed in v2.11.0:** the default was `global` through v2.10.0. It is now `per-file`, so merged DELTA no longer depends on how the input set was assembled. Pass `--delta-scope global` (or set this key) to restore the previous behavior.

**Interaction with `collapse_duplicates`:** under `per-file`, collapsing cannot change any surviving record's DELTA — that value is a property of the record's own file, not of the merged stream. Under `global` it can, since suppressed rows no longer advance the shared tracker.

**Validation:** an unrecognized name is a config error at load time (exit `5`); an unrecognized `--delta-scope` is a usage error (exit `4`).

### `collapse_duplicates`

**Type:** bool · **Default:** `false` · **CLI:** `--collapse-duplicates`

Enable cross-recorder duplicate collapsing.

### `collapse_window_us`

**Type:** int · **Default:** `0` · **CLI:** `--collapse-window-us`

Timestamp tolerance in microseconds: two recorders' copies of the same event collapse when their timestamps differ by at most this much. `0` requires an exact-microsecond match (the safest setting — never over-collapses); widen it for recorders whose IRIG clocks are not perfectly synced. **Validation:** non-negative integer no larger than 9223372036854775807 (2^63 - 1); a negative value, or a literal too large for that range, is rejected at load time rather than clamped.

### `max_collapse_survivors`

**Type:** int · **Default:** `4096` · **CLI:** `--max-collapse-survivors`

Cap on how many survivors the collapse window retains at once (L2-MRG-008).

`collapse_window_us` bounds retention in **time**. It cannot bound it in **count**: a corrupt recording whose timestamps all decode to one value, or a wide window on a dense bus, puts arbitrarily many records inside a single window. This is the second bound, and it is what makes the merge's constant-memory guarantee unconditional — the same role `output.max_sort_group` plays for the canonical-order stage, with the same default for the same reason.

On reaching the cap the decoder drops the oldest survivor to make room, emits **one** warning for the whole run, and carries on: collapsing becomes best-effort rather than exact. No record is ever dropped from the *output*. Raise this if you widen `collapse_window_us` on a busy bus and see that warning.

**Validation:** integer within `[1, 1048576]`, checked at load time.

---

## `[filter]`

Filtering happens after decoding and before CSV output. Filtered messages are silently dropped — they do not appear in the output CSV and are not counted in `count`.

All four filter lists use **OR logic** (L2-FLT-002): a message is excluded if it matches **any** of the configured exclusion criteria. There is no AND.

CLI filter values **merge** with config-file values (L2-CFG-004) — they don't replace them.

### `exclude_types`

**Type:** array of string or integer · **Default:** `[]` · **CLI:** `--exclude-types <name1,name2,...>` (additive)

Exclude messages by Type Word message type. In a TOML config each array element may be a symbolic name (case-insensitive), a hexadecimal-code string (`"0x02"`), or a bare integer code (`2`); the three are interchangeable per L2-CFG-007. (On the CLI the value is always a string.) Codes are bounded to a `u8` (`0..=255`) in both implementations — an out-of-range code (e.g. `"0x100"`) is rejected (a CLI usage error → exit 4, or a config error → exit 5), never silently ignored.

| Symbolic | Hex | Description |
|----------|-----|-------------|
| `MODE_COMMAND` | `0x01` | Mode code messages |
| `BC_TO_RT` | `0x02` | Bus Controller to Remote Terminal |
| `RT_TO_BC` | `0x04` | Remote Terminal to Bus Controller |
| `RT_TO_RT` | `0x08` | Terminal-to-Terminal transfers |
| `BROADCAST_BC_TO_RT` | `0x10` | Broadcast BC→RT |
| `BROADCAST_RT_TO_RT` | `0x18` | Broadcast RT→RT |
| `SPURIOUS_DATA` | `0x20` | Spurious bus noise (records without a Command Word) |

```toml
exclude_types = ["SPURIOUS_DATA", "0x01"]   # mixed forms OK
```

**Validation:** unknown symbolic names or invalid hex are rejected at load time with a clear error naming the offending entry.

### `exclude_rts`

**Type:** array of int · **Default:** `[]` · **CLI:** `--exclude-rts <n1,n2,...>` (additive)

Exclude messages by Remote Terminal address. Each value must be an integer in `[0, 31]`. Address 31 is the MIL-STD-1553 broadcast address.

```toml
exclude_rts = [0, 31]   # exclude broadcast + RT 0
```

SPURIOUS_DATA records have no RT and are unaffected by this filter.

**Validation:** out-of-range values rejected at load time (per L2-CFG schema reference).

### `exclude_buses`

**Type:** array of string · **Default:** `[]` · **CLI:** `--exclude-buses <A|B,...>` (additive)

Exclude messages by bus. Each value must be `"A"` or `"B"` (case-insensitive).

```toml
exclude_buses = ["B"]   # decode only Bus A
```

**Validation:** any value other than A/B (case-insensitive) rejected at load time.

### `exclude_subaddresses`

**Type:** array of int · **Default:** `[]` · **CLI:** `--exclude-subaddresses <n1,n2,...>` (additive)

Exclude messages by subaddress. Each value must be an integer in `[0, 31]`. Subaddresses 0 and 31 are mode-code subaddresses per MIL-STD-1553B.

```toml
exclude_subaddresses = [0, 31]   # exclude mode-code subaddresses
```

SPURIOUS_DATA records have no subaddress and are unaffected.

**Validation:** out-of-range values rejected at load time.

---

## Unknown keys

Per L2-CFG-009, unknown top-level TOML keys produce a `WARN` at load time naming the offending key and its line but **do not fail the load**. This is forward-compatible: an older binary opening a newer config logs the unknown keys it doesn't understand and continues with the keys it does.

Examples that produce a WARN but still load:

```toml
[output]
format = "csv"
unknown_thing = true   # WARN: unknown config key 'output.unknown_thing' at line 3; ignored

[filter]
exclude_subdresses = [0]   # WARN: unknown config key 'filter.exclude_subdresses' at line 6; ignored
```

Use the `WARN`-level log to catch typos in your config without an explicit schema validator.

---

## CLI-only options (no TOML key)

Some `decode` capabilities are intentionally **CLI-only** and have **no
configuration-file key**:

- **Include filters** — `--include-types` / `--include-rts` / `--include-buses`
  / `--include-subaddresses` (per-invocation overrides; see the `[filter]`
  section for the exclude-side keys).
- **Multi-file merge inputs** — the multiple positionals, `--manifest`, and
  `--glob` that select a set of recordings to merge (L2-MRG-001). Whether to
  merge, and which files, is a per-invocation decision, so those input-selection
  options are CLI-only. The merge honors the existing `[decode]` / `[filter]` /
  `[output]` keys (e.g. `strict`, `allow_partial`, `standard_tick_rate_hz`,
  filters) applied uniformly across all inputs, plus the `[merge]` section above
  for cross-recorder duplicate collapsing (L2-MRG-007).

---

## Validation timing

Per L2-CFG-010, all schema validation (type checks, range checks, enum membership, unknown-key detection) happens at **configuration load time**, not at use time. By the time a `DecoderConfig` / `MieConfig` is constructed, the values have been validated.

This means a config file is either fully accepted (with optional WARN lines for unknown keys) or fully rejected at the very start of CLI invocation, before any input is opened or output written. There is no class of "config error surfacing mid-decode."

When a load-time validation fails, the CLI exits `5` (the configuration-error class, L1-EXIT-008 / L2-CLI-011) with a stderr message naming the offending key and the rule it broke, and creates no output file. The message begins with the config file's path, and it reads the same from every implementation (L2-CLI-022):

```text
Error: /etc/aero1553/site.toml: Invalid decode.detect_records: 0. Valid range: [1, 32]
```

A value the message repeats is quoted in double quotes, with any character outside printable ASCII written as `\u{hex}` -- so `strïct = true` is reported as `unsupported key "str\u{ef}ct"`, by the same rule as every printed text (L2-CLI-025) -- and a rejected decimal is repeated exactly as you wrote it.

---

## File format

A config file is **UTF-8** text (TOML 1.0); a file in any other encoding is a configuration error (exit `5`), reported as `<path>: not valid UTF-8`. Lines may end in LF or CRLF.

The parser removes **spaces and tabs only** around a line, a key, a value and an array item (L2-CFG-013). Any other character is content, including a no-break space (U+00A0) or an ideographic space (U+3000) that an editor or a copy from a web page may slip in -- so `level<no-break space>= "INFO"` is an unsupported key, not a level setting. Names the schema matches regardless of case (log levels, type names, buses, enum values) are compared by ASCII case only.

---

## Per-implementation notes

### Python

The Python package's `aero1553.config.load_config` is the Rust loader described below, run through the package's compiled extension (L3-PY-005): the accepted subset, the schema checks, the error messages and the unknown-key warnings are the CLI's. Before v4.0.0 Python parsed with `tomllib` (or `tomli` on 3.10) and validated separately.

### Rust hand-rolled TOML parser (accepted subset)

To keep the crate's dependencies to its CSV writer, Rust parses TOML with a hand-rolled reader that accepts a deliberately small subset — everything the decoder's schema needs, and nothing more:

- `[section]` headers (a simple identifier — letters, digits, underscore) and `key = value` pairs, one per line, where the key is a simple identifier;
- values:
  - **numbers** in TOML 1.0's grammar (`L2-CFG-014`, since 5.9.0):
    - decimal integers and floats, `[+-]? (0 | [1-9] D) (. D)? ([eE] [+-]? D)?`, where `D` is a run of digits with single underscores allowed *between* digits: `8`, `-1`, `1.5`, `1e6`, `1_000_000`, `1_000_000.0`;
    - integers in hex, octal or binary after a lowercase, unsigned `0x` / `0o` / `0b`: `0x08`, `0xFF`, `0xdead_beef`, `0o10`, `0b1000` (leading zeros after the prefix are fine: `0x0008`);
    - **not** leading zeros in a decimal (`08`), a bare trailing dot (`1.`), a misplaced separator (`_1`, `1_`, `1__0`, `0x_8`), a signed or uppercase prefix (`-0x1`, `0X8`), a digit the prefix does not allow (`0o8`, `0b2`), or `inf` / `nan` (no key accepts a non-finite value);
    - a value is range-checked after it is read, so `threads = 0x11` fails exactly as `threads = 17` does, and the message names it as `17`. An integer outside 64 bits is refused as written: `invalid integer "0x8000_0000_0000_0000"`;
  - **strings** — double-quoted, supporting exactly the escapes `\"` `\\` `\n` `\t` (not `\r`, `\uXXXX`, or others);
  - **booleans** (`true` / `false`), and **single-line** arrays of the above (`[1, 2, 3]` or `["A", "B"]`);
- `#` line comments and trailing comments (a `#` inside a quoted string is preserved).

**Anything outside this flat subset is a load-time config error (exit `5`) on every implementation.** Rather than accept different subsets and reconcile them one form at a time, every loader accepts exactly this grammar and refuses the rest (since v4.0.0 the Python package runs the Rust loader itself, L3-PY-005). The full-TOML forms that are therefore rejected include:

- multi-line / spanning arrays;
- the number forms listed above as refused: leading zeros (`08`, `01`), a bare trailing dot (`1.`), misplaced separators, signed or uppercase prefixes, `inf` / `nan`;
- string escapes beyond `\"` `\\` `\n` `\t` (e.g. `\r`, `\uXXXX`);
- inline tables (`{ ... }`) and date-time values;
- quoted keys (`"strict" = ...`);
- dotted keys (`decode.strict = true`), dotted section headers (`[output.no_clobber]`), and array-of-tables headers (`[[decode]]`).

A full TOML parser and a language's native number/string parsing each accept forms the other does not (`tomllib` honors dotted keys; Rust's `i64`/`f64` accept `08` / `1.`), so the loaders are pinned to this single explicit grammar instead of reconciled form by form. Two guards run the CLIs against each other in CI: a curated parity corpus (`tests/conformance/config_parity.py`) and a differential **fuzzer** (`config_fuzz.py`) that generates config documents and asserts identical accept/reject — so a new divergence is caught by CI rather than in the field. Since both CLIs run one parser, the number grammar has a third, independent judge: `python/tests/test_config_numbers.py` checks the parser against `tomllib` on about 4,000 literals, value as well as verdict.

**Duplicate keys and re-declared sections are rejected by both implementations.** A repeated `(section, key)`, or a `[section]` header declared more than once (even with different keys inside), is a load-time config error (exit `5`) on every implementation — the hand-rolled parser previously kept the *first* value / silently merged the re-opened section; it now raises, as the TOML spec requires.

The bundled `config/default.toml` stays within this subset, so a config derived from it is portable across both implementations.

### Implementations may add namespaced keys

Per L2-CFG-008, implementations MAY add additional keys under namespaces that don't collide with the shared schema (e.g., a Rust-only `[rust]` section), and implementations that don't recognize a key warn rather than reject. Today neither impl exercises this; reserved for future per-impl features.

---

## Examples

### Minimal — disable error file for cleaner output

```toml
[decode]
error_mode = "inline"
```

### Strict pipeline mode — fail fast on any anomaly

```toml
[decode]
strict = true

[output]
no_clobber = true
```

### Field-deployed analysis — extract maximum data even from corrupt recordings

```toml
[decode]
strict        = false   # default; explicit for clarity
allow_partial = true    # don't lose what was decoded

[logging]
level = "INFO"          # see recovery summary
```

### Vendor-exact output — for a byte-for-byte diff against DDC CSV

```toml
[mux]
enabled = false          # leave MUX empty like the other placeholder columns

[output]
max_sort_group = 1       # raw capture order, no equal-timestamp reordering
```

Equivalent on the command line: `--no-mux --max-sort-group 1`. See
[`VENDOR-CSV-DIFFS.md`](VENDOR-CSV-DIFFS.md) §3 and §3a.

### Focused investigation — only Bus A, only Receive transactions, no spurious

```toml
[filter]
exclude_buses = ["B"]
exclude_types = ["RT_TO_BC", "SPURIOUS_DATA", "MODE_COMMAND"]
```

### Site-wide config + per-invocation tweak

```toml
# /etc/aero1553/site.toml
[filter]
exclude_types = ["SPURIOUS_DATA"]

[logging]
level = "INFO"
```

```bash
aero1553 --config /etc/aero1553/site.toml --log-level WARNING \
            decode flight.mie \
            --exclude-rts 31
# Effective: SPURIOUS_DATA filtered (config), RT 31 filtered (CLI merge),
# log level WARNING (CLI override of INFO).
```
