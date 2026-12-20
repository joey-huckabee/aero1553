"""The Parquet output (``decode --format parquet``) is the CSV in another encoding.

L1-OUT-005 / L2-WRT-029: a Parquet file holds the rows of the CSV the same decode writes, in
its order, under its column names, each cell the CSV's value typed, and a null exactly where
the CSV's cell is empty. That is checked here the only way that proves it: every decode is
run twice, once to CSV and once to Parquet, and the Parquet file -- read by PyArrow, Apache
Arrow's own reader, not the parquet crate that wrote it -- is rendered back to CSV text by
the rules below and compared with the CSV cell by cell. The decodes are every conformance
case that writes a file, with its flags, configs, merges and ``.partial`` outputs, and every
small golden recording under the options that shape the output.

The rendering is this file's own: a word is four upper-case hexadecimal digits, ``DELTA``
six decimals, ``RT`` a decimal integer, text as it is, and a null an empty cell.

``TIME_STAMP`` is a 64-bit integer whose meaning depends on the recording and on what the
operator supplied (L2-WRT-030). It is rendered back to the CSV's text by Python's own
``datetime`` and integer arithmetic -- never by the decoder -- from the decode's year, UTC
offset, time anchor and tick rate, read from its command line and config file.
"""

from __future__ import annotations

import csv
import importlib.util
import json
import re
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any

import pandas as pd
import pyarrow as pa
import pyarrow.parquet as pq
import pytest

from aero1553.cli import main

ROOT = Path(__file__).resolve().parents[2]
SUITE = ROOT / "tests" / "conformance"


def _module(path: Path, name: str) -> Any:
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


golden = _module(ROOT / "tests" / "golden" / "golden.py", "golden")


def _materialize(into: Path, case: dict[str, Any]) -> list[Path]:
    """A conformance case's inputs as files, as `tests/conformance/run.py` writes them:
    named from `input_names` when given, and `<missing>` named but not written."""
    specs = case.get("inputs") or [case["input"]]
    names = case.get("input_names")
    sources = []
    for i, spec in enumerate(specs):
        source = into / (names[i] if names else f"{case['name']}-in{i}.mie")
        if spec != "<missing>":
            lines = (SUITE / spec).read_text(encoding="utf-8").splitlines()
            source.write_bytes(bytes.fromhex("".join(line.split("#", 1)[0] for line in lines)))
        sources.append(source)
    return sources


def _command(case: dict[str, Any], sources: list[Path], output: Path) -> list[str]:
    """A conformance case's `decode` command line, as `tests/conformance/run.py` builds it."""
    argv = ["--config", str(SUITE / case["config"])] if "config" in case else []
    return [
        *argv,
        *case.get("global_args", []),
        "decode",
        *case.get("subcommand_args", []),
        *(str(s) for s in sources),
        "-o",
        str(output),
        *case.get("args", []),
    ]


MICROS_PER_DAY = 86_400_000_000
UTC = timezone.utc  # datetime.UTC is Python 3.11+; the package supports 3.10
EPOCH = datetime(1970, 1, 1, tzinfo=UTC)


@dataclass
class TimeContext:
    """What a decode was told about time: the settings L2-WRT-030 types TIME_STAMP by, and
    the CSV rendering its text is in."""

    csv_format: str = "doy"
    year: int | None = None
    utc_offset_minutes: int = 0
    anchor: str | None = None
    tick_rate_hz: float | None = None
    # A freerun recording's `doy` text looks like a locked one's; the caller says which.
    freerun: bool = False
    # L2-WRT-031: the table the file is typed for.
    profile: str = "impala"

    @classmethod
    def of(cls, argv: list[str]) -> TimeContext:
        """The settings in `argv` and the config file it names; a flag beats the config."""
        ctx = cls()
        flags: dict[str, str] = {}
        i = 0
        while i < len(argv):
            arg = argv[i]
            name, eq, value = arg.partition("=")
            if name.startswith("--") and not eq and i + 1 < len(argv):
                value = argv[i + 1]
            flags[name] = value
            i += 1
        if "--config" in flags:
            # tomllib is Python 3.11+: on 3.10 a decode driven by a config file is skipped.
            tomllib = pytest.importorskip("tomllib")
            doc = tomllib.loads(Path(flags["--config"]).read_text(encoding="utf-8"))
            output, decode = doc.get("output", {}), doc.get("decode", {})
            ctx.csv_format = output.get("output_time_format", ctx.csv_format).lower()
            ctx.year = output.get("year")
            ctx.utc_offset_minutes = _offset_minutes(output.get("utc_offset", "Z"))
            ctx.anchor = output.get("time_anchor")
            rate = decode.get("standard_tick_rate_hz")
            ctx.tick_rate_hz = None if rate is None else float(rate)
            ctx.profile = output.get("parquet_profile", ctx.profile)
        if "--parquet-profile" in flags:
            ctx.profile = flags["--parquet-profile"]
        if "--output-time-format" in flags:
            ctx.csv_format = flags["--output-time-format"].strip().lower()
        if "--year" in flags:
            ctx.year = int(flags["--year"].strip())
        if "--utc-offset" in flags:
            ctx.utc_offset_minutes = _offset_minutes(flags["--utc-offset"].strip())
        if "--time-anchor" in flags:
            ctx.anchor = flags["--time-anchor"]
        if "--standard-tick-rate-hz" in flags:
            ctx.tick_rate_hz = float(flags["--standard-tick-rate-hz"].strip())
        return ctx

    def zone(self) -> timezone:
        return timezone(timedelta(minutes=self.utc_offset_minutes))

    def anchor_micros(self) -> int:
        assert self.anchor is not None
        return (anchor_datetime(self.anchor) - EPOCH) // timedelta(microseconds=1)


_ANCHOR = re.compile(
    r"(\d{4})-(\d\d)-(\d\d)T(\d\d):(\d\d):(\d\d)(?:\.(\d{1,6}))?([Zz]|[+-]\d\d:\d\d)"
)


def anchor_datetime(text: str) -> datetime:
    """An anchor as Python's `datetime`. Python 3.10's `fromisoformat` reads neither `Z`
    nor a fraction of other than three or six digits, so the fields are split here and
    `datetime` builds and checks the instant."""
    match = _ANCHOR.fullmatch(text)
    assert match, text
    *fields, fraction, zone = match.groups()
    micro = int((fraction or "").ljust(6, "0"))
    offset = timedelta(minutes=_offset_minutes(zone))
    return datetime(*map(int, fields), micro, tzinfo=timezone(offset))


def _offset_minutes(text: str) -> int:
    if text.upper() == "Z":
        return 0
    sign = -1 if text[0] == "-" else 1
    return sign * (int(text[1:3]) * 60 + int(text[4:6]))


def _irig_micros(text: str) -> int:
    """A `doy` CSV cell, `DAY:HH:MM:SS.uuuuuu`, in microseconds since 00:00:00 on day 1."""
    day, hour, minute, rest = text.split(":")
    second, micro = rest.split(".")
    seconds = (int(hour) * 60 + int(minute)) * 60 + int(second)
    return (int(day) - 1) * MICROS_PER_DAY + seconds * 1_000_000 + int(micro)


def _irig_text(micros: int) -> str:
    """Microseconds since 00:00:00 on day 1 as a `doy` CSV cell."""
    day, rest = divmod(micros, MICROS_PER_DAY)
    seconds, micro = divmod(rest, 1_000_000)
    minutes, second = divmod(seconds, 60)
    hour, minute = divmod(minutes, 60)
    return f"{day + 1}:{hour:02d}:{minute:02d}:{second:02d}.{micro:06d}"


def _time_column(table: pa.Table) -> list[int]:
    """TIME_STAMP as integers, a timestamp as its microseconds since the epoch. Read as the
    stored INT64 rather than as `datetime`s, which end at the years 1 and 9999 where an
    anchor's offset can carry an instant past."""
    return table.column("TIME_STAMP").cast(pa.int64()).to_pylist()


def time_kind(ctx: TimeContext, first: str) -> str:
    """The kind L2-WRT-030 gives a file whose recording's first CSV cell is `first`."""
    standard = first.startswith("0x")
    if ctx.anchor is not None:
        return "timestamp-anchored"
    if standard:
        return "standard-ticks"
    if ctx.freerun or first.split(":", 1)[0] == "0":
        # Day 0 is only ever freerun; otherwise the caller says, as the CSV cannot.
        return "freerun-us"
    return "irig-us-of-year" if ctx.year is None else "timestamp-utc"


def time_text(ctx: TimeContext, kind: str, first: str, value: int) -> str:
    """The CSV's TIME_STAMP cell for a Parquet `value`, rendered by Python alone."""
    if kind == "standard-ticks":
        return f"0x{value:08X}"
    if kind in ("irig-us-of-year", "freerun-us"):
        return _irig_text(value)
    local = (EPOCH + timedelta(microseconds=value)).astimezone(ctx.zone())
    clock = local.strftime("%H:%M:%S.%f")
    if ctx.csv_format == "iso":
        # A year's or an anchor's instant alike, shown at the offset (L2-WRT-030 clause 7).
        zone = "Z" if ctx.utc_offset_minutes == 0 else local.strftime("%z")
        zone = zone if zone == "Z" else f"{zone[:3]}:{zone[3:]}"
        return local.strftime("%Y-%m-%dT") + clock + zone
    if ctx.csv_format == "dom":
        return f"{local.day:02d}:{clock}"
    if kind == "timestamp-utc":
        return f"{local.timetuple().tm_yday}:{clock}"
    assert kind == "timestamp-anchored", kind
    since_anchor = value - ctx.anchor_micros()
    if first.startswith("0x"):
        assert ctx.tick_rate_hz is not None and ctx.tick_rate_hz <= 1e6
        # Exact at a rate of at most 1 MHz: each tick is a distinct microsecond.
        ticks = round(since_anchor * ctx.tick_rate_hz / 1_000_000) + int(first, 16)
        return f"0x{ticks % 2**32:08X}"
    return _irig_text(_irig_micros(first) + since_anchor)


WORDS = {f"WD{i:02d}" for i in range(1, 33)} | {"STAT", "CMD", "ERROR_CODE"}
INT16 = {"RT"}
DOUBLE = {"DELTA"}


def _cell(name: str, value: Any) -> str:
    if value is None:
        return ""
    if name in WORDS:
        return f"{value:04X}"
    if name in DOUBLE:
        return f"{value:.6f}"
    text = str(value)
    assert text, f"{name}: an empty string where the CSV's empty cell must be a null"
    return text


METADATA_KEYS = [
    "aero1553.version",
    "aero1553.time_stamp",
    "aero1553.year",
    "aero1553.utc_offset",
    "aero1553.time_anchor",
    "aero1553.standard_tick_rate_hz",
    "aero1553.parquet_profile",
]
#: L2-WRT-031: each --parquet-profile name and the tablekit profile it writes.
PROFILE_IDS = {"impala": "cloudera-impala-hive-v1", "iceberg": "iceberg-lakehouse-v1"}


def _offset_text(minutes: int) -> str:
    if minutes == 0:
        return "Z"
    sign = "-" if minutes < 0 else "+"
    return f"{sign}{abs(minutes) // 60:02d}:{abs(minutes) % 60:02d}"


def _check_metadata(path: Path, ctx: TimeContext, kind: str) -> None:
    """L2-WRT-030 clause 2: exactly the decoder's keys, each always present, each
    the setting the decode was given or empty."""
    raw = pq.ParquetFile(path).metadata.metadata or {}
    meta = {k.decode(): v.decode() for k, v in raw.items()}
    # PyArrow returns the footer's pairs as a dict whose order is its own.
    assert sorted(meta) == sorted(METADATA_KEYS), f"{path.name}: {list(meta)}"
    from aero1553 import __version__

    assert meta["aero1553.version"] == __version__
    assert meta["aero1553.time_stamp"] == kind, (path.name, meta, kind)
    assert meta["aero1553.year"] == ("" if ctx.year is None else str(ctx.year))
    assert meta["aero1553.utc_offset"] == _offset_text(ctx.utc_offset_minutes)
    assert meta["aero1553.time_anchor"] == (ctx.anchor or "")
    rate = meta["aero1553.standard_tick_rate_hz"]
    assert (float(rate) if rate else None) == ctx.tick_rate_hz
    assert meta["aero1553.parquet_profile"] == PROFILE_IDS[ctx.profile]


def _check_schema(table: pa.Table, path: Path, kind: str, profile: str = "impala") -> None:
    """The types L2-WRT-029 clause 1 and L2-WRT-030 clause 1 name, every column nullable;
    under the Iceberg profile (L2-WRT-031) every integer a plain 32- or 64-bit one and each
    column numbered by its position, 1 to 46."""
    iceberg = profile == "iceberg"
    for position, field in enumerate(table.schema, start=1):
        ids = (field.metadata or {}).get(b"PARQUET:field_id")
        assert ids == (str(position).encode() if iceberg else None), (path.name, field.name)
        assert field.nullable, f"{path.name}: {field.name} is not nullable"
        if field.name == "TIME_STAMP":
            timestamp = kind.startswith("timestamp-")
            want = pa.timestamp("us", tz="UTC") if timestamp else pa.int64()
        elif field.name in WORDS:
            want = pa.int32()
        elif field.name in INT16:
            want = pa.int32() if iceberg else pa.int16()
        elif field.name in DOUBLE:
            want = pa.float64()
        else:
            want = pa.string()
        assert field.type == want, f"{path.name}: {field.name} is {field.type}, not {want}"
    parquet = pq.ParquetFile(path)
    if iceberg:
        # Plain INT32 / INT64, not INT32 annotated as a narrower integer.
        for column in parquet.schema:
            if column.physical_type in ("INT32", "INT64") and column.name != "TIME_STAMP":
                assert column.logical_type.type == "NONE", (path.name, column.name)
    assert parquet.metadata.created_by.startswith("tablekit "), parquet.metadata.created_by


def assert_same_table(
    parquet_path: Path, csv_path: Path, ctx: TimeContext | None = None, first: str | None = None
) -> int:
    """The Parquet file at `parquet_path` holds the CSV at `csv_path`, cell for cell, under
    the time settings `ctx`; `first` is the recording's first TIME_STAMP cell, which the
    file's first row is unless a filter dropped it."""
    ctx = ctx or TimeContext()
    table = pq.read_table(parquet_path)
    with csv_path.open(newline="", encoding="utf-8") as fh:
        rows = list(csv.reader(fh))
    header, body = rows[0], rows[1:]
    first = first or (body[0][0] if body else None)
    if first is not None:
        kind = time_kind(ctx, first)
    else:
        # No row: the kind is the recording's, which a file another filter or the split
        # emptied still states; only an empty recording leaves it empty.
        raw = pq.ParquetFile(parquet_path).metadata.metadata or {}
        kind = raw.get(b"aero1553.time_stamp", b"").decode()
    _check_schema(table, parquet_path, kind, ctx.profile)
    _check_metadata(parquet_path, ctx, kind)
    assert table.column_names == header
    assert table.num_rows == len(body), (parquet_path.name, table.num_rows, len(body))
    columns = [table.column(name).to_pylist() for name in header[1:]]
    if first is not None:
        micros = _time_column(table)
        columns.insert(0, [time_text(ctx, kind, first, v) for v in micros])
    else:
        columns.insert(0, [])
    for r, row in enumerate(body):
        got = [_cell(name, column[r]) for name, column in zip(header, columns, strict=True)]
        if got != row:
            diffs = [(n, g, w) for n, g, w in zip(header, got, row, strict=True) if g != w]
            pytest.fail(f"{parquet_path.name} row {r}: (column, parquet, csv) {diffs}")
    return len(body)


def _outputs(directory: Path, inputs: set[str]) -> list[str]:
    return sorted(p.name for p in directory.iterdir() if p.name not in inputs)


def _decode_both(
    directory: Path, argv: list[str], output: Path, inputs: set[str], extra: tuple[str, ...] = ()
) -> int:
    """Run `argv` (whose `-o` is `output`, a .csv) as is and again to Parquet, with `extra`
    Parquet flags; both must exit alike and leave the same files, extension apart."""
    as_parquet = [str(output.with_suffix(".parquet")) if a == str(output) else a for a in argv]
    # Right after the subcommand: a case may end its options with `--`.
    at = as_parquet.index("decode") + 1
    as_parquet[at:at] = ["--format", "parquet", *extra]
    code = main(argv)
    assert main(as_parquet) == code
    names = _outputs(directory, inputs)
    csvs = [n for n in names if ".csv" in n]
    parquets = sorted(n.replace(".parquet", ".csv") for n in names if ".parquet" in n)
    assert csvs == parquets, f"CSV run left {csvs}, Parquet run {parquets}"
    assert len(csvs) + len(parquets) == len(names), f"stray files: {names}"
    return code


def _pairs(directory: Path) -> list[tuple[Path, Path]]:
    """Each output CSV in `directory` with its Parquet twin."""
    pairs = []
    for written in sorted(directory.iterdir()):
        if ".csv" in written.name:
            twin = directory / written.name.replace(".csv", ".parquet")
            assert twin.exists(), f"no Parquet twin of {written.name}"
            pairs.append((twin, written))
    return pairs


def _file_cases() -> list[dict[str, Any]]:
    """The conformance cases whose decode commits a file (the ones Parquet applies to)."""
    manifest = json.loads((SUITE / "manifest.json").read_text(encoding="utf-8"))
    return [
        case
        for case in manifest["cases"]
        if case.get("mode", "decode") == "decode"
        and case.get("expected_exit", 0) == 0
        and not case.get("pre_existing_output")
        and not case.get("compare_stdout")
    ]


@pytest.mark.requirement("L1-OUT-005")
@pytest.mark.requirement("L2-WRT-029")
@pytest.mark.requirement("L2-WRT-031")
@pytest.mark.parametrize("profile", ["impala", "iceberg"])
@pytest.mark.parametrize("case", _file_cases(), ids=lambda c: c["name"])
def test_every_conformance_decode_is_the_csv(
    tmp_path: Path, case: dict[str, Any], profile: str
) -> None:
    """Each conformance decode, its flags and config included, as CSV and as Parquet under
    each profile: the profile changes the types, never a value."""
    sources = _materialize(tmp_path, case)
    output = tmp_path / case.get("output_name", "out.csv")
    if output.suffix != ".csv":
        output = output.with_suffix(".csv")
    argv = _command(case, sources, output)
    extra = ("--parquet-profile", profile)
    assert _decode_both(tmp_path, argv, output, {s.name for s in sources}, extra) == 0
    pairs = _pairs(tmp_path)
    assert pairs, "the decode wrote nothing"
    ctx = TimeContext.of([*argv, *extra])
    for parquet_path, csv_path in pairs:
        assert_same_table(parquet_path, csv_path, ctx)


@pytest.fixture(scope="module")
def recordings(tmp_path_factory: pytest.TempPathFactory) -> dict[str, Path]:
    directory = tmp_path_factory.mktemp("golden")
    names = ("a-small", "b-small", "standard-small", "freerun-small")
    return {name: golden.write(name, directory) for name in names}


GOLDEN_OPTIONS = {
    "default": [],
    "separate-errors": ["--separate-errors"],
    "iso-2024": ["--output-time-format", "iso", "--year", "2024"],
    "dom-offset": ["--output-time-format", "dom", "--year", "2024", "--utc-offset", "-05:30"],
    "no-mux": ["--no-mux"],
    "filtered": ["--exclude-buses", "B"],
    "single-thread": ["--threads", "0"],
    # No effect on the CSV; the Parquet must still be the CSV under each.
    "zstd": ["--parquet-compression", "zstd"],
    "small-row-groups": ["--parquet-row-group-rows", "100", "--parquet-compression", "none"],
    # L2-WRT-031: the Iceberg profile types the columns differently and holds the same values.
    "iceberg": ["--parquet-profile", "iceberg"],
    "iceberg-year": ["--parquet-profile", "iceberg", "--year", "2024", "--separate-errors"],
    # L2-WRT-030: what TIME_STAMP holds. A year makes a calendar-locked recording's a UTC
    # instant (the CSV stays `doy`); an anchor makes a freerun or Standard one's an instant.
    "year": ["--year", "2024"],
    "year-offset": ["--year", "2024", "--utc-offset", "+09:30"],
    "anchored": [
        "--time-anchor",
        "2026-07-11T15:00:00.25-05:30",
        "--standard-tick-rate-hz",
        "1000000",
    ],
    # L2-WRT-030 clause 7: the CSV's anchored text is the same instant, shown at the offset.
    "anchored-iso": [
        "--time-anchor",
        "2026-07-11T15:00:00.25-05:30",
        "--standard-tick-rate-hz",
        "1000000",
        "--output-time-format",
        "iso",
        "--utc-offset",
        "+05:45",
    ],
    "anchored-dom": [
        "--time-anchor",
        "2026-12-31T23:59:59Z",
        "--standard-tick-rate-hz",
        "32768",
        "--output-time-format",
        "dom",
        "--utc-offset",
        "-09:00",
    ],
    "anchored-before-1970": [
        "--time-anchor",
        "1969-12-31T23:59:59.999999Z",
        "--standard-tick-rate-hz",
        "32768",
    ],
}


@pytest.mark.requirement("L1-OUT-005")
@pytest.mark.requirement("L2-WRT-029")
@pytest.mark.requirement("L2-WRT-030")
@pytest.mark.parametrize("option", GOLDEN_OPTIONS, ids=str)
@pytest.mark.parametrize("name", ["a-small", "b-small", "standard-small", "freerun-small"])
def test_every_golden_decode_is_the_csv(
    tmp_path: Path, recordings: dict[str, Path], name: str, option: str
) -> None:
    """Each small golden recording, under each option that shapes the output."""
    flags = GOLDEN_OPTIONS[option]
    anchored = "--time-anchor" in flags
    if (
        name in ("standard-small", "freerun-small")
        and "--output-time-format" in flags
        and not anchored
    ):
        pytest.skip("a calendar rendering of an unanchored clock is refused (L2-WRT-026)")
    if name in ("a-small", "b-small") and "--time-anchor" in flags:
        pytest.skip("an anchor on a calendar-locked clock is refused (L2-WRT-030)")
    output = tmp_path / "out.csv"
    argv = ["decode", str(recordings[name]), "-o", str(output), *flags]
    assert _decode_both(tmp_path, argv, output, set()) == 0
    ctx = TimeContext.of(argv)
    ctx.freerun = name == "freerun-small"
    rows = sum(assert_same_table(p, c, ctx) for p, c in _pairs(tmp_path))
    assert rows > 0


ANCHORS = [
    "2026-07-11T15:00:00Z",
    "2026-07-11T15:00:00z",
    "2024-02-29T23:59:59.999999+14:00",
    "2000-03-01T00:00:00.5-12:00",
    "1970-01-01T00:00:00Z",
    "1969-12-31T23:59:59.000001+00:00",
    "0001-01-01T00:00:00+23:59",
    "9999-12-31T23:59:59.999999-23:59",
]


@pytest.mark.requirement("L2-WRT-030")
@pytest.mark.parametrize("anchor", ANCHORS)
def test_an_anchor_is_the_instant_python_reads(
    tmp_path: Path, recordings: dict[str, Path], anchor: str
) -> None:
    """The first record of an anchored file is the anchor, to the microsecond, as Python's
    own `datetime` reads it: every offset sign, fractions of every width, a
    leap day, both sides of 1970 and both ends of the calendar."""
    output = tmp_path / "out.parquet"
    argv = ["decode", str(recordings["freerun-small"]), "--format", "parquet"]
    assert main([*argv, "-o", str(output), "--time-anchor", anchor]) == 0
    first = _time_column(pq.read_table(output))[0]
    want = anchor_datetime(anchor)
    assert first == (want - EPOCH) // timedelta(microseconds=1)


@pytest.mark.requirement("L2-WRT-030")
@pytest.mark.parametrize(
    "anchor",
    [
        "2026-07-11T15:00:00",  # no zone: not an instant
        "2026-07-11 15:00:00Z",  # Python accepts a space; the grammar does not
        "20260711T150000Z",  # basic format
        "2026-07-11T15:00Z",  # no seconds
        "2026-07-11T15:00:00.1234567Z",  # below a microsecond
        "2025-02-29T00:00:00Z",  # no such day
        "2026-07-11T24:00:00Z",
        "2026-07-11T23:59:60Z",  # leap second
        "2026-07-11T15:00:00+24:00",
        "0000-01-01T00:00:00Z",
        "2026-07-11T15:00:00+0200",
        "",
    ],
)
def test_a_malformed_anchor_is_a_usage_error(
    tmp_path: Path, recordings: dict[str, Path], anchor: str
) -> None:
    """Anything that is not exactly an instant in the grammar is refused before any input
    is read, even where Python's own reader would accept it."""
    output = tmp_path / "out.parquet"
    argv = ["decode", str(recordings["freerun-small"]), "--format", "parquet", "-o", str(output)]
    assert main([*argv, "--time-anchor", anchor]) == 4
    assert not output.exists()


@pytest.mark.requirement("L1-OUT-005")
@pytest.mark.requirement("L2-WRT-029")
@pytest.mark.parametrize("scope", ["per-file", "global"])
def test_a_merge_is_the_csv(tmp_path: Path, recordings: dict[str, Path], scope: str) -> None:
    """Two recorders merged, de-duplicated, with either DELTA scope."""
    output = tmp_path / "out.csv"
    argv = [
        "decode",
        str(recordings["a-small"]),
        str(recordings["b-small"]),
        "--collapse-duplicates",
        "--delta-scope",
        scope,
        "-o",
        str(output),
    ]
    assert _decode_both(tmp_path, argv, output, set()) == 0
    for parquet_path, csv_path in _pairs(tmp_path):
        assert assert_same_table(parquet_path, csv_path, TimeContext.of(argv)) > 0


@pytest.mark.requirement("L2-WRT-029")
def test_null_exactly_where_the_csv_is_empty(tmp_path: Path, recordings: dict[str, Path]) -> None:
    """The vendor-empty columns are all null; the others hold nulls only where the CSV
    does -- checked against the counts of empty CSV cells, not by the rendering above."""
    output = tmp_path / "out.csv"
    argv = ["decode", str(recordings["a-small"]), "-o", str(output)]
    assert _decode_both(tmp_path, argv, output, set()) == 0
    table = pq.read_table(output.with_suffix(".parquet"))
    with output.open(newline="", encoding="utf-8") as fh:
        reader = csv.DictReader(fh)
        empties: dict[str, int] = dict.fromkeys(reader.fieldnames or [], 0)
        for row in reader:
            for key, value in row.items():
                empties[key] += value == ""
    for name in ("TERM_NAME", "IM_GAP", "RCV_GAP", "XMT_GAP"):
        assert table.column(name).null_count == table.num_rows
    for name, count in empties.items():
        assert table.column(name).null_count == count, name
    assert 0 < table.column("WD02").null_count < table.num_rows
    assert 0 < table.column("ERROR").null_count < table.num_rows


@pytest.mark.requirement("L2-WRT-029")
@pytest.mark.parametrize(
    ("name", "codec"),
    [("snappy", "SNAPPY"), ("zstd", "ZSTD"), ("gzip", "GZIP"), ("none", "UNCOMPRESSED")],
)
def test_the_file_is_compressed_as_asked(
    tmp_path: Path, recordings: dict[str, Path], name: str, codec: str
) -> None:
    """`--parquet-compression`: every column chunk carries the codec asked for, read from
    the file's own metadata."""
    output = tmp_path / "out.parquet"
    argv = ["decode", str(recordings["a-small"]), "--format", "parquet", "-o", str(output)]
    assert main([*argv, "--parquet-compression", name]) == 0
    meta = pq.ParquetFile(output).metadata
    codecs = {
        meta.row_group(g).column(c).compression
        for g in range(meta.num_row_groups)
        for c in range(meta.num_columns)
    }
    assert codecs == {codec}


@pytest.mark.requirement("L2-WRT-029")
@pytest.mark.parametrize("rows", [100, 250, 10_000_000])
def test_row_groups_hold_the_rows_asked_for(
    tmp_path: Path, recordings: dict[str, Path], rows: int
) -> None:
    """`--parquet-row-group-rows`: every row group but the last holds exactly that many
    records, the last the remainder -- and a value above the recording's size is one group."""
    output = tmp_path / "out.parquet"
    argv = ["decode", str(recordings["a-small"]), "--format", "parquet", "-o", str(output)]
    assert main([*argv, "--parquet-row-group-rows", str(rows)]) == 0
    meta = pq.ParquetFile(output).metadata
    sizes = [meta.row_group(g).num_rows for g in range(meta.num_row_groups)]
    full, rest = divmod(meta.num_rows, rows)
    assert sizes == [rows] * full + ([rest] if rest else [])
    assert meta.num_rows > 250


@pytest.mark.requirement("L2-WRT-029")
def test_word_columns_hold_numbers(tmp_path: Path, recordings: dict[str, Path]) -> None:
    """The point of the format: a word is a number a query can compare, not hex text."""
    output = tmp_path / "out.parquet"
    argv = ["decode", str(recordings["a-small"]), "--format", "parquet", "-o", str(output)]
    assert main(argv) == 0
    table = pq.read_table(output)
    rt = table.column("RT").to_pylist()
    assert set(rt) - {None} <= set(range(32))
    cmd = [c for c in table.column("CMD").to_pylist() if c is not None]
    assert all(0 <= c <= 0xFFFF for c in cmd)
    # A Command Word's RT is its top five bits.
    pairs = zip(table.column("CMD").to_pylist(), rt, strict=True)
    assert all(c >> 11 == r for c, r in pairs if c is not None)


@pytest.mark.requirement("L2-WRT-029")
@pytest.mark.parametrize(
    ("column", "value"),
    [
        ("WD01", "0401"),
        ("DELTA", "0.123457"),
        ("ERROR", "ERROR"),
        ("RT", ""),
        ("TIME_STAMP", "1:00:00:00.000001"),
    ],
)
def test_the_comparison_catches_one_changed_cell(
    tmp_path: Path, recordings: dict[str, Path], column: str, value: str
) -> None:
    """The check above can fail: one cell changed in the CSV -- a word, a rounding, a null
    turned into text, a value turned into a null -- is reported."""
    output = tmp_path / "out.csv"
    argv = ["decode", str(recordings["a-small"]), "-o", str(output)]
    assert _decode_both(tmp_path, argv, output, set()) == 0
    with output.open(newline="", encoding="utf-8") as fh:
        rows = list(csv.reader(fh))
    at = rows[0].index(column)
    row = next(r for r in rows[1:] if r[at] != value and r[rows[0].index("RT")] != "")
    row[at] = value
    with output.open("w", newline="", encoding="utf-8") as fh:
        csv.writer(fh, lineterminator="\n").writerows(rows)
    with pytest.raises(pytest.fail.Exception, match=column):
        assert_same_table(output.with_suffix(".parquet"), output)


def _doc_block(text: str, marker: str) -> str:
    """The ```text block that follows `marker` in a document."""
    after = text.split(f"<!-- {marker} -->", 1)[1]
    return after.split("```text\n", 1)[1].split("\n```", 1)[0]


def _schema_lines(path: Path) -> list[str]:
    """PyArrow's schema of `path`, one line a field, as the guide shows it."""
    schema = pq.ParquetFile(path).schema_arrow.to_string(show_schema_metadata=False)
    return schema.splitlines()


@pytest.mark.requirement("L1-OUT-005")
@pytest.mark.requirement("L2-WRT-029")
@pytest.mark.requirement("L2-WRT-030")
def test_the_user_guide_example_is_what_the_decoder_writes(
    tmp_path: Path, recordings: dict[str, Path]
) -> None:
    """docs/USER-GUIDE.md "What a Parquet file looks like" shows real output: its CSV lines,
    its pandas table, its schema and its metadata are regenerated here and must match."""
    guide = (ROOT / "docs" / "USER-GUIDE.md").read_text(encoding="utf-8")
    source = recordings["a-small"]
    assert source.name == "golden.draw.data.1553.aa.unused.mie_irig"
    csv_path, parquet_path = tmp_path / "rec.csv", tmp_path / "rec.parquet"
    assert main(["decode", str(source), "-o", str(csv_path)]) == 0
    argv = ["decode", str(source), "--format", "parquet", "--year", "2024"]
    assert main([*argv, "-o", str(parquet_path)]) == 0
    assert " ".join(argv[2:]) in guide.replace(f"{source.name} ", "")
    rows = [0, 1, 58, 37]

    lines = csv_path.read_text(encoding="utf-8").splitlines()
    assert _doc_block(guide, "parquet-example-csv").splitlines() == [
        lines[0],
        *(lines[i + 1] for i in rows),
    ]

    df = pd.read_parquet(parquet_path, dtype_backend="numpy_nullable")
    cols = ["TIME_STAMP", "RT", "MSG", "WD01", "WD02", "WD32", "STAT", "CMD"]
    cols += ["MUX", "BUS", "DELTA", "ERROR", "ERROR_CODE"]
    assert _doc_block(guide, "parquet-example-table") == df.loc[rows, cols].to_string()

    documented = _doc_block(guide, "parquet-example-schema").splitlines()
    kept = [line for line in documented if not line.startswith("...")]
    words = {f"WD{i:02d}: int32" for i in range(2, 32)}
    assert kept == [line for line in _schema_lines(parquet_path) if line not in words]

    parquet = pq.ParquetFile(parquet_path)
    meta = parquet.metadata
    assert (meta.num_columns, meta.num_rows, meta.num_row_groups) == (46, 723, 1)
    documented_meta = _doc_block(guide, "parquet-example-metadata")
    assert f"created_by: {meta.created_by}\n" in documented_meta
    pairs = {k.decode(): v.decode() for k, v in (meta.metadata or {}).items()}
    shown = documented_meta.split("\n\n", 1)[1].splitlines()
    assert [line.split(":", 1)[0] for line in shown] == METADATA_KEYS
    for line in shown[1:]:  # the version is the release's, not this build's
        key, value = line.split(":", 1)
        assert pairs[key] == value.strip(), key
    cmd = meta.row_group(0).column(36)
    assert cmd.path_in_schema == "CMD"
    assert (cmd.statistics.min, cmd.statistics.max, cmd.statistics.null_count) == (10256, 63970, 33)
    assert cmd.compression == "ZSTD"


@pytest.mark.requirement("L2-WRT-030")
def test_the_user_guide_time_stamp_values_are_the_decoders(
    tmp_path: Path, recordings: dict[str, Path]
) -> None:
    """The guide's table of one record's TIME_STAMP under each decode holds the values the
    decoder writes, and Python's datetime reads each as the guide says."""
    guide = (ROOT / "docs" / "USER-GUIDE.md").read_text(encoding="utf-8")
    table = guide.split("<!-- parquet-time-kinds -->\n", 1)[1].split("\n\n", 1)[0]
    documented = {}
    for line in table.splitlines()[2:]:
        decode, value, _ = (cell.strip().strip("`") for cell in line.strip("|").split("|"))
        documented[decode] = int(value)
    output = tmp_path / "out.parquet"
    argv = ["decode", str(recordings["a-small"]), "--format", "parquet", "-o", str(output)]
    for decode, value in documented.items():
        flags = [] if decode == "nothing" else decode.split()
        assert main([*argv, *flags]) == 0
        first = _time_column(pq.read_table(output))[0]
        assert first == value, decode
    year_start = datetime(2024, 1, 1, tzinfo=UTC)
    assert year_start + timedelta(microseconds=documented["nothing"]) == datetime(
        2024, 12, 30, 23, 59, 59, 950175, tzinfo=UTC
    )
    assert EPOCH + timedelta(microseconds=documented["--year 2024"]) == datetime(
        2024, 12, 30, 23, 59, 59, 950175, tzinfo=UTC
    )


def _standard_record(rt: int, counter: int) -> bytes:
    """A 70-byte Standard-timestamp record (the conformance suite's layout) for `rt`."""
    words = [0x2302, counter >> 16, counter & 0xFFFF, (rt << 11) | (11 << 5) | 30, 0x0400]
    words += [0, 0, 0x002F, 0xCA22, 0x002F, 0xCA22] + [0] * 22 + [0xC771, 0x7800]
    return b"".join(w.to_bytes(2, "little") for w in words)


@pytest.mark.requirement("L2-WRT-030")
@pytest.mark.parametrize("threads", ["0", "2"])
def test_a_filtered_wrap_still_counts(tmp_path: Path, threads: str) -> None:
    """A Standard counter's wraps are the recording's: a filter that drops the records
    around a wrap leaves the records after it 2^32 ticks on, as an unfiltered decode has
    them."""
    source = tmp_path / "wrap.mie"
    source.write_bytes(
        b"".join(
            _standard_record(rt, counter)
            for rt, counter in [(1, 100), (2, 4_294_967_290), (2, 5), (1, 200)]
        )
    )
    output = tmp_path / "out.parquet"
    anchor = "2026-07-11T15:00:00Z"
    argv = ["decode", str(source), "--format", "parquet", "-o", str(output)]
    argv += ["--input-time-format", "standard", "--standard-tick-rate-hz", "1000000"]
    argv += ["--time-anchor", anchor, "--include-rts", "1", "--threads", threads]
    assert main(argv) == 0
    start = (anchor_datetime(anchor) - EPOCH) // timedelta(microseconds=1)
    assert _time_column(pq.read_table(output)) == [start, start + 200 + 2**32 - 100]


@pytest.mark.requirement("L2-WRT-030")
def test_a_file_no_record_reached_still_states_its_kind(
    tmp_path: Path, recordings: dict[str, Path]
) -> None:
    """When the filters drop every record, the kind is the recording's first record's: the
    footer states it and TIME_STAMP has its type."""
    output = tmp_path / "out.parquet"
    argv = ["decode", str(recordings["a-small"]), "--format", "parquet", "-o", str(output)]
    assert main([*argv, "--year", "2024", "--include-rts", "30", "--exclude-types", "0x20"]) == 0
    table = pq.read_table(output)
    assert table.num_rows == 0
    assert pa.types.is_timestamp(table.schema.field("TIME_STAMP").type)
    meta = pq.ParquetFile(output).metadata.metadata or {}
    assert meta[b"aero1553.time_stamp"] == b"timestamp-utc"
