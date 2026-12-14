#!/usr/bin/env python3
"""
Run each caio backend in a separate subprocess so thread pools from one
backend cannot influence measurements of the next.

Every per-backend CSV uses the same schema. The merge step validates that
schema instead of silently attaching an outdated header to wider rows.

Usage:
  CAIO_BENCH_DATA=/tmp/caio-bench CAIO_RESULTS=/tmp/results uv run python bench_runner.py
"""
import csv
import os
import pathlib
import subprocess
import sys

import caio

BACKENDS = [module.__name__.split(".")[-1] for module in caio.variants]

RESULTS_DIR = pathlib.Path(os.environ.get("CAIO_RESULTS", "/tmp/results"))
BENCH       = pathlib.Path(__file__).parent / "bench.py"

CSV_COLUMNS = [
    "backend",
    "sweep",
    "op",
    "concurrency",
    "chunk_bytes",
    "latency_us",
    "wall_s",
    "n_ops",
]


def run_backend(name: str):
    print(f"\n{'━' * 80}", flush=True)
    print(f"  backend: {name}", flush=True)
    print(f"{'━' * 80}", flush=True)

    subprocess.run(
        [sys.executable, str(BENCH), "--backend", name],
        check=True,
    )


def merge_results():
    # Merge all per-backend CSVs into one, rejecting incompatible files
    # rather than producing a syntactically valid but column-shifted result.
    rows: list[dict[str, str]] = []

    def collect(path: pathlib.Path):
        with path.open(newline="") as fp:
            reader = csv.DictReader(fp)
            if reader.fieldnames != CSV_COLUMNS:
                raise ValueError(f"{path} has an incompatible CSV header")
            rows.extend(reader)

    for name in BACKENDS:
        collect(RESULTS_DIR / f"bench_{name}.csv")

    merged = RESULTS_DIR / "bench_all.csv"
    with merged.open("w", newline="") as fp:
        writer = csv.DictWriter(fp, fieldnames=CSV_COLUMNS)
        writer.writeheader()
        writer.writerows(rows)
    print(f"\nMerged CSV → {merged}")


def main():
    RESULTS_DIR.mkdir(parents=True, exist_ok=True)

    for name in BACKENDS:
        run_backend(name)

    merge_results()


if __name__ == "__main__":
    main()
