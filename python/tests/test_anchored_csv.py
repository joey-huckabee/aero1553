"""Calendar renderings of a recording's time in the CSV (L2-WRT-025, L2-WRT-030).

`--output-time-format iso` and `dom` place a record on the calendar. A calendar-locked
recording needs a year; a freerun IRIG recording, or a Standard one with its tick rate, needs
an anchor -- the real time of its first record. Every cell checked here is rebuilt by Python
alone from the same recording's vendor (`doy`) CSV: the record's distance from the first on
the card's clock, added to the anchor with `datetime`, a Standard counter's wraps counted and
its ticks converted with exact fractions. None of the decoder's arithmetic is reused.
"""

from __future__ import annotations

import csv
import importlib.util
import io
import math
from datetime import datetime, timedelta, timezone
from fractions import Fraction
from pathlib import Path
from typing import Any

import pytest

from aero1553.cli import main
from aero1553.models import OutputTimeFormat, TimeRender
from aero1553.reader import MieFileReader
from aero1553.writer import WriteOptions, write_csv, write_csv_split

ROOT = Path(__file__).resolve().parents[2]
UTC = timezone.utc  # datetime.UTC is Python 3.11+; the package supports 3.10
EPOCH = datetime(1970, 1, 1, tzinfo=UTC)
MICROS_PER_DAY = 86_400_000_000


def _module(path: Path, name: str) -> Any:
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


golden = _module(ROOT / "tests" / "golden" / "golden.py", "golden_anchored")


@pytest.fixture(scope="module")
def recordings(tmp_path_factory: pytest.TempPathFactory) -> dict[str, Path]:
    directory = tmp_path_factory.mktemp("golden")
    names = ("a-small", "standard-small", "freerun-small")
    return {name: golden.write(name, directory) for name in names}


def _times(path: Path) -> list[str]:
    with path.open(newline="", encoding="utf-8") as fh:
        return [row[0] for row in list(csv.reader(fh))[1:]]


def _decode(tmp_path: Path, source: Path, name: str, *flags: str) -> list[str]:
    output = tmp_path / name
    assert main(["decode", str(source), "-o", str(output), *flags]) == 0
    return _times(output)


def _irig_micros(text: str) -> int:
    """A `doy` cell in microseconds since 00:00:00 on day 1."""
    day, hour, minute, rest = text.split(":")
    second, micro = rest.split(".")
    seconds = (int(hour) * 60 + int(minute)) * 60 + int(second)
    return (int(day) - 1) * MICROS_PER_DAY + seconds * 1_000_000 + int(micro)


def _anchor_micros(anchor: str) -> int:
    # Python 3.10's fromisoformat reads neither `Z` nor a fraction of other than 3 or 6 digits.
    clock, zone = anchor[:-1], "+00:00"
    if anchor[-1] not in "Zz":
        clock, zone = anchor[:-6], anchor[-6:]
    if "." in clock:
        whole, fraction = clock.split(".")
        clock = f"{whole}.{fraction.ljust(6, '0')}"
    return (datetime.fromisoformat(clock + zone) - EPOCH) // timedelta(microseconds=1)


def _half_away(q: Fraction) -> int:
    return math.floor(q + Fraction(1, 2)) if q >= 0 else -math.floor(-q + Fraction(1, 2))


def _instants(doy: list[str], anchor: str, rate: float | None) -> list[int]:
    """Each record's instant: the anchor plus its distance from the first record."""
    start = _anchor_micros(anchor)
    if rate is None:
        first = _irig_micros(doy[0])
        return [start + _irig_micros(t) - first for t in doy]
    first, previous, wraps, out = int(doy[0], 16), None, 0, []
    for text in doy:
        ticks = int(text, 16)
        if previous is not None and ticks < previous:
            wraps += 1
        previous = ticks
        elapsed = ticks + wraps * 2**32 - first
        out.append(start + _half_away(Fraction(elapsed * 1_000_000) / Fraction(rate)))
    return out


def _text(micros: int, offset_minutes: int, fmt: str) -> str:
    zone = timezone(timedelta(minutes=offset_minutes))
    local = (EPOCH + timedelta(microseconds=micros)).astimezone(zone)
    clock = local.strftime("%H:%M:%S.%f")
    if fmt == "dom":
        return f"{local.day:02d}:{clock}"
    if offset_minutes == 0:
        designator = "Z"
    else:
        sign = "-" if offset_minutes < 0 else "+"
        designator = f"{sign}{abs(offset_minutes) // 60:02d}:{abs(offset_minutes) % 60:02d}"
    return local.strftime("%Y-%m-%dT") + clock + designator


CASES = [
    ("freerun-small", "iso", "2026-07-11T15:00:00Z", 0, None),
    ("freerun-small", "dom", "2026-07-11T15:00:00Z", -330, None),
    ("freerun-small", "iso", "2024-12-31T23:59:59.999-05:00", 120, None),
    ("standard-small", "iso", "2026-07-11T15:00:00.25+02:00", 0, 1_000_000.0),
    ("standard-small", "dom", "1999-12-31T23:59:00Z", 0, 32_768.0),
    ("standard-small", "iso", "2026-07-11T15:00:00Z", -480, 20_000_000.0),
]


@pytest.mark.requirement("L2-WRT-030")
@pytest.mark.requirement("L2-WRT-025")
@pytest.mark.parametrize(("name", "fmt", "anchor", "offset", "rate"), CASES)
def test_an_anchored_calendar_rendering_is_pythons(
    tmp_path: Path,
    recordings: dict[str, Path],
    name: str,
    fmt: str,
    anchor: str,
    offset: int,
    rate: float | None,
) -> None:
    """Every row of an anchored `iso` / `dom` CSV is the anchor plus the record's distance
    from the first, shown at `--utc-offset`, as Python computes it."""
    source = recordings[name]
    rate_flags = [] if rate is None else ["--standard-tick-rate-hz", repr(rate)]
    doy = _decode(tmp_path, source, "doy.csv", *rate_flags)
    flags = ["--output-time-format", fmt, "--time-anchor", anchor]
    flags += ["--utc-offset", "Z" if offset == 0 else _text(0, offset, "iso")[-6:]]
    got = _decode(tmp_path, source, "cal.csv", *flags, *rate_flags)
    want = [_text(us, offset, fmt) for us in _instants(doy, anchor, rate)]
    assert len(got) == len(want) > 20
    mismatches = [(i, g, w) for i, (g, w) in enumerate(zip(got, want, strict=True)) if g != w]
    assert not mismatches, mismatches[:5]


@pytest.mark.requirement("L2-WRT-030")
@pytest.mark.parametrize("fmt", ["iso", "dom"])
def test_a_year_rendering_is_unchanged_and_pythons(
    tmp_path: Path, recordings: dict[str, Path], fmt: str
) -> None:
    """A calendar-locked recording's `iso` / `dom` text is its fields in the year, shown with
    the offset as a designator -- as before anchors existed, checked against Python."""
    source = recordings["a-small"]
    doy = _decode(tmp_path, source, "doy.csv")
    got = _decode(
        tmp_path, source, "cal.csv", "--output-time-format", fmt, "--year", "2024",
        "--utc-offset", "-05:00",
    )  # fmt: skip
    # Local fields in 2024, at -05:00: the instant is the local time plus five hours.
    year_start = (datetime(2024, 1, 1, tzinfo=UTC) - EPOCH) // timedelta(microseconds=1)
    want = [_text(year_start + _irig_micros(t) + 300 * 60_000_000, -300, fmt) for t in doy]
    assert got == want


@pytest.mark.requirement("L2-WRT-030")
def test_an_anchor_does_not_change_doy(tmp_path: Path, recordings: dict[str, Path]) -> None:
    """`doy` is the vendor's text, whatever the anchor: the anchor only WARNs."""
    source = recordings["freerun-small"]
    plain = _decode(tmp_path, source, "plain.csv")
    anchored = _decode(tmp_path, source, "anchored.csv", "--time-anchor", "2026-07-11T15:00:00Z")
    assert anchored == plain


def _library_rows(output: Path | io.StringIO) -> list[str]:
    if isinstance(output, Path):
        return _times(output)
    return [row[0] for row in list(csv.reader(io.StringIO(output.getvalue())))[1:]]


@pytest.mark.requirement("L2-WRT-030")
@pytest.mark.parametrize("target", ["file", "stream", "split"])
def test_the_library_writes_the_clis_anchored_rows(
    tmp_path: Path, recordings: dict[str, Path], target: str
) -> None:
    """`WriteOptions.time_anchor` gives `write_csv` -- to a file or a text stream -- and
    `write_csv_split` the CLI's anchored rows."""
    source, anchor, rate = recordings["standard-small"], "2026-07-11T15:00:00.25+02:00", 32_768.0
    want = _decode(
        tmp_path, source, "cli.csv", "--output-time-format", "iso", "--time-anchor", anchor,
        "--standard-tick-rate-hz", repr(rate), "--utc-offset", "-05:00",
    )  # fmt: skip
    opts = WriteOptions(
        time_render=TimeRender(OutputTimeFormat.ISO, None, -300),
        time_anchor=anchor,
        standard_tick_rate_hz=rate,
    )
    messages = MieFileReader(source, standard_tick_rate_hz=rate)
    output: Path | io.StringIO = io.StringIO() if target == "stream" else tmp_path / "lib.csv"
    if target == "split":
        write_csv_split(messages, output, opts)
    else:
        write_csv(messages, output, opts)
    got = _library_rows(output)
    if target == "split":
        errors = tmp_path / "lib_errors.csv"
        got += _times(errors) if errors.exists() else []
        got.sort()
        want = sorted(want)
    assert got == want


@pytest.mark.requirement("L2-WRT-030")
def test_the_library_refuses_a_malformed_anchor(
    tmp_path: Path, recordings: dict[str, Path]
) -> None:
    opts = WriteOptions(time_render=TimeRender(OutputTimeFormat.ISO), time_anchor="yesterday")
    with pytest.raises(ValueError, match='invalid time_anchor: "yesterday"'):
        write_csv(MieFileReader(recordings["freerun-small"]), tmp_path / "x.csv", opts)
    assert not (tmp_path / "x.csv").exists()
