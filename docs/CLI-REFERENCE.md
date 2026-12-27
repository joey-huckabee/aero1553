# Aero1553 — CLI Reference

Complete reference for every command-line flag the decoder accepts. Use this when:

- You need the full flag surface for a subcommand, with defaults and value ranges.
- You're scripting `aero1553` and want the exact semantics of a flag.
- You're mapping a CLI flag to its `aero1553.toml` equivalent (or vice-versa).

The **Rust and Python builds expose an identical flag surface** — every flag
below works the same in both. The Python package's command line *is* the Rust
CLI, run in-process through the package's compiled extension, so the two share
one parser and one help text by construction, and the `cli-surface-parity` check
in `tests/conformance/run.py` diffs the long-option set across both CLIs'
top-level and per-subcommand `--help` output and fails CI on any divergence. Treat this document as the reference and `--help` as the quick
reminder.

For the TOML config keys these flags override, see
[`docs/CONFIG-REFERENCE.md`](CONFIG-REFERENCE.md). For exit codes and error
classes, see [`docs/ERROR-CATALOG.md`](ERROR-CATALOG.md). For the underlying
requirement IDs (`L1-*` / `L2-*`), see [`docs/L1-REQ.md`](L1-REQ.md) /
[`docs/L2-REQ.md`](L2-REQ.md). Task-oriented walkthroughs live in
[`docs/USER-GUIDE.md`](USER-GUIDE.md) and [`docs/EXAMPLES.md`](EXAMPLES.md).

Precedence for any setting that also has a config key: **CLI flag > config file >
built-in default**.

---

## Invocation

```
aero1553 [global options] <subcommand> [subcommand options]
```

Subcommands: [`decode`](#decode) (binary → CSV), [`count`](#count) (print a record
count), [`dump`](#dump) (annotated hex dump).

### Attaching a value to a flag

Every flag that takes a value accepts **both** spellings, in both
implementations, for global and subcommand flags alike:

```bash
aero1553 decode rec.mie -o out.csv --exclude-rts 3,7        # separated
aero1553 decode rec.mie -o out.csv --exclude-rts=3,7        # joined
```

They are the same invocation and produce byte-identical output. Use whichever
suits the context — the joined form is the safer one to generate from a script,
since a variable that expands to nothing cannot silently consume the next
argument as its value.

Three details are worth stating, because each has a defensible opposite:

- **`--flag=` is the flag carrying an empty value**, not a malformed flag. What
  happens next is the individual flag's decision: a list flag treats it as an
  empty list (`--exclude-rts=` excludes nothing and decodes exactly as though
  the flag were absent), while a flag that requires content rejects it
  (`--mux-delimiter=` is a usage error, exit `4`).
- **Only the first `=` separates.** `--mux-delimiter==` sets the delimiter to
  `=`. Everything after the first `=` is the value, verbatim.
- **The separated form will not swallow a following flag.** If the next token
  looks like an option, it is a usage error (exit `4`) rather than a value:

  ```bash
  aero1553 decode rec.mie --mux-delimiter --no-mux       # error: --mux-delimiter
                                                         # requires a value
  aero1553 decode rec.mie --mux-delimiter=--no-mux       # fine: the delimiter
                                                         # is the string "--no-mux"
  ```

  The **joined form always works** for such a value, and the error message says
  so. This is why it is the right form to generate from a script.

  A token "looks like an option" when it starts with `-`, is more than one
  character, has no space in it, and does not begin like a number. Those
  exemptions are deliberate — each keeps a real invocation working:

  | Passed as a value | Treated as | Why it matters |
  |---|---|---|
  | `-` | value | `-o -` writes a file named `-` |
  | `-1`, `-5.5`, `-.5` | value | `--mux-field -1` counts from the end |
  | `- x` | value | no flag is spelled with a space |
  | `-x`, `-o`, `-abc`, `--foo` | **option → error** | almost always a forgotten value |

  Note "begins like a number", not "is a number": `-1a` is treated as a value,
  so a mistyped number is reported by **the flag itself**, naming the bad value
  (`--mux-field -1a` → *invalid `--mux-field`: "-1a"*), rather than by the
  guard, which could only have told you it looked like an option.

  This holds in every implementation and on every supported Python version —
  `-5e3`, `-0x5` and `-1a` included. (Before v4.0.0 the Python CLI used
  `argparse`, which rejected those three shapes on Python 3.10–3.13.)

Flags that take no value — `--no-mux`, `--separate-errors`, `--allow-partial`
and the rest — have nothing to attach, and `--no-mux=true` is a usage error
rather than a way to spell "on".

> This is `L2-CLI-015`. Both spellings and the rules above are pinned across
> both implementations by the `flag-eq-form-*` cases in
> `tests/conformance/manifest.json`, not merely by each implementation's own
> tests — `cli-surface-parity` compares flag *names*, which cannot see how a
> value is attached to one.

### Numeric values

A numeric value may be surrounded by ASCII whitespace (space, tab, newline,
vertical tab, form feed, carriage return), which is ignored: `--year " 2026 "`
is `--year 2026`. Whitespace inside the number, or a non-ASCII space around it,
is a usage error. The same applies to each element of a comma-separated list
such as `--include-rts 3,15`.

Integers are decimal digits with an optional sign. A value too large for the
flag is a usage error, never clamped to the largest one that fits: the limit is
2^63 - 1 for `--collapse-window-us` and `--mux-field` (whose negative values
count back from the end), and 2^64 - 1 for `dump --offset`, `--length` and
`--records`. Flags with a documented range, such as `--detect-records`, refuse
anything outside it. `--standard-tick-rate-hz` takes a decimal number with an
optional fraction and exponent (`1e6`, `.5`); hexadecimal forms such as `0x10`
are refused, and so is any value that is not finite, including `inf` and one
that overflows, such as `1e400`. `dump --offset`, `--length` and `--records`,
and each value of the RT and subaddress filters, also take hexadecimal: `0x`
or `0X` followed by hex digits (`--offset 0x48`, `--include-rts 0x0F`), with
no sign. (`L2-CLI-020`)

### File names that are not valid Unicode

A file name is whatever the operating system allows: any byte string on Linux,
and on Windows any UTF-16, including an unpaired surrogate. Such a name may be
given wherever a file is named -- an input, `--output`, `--config`,
`--manifest` -- and the file is used under exactly that name. Any other value
that is not valid Unicode is a usage error (exit `4`), and a message that
quotes one shows it escaped in ASCII (`in\xFF.mie`). (`L2-CLI-021`)

### How names and values are printed

A file name, argument, config value or operating-system message in a message is
printed by one rule (`L2-CLI-025`): printable ASCII as itself, every other
character as `\u{hex}` (`caf\u{e9}.mie`; a newline is `\u{a}`), and a byte
of a file name that is not UTF-8 as `\xNN`. Every line on stdout and stderr is
therefore ASCII, reads the same on any console, and a newline in a file name
cannot start a line of its own. The CSV is not affected: `MUX` keeps the
characters it was given.

### What a usage error prints

A command line the CLI cannot accept exits `4` and says what is wrong, then
where to look -- it does not print the whole help:

```text
ERROR [aero1553::cli] unknown decode option: --bogus
Error: unknown decode option: --bogus
Run 'aero1553 --help' for usage.
```

Only `aero1553` with no arguments at all prints the help, to stderr, and still
exits `4`. Every implementation prints these lines, the help and the version
identically, with LF line endings on every platform (`L2-CLI-022`).

### `--`: everything after this is a file name

A file whose name begins with a dash cannot be passed as an ordinary argument —
the CLI would read it as a flag. `--` marks the end of the options; every token
after it is a path, whatever it looks like:

```bash
aero1553 decode -- -weird-name.mie -o out.csv       # WRONG: -o and out.csv
                                                     # are also paths now
aero1553 decode -o out.csv -- -weird-name.mie       # right: flags first
```

Put the flags **before** the separator. That is the whole rule, and the first
example above shows why: `--` is not "escape the next token", it is "stop
parsing options entirely".

Three details:

- **Only the first `--` is consumed.** A second one is an ordinary path, which
  is how you decode a file that is genuinely called `--`.
- **It is scoped to one parser.** A `--` before the subcommand only means "the
  next word is the subcommand" — `-- decode rec.mie --no-mux` still honours
  `--no-mux`. It does suppress the global flags, so `-- --version` reports an
  unknown command instead of printing the version.
- **It is not a flag value.** `-o -- x.mie` is a usage error; `--` looks like an
  option, so it is refused as one under the rule above.

> This is `L2-CLI-016`. The separator behaves identically in every
> implementation in every position: immediately before the paths it applies to
> (`decode -o out.csv -- -weird.mie`), before the subcommand (`-- decode
> rec.mie`), and trailing after a flag's value (`decode rec.mie -o out.csv --`,
> a no-op). Before v4.0.0 the last two were not portable to the Python CLI,
> whose `argparse` rejected them.

### Global options

Global options are placed **before** the subcommand.

| Flag | Value | Default | Description |
|------|-------|---------|-------------|
| `--config PATH` | path | *(none)* | TOML configuration file. Applies to `decode`, `count`, and `dump` (the last consumes only its `[logging]` level). Must be a regular file; missing or unparseable is exit `5`. Any readable location is accepted — see [Trust boundary](CONFIG-REFERENCE.md#trust-boundary). |
| `--log-level LEVEL` | `DEBUG` \| `INFO` \| `WARNING` \| `WARN` \| `ERROR` \| `CRITICAL` \| `OFF` | `WARNING` | Log verbosity (case-insensitive). Overrides the config file's `[logging] level`. Validated after `--version` / `--help`. |
| `--no-irig-day-advisory` | — | *(advisory on)* | Never emit the one-time IRIG day-of-year advisory (`L2-LOG-001`). The advisory is logged at `INFO`, so it is **already silent at the default level** — this flag additionally suppresses it under `--log-level INFO` / `DEBUG`. Use it when you have diffed your card model's day-of-year against vendor CSV and want a readable verbose run; see [`VENDOR-CSV-DIFFS.md`](VENDOR-CSV-DIFFS.md) §5. Config-key equivalent: `[logging] irig_day_advisory = false`. Takes no value — `--no-irig-day-advisory=true` is a usage error, not a way to re-enable it. |
| `-V`, `-v`, `--version` | — | — | Print the version and exit. Both short forms are accepted, and `--version` matches in any letter case (`--VERSION`, `--Version`, …). |
| `-h`, `--help` | — | — | Print help and exit. Accepted before the subcommand and within one. A pending help flag **outranks a broken command line** — `decode --nonsense --help` prints help rather than reporting the unknown option (`L2-CLI-017`) — but it cannot rescue a flag that could not take its value (`--log-level -h` is a usage error), and after `--` it is a path rather than a request. The two builds differ in *shape*, not in content: Python (`argparse`) prints help for the given subcommand, while Rust prints one combined screen covering every subcommand regardless of where `--help` appears. The flag *surface* is identical either way, and `cli-surface-parity` in `tests/conformance/run.py` enforces that. |

---

## decode

Decode one or more MIE binary files to CSV.

```
aero1553 decode <INPUT>... [options]
```

### Input selection

Exactly one of these three methods supplies the inputs; they are **mutually
exclusive**. Passing more than one input (by any method) performs a time-sorted
multi-file merge — see [Merge](#merge-multi-file) below.

| Flag | Value | Default | Description |
|------|-------|---------|-------------|
| `INPUT...` (positional) | path(s) or `-` | — | One or more MIE recording files. More than one merges them. A lone `-` reads the recording from standard input -- see [Standard input](#standard-input). |
| `--manifest PATH` | path | *(none)* | Read input paths from a file, one per line; blank lines and `#`-comments are ignored. |
| `--glob PATTERN` | glob | *(none)* | Expand a single-directory glob (e.g. `dir/*.mie`); `*` and `?` match over the filename only. A wildcard in the directory part (`captures/**/*.mie`, `capt*/a.mie`) is a usage error (exit `4`): there is no recursion. For a set spread over several directories, list it in a `--manifest`. |

> **`--glob` selects by *filename*, not by content.** Every file whose name
> matches is treated as a recording and decoded — the glob does no content or
> extension sniffing. If the pattern catches a non-recording (a `README.txt`, a
> log file, etc.), the decoder will try to decode it. Often that fails with
> **exit 2** (`no valid records`) — and in a multi-file merge that failure
> happens *before any output is written*, so one stray file loses the whole
> batch. But **exit 2 is not guaranteed**: detection is heuristic, and a text
> file can present enough plausible structure to decode into rows, silently
> polluting the output with fabricated records rather than failing (see
> L1-EXIT-002). Raising `--lookahead-records` cuts this down a lot — and costs
> a genuine recording nothing — but no depth eliminates it. Either
> way, prefer a pattern that matches recordings
> only — `dir/*.mie` (or `dir/*.mie_irig` for the IRIG naming) — over a broad
> `dir/*`. The same applies to a `--manifest` that lists a non-recording path.
>
> If a mixed directory is unavoidable, `--allow-partial` makes a **merge** skip
> an undecodable input (WARN) and commit a `.partial` output instead of aborting
> — but it does not rescue a single-file glob, and it marks the output partial
> (signalling possible data loss), so a precise pattern is the better default.

### Standard input

`-` as the input reads the recording from standard input, so a decode can run
straight from a pipe, with no temporary file (`L2-CLI-023`):

```bash
ssh recorder 'cat /data/rec.mie' | aero1553 decode - -o rec.csv
zcat rec.mie.gz | aero1553 decode - -o rec.csv
aero1553 decode - -o rec.csv < rec.mie
```

The result is exactly what the same bytes give from a file -- rows, exit code
and warnings -- with `<stdin>` where the file's name would appear. Memory stays
constant however long the stream is. The differences all follow from a stream
having no name and being readable once:

- **`-` must be the only input.** A merge reads files: `decode - other.mie` is a
  usage error (exit `4`).
- **`MUX` is empty** -- there is no file name to take it from -- unless you set
  one with `--mux-value`.
- **No input/output collision check**: there is no input path. `--no-clobber`
  still protects the destination.
- **A terminal is refused** (exit `4`): `decode -` typed with nothing piped in
  would otherwise wait for input that cannot be typed.
- **`dump -` is refused** (exit `4`): the dump states the input's size first.
- **Don't `cat` recordings together into one pipe.** A recording ends at its
  end-of-records terminator, so `cat a.mie b.mie | aero1553 decode -` decodes
  `a` only. The decoder warns when non-zero data follows the terminator
  (`L2-RDR-022`), but the rows of `b` are not in the output. To combine
  recordings, list them as inputs: `aero1553 decode a.mie b.mie`. Merging
  several *streams* is not supported yet (`ROADMAP.md`).
- **`-` is special only as the positional input, before `--`.** `decode -- -`
  decodes a file named `-`, a manifest line or glob match of `-` is a file, and
  `-o -` still writes a file named `-`: stdout is chosen by leaving out `-o`.

On Windows, pipe from `cmd` (`type rec.mie | aero1553 decode -`), redirect
(`aero1553 decode - < rec.mie`), or use PowerShell 7.4 or later
(`cmd /c type rec.mie | aero1553 decode -`). **Windows PowerShell 5.1 corrupts
binary data piped between programs** -- it re-encodes it as text -- so do not
pipe a recording through it; redirect with `cmd` instead.

### Output

| Flag | Value | Default | Description |
|------|-------|---------|-------------|
| `-o`, `--output PATH` | path | *(stdout)* | Output CSV file. If omitted, writes to stdout (which forces inline error mode — you cannot split stdout). |
| `--format FORMAT` | `csv` \| `parquet` | `csv` | Output format. `parquet` writes the same rows and columns as the CSV, typed, to an Apache Parquet file (`L2-WRT-029`); it needs `-o` and is never written to standard output ([why](USER-GUIDE.md#why-parquet-needs--o)). Exact spelling, lower case. Overrides `[output] format`. See [`USER-GUIDE.md`](USER-GUIDE.md#parquet-output). |
| `--parquet-compression NAME` | `zstd` \| `snappy` \| `gzip` \| `none` | `zstd` | How a Parquet output's pages are compressed (`L2-WRT-029`). Same rows whichever is chosen; `zstd` is about a fifth smaller than `snappy` at the same speed, `gzip` about the size of `zstd` at twice the time. Choose `snappy` for a reader that refuses zstd (old Impala). No effect on CSV. Overrides `[output] parquet_compression`. |
| `--parquet-row-group-rows N` | integer, `1` and up, no upper limit | `65536` | Records per Parquet row group (`L2-WRT-029`): the most a Parquet decode holds in memory at once, about 280 bytes a record (twice that with the encoding thread). No upper limit -- size it to the machine. No effect on CSV. Overrides `[output] parquet_row_group_rows`. |
| `--parquet-column-workers N` | int `1..=16` | `min(cores, 8)` | Threads encoding one row group's columns, per Parquet file (`L2-WRT-029`). A Parquet decode waits on its encoder, so this is its speed setting: on the golden recording (4 CPUs) 4 workers made a decode 28% faster than 1, and 8 made it 33% faster. **The file is byte-identical at every count.** `--threads 0` starts no threads at all, so the columns are then encoded one after another whatever this says. With `--separate-errors` each of the two files has its own workers. An out-of-range value is a usage error (exit `4`). No effect on CSV. Overrides `[output] parquet_column_workers`. |
| `--parquet-profile NAME` | `impala` \| `iceberg` | `impala` | The table the Parquet file is typed for (`L2-WRT-031`). `impala` writes Impala/Hive types (`RT` a 16-bit integer) with no field IDs -- 5.13.0's only output. `iceberg` writes Iceberg types (every integer a plain 32- or 64-bit one) and numbers the columns with Parquet field IDs 1 to 46. Same rows and values either way; the file's footer names the profile (`aero1553.parquet_profile`). [`sql`](#sql) prints the matching `CREATE TABLE`. No effect on CSV. Overrides `[output] parquet_profile`. |
| `--no-clobber` | flag | off | Refuse to overwrite an existing output file (`L2-WRT-017`). Before decoding, the run is refused if any file the options could write already exists: the `-o` file; its `_errors` file with `--separate-errors`; and the `.partial` of each with `--allow-partial` — whether or not this run would have written it. The refusal is also enforced **at the commit** and is atomic (`L2-WRT-023`), so a file created while the decode is running is refused rather than overwritten. Outside Windows the commit needs a hard link: on a filesystem that cannot link (FAT, exFAT, some network shares) the run is refused before decoding, exit `1`; write the output elsewhere or drop the flag. Mirrors `[output] no_clobber`. |
| `--separate-errors` | flag | off | Route errored/spurious messages to a separate `<output>_errors.csv`, leaving only clean records in the main CSV. Default (omitted): every record goes to one CSV with the `ERROR`/`ERROR_CODE` columns populated. Stdout is always inline, so the flag is ignored there with a WARN. Mirrors `[decode] error_mode`. |
| `--max-sort-group N` | int `1..=1048576` | `65536` | Maximum consecutive same-`TIME_STAMP` records buffered while ordering rows by `RT` then `MSG` (`L1-OUT-003`, `L2-WRT-022`). **`1` disables reordering** and emits raw DDC capture order — use it with `--no-mux` for a byte-for-byte vendor-CSV diff. On overflow the run is written in arrival order with one WARN; no row is dropped. Mirrors `[output] max_sort_group`. |
| `--max-collapse-survivors N` | int `1..=1048576` | `4096` | Maximum records the `--collapse-duplicates` window retains at once (`L2-MRG-008`). `--collapse-window-us` bounds the survivor set in **time**; this bounds it in **count**, which is what makes the merge's constant-memory guarantee unconditional — a recording whose timestamps all decode alike puts every record inside one window. On reaching the cap the oldest survivor is dropped to make room, one WARN is emitted for the whole run, and collapsing becomes best-effort; no row is dropped from the output. Mirrors `[merge] max_collapse_survivors`. |
| `--threads N` | int `0..=16` | `min(cores - 1, 2)` | Worker threads that render CSV rows (`L2-WRT-027`). Decoding, ordering, `DELTA`, logging and writing stay on the main thread; workers only turn records into text, so **the output is byte-identical at every count**. **`0` renders on the decoding thread.** The default is 2 on most machines (1 on two cores, 0 on one); more than about 4 gains nothing, because the decoding thread is then the bottleneck. A recording under 2048 records starts no threads. An out-of-range value is a usage error (exit `4`). Mirrors `[output] threads`. |

### Timestamp format & detection

> **Two concerns, two flags (v3.0.0).** `--input-time-format` decides how the
> bytes on disk are **parsed**; `--output-time-format` decides how the resulting
> instant is **written** to the `TIME_STAMP` column. They are independent: any
> input encoding can feed any rendering, subject to the calendar preconditions
> below. Before v3.0.0 there was one `--time-format` flag, and it only ever did
> the first job; passing it now is a usage error naming both replacements
> (`L2-CLI-019`).
>
> **Parquet is different.** A Parquet `TIME_STAMP` is a number, not text, so
> `--output-time-format` does not affect it. `--year`, `--utc-offset`,
> `--time-anchor` and `--standard-tick-rate-hz` decide whether that number is a
> real timestamp or the recording's own count (`L2-WRT-030`; see the User Guide,
> "What TIME_STAMP holds in a Parquet file").

| Flag | Value | Default | Description |
|------|-------|---------|-------------|
| `--input-time-format FORMAT` | `auto` \| `irig` \| `standard` | `auto` | How timestamps are **parsed** (case-insensitive). `auto` probes the recording; `irig` / `standard` force the choice. Overrides `[decode] input_time_format`. **Renamed from `--time-format` in v3.0.0.** |
| `--output-time-format FORMAT` | `doy` \| `iso` \| `dom` | `doy` | How `TIME_STAMP` is **written** (case-insensitive, `L2-WRT-025`). `doy` is `DAY:HH:MM:SS.uuuuuu` — the DDC vendor rendering, and **the only setting that keeps output vendor-diffable**. `iso` is `YYYY-MM-DDTHH:MM:SS.uuuuuu` plus a zone designator. `dom` is `DD:HH:MM:SS.uuuuuu`, day of month, with the month **not** in the cell. `iso` and `dom` require a year, or for a freerun IRIG or Standard recording `--time-anchor`. No effect on a Parquet file, whose `TIME_STAMP` is a number. Mirrors `[output] output_time_format`. |
| `--year YYYY` | int `1..=9999` | *(unset)* | Calendar year used to resolve the IRIG day-of-year field (`L2-WRT-026`). An MIE recording carries **no year** — day 192 is July 10 in a leap year and July 11 in a common one — so `iso` and `dom` require one (or an anchor) and `doy` ignores it. There is no year the decoder could default to that would be right, so selecting a calendar rendering without a year or an anchor is a usage error (exit `4`) rather than a guess. No effect on an anchored rendering. **Parquet:** makes a calendar-locked recording's `TIME_STAMP` a UTC timestamp (`timestamp-utc`, `L2-WRT-030`); a day that does not exist in the year fails the decode (exit `2`). No effect on a freerun or Standard recording's. Mirrors `[output] year`. |
| `--utc-offset OFFSET` | `Z` \| `+HH:MM` \| `-HH:MM` | `Z` (UTC) | Zone designator for the `iso` rendering (`L2-WRT-025`). IRIG-B carries no timezone, so this states what the recording could not; for a calendar-locked recording it is applied as a **designator only** and never shifts the time fields, and `dom` ignores it. An **anchored** `iso` or `dom` time is an instant, shown at this offset: the offset converts it (`L2-WRT-030`). Ignored by `doy`. **Parquet:** the recording clock's offset from UTC, used with `--year` to make the timestamp; the stored value is always UTC. Mirrors `[output] utc_offset`. |
| `--time-anchor TIME` | `YYYY-MM-DDTHH:MM:SS[.ffffff]` then `Z` or `+HH:MM` / `-HH:MM` | *(unset)* | The real time of the recording's first record (before any filter), for a freerun IRIG recording, or a Standard one with `--standard-tick-rate-hz` (`L2-WRT-030`). **CSV:** `iso` and `dom` place each record in time, shown at `--utc-offset`; `doy` ignores it, with a WARN. **Parquet:** makes `TIME_STAMP` a timestamp (`timestamp-anchored`). A Standard counter's backward step is counted as one 32-bit wrap, with a WARN. The zone is required; the date must exist; one to six fraction digits. A malformed anchor is a usage error (exit `4`). An anchor on a calendar-locked recording, or on a Standard one without a tick rate, fails the decode (exit `2`), and with two or more inputs it is a usage error (exit `4`). Mirrors `[output] time_anchor`. |
| `--standard-tick-rate-hz HZ` | float > 0 | *(unset)* | Standard-counter frequency in Hz. When set, Standard timestamps convert to microseconds and join DELTA tracking; unset leaves an empty `DELTA` for Standard records (`L2-DEC-017`). Mirrors `[decode] standard_tick_rate_hz`. |
| `--detect-records N` | int `1..=32` | `8` | Records the `auto` timestamp-format probe walks before committing to IRIG vs Standard (`L2-DEC-015`). Mirrors `[decode] detect_records`. |
| `--lookahead-records N` | int `1..=32` | `2` | Total records checked per sync validation (1 candidate + `N-1` look-ahead), used for header detection, continuous validation, and recovery (`L2-SYN-026`). Mirrors `[decode] lookahead_records`. |

### Error handling

| Flag | Value | Default | Description |
|------|-------|---------|-------------|
| `--strict` | flag | off (lenient) | Raise on invalid records instead of skipping them. Overrides `[decode] strict`. |
| `--allow-partial` | flag | off | On an unrecoverable mid-file sync loss, write `<output>.partial` and exit `0` instead of exit `3` (`L1-EXIT-004`). In a merge, a per-file failure is tolerated and the combined output is committed as `.partial` — unless **every** input fails, in which case the run fails with the first failing input's own error (exit `1` or `2`) and writes nothing (`L2-MRG-004`). Mirrors `[decode] allow_partial`. |

### MUX column

The `MUX` column is populated from a field of each input's **file name** by
default, so a decoded CSV can carry the source/recorder identity encoded in the
name (`L2-WRT-020`). For example, given
`full_loadout.draw.data.1553.aa.unused.mie_irig`, the default (`.` delimiter,
field index `4`) yields `MUX = aa`. In a merge, each row carries the MUX of the
file it was decoded from. An out-of-range field leaves MUX empty. To produce
output that matches the DDC vendor CSV byte-for-byte (empty MUX), use `--no-mux`.

`--mux-value TEXT` sets MUX directly, for every row, in place of the file name's
field (`L2-WRT-028`): for a file named without a recorder field, and for
standard input, which has no name. It is refused with `--no-mux` (they
contradict), when empty (use `--no-mux`), and on a decode of two or more inputs,
where MUX is how rows tell their recorders apart (all exit `4`). In the Python
library each `MieFileReader(..., mux_value=...)` carries its own value, so a
merge of readers can label each input.

| Flag | Value | Default | Description |
|------|-------|---------|-------------|
| `--no-mux` | flag | off (MUX on) | Leave the `MUX` column empty (vendor-exact). Mirrors `[mux] enabled = false`. |
| `--mux-delimiter D` | string | `.` | Field separator used to split the filename. Mirrors `[mux] delimiter`. |
| `--mux-field N` | int | `4` | 0-based field index into the split filename; negative counts from the end. Mirrors `[mux] field`. |
| `--mux-value TEXT` | string | *(unset)* | A fixed MUX value for every row, replacing the file name's field. Not with `--no-mux`, not empty, not with 2+ inputs. Overrides `[mux] value` and `[mux] enabled = false`. Mirrors `[mux] value`. |

See [`docs/VENDOR-CSV-DIFFS.md`](VENDOR-CSV-DIFFS.md) for the vendor-exact
workflow.

### Filtering

Filter flags accept **one value**, which may be comma-separated, and are
**repeatable** (`--exclude-rts 15,31` is equivalent to `--exclude-rts 15
--exclude-rts 31`). The `--flag=VAL` form is equivalent to `--flag VAL`. The old
space-separated greedy form (`--include-rts 15 31 file.mie`) is **not** accepted —
it would consume `file.mie` as another value.

`exclude_*` flags **merge with** the config file's `[filter]` section;
`include_*` flags are **CLI-only** (no config key) and, when present, restrict
output to matching records (`L3-PY-013` / `L3-RS-010`).

| Flag | Value | Description |
|------|-------|-------------|
| `--exclude-types VAL` | names or hex | Exclude message types. Accepts names (`MODE_COMMAND`, `BC_TO_RT`, `RT_TO_BC`, `RT_TO_RT`, `BROADCAST_BC_TO_RT`, `BROADCAST_RT_TO_RT`, `SPURIOUS_DATA`) or hex codes (`0x01`, `0x02`, …). |
| `--exclude-rts VAL` | RT addresses | Exclude by RT address. |
| `--exclude-buses VAL` | `A` / `B` | Exclude by bus. |
| `--exclude-subaddresses VAL` | subaddresses | Exclude by subaddress. |
| `--include-types VAL` | names or hex | Include **only** these types (same syntax as `--exclude-types`). CLI-only. |
| `--include-rts VAL` | RT addresses | Include only these RT addresses. CLI-only. |
| `--include-buses VAL` | `A` / `B` | Include only these buses. CLI-only. |
| `--include-subaddresses VAL` | subaddresses | Include only these subaddresses. CLI-only. |

**Records with no Command Word** (`SPURIOUS_DATA`, `L2-FLT-003`) have no RT or
subaddress:

- A **standalone** one (`ERROR_CODE` `2001`) is never matched by an RT or
  subaddress exclusion, is dropped by an RT or subaddress inclusion, and is
  filtered by type and bus like any record.
- A **continuation** (`ERROR_CODE` `2000`) shares its errored parent's fate: the
  RT, subaddress and bus filters, and a type exclusion naming the parent's type,
  keep or remove the two rows together. So `--exclude-rts 15` removes RT15's
  errors *and* their continuations, and `--include-rts 15` keeps both. Type
  filters judge the continuation on its own type: `--exclude-types SPURIOUS_DATA`
  removes it, and `--include-types SPURIOUS_DATA` keeps it (without its parent).

### Merge (multi-file)

Passing more than one input (positionals, `--manifest`, or `--glob`) merges the
recordings into a single time-sorted CSV, streaming in constant memory in the
record count. Records are ordered by absolute IRIG time, so **every input must be
calendar-locked IRIG** — a Standard-format, freerun, or mixed-format set is
rejected before any output with exit code `6`. Up to `256` files may be merged at
once. Per-file failures follow the same `--strict` / lenient / `--allow-partial`
policy as a single decode. Rust and Python produce byte-identical merged output.

| Flag | Value | Default | Description |
|------|-------|---------|-------------|
| `--delta-scope SCOPE` | `per-file` \| `global` | `per-file` | Scope the `DELTA` column is measured over in a **multi-file merge** (`L2-MRG-005`). `per-file` measures each gap against the previous same-RT/MSG record from the record's *own* file, so the value matches decoding that file alone — and matches DDC vendor output, which has no merge. `global` measures across the merged timeline instead. No effect on a single input. Mirrors `[merge] delta_scope`. |
| `--collapse-duplicates` | flag | off | When several recorders on the same bus overlap, collapse each transaction's duplicate rows into one instead of inflating the count. Off by default, so the default never drops a row (multi-file merge only). Mirrors `[merge] collapse_duplicates`. |
| `--collapse-window-us N` | int µs | `0` | Timestamp tolerance for `--collapse-duplicates`, for recorders whose clocks differ slightly. `0` = exact match. Mirrors `[merge] collapse_window_us`. |

---

## count

Print the number of valid records, without producing a CSV.

```
aero1553 count <INPUT>
```

| Argument | Value | Description |
|----------|-------|-------------|
| `INPUT` (positional) | path or `-` | The MIE recording file to count; `-` reads standard input (see [Standard input](#standard-input)). |

Streams the file and prints the integer count to stdout, with a status summary on
stderr. Honors the config file's `[filter]` section (CLI filter flags are
decode-only) and the global `--config` / `--log-level`.

---

## dump

Hex dump of the binary, with optional per-record annotations. A diagnostic tool
for inspecting a corrupt or unusual file.

```
aero1553 dump <INPUT> [options]
```

| Flag | Value | Default | Description |
|------|-------|---------|-------------|
| `INPUT` (positional) | path | — | The MIE file to dump. `-` (standard input) is refused, exit `4`: the dump reports the file's size first. |
| `--raw` | flag | off | Raw hex dump with no record parsing. |
| `--offset N` | int (accepts `0x…`) | `0` | Start offset in bytes. |
| `--length N` | int (accepts `0x…`) | *(all)* | Number of bytes to dump (raw mode). |
| `--records N` | int (accepts `0x…`) | *(all)* | Maximum number of records to dump (record mode). |

`dump` consumes only the `[logging]` level from `--config`; the decode-time keys
(`input_time_format`, filters, `strict`, …) do not apply to a hex dump.

---

## sql

Print the `CREATE TABLE` statement for the Parquet files `decode --format parquet` writes
(`L1-OUT-006`, `L2-CLI-026`). It reads no recording.

```
aero1553 sql --time-stamp timestamp|count [options]
```

| Flag | Value | Default | Description |
|------|-------|---------|-------------|
| `--time-stamp KIND` | `timestamp` \| `count` | *(required)* | The `TIME_STAMP` the table holds. `timestamp` for files decoded with `--year` (a calendar-locked recording) or `--time-anchor`: their footer's `aero1553.time_stamp` is `timestamp-utc` or `timestamp-anchored`. `count` for the rest: `irig-us-of-year`, `freerun-us`, `standard-ticks`. One table cannot hold both. |
| `--profile NAME` | `impala` \| `iceberg` | `[output] parquet_profile`, else `impala` | The table's dialect, matching `decode --parquet-profile`: `impala` prints an Impala `CREATE EXTERNAL TABLE ... STORED AS PARQUET`; `iceberg` a Trino `CREATE TABLE ... WITH (format = 'PARQUET')` for the Iceberg connector, followed by a commented `add_files` statement. |
| `--table NAME` | identifier | `records` | Table name. |
| `--schema NAME` | identifier | `mil1553` | Database (Impala) or schema (Trino). |
| `--catalog NAME` | identifier | `iceberg` | Trino catalog; `iceberg` profile only (with `impala` it is a usage error). |
| `--location URI` | printable ASCII, no `'` or `\` | *(the engine's)* | The table's storage location, written as given: `hdfs://...`, `s3://...`. |
| `-o`, `--output FILE` | path | *(stdout)* | Write the statement to `FILE` instead, atomically, as `decode` writes its output. |
| `--no-clobber` | flag | off | Refuse (exit `1`) to replace an existing `FILE`. |

An identifier is letters, digits and `_`, starting with a letter (Impala also allows a
leading `_`); the Iceberg statement writes it in lower case. Column types come from the
same tablekit profile the Parquet writer uses, so the table matches the files. A build
without Parquet support (`--no-default-features`) refuses `sql`, exit `4`. See
[`USER-GUIDE.md`](USER-GUIDE.md#loading-parquet-into-a-table).

---

## Examples

```bash
# Decode to CSV
aero1553 decode recording.mie -o decoded.csv

# Drop spurious + broadcast traffic
aero1553 decode rec.mie -o clean.csv \
  --exclude-types SPURIOUS_DATA,BROADCAST_BC_TO_RT

# Only Bus A, only RT 15 (positive filters)
aero1553 decode rec.mie -o rt15.csv --include-buses A --include-rts 15

# Split errored/spurious records into a sibling _errors.csv
aero1553 decode rec.mie -o clean.csv --separate-errors

# Force Standard timestamp format with a known counter rate (enables DELTA)
aero1553 decode rec.mie -o decoded.csv \
  --input-time-format standard --standard-tick-rate-hz 1000000

# Multi-file, time-sorted merge; de-dup overlapping recorders
aero1553 decode a.mie b.mie c.mie -o merged.csv --collapse-duplicates
aero1553 decode --glob 'recordings/*.mie' -o merged.csv
aero1553 decode --manifest files.txt -o merged.csv

# Custom / disabled MUX
aero1553 decode rec.mie --mux-delimiter _ --mux-field 1 -o out.csv
aero1553 decode rec.mie --no-mux -o out.csv             # vendor-exact empty MUX

# Count records; annotated hex dump
aero1553 count recording.mie
aero1553 dump recording.mie --records 10

# Debug logging (global flag precedes the subcommand)
aero1553 --log-level DEBUG decode rec.mie -o decoded.csv
```
