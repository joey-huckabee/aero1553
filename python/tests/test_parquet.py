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
"""

from __future__ import annotations

import csv
import importlib.util
import json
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


def _check_schema(table: pa.Table, path: Path) -> None:
    """The types L2-WRT-029 clause 1 names, every column nullable."""
    for field in table.schema:
        assert field.nullable, f"{path.name}: {field.name} is not nullable"
        if field.name in WORDS:
            want = pa.int32()
        elif field.name in INT16:
            want = pa.int16()
        elif field.name in DOUBLE:
            want = pa.float64()
        else:
            want = pa.string()
        assert field.type == want, f"{path.name}: {field.name} is {field.type}, not {want}"
    metadata = pq.ParquetFile(path).metadata
    assert metadata.created_by.startswith("tablekit "), metadata.created_by


def assert_same_table(parquet_path: Path, csv_path: Path) -> int:
    """The Parquet file at `parquet_path` holds the CSV at `csv_path`, cell for cell."""
    table = pq.read_table(parquet_path)
    _check_schema(table, parquet_path)
    with csv_path.open(newline="", encoding="utf-8") as fh:
        rows = list(csv.reader(fh))
    header, body = rows[0], rows[1:]
    assert table.column_names == header
    assert table.num_rows == len(body), (parquet_path.name, table.num_rows, len(body))
    columns = [table.column(name).to_pylist() for name in header]
    for r, row in enumerate(body):
        got = [_cell(name, column[r]) for name, column in zip(header, columns, strict=True)]
        if got != row:
            diffs = [(n, g, w) for n, g, w in zip(header, got, row, strict=True) if g != w]
            pytest.fail(f"{parquet_path.name} row {r}: (column, parquet, csv) {diffs}")
    return len(body)


def _outputs(directory: Path, inputs: set[str]) -> list[str]:
    return sorted(p.name for p in directory.iterdir() if p.name not in inputs)


def _decode_both(directory: Path, argv: list[str], output: Path, inputs: set[str]) -> int:
    """Run `argv` (whose `-o` is `output`, a .csv) as is and again to Parquet; both must
    exit alike and leave the same files, extension apart."""
    as_parquet = [str(output.with_suffix(".parquet")) if a == str(output) else a for a in argv]
    # Right after the subcommand: a case may end its options with `--`.
    at = as_parquet.index("decode") + 1
    as_parquet[at:at] = ["--format", "parquet"]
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
@pytest.mark.parametrize("case", _file_cases(), ids=lambda c: c["name"])
def test_every_conformance_decode_is_the_csv(tmp_path: Path, case: dict[str, Any]) -> None:
    """Each conformance decode, its flags and config included, as CSV and as Parquet."""
    sources = _materialize(tmp_path, case)
    output = tmp_path / case.get("output_name", "out.csv")
    if output.suffix != ".csv":
        output = output.with_suffix(".csv")
    argv = _command(case, sources, output)
    assert _decode_both(tmp_path, argv, output, {s.name for s in sources}) == 0
    pairs = _pairs(tmp_path)
    assert pairs, "the decode wrote nothing"
    for parquet_path, csv_path in pairs:
        assert_same_table(parquet_path, csv_path)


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
}


@pytest.mark.requirement("L1-OUT-005")
@pytest.mark.requirement("L2-WRT-029")
@pytest.mark.parametrize("option", GOLDEN_OPTIONS, ids=str)
@pytest.mark.parametrize("name", ["a-small", "b-small", "standard-small", "freerun-small"])
def test_every_golden_decode_is_the_csv(
    tmp_path: Path, recordings: dict[str, Path], name: str, option: str
) -> None:
    """Each small golden recording, under each option that shapes the output."""
    flags = GOLDEN_OPTIONS[option]
    if name in ("standard-small", "freerun-small") and "--year" in flags:
        pytest.skip("a calendar rendering of an unanchored clock is refused (L2-WRT-026)")
    output = tmp_path / "out.csv"
    argv = ["decode", str(recordings[name]), "-o", str(output), *flags]
    assert _decode_both(tmp_path, argv, output, set()) == 0
    rows = sum(assert_same_table(p, c) for p, c in _pairs(tmp_path))
    assert rows > 0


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
        assert assert_same_table(parquet_path, csv_path) > 0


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
    [("WD01", "0401"), ("DELTA", "0.123457"), ("ERROR", "ERROR"), ("RT", "")],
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


@pytest.mark.requirement("L1-OUT-005")
@pytest.mark.requirement("L2-WRT-029")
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
    assert main(["decode", str(source), "--format", "parquet", "-o", str(parquet_path)]) == 0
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

    parquet = pq.ParquetFile(parquet_path)
    schema = parquet.schema_arrow.to_string(show_schema_metadata=False).splitlines()
    documented = (
        "TIME_STAMP: string\n" + guide.split("TIME_STAMP: string\n", 1)[1].split("\n```")[0]
    )
    kept = [line for line in documented.splitlines() if not line.startswith("...")]
    words = {f"WD{i:02d}: int32" for i in range(2, 32)}
    assert kept == [line for line in schema if line not in words]

    meta = parquet.metadata
    assert (meta.num_columns, meta.num_rows, meta.num_row_groups) == (46, 723, 1)
    assert f"created_by: {meta.created_by}\n" in guide
    cmd = meta.row_group(0).column(36)
    assert cmd.path_in_schema == "CMD"
    assert (cmd.statistics.min, cmd.statistics.max, cmd.statistics.null_count) == (10256, 63970, 33)
    assert cmd.compression == "ZSTD"
