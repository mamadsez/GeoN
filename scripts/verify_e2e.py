#!/usr/bin/env python3
"""Verify GeoN's end-to-end results against Shapely ground truth.

This is the correctness gate for Phase 1: it proves that the SQL surface, the
GeoParquet reader, and the spatial kernels agree with an independent, widely
trusted implementation. Without this, a benchmark number would be meaningless.

Runs the `geon` binary against the fixture produced by gen_test_geoparquet.py and
compares each result with `expected.json` within a tolerance.

Exit code 0 = all checks passed, 1 = at least one mismatch (details on stderr).
"""

from __future__ import annotations

import argparse
import json
import pathlib
import subprocess
import sys

TOL = 1e-6
FAILURES: list[str] = []


def run_sql(binary: str, sql: str, fmt: str = "json") -> object:
    proc = subprocess.run(
        [binary, "--format", fmt, "--sql", sql],
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"geon failed for {sql!r}\nstderr:\n{proc.stderr}")
    out = proc.stdout.strip()
    if not out:
        return None
    return json.loads(out)


def _is_number(v: object) -> bool:
    return isinstance(v, (int, float)) and not isinstance(v, bool)


def check(name: str, got: object, want: object, tol: float = TOL) -> None:
    """Compares one value, allowing tolerance for floats and exactness otherwise.

    Integers stay exact: a row count that is off by one must fail, even if it is
    within a float tolerance.
    """
    if _is_number(want) and _is_number(got):
        if isinstance(want, int) and isinstance(got, int):
            ok = got == want
        else:
            ok = abs(float(got) - float(want)) <= tol
    else:
        ok = got == want
    status = "PASS" if ok else "FAIL"
    print(f"[{status}] {name}: got={got!r} want={want!r}")
    if not ok:
        FAILURES.append(f"{name}: got {got!r}, want {want!r}")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--dir", type=pathlib.Path, required=True)
    ap.add_argument("--bin", required=True)
    args = ap.parse_args()

    d = args.dir
    cities = d / "cities.parquet"
    zones = d / "zones.parquet"
    expected = json.loads((d / "expected.json").read_text())
    binary = args.bin

    # 1. row count
    rows = run_sql(binary, f"SELECT count(*) AS n FROM read_geoparquet('{cities}')")
    check("cities row count", rows[0]["n"], expected["cities_rows"])

    # 2. spatial predicate (point in polygon) over the whole file
    n = run_sql(
        binary,
        f"""SELECT count(*) AS n FROM read_geoparquet('{cities}')
            WHERE ST_Intersects(geometry,
                  ST_GeomFromText('POLYGON((0 0,10 0,10 10,0 10,0 0))', 4326))""",
    )
    check("points in centre box", n[0]["n"], expected["in_center_box"])

    # 3. aggregate of a spatial measure
    area = run_sql(
        binary,
        f"SELECT round(sum(ST_Area(geometry)), 6) AS total FROM read_geoparquet('{zones}')",
    )
    check("total zone area", area[0]["total"], expected["total_zone_area"], tol=1e-5)

    # 4. polygon-with-hole area (ring handling)
    ring = run_sql(
        binary,
        f"""SELECT round(ST_Area(geometry), 6) AS a FROM read_geoparquet('{zones}')
            WHERE zone_id = 'z_ring'""",
    )
    check("ring zone area (excludes hole)", ring[0]["a"], expected["ring_area"], tol=1e-5)

    # 5. spatial join between two files
    pairs = run_sql(
        binary,
        f"""SELECT count(*) AS n
            FROM read_geoparquet('{cities}') c
            JOIN read_geoparquet('{zones}') z ON ST_Intersects(c.geometry, z.geometry)""",
    )
    check("spatial join pairs", pairs[0]["n"], expected["join_pairs"])

    # 6. per-zone counts (grouped join)
    per_zone = run_sql(
        binary,
        f"""SELECT z.zone_id AS zone_id, count(*) AS n
            FROM read_geoparquet('{cities}') c
            JOIN read_geoparquet('{zones}') z ON ST_Intersects(c.geometry, z.geometry)
            GROUP BY z.zone_id""",
    )
    got_counts = {r["zone_id"]: r["n"] for r in per_zone}
    for zid, want in expected["per_zone_counts"].items():
        check(f"zone {zid} count", got_counts.get(zid, 0), want)

    # 7. bbox accessor agrees with ST_Area-derived extent for a known zone
    xmin = run_sql(
        binary,
        f"""SELECT ST_XMin(geometry) AS x FROM read_geoparquet('{zones}')
            WHERE zone_id = 'z_center'""",
    )
    check("ST_XMin for centre zone", xmin[0]["x"], -5.0)

    print()
    if FAILURES:
        print(f"{len(FAILURES)} check(s) FAILED", file=sys.stderr)
        for f in FAILURES:
            print(f"  - {f}", file=sys.stderr)
        return 1
    print("all end-to-end checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
