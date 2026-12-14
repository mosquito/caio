# Measure file I/O

Use a release build and a separate results directory for each Python ABI.
Run these commands from the repository root on Linux. Use a file system
with at least 2 GiB of free space. The input files use about 800 MiB.
The write target uses up to 1 GiB in the system temporary directory.

```sh
export CAIO_BENCH_DATA="$PWD/benchmark/data"
uv run --no-project --with rich python benchmark/gen_data.py

for abi in 3.14 3.14t; do
    uv build --wheel --python "$abi"
    uv venv --python "$abi" ".venv-$abi"
    uv pip install --python ".venv-$abi/bin/python" --no-index --find-links dist caio
    CAIO_RESULTS="$PWD/benchmark/results/$abi" \
        ".venv-$abi/bin/python" benchmark/bench_runner.py
done

CAIO_RESULTS_GIL="$PWD/benchmark/results/3.14" \
CAIO_RESULTS_NOGIL="$PWD/benchmark/results/3.14t" \
PLOT_RESULTS="$PWD/benchmark/results/local" \
    uv run --no-project --with matplotlib --with numpy --with pillow python benchmark/plot_results.py
```

Check `sys._is_gil_enabled()` in each interpreter before comparing results.
The runner starts one process per available backend. It checks every
task result, including warm-up operations. A failed operation stops the
run. Use `bench.py --backend thread_aio` to run a single backend.

## Compare caio backends

The bars show throughput for 1 and 64 concurrent requests on the same
backend. The last panel divides sequential write throughput at 64 requests
by throughput at one request. A ratio of 1 means no change.

![Backend throughput and write speedup with the GIL](results/backend_comparison_gil.png)

![Backend throughput and write speedup without the GIL](results/backend_comparison_nogil.png)

## Read the results

The concurrency sweep uses 16 KiB blocks and 1 to 4096 concurrent requests.
The block size sweep uses 64 concurrent requests and 4 KiB to 4 MiB blocks.
Each case runs 500 warm-up operations and 10,000 timed operations. The
runner measures the wall time for all timed operations and samples about
10 percent of individual latencies. Each CSV row is one sample. Divide
`n_ops` by `wall_s` once per case to get operations per second.

The [standard](results/bench_all.csv.gz) and [free-threaded](results/bench_all_nogil.csv.gz)
data come from an Arch Linux VM with 16 virtual CPUs, Linux 7.3.8, tmpfs,
CPython 3.14.10 and CPython 3.14.7t. These runs measure cached transfers
and Python overhead. They do not measure durable writes. The VM also ran
build jobs during part of the sweep. Repeat the measurements on the target
system before you select a backend.

[Sequential throughput](results/concurrency_sweep_throughput_seq.png) ·
[Random access latency](results/concurrency_sweep_latency_rand.png) ·
[Latency distributions](results/latency_histograms.png)

Use Git LFS to download the stored data and figures. To generate the
figures from the stored data, run `plot_results.py` without the two
`CAIO_RESULTS_*` environment variables.

## Compare Python file libraries

The [aiofile benchmark](https://github.com/mosquito/aiofile/tree/9c9616359d0134043458d64153bb46b58a46d468/benchmark)
measures buffered operations on one open file. The first four rows use
the public `aiofile` API with a different caio backend in each row.
The standard library uses `asyncio.to_thread` with `preadv` and `pwritev`.
For `aiofiles` and `aiomisc.io`, the benchmark locks the shared cursor
until both the seek and the transfer finish. Those two rows show the cost
of this access pattern. Applications with a separate file per task can
get different results.

Each cell shows **reads / writes per second** for sequential 16 KiB
transfers. Each value is the median of three runs. The column headings
give the maximum number of concurrent requests.

| Library and backend | GIL, 1 | GIL, 64 | Free-threaded, 1 | Free-threaded, 64 |
|---|---:|---:|---:|---:|
| aiofile · linux_uring | 36,389 / 31,081 | 125,456 / 97,852 | 34,256 / 30,229 | 140,644 / 162,852 |
| aiofile · linux_aio | 79,111 / 75,477 | 120,448 / 101,073 | 75,196 / 74,149 | 139,604 / 127,122 |
| aiofile · thread_aio | 12,638 / 14,009 | 23,580 / 22,212 | 15,942 / 13,389 | 54,066 / 41,914 |
| aiofile · python_aio | 5,790 / 5,174 | 19,096 / 18,399 | 10,920 / 12,062 | 54,075 / 43,571 |
| Standard library | 7,844 / 17,343 | 13,004 / 12,986 | 9,815 / 25,560 | 32,561 / 31,199 |
| aiofiles | 9,657 / 9,922 | 8,054 / 7,879 | 14,656 / 12,566 | 11,514 / 9,743 |
| aiomisc.io | 9,577 / 9,969 | 6,857 / 7,485 | 14,925 / 12,431 | 11,021 / 9,234 |

The [results for each run](libraries.csv) also include random offsets,
sample counts and sampled p50 and p99 latency in microseconds. The runner
checks each byte count. It measures 4,096 transfers after 256 warm-up
operations on a 64 MiB file in tmpfs. The timer excludes open, close and
sync. The standard library also runs a direct I/O case. The table and
CSV include only the buffered cases.

### Repeat the comparison

Use the same Arch Linux VM and Python versions described above. Run the
following commands from the caio root after you build both wheels and
create both environments. Use a separate checkout of aiofile at commit
`9c9616359d0134043458d64153bb46b58a46d468`. This revision of aiofile
3.9.0 requires caio 0.12.x. The benchmark uses `--no-deps` only in the
isolated environments to keep the local Rust build of caio 0.10.2.

```sh
set -e
suite=/path/to/aiofile
for abi in 3.14 3.14t; do
    py=".venv-$abi/bin/python"
    uv pip install --python "$py" aiofiles==25.1.0 aiomisc==18.0.55 aiothreads==1.1.4
    uv pip install --python "$py" --no-deps "$suite"
    "$py" -c 'import caio._native, aiofile, aiofiles, aiomisc.io, sys; print(sys._is_gil_enabled())'
done
for run in 1 2 3; do
    for abi in 3.14 3.14t; do
        AIOFILE_BENCH_RESULTS="$PWD/benchmark/results/libraries-$abi-$run" \
            ".venv-$abi/bin/python" "$suite/benchmark/bench_runner.py" \
            --dir /dev/shm --file-size 67108864 --block-sizes 16384 \
            --concurrency-levels 1 64 --ops 4096 --warmup-ops 256
    done
done
```

Group the buffered rows by library, backend, pattern, operation and
concurrency in each TSV. Multiply one `mib_s` value per group by 64 to
get operations per second. The runner repeats the same value for each
latency sample. Use the median of the three rates for each Python ABI.
