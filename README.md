# Inference Profiler: Prompt 01 development checkpoint

**Status: `IMPLEMENTED_UNVERIFIED`.** This source has never been compiled, and no tests or benchmarks have been run. Expect compile errors on the first build. `CHECKPOINT.json` lists the known defects, missing deliverables and next steps.

The crate and its binary are both named `inference-profiler`.

## System dependencies

| Dependency | Needed for | Notes |
| --- | --- | --- |
| Rust and Cargo | Building | Edition 2021. `Cargo.toml` declares Rust 1.70 as the minimum, which is unconfirmed. |
| C linker (`gcc` or `clang`) | Building | Used by `rustc` for the final link. |
| SQLite development library | Building and running | Linked as `sqlite3`. Use SQLite 3.38 or later: the schema uses `STRICT` tables (added in 3.37) and `json_valid` (built in by default from 3.38). |
| Linux `/proc` and `/sys/class/drm` | CPU, RAM and AMD GPU telemetry | Optional. Metrics are recorded as unknown when these are absent. |
| `nvidia-smi` on `PATH` | NVIDIA GPU telemetry | Optional. Metrics are recorded as unknown when it is absent. |
| Python 3 | `preflight/` only | Not needed to build or run the profiler. |

There are no crates.io dependencies, so the build does not need network access.

Debian or Ubuntu:

```sh
sudo apt-get install build-essential libsqlite3-dev
```

Fedora:

```sh
sudo dnf install gcc sqlite-devel
```

macOS:

```sh
xcode-select --install
```

## Build

```sh
cargo build --release --locked
./target/release/inference-profiler help
```

If SQLite is installed outside the linker's search path, point the build at the directory that holds the library:

```sh
SQLITE3_LIB_DIR=/path/to/lib cargo build --release --locked
```

`Cargo.lock` was written by hand. If Cargo rejects it, run `cargo generate-lockfile` and build again.

`cargo test` has nothing to run yet because no tests have been written.

## Input files you need to supply

No example configuration or mock profile exists yet. The `validate`, `run` and `simulate` commands need an experiment configuration, and `simulate` and `mock-server` need a mock profile. The accepted fields are defined in `src/config.rs` and in `MockProfile::from_json` in `src/mock.rs`.

For `simulate`, `target.base_url` must include an explicit port and end in `/v1`, because the mock server binds to that address and serves that path.

## Preflight utilities

`preflight/rsparse.py` is a hand-written parser for a subset of Rust. `preflight/std.stub` holds standard library signatures for a type checker that has not been written. A successful parse says nothing about types, borrows or name resolution, and it is not evidence that the code compiles.

To parse the packaged source:

```sh
cd preflight
python3 - <<'PY'
from pathlib import Path
import rsparse

macros = {}
rsparse.parse_file("../src/contracts.rs", macros)
sources = [*sorted(Path("../src").glob("*.rs")), Path("../build.rs")]
for source in sources:
    rsparse.parse_file(str(source), dict(macros))
print(f"parsed {len(sources)} files")
PY
```

## Integrity

`SHA256SUMS` covers every file in the archive except itself.

```sh
sha256sum -c SHA256SUMS
```

On macOS, use `shasum -a 256 -c SHA256SUMS`.
