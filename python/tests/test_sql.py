"""``aero1553 sql`` describes the files ``decode --format parquet`` writes.

L1-OUT-006 / L2-CLI-026 / L3-RS-023: the statement's column types come from the same
tablekit profile the Parquet writer uses, so the decoder's agreement with itself would prove
nothing. The referee is the file: each golden recording is decoded under each profile, read
by PyArrow, and every column's Parquet type is mapped to the SQL type that holds it by the
tables below -- written from the Impala and Trino Iceberg documentation, not from the
decoder -- and compared with the column ``sql`` declares.
"""

from __future__ import annotations

import importlib.util
import re
from pathlib import Path
from typing import Any

import pyarrow.parquet as pq
import pytest

from aero1553.cli import main

ROOT = Path(__file__).resolve().parents[2]

# (physical type, logical annotation) -> the SQL type a column of it is declared as.
# Impala: https://impala.apache.org/docs/build/html/topics/impala_parquet.html
IMPALA = {
    ("INT64", "TIMESTAMP"): "TIMESTAMP",
    ("INT64", "INT(64)"): "BIGINT",
    ("INT32", "INT(16)"): "SMALLINT",
    ("INT32", "INT(32)"): "INT",
    ("DOUBLE", "NONE"): "DOUBLE",
    ("BYTE_ARRAY", "STRING"): "STRING",
}
# Trino's Iceberg connector: timestamptz, long, int, double, string.
ICEBERG = {
    ("INT64", "TIMESTAMP"): "TIMESTAMP(6) WITH TIME ZONE",
    ("INT64", "NONE"): "BIGINT",
    ("INT32", "NONE"): "INTEGER",
    ("DOUBLE", "NONE"): "DOUBLE",
    ("BYTE_ARRAY", "STRING"): "VARCHAR",
}
COLUMN = re.compile(r"^  [`\"](?P<name>\w+)[`\"] (?P<type>.+?) COMMENT '[^']*',?$")


def _golden() -> Any:
    spec = importlib.util.spec_from_file_location("golden", ROOT / "tests/golden/golden.py")
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


@pytest.fixture(scope="module")
def recordings(tmp_path_factory: pytest.TempPathFactory) -> dict[str, Path]:
    directory = tmp_path_factory.mktemp("golden")
    golden = _golden()
    return {n: golden.write(n, directory) for n in ("a-small", "freerun-small")}


def _annotation(column: Any) -> str:
    logical = column.logical_type
    if logical.type == "INT":
        width = re.search(r"bitWidth=(\d+)", str(logical))
        assert width, logical
        return f"INT({width.group(1)})"
    return str(logical.type)


def _sql(capfd: pytest.CaptureFixture[str], *args: str) -> str:
    capfd.readouterr()
    assert main(["sql", *args]) == 0
    return capfd.readouterr().out


DECODES = {
    # (recording, decode flags) for each --time-stamp
    "timestamp": ("a-small", ["--year", "2024"]),
    "count": ("freerun-small", []),
}


@pytest.mark.requirement("L1-OUT-006")
@pytest.mark.requirement("L2-CLI-026")
@pytest.mark.requirement("L3-RS-023")
@pytest.mark.parametrize("time_stamp", ["timestamp", "count"])
@pytest.mark.parametrize("profile", ["impala", "iceberg"])
def test_the_table_types_every_column_of_the_file(
    tmp_path: Path,
    capfd: pytest.CaptureFixture[str],
    recordings: dict[str, Path],
    profile: str,
    time_stamp: str,
) -> None:
    name, flags = DECODES[time_stamp]
    output = tmp_path / "rec.parquet"
    argv = ["decode", str(recordings[name]), "--format", "parquet", "-o", str(output)]
    assert main([*argv, "--parquet-profile", profile, *flags]) == 0
    kind = (pq.ParquetFile(output).metadata.metadata or {})[b"aero1553.time_stamp"].decode()
    assert kind.startswith("timestamp-") == (time_stamp == "timestamp")

    statement = _sql(capfd, "--profile", profile, "--time-stamp", time_stamp)
    declared = [m.groupdict() for line in statement.splitlines() if (m := COLUMN.match(line))]
    schema = pq.ParquetFile(output).schema
    assert len(declared) == len(schema) == 46
    mapping = IMPALA if profile == "impala" else ICEBERG
    for position, (column, decl) in enumerate(zip(schema, declared, strict=True), start=1):
        if profile == "impala":
            # Impala matches a file's columns to the table's by position, and the names are
            # the CSV's.
            assert decl["name"] == column.name
        else:
            # Iceberg matches them by field ID: the table's Nth column gets ID N.
            assert decl["name"] == column.name.lower()
            field = pq.ParquetFile(output).schema_arrow.field(position - 1)
            assert field.metadata == {b"PARQUET:field_id": str(position).encode()}
        want = mapping[(column.physical_type, _annotation(column))]
        assert decl["type"] == want, (column.name, decl, want)


@pytest.mark.requirement("L2-CLI-026")
def test_the_output_file_is_the_printed_statement(
    tmp_path: Path, capfd: pytest.CaptureFixture[str]
) -> None:
    printed = _sql(capfd, "--time-stamp", "count")
    target = tmp_path / "records.sql"
    assert main(["sql", "--time-stamp", "count", "-o", str(target)]) == 0
    assert target.read_bytes() == printed.encode("ascii")
    assert main(["sql", "--time-stamp", "timestamp", "-o", str(target), "--no-clobber"]) == 1
    assert target.read_bytes() == printed.encode("ascii"), "--no-clobber replaced the file"
    assert [p.name for p in tmp_path.iterdir()] == ["records.sql"], "a temp file was left"
