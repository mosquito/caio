#!/usr/bin/env bash
# Run this script in a PyPA Linux build image.
set -euo pipefail

if ! command -v cargo >/dev/null; then
    curl --proto '=https' --tlsv1.2 -fsS https://sh.rustup.rs |
        sh -s -- -y --profile minimal --no-modify-path
    export PATH="$HOME/.cargo/bin:$PATH"
fi

if [[ -f /etc/alpine-release ]]; then
    platform=musllinux_1_2
    export RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=-crt-static"
elif [[ "$(uname -m)" == riscv64 ]]; then
    platform=manylinux_2_39
else
    platform=manylinux_2_34
fi

if (( $# == 0 )); then
    set -- cp310-cp310 cp311-cp311 cp312-cp312 cp313-cp313 \
        cp314-cp314 cp314-cp314t cp315-cp315 cp315-cp315t
fi

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/caio-target}"
for abi in "$@"; do
    python="/opt/python/$abi/bin/python"
    uvx --python "$python" --from 'maturin>=1.12,<2' maturin build \
        --locked --release --compatibility "$platform" -i "$python" -o dist
    # Import the installed wheel outside the source directory.
    site=$(mktemp -d)
    uv pip install --python "$python" --target "$site" --no-deps dist/caio-*-"$abi"-*"$platform"*.whl
    (cd "$site" && "$python" -c 'import caio._native, caio.thread_aio')
done
