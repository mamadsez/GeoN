# Installing GeoN

> **Maturity:** `0.1.0-dev`, experimental. Not for production data.

## Supported platform

GeoN is developed and validated on **Ubuntu 24.04 LTS, x86_64**. Other Linux
distributions usually work; macOS and Windows are not supported yet (see
`docs/ROADMAP.md` Phase 6).

## Prerequisites

| Requirement | Version | Why |
|---|---|---|
| Rust toolchain | **1.95 or newer** (stable) | DataFusion 56 requires 1.95; arrow-rs 60 requires 1.88 |
| C toolchain | `build-essential` (gcc, libc headers) | needed by a few transitive crates |
| Python 3 | 3.10+ (optional) | only for generating test datasets and cross-checking results |
| Disk | ~4 GB | Rust build artifacts are large in debug mode |

Install Rust with rustup:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
rustup show          # confirm your toolchain
```

Install system packages:

```bash
sudo apt-get update
sudo apt-get install -y build-essential pkg-config
```

## Build

```bash
git clone https://github.com/mamadsez/GeoN.git
cd GeoN

# Debug build (fast to compile, slow to run)
cargo build

# Release build (recommended for anything beyond a smoke test)
cargo build --release
```

The binary lands at `target/release/geon`. To put it on your `PATH`:

```bash
install -m 755 target/release/geon ~/.local/bin/geon
```

## Verify the installation

```bash
geon --version
geon --sql "SELECT ST_Area(ST_GeomFromText('POLYGON((0 0,0 2,2 2,2 0,0 0))', 4326)) AS area"
```

Expected: a one-row table with `4.0`.

## Run the tests

```bash
cargo test --workspace            # unit + integration
cargo test -p geon-core --lib     # the dependency-free kernel only (fast)
cargo bench -p geon-core          # spatial index microbenchmarks
```

## End-to-end check with a real GeoParquet file

```bash
python3 -m venv .venv && source .venv/bin/activate
pip install pyarrow shapely numpy

python3 scripts/gen_test_geoparquet.py --rows 50000 --out /tmp/geon-test
geon --sql "SELECT count(*) FROM read_geoparquet('/tmp/geon-test/cities.parquet')"
geon --sql "SELECT zone_id, count(*) FROM read_geoparquet('/tmp/geon-test/cities.parquet') c
            JOIN read_geoparquet('/tmp/geon-test/zones.parquet') z
              ON ST_Intersects(c.geometry, z.geometry)
            GROUP BY zone_id"
```

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `rustc 1.xx is not supported by datafusion` | toolchain too old | `rustup update stable` |
| `failed to run custom build command for ...` | missing C compiler | `sudo apt install build-essential` |
| `cannot open '...': No such file` | relative path resolved from CWD | use an absolute path |
| Build runs out of memory | debug builds of Arrow are heavy | `CARGO_PROFILE_DEV_DEBUG=0 cargo build` |
| `no geo metadata found`-style error | file is plain Parquet | query it as Parquet, or add GeoParquet metadata |

## Uninstall

```bash
rm ~/.local/bin/geon
rm -rf ~/.cargo/git ~/.cargo/registry   # optional: reclaim registry space
```
