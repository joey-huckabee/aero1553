"""The performance suite: Rust and Python, one report, gated on ratios.

Run from the repository root, in the Python package's environment::

    uv --directory python run python ../perf/run.py --repeat 5

It builds the golden recordings (``tests/golden``, checked against their
pinned hashes), builds the Rust harness (``rust/benches/perf.rs``) and CLI,
then runs every case -- Rust library, Python library, and both CLIs as whole
processes -- and checks what each produced against the golden pins, so a
fast wrong answer fails rather than winning. It writes ``perf-report.json``
and ``perf-report.md`` (and the GitHub job summary when there is one).

Gates (``perf/gates.json``) compare two cases *of the same run*. Shared CI
runners vary run to run by more than any regression worth catching, so an
absolute time limit would fail at random; a ratio between two cases measured
side by side on the same machine does not. Each gate's two cases are timed
again in interleaved pairs -- one run of each per round, in shuffled order --
and the gate is the median of the per-round ratios, so a runner that slows
down while one case's runs are in progress cannot decide it. A gate over its
limit is timed again for ``--confirm-rounds`` more pairs and judged on the
median of every round, so one unlucky set of seven cannot fail the build.
Everything else is reported, not gated. See ``perf/README.md``.

``--selftest-overshoot F`` proves the confirmation cannot hide a regression:
after each gate, its numerator is made slow enough to sit a fraction ``F``
beyond the limit, the gate is judged again the same way, and the run passes
only if every gate catches it.
"""

from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
import platform
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
PERF = ROOT / "perf"
RUST = ROOT / "rust"
EXE = ".exe" if sys.platform == "win32" else ""

_spec = importlib.util.spec_from_file_location("golden", ROOT / "tests" / "golden" / "golden.py")
assert _spec is not None and _spec.loader is not None
golden = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(golden)

sys.path.insert(0, str(PERF))
from cases import CASES as PY_CASES  # noqa: E402
from cases import NEEDS  # noqa: E402
from machine import cpu_model  # noqa: E402

RUST_CASES = (
    "rust.iterate",
    "rust.filter_order",
    "rust.decode_csv",
    "rust.decode_parquet",
    "rust.merge_csv",
)
IMPORTS = ("aero1553", "numpy", "pandas")


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def recording(name: str, data: Path) -> Path:
    """The golden recording ``name`` in ``data``, reused when its hash checks."""
    pinned = golden.manifest()["recordings"][name]
    path = data / pinned["file"]
    if path.exists() and sha256(path) == pinned["sha256"]:
        return path
    return golden.write(name, data)


def memory_backed_dir() -> str | None:
    """Where the cases write their CSV: memory-backed storage when there is
    some (``/dev/shm`` on Linux), else the default temporary directory.

    The write cases produce 100-150 MB of CSV per run, five runs each. On a
    CI runner's disk, dirty-page writeback then stalls some runs and not
    others -- the first run of a case was reliably fast and the rest up to 60%
    slower -- so which case a stall landed on decided a gate: the merge ratio
    read 0.91 on one run and 1.25 on the next with no code change. Writing to
    memory takes the disk out of a measurement of the decoder.
    """
    shm = Path("/dev/shm")
    return str(shm) if shm.is_dir() and os.access(shm, os.W_OK) else None


def build_rust() -> tuple[Path, Path]:
    """Build the release CLI and the bench harness; return both executables.

    Raises:
        subprocess.CalledProcessError: if either cargo invocation fails.
        RuntimeError: if cargo's JSON messages name no ``perf`` bench executable.
    """
    subprocess.run(["cargo", "build", "--release", "--quiet"], cwd=RUST, check=True)
    out = subprocess.run(
        ["cargo", "bench", "--bench", "perf", "--no-run", "--message-format=json", "--quiet"],
        cwd=RUST,
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    harness = None
    for line in out.splitlines():
        msg = json.loads(line)
        if msg.get("reason") == "compiler-artifact" and msg.get("target", {}).get("name") == "perf":
            harness = msg.get("executable")
    if not harness:
        raise RuntimeError("could not find the perf bench executable")
    return RUST / "target" / "release" / f"aero1553{EXE}", Path(harness)


def run_json(cmd: list[str]) -> dict[str, Any]:
    out = subprocess.run(cmd, check=True, capture_output=True, text=True)
    return json.loads(out.stdout.strip().splitlines()[-1])


def time_process(
    cmd: list[str], repeat: int, *, peak: bool = True, stdin: Path | None = None
) -> tuple[list[float], int | None]:
    """Wall time of a whole process, and (POSIX) its peak memory. ``stdin``
    is a file the process reads as its standard input."""
    runs = []
    for _ in range(repeat):
        with stdin.open("rb") if stdin else Path(os.devnull).open("rb") as feed:
            start = time.perf_counter()
            subprocess.run(cmd, check=True, capture_output=True, stdin=feed)
            runs.append(time.perf_counter() - start)
    peak_bytes = None
    if peak and sys.platform != "win32":
        # RUSAGE_CHILDREN is the largest child a process has had, so it is
        # read in a fresh wrapper whose only child is the command itself.
        wrapper = (
            "import resource, subprocess, sys;"
            "subprocess.run(sys.argv[1:], check=True, capture_output=True);"
            "print(resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss * 1024)"
        )
        with stdin.open("rb") if stdin else Path(os.devnull).open("rb") as feed:
            peak_bytes = int(
                subprocess.run(
                    [sys.executable, "-c", wrapper, *cmd],
                    check=True,
                    capture_output=True,
                    text=True,
                    stdin=feed,
                ).stdout
            )
    return runs, peak_bytes


def paired_ratio(
    numerator: Callable[[], float], denominator: Callable[[], float], rounds: int, seed: int
) -> list[float]:
    """Per-round ratios numerator / denominator, each round one run of each in
    shuffled order: pairing each run with the one beside it cancels a runner
    whose speed drifts during the job (the method of ``perf/baseline.py``)."""
    rng = random.Random(seed)
    ratios = []
    for _ in range(rounds):
        order = [("n", numerator), ("d", denominator)]
        rng.shuffle(order)
        times = {side: run() for side, run in order}
        ratios.append(times["n"] / times["d"])
    return ratios


def within(gate: dict[str, Any], ratio: float) -> bool:
    """Whether ``ratio`` meets the gate's ``max`` and ``min``, where it has them."""
    return ("max" not in gate or ratio <= gate["max"]) and (
        "min" not in gate or ratio >= gate["min"]
    )


def settle(trials: list[dict[str, Any]], confirm: int) -> None:
    """Judge each trial, confirming every one over its limit first.

    A trial is a gate's first rounds (``raw``, per-round ratios) and a
    ``factor`` its ratios are scaled by: 1, or the self-test's slowdown --
    scaling a round's ratio is what slowing its numerator's run by that factor
    gives the gate. A trial over its limit gets ``confirm`` more rounds and is
    judged on the median of them all: seven rounds land over a limit by luck
    now and then, a real regression stays over however many are taken. The
    confirmations run after every trial's first rounds, so a runner that slowed
    down for one gate has had minutes to recover. Only a failure is confirmed,
    so a passing run costs what it did."""
    for t in trials:
        t["first_ratio"] = statistics.median(r * t["factor"] for r in t["raw"])
        t["first_rounds"] = len(t["raw"])
        t["confirmed"] = not within(t["gate"], t["first_ratio"]) and confirm > 0
    for t in trials:
        if t["confirmed"]:
            t["raw"] += paired_ratio(t["numerator"], t["denominator"], confirm, t["seed"] + 1000)
    for t in trials:
        t["rounds"] = [r * t["factor"] for r in t["raw"]]
        t["ratio"] = statistics.median(t["rounds"])
        t["ok"] = within(t["gate"], t["ratio"])


def trial(
    gate: dict[str, Any],
    numerator: Callable[[], float],
    denominator: Callable[[], float],
    rounds: int,
    seed: int,
) -> dict[str, Any]:
    """A gate's first ``rounds`` interleaved pairs, unscaled, for ``settle``."""
    return {
        "gate": gate,
        "numerator": numerator,
        "denominator": denominator,
        "seed": seed,
        "factor": 1.0,
        "raw": paired_ratio(numerator, denominator, rounds, seed),
    }


def verdict(t: dict[str, Any]) -> dict[str, Any]:
    """A settled trial's report fields."""
    keys = ("ratio", "rounds", "first_ratio", "first_rounds", "confirmed", "ok")
    return {k: t[k] for k in keys}


def time_import(lib: str, repeat: int) -> list[float]:
    """Seconds to import ``lib`` in a fresh interpreter, ``repeat`` times."""
    code = f"import time; t = time.perf_counter(); import {lib}; print(time.perf_counter() - t)"
    return [
        float(
            subprocess.run(
                [sys.executable, "-c", code], check=True, capture_output=True, text=True
            ).stdout
        )
        for _ in range(repeat)
    ]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--repeat", type=int, default=5)
    parser.add_argument("--data", type=Path, help="Where to keep the golden recordings (cached).")
    parser.add_argument("--out", type=Path, default=Path.cwd(), help="Where to write the report.")
    parser.add_argument(
        "--small",
        action="store_true",
        help="Use the small recordings (a smoke run). Gates are reported, not enforced: "
        "they are calibrated on the large recording, and on a few hundred records "
        "fixed per-call costs dominate the ratios.",
    )
    parser.add_argument(
        "--no-gates", action="store_true", help="Report only; never fail on a gate."
    )
    parser.add_argument(
        "--gate-rounds",
        type=int,
        default=7,
        help="Interleaved rounds per gate; the gate is the median of the per-round "
        "ratios (default 7).",
    )
    parser.add_argument(
        "--confirm-rounds",
        type=int,
        default=21,
        help="More rounds for a gate over its limit, judged on the median of every "
        "round (default 21; 0 judges on the first rounds alone).",
    )
    parser.add_argument(
        "--selftest-overshoot",
        type=float,
        metavar="F",
        help="Self-test the gates: after each, slow its numerator to sit F (e.g. 0.10) "
        "beyond the limit and judge it again; pass only if every gate catches it.",
    )
    args = parser.parse_args()

    size = "small" if args.small else "large"
    a_name, b_name = f"a-{size}", f"b-{size}"
    pins = golden.manifest()
    data = args.data or Path(tempfile.mkdtemp(prefix="aero1553-perf-"))
    data.mkdir(parents=True, exist_ok=True)
    a, b = recording(a_name, data), recording(b_name, data)
    cli, harness = build_rust()
    scratch = Path(tempfile.mkdtemp(prefix="aero1553-perf-out-", dir=memory_backed_dir()))

    results: dict[str, dict[str, Any]] = {}
    problems: list[str] = []
    # One untimed-overhead run of a case, in seconds: what a gate pairs.
    once: dict[str, Callable[[], float]] = {}

    def json_once(cmd: list[str], out: Path | None) -> Callable[[], float]:
        def run() -> float:
            res = run_json([*cmd, "--repeat", "1"])
            # A gate's two outputs must not pile up in memory-backed storage.
            if out is not None:
                out.unlink(missing_ok=True)
            first = res["runs"][0]
            return float(sum(first.values()) if isinstance(first, dict) else first)

        return run

    def process_once(cmd: list[str], feed: Path | None, out: Path) -> Callable[[], float]:
        def run() -> float:
            took = time_process(cmd, 1, peak=False, stdin=feed)[0][0]
            out.unlink(missing_ok=True)
            return took

        return run

    def check(case: str, **want: Any) -> None:
        got = results[case].get("fingerprint", {})
        for key, value in want.items():
            if got.get(key) != value:
                problems.append(f"{case}: {key} = {got.get(key)!r}, expected {value!r}")

    def check_csv(case: str, path: Path, pinned: str) -> None:
        if sha256(path) != pinned:
            problems.append(f"{case}: CSV output differs from the golden pin")
        # Checked, so no longer needed -- and in memory-backed storage, each
        # output kept would hold its size in RAM for the rest of the run.
        path.unlink(missing_ok=True)

    # Interpreter start-up and imports, each in a fresh process.
    startup, _ = time_process([sys.executable, "-c", "pass"], args.repeat, peak=False)
    results["python.startup"] = {"runs": [{"start": t} for t in startup]}
    for lib in IMPORTS:
        results[f"import.{lib}"] = {"runs": [{"import": t} for t in time_import(lib, args.repeat)]}

    # Rust library cases.
    for case in RUST_CASES:
        name = case.split(".", 1)[1]
        cmd = [str(harness), "--case", name, "--input", str(a)]
        out = scratch / (f"{name}.parquet" if name == "decode_parquet" else f"{name}.csv")
        writes = name in ("decode_csv", "decode_parquet", "merge_csv")
        if name == "merge_csv":
            cmd += ["--input", str(b)]
        if writes:
            cmd += ["--output", str(out)]
        once[case] = json_once(cmd, out if writes else None)
        res = run_json([*cmd, "--repeat", str(args.repeat)])
        results[case] = {
            "runs": [{"run": t} for t in res["runs"]],
            "fingerprint": {"rows": res["rows"], "rt_sum": res["rt_sum"]},
            "peak_bytes": res["peak_bytes"],
        }
        if name == "decode_csv":
            check_csv(case, out, pins["recordings"][a_name]["csv_sha256"])
        if name == "merge_csv":
            check_csv(case, out, pins["merges"][f"{a_name}+{b_name}"]["csv_sha256"])
        if name == "decode_parquet":
            # No pinned hash: the file names the tablekit version that wrote it. Its
            # cells are checked against the CSV by python/tests/test_parquet.py; here
            # the row count is, below.
            out.unlink(missing_ok=True)

    # Both CLIs as whole processes: what an operator waits for -- reading the
    # recording from its path, and from standard input as `decode -`
    # (L2-CLI-023), which must cost no more. A stream has no file name, so its
    # MUX column is empty: it is held to the file decoded with `--no-mux`,
    # byte for byte and in time, since rendering MUX has a cost of its own.
    no_mux = scratch / "no-mux-reference.csv"
    subprocess.run([str(cli), "decode", str(a), "--no-mux", "-o", str(no_mux)], check=True)
    no_mux_sha = sha256(no_mux)
    no_mux.unlink()
    for case, cmd_head, source, pinned in (
        ("rust.cli_process", [str(cli)], [str(a)], pins["recordings"][a_name]["csv_sha256"]),
        ("rust.cli_no_mux", [str(cli)], [str(a), "--no-mux"], no_mux_sha),
        ("rust.cli_stdin", [str(cli)], ["-"], no_mux_sha),
        (
            "py.cli_process",
            [sys.executable, "-m", "aero1553"],
            [str(a)],
            pins["recordings"][a_name]["csv_sha256"],
        ),
        ("py.cli_stdin", [sys.executable, "-m", "aero1553"], ["-"], no_mux_sha),
    ):
        out = scratch / f"{case}.csv"
        cmd = [*cmd_head, "decode", *source, "-o", str(out)]
        feed = a if source == ["-"] else None
        runs, peak = time_process(cmd, args.repeat, stdin=feed)
        results[case] = {"runs": [{"process": t} for t in runs], "peak_bytes": peak}
        check_csv(case, out, pinned)
        once[case] = process_once(cmd, feed, out)

    # Python library cases.
    for case in PY_CASES:
        out = scratch / f"{case}.csv"
        cmd = [
            sys.executable,
            str(PERF / "cases.py"),
            case,
            "--input",
            str(a),
            "--output",
            str(out),
        ]
        if case == "py.merge_csv":
            cmd += ["--input", str(b)]
        once[case] = json_once(cmd, out)
        results[case] = run_json([*cmd, "--repeat", str(args.repeat)])
        if case in ("py.decode_csv", "py.cli_decode", "py.csv_pandas"):
            check_csv(case, out, pins["recordings"][a_name]["csv_sha256"])
        if case == "py.merge_csv":
            check_csv(case, out, pins["merges"][f"{a_name}+{b_name}"]["csv_sha256"])

    pinned_a = pins["recordings"][a_name]
    check("rust.iterate", rows=pinned_a["rows"], rt_sum=pinned_a["rt_sum"])
    check("rust.decode_csv", rows=pinned_a["rows"])
    check("rust.decode_parquet", rows=pinned_a["rows"])
    check("rust.merge_csv", rows=pins["merges"][f"{a_name}+{b_name}"]["rows"])
    for case in (
        "py.iterate",
        "py.columns_numpy",
        "py.columns_pandas",
        "py.columns_pandas_numeric",
        "py.to_dict_dataclass",
        "py.attrs_dataclass",
        "py.to_dict_pandas",
        "py.attrs_pandas",
        "py.csv_pandas",
    ):
        check(case, rows=pinned_a["rows"], rt_sum=pinned_a["rt_sum"])
    check("py.decode_csv", rows=pinned_a["rows"])
    check("py.cli_decode", exit=0)
    check("py.filter_order", **results["rust.filter_order"]["fingerprint"])

    # Summaries: best total per case, import cost, and a total that adds it back.
    import_median = {
        lib: statistics.median(r["import"] for r in results[f"import.{lib}"]["runs"])
        for lib in IMPORTS
    }
    for case, res in results.items():
        totals = [sum(run.values()) for run in res["runs"]]
        res["best"] = min(totals)
        res["median"] = statistics.median(totals)
        needs = (
            ["aero1553", *NEEDS[case]]
            if case.startswith("py.") and case not in ("py.cli_process", "py.cli_stdin")
            else []
        )
        res["imports"] = {lib: import_median[lib] for lib in needs}
        res["total_with_imports"] = res["best"] + sum(res["imports"].values())
        rows = res.get("fingerprint", {}).get("rows") or (
            pinned_a["rows"] if "cli" in case else None
        )
        res["rows_per_s"] = rows / res["best"] if rows else None

    # Gates.
    gates = json.loads((PERF / "gates.json").read_text(encoding="utf-8"))["gates"]
    once_of = [(once[g["numerator"]], once[g["denominator"]]) for g in gates]
    trials = [trial(g, *once_of[i], args.gate_rounds, seed=i) for i, g in enumerate(gates)]
    settle(trials, args.confirm_rounds)
    gate_results = [
        {
            **g,
            **verdict(t),
            "best_ratio": results[g["numerator"]]["best"] / results[g["denominator"]]["best"],
        }
        for g, t in zip(gates, trials, strict=True)
    ]
    if args.selftest_overshoot is not None:
        # Each gate's numerator slowed so the ratio sits the overshoot beyond
        # the limit. The slowdown is aimed from where this runner put the
        # ratio, over every round taken of the gate: a fixed one would cross
        # the limit on one CPU type and not another, and one set of seven can
        # be a slow phase of the runner that leaves the aim short.
        over = 1 + args.selftest_overshoot
        injected = []
        for i, (g, t) in enumerate(zip(gates, trials, strict=True)):
            new = trial(g, *once_of[i], args.gate_rounds, seed=i + 2000)
            target = g["max"] * over if "max" in g else g["min"] / over
            new["factor"] = target / statistics.median(t["raw"] + new["raw"])
            new["target"] = target
            injected.append(new)
        settle(injected, args.confirm_rounds)
        for result, t in zip(gate_results, injected, strict=True):
            result["selftest"] = {"target": t["target"], "factor": t["factor"], **verdict(t)}

    shutil.rmtree(scratch, ignore_errors=True)

    report = {
        "environment": {
            "aero1553": _version(),
            "python": platform.python_version(),
            "platform": f"{platform.system()} {platform.machine()}",
            "cpu": cpu_model(),
            # The default decode thread count follows it (L2-WRT-027).
            "cpu_count": os.cpu_count(),
            "recording": {"a": pinned_a, "b": pins["recordings"][b_name]},
            "repeat": args.repeat,
            "gate_rounds": args.gate_rounds,
            "confirm_rounds": args.confirm_rounds,
            "selftest_overshoot": args.selftest_overshoot,
        },
        "cases": results,
        "gates": gate_results,
        "problems": problems,
    }
    args.out.mkdir(parents=True, exist_ok=True)
    (args.out / "perf-report.json").write_bytes(
        (json.dumps(report, indent=2) + "\n").encode("utf-8")
    )
    markdown = render(report)
    (args.out / "perf-report.md").write_bytes(markdown.encode("utf-8"))
    print(markdown)
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with Path(summary).open("a", encoding="utf-8") as fh:
            fh.write(markdown)

    if problems:
        return 1
    if args.selftest_overshoot is not None:
        # The self-test passes when every injected regression was caught; the
        # unmodified gates are the ordinary run's to judge.
        return 0 if all(not g["selftest"]["ok"] for g in gate_results) else 1
    enforce = not args.no_gates and not args.small
    if enforce and not all(g["ok"] for g in gate_results):
        return 1
    return 0


def _version() -> str:
    import aero1553

    return aero1553.__version__


def render(report: dict[str, Any]) -> str:
    env = report["environment"]
    a = env["recording"]["a"]
    lines = [
        "## Performance report",
        "",
        f"aero1553 {env['aero1553']} | Python {env['python']} | {env['platform']} | "
        f"{env['cpu']} | {env['cpu_count']} CPUs | "
        f"{a['rows']:,} records ({a['bytes'] / 1e6:.2f} MB golden recording) | "
        f"{env['repeat']} runs per case",
        "",
        "Times are seconds. **Best** is the fastest run; **Total** adds the median import time of "
        "every library the case uses (each measured in a fresh interpreter) to that best run. "
        "Process cases include interpreter start-up and imports already.",
        "",
        "| Case | Phases (best run) | Runs | Best | Imports | Total | Records/s | Peak MB |",
        "|---|---|---|---:|---|---:|---:|---:|",
    ]
    for case, res in report["cases"].items():
        best_run = min(res["runs"], key=lambda r: sum(r.values()))
        phases = ", ".join(f"{k} {v:.3f}" for k, v in best_run.items()) if len(best_run) > 1 else ""
        runs = " ".join(f"{sum(r.values()):.3f}" for r in res["runs"])
        imports = ", ".join(f"{k} {v:.3f}" for k, v in res["imports"].items())
        rate = f"{res['rows_per_s']:,.0f}" if res.get("rows_per_s") else ""
        peak = f"{res['peak_bytes'] / 1e6:,.0f}" if res.get("peak_bytes") else ""
        lines.append(
            f"| `{case}` | {phases} | {runs} | {res['best']:.3f} | {imports} | "
            f"{res['total_with_imports']:.3f} | {rate} | {peak} |"
        )
    lines += [
        "",
        f"### Gates (median of {env['gate_rounds']} interleaved paired rounds; "
        f"{env['confirm_rounds']} more when over the limit)",
        "",
        "| Gate | Ratio | Rounds | First | Best / best | Limit | Result |",
        "|---|---:|---:|---:|---:|---|---|",
    ]
    for g in report["gates"]:
        lines.append(f"| {g['name']} (`{g['numerator']}` / `{g['denominator']}`) | {cells(g)} |")
    if env["selftest_overshoot"] is not None:
        lines += [
            "",
            f"### Self-test: each numerator slowed to {env['selftest_overshoot']:.0%} "
            "beyond its limit (caught = FAIL)",
            "",
            "| Gate | Factor | Ratio | Rounds | First | Target | Limit | Result |",
            "|---|---:|---:|---:|---:|---:|---|---|",
        ]
        for g in report["gates"]:
            t = {**g, **g["selftest"]}
            lines.append(f"| {g['name']} | {t['factor']:.3f} | {cells(t, target=True)} |")
    if report["problems"]:
        lines += ["", "### Wrong answers", ""] + [f"- {p}" for p in report["problems"]]
    else:
        lines += ["", "Every case's output matched the golden pins."]
    return "\n".join(lines) + "\n"


def cells(g: dict[str, Any], *, target: bool = False) -> str:
    """A gate's ratio, round range, first-rounds median and verdict, as table cells."""
    limit = " and ".join(f"{k} {g[k]}" for k in ("min", "max") if k in g)
    first = f"{g['first_ratio']:.3f} ({g['first_rounds']})" if g["confirmed"] else ""
    verdict = "pass" if g["ok"] else "**FAIL**"
    if g["confirmed"]:
        verdict += f" after {len(g['rounds'])} rounds"
    extra = f"{g['target']:.3f} | " if target else f"{g['best_ratio']:.3f} | "
    return (
        f"{g['ratio']:.3f} | {min(g['rounds']):.3f}-{max(g['rounds']):.3f} | {first} | "
        f"{extra}{limit} | {verdict}"
    )


if __name__ == "__main__":
    sys.exit(main())
