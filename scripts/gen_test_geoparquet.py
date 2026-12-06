#!/usr/bin/env python3
"""Generate a GeoParquet fixture for GeoN's end-to-end tests.

Writes a deterministic dataset so that Shapely-based cross-checks can assert exact
expected values. Emits:
  <out>/cities.parquet       point features with name/population
  <out>/zones.parquet        polygon features with zone_id/name
  <out>/expected.json        ground-truth aggregates computed with Shapely

The geo metadata is written explicitly (rather than relying on a geopandas
version) so the fixture exercises exactly the GeoParquet 1.0.0 contract GeoN reads.
"""

from __future__ import annotations

import argparse
import json
import math
import pathlib
import random

import pyarrow as pa
import pyarrow.parquet as pq
from shapely.geometry import Point, Polygon, mapping
from shapely import wkb as shapely_wkb
from shapely import wkt as shapely_wkt


GEO_KEY = "geo"


def geo_metadata(primary: str, geom_type: str, srid: int = 4326) -> str:
    return json.dumps(
        {
            "version": "1.0.0",
            "primary_column": primary,
            "columns": {
                primary: {
                    "encoding": "WKB",
                    "geometry_types": [geom_type],
                    "crs": f"EPSG:{srid}",
                }
            },
        }
    )


def write_geo_parquet(path: pathlib.Path, table: pa.Table, geom_col: str,
                      geom_type: str, srid: int = 4326) -> None:
    existing = dict(table.schema.metadata or {})
    existing[GEO_KEY] = geo_metadata(geom_col, geom_type, srid).encode()
    table = table.replace_schema_metadata(existing)
    pq.write_table(table, path, compression="snappy", row_group_size=2048)


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--rows", type=int, default=20000)
    ap.add_argument("--out", type=pathlib.Path, required=True)
    ap.add_argument("--seed", type=int, default=20261206)
    args = ap.parse_args()

    args.out.mkdir(parents=True, exist_ok=True)
    rng = random.Random(args.seed)

    # ---- cities: uniformly distributed points in a 100x100 degree box ----
    names, pops, geoms = [], [], []
    for i in range(args.rows):
        x = rng.uniform(-50.0, 50.0)
        y = rng.uniform(-50.0, 50.0)
        names.append(f"city_{i:07d}")
        pops.append(rng.randint(1_000, 5_000_000))
        geoms.append(shapely_wkb.dumps(Point(x, y)))

    cities = pa.table(
        {
            "id": pa.array(range(args.rows), pa.int64()),
            "name": pa.array(names, pa.string()),
            "population": pa.array(pops, pa.int64()),
            "geometry": pa.array(geoms, pa.binary()),
        }
    )
    write_geo_parquet(args.out / "cities.parquet", cities, "geometry", "Point")

    # ---- zones: fixed polygons so expected answers are stable ----
    zone_polys = [
        ("z_nw", "NorthWest", [(-40, 0), (-10, 0), (-10, 30), (-40, 30), (-40, 0)]),
        ("z_ne", "NorthEast", [(10, 0), (40, 0), (40, 30), (10, 30), (10, 0)]),
        ("z_sw", "SouthWest", [(-40, -30), (-10, -30), (-10, 0), (-40, 0), (-40, -30)]),
        ("z_center", "Center", [(-5, -5), (5, -5), (5, 5), (-5, 5), (-5, -5)]),
        # Polygon with a hole, to exercise ring handling.
        (
            "z_ring",
            "Ring",
            [
                [(-45, 35), (45, 35), (45, 45), (-45, 45), (-45, 35)],
                [(-10, 38), (10, 38), (10, 42), (-10, 42), (-10, 38)],
            ],
        ),
    ]
    zone_ids, zone_names, zone_geoms, zone_shapes = [], [], [], []
    for zid, zname, rings in zone_polys:
        # Two shapes are allowed in the table above: a flat ring (a list of
        # points) for simple zones, and a list of rings when there are holes.
        # Shapely also treats an empty second argument as a coordinate list, so
        # holes are only passed when they exist.
        if rings and isinstance(rings[0][0], (int, float)):
            shell, holes = rings, []          # flat ring: no hole
        else:
            shell, holes = rings[0], rings[1:]
        poly = Polygon(shell, holes) if holes else Polygon(shell)
        zone_ids.append(zid)
        zone_names.append(zname)
        zone_geoms.append(shapely_wkb.dumps(poly))
        zone_shapes.append((zid, poly))

    zones = pa.table(
        {
            "zone_id": pa.array(zone_ids, pa.string()),
            "name": pa.array(zone_names, pa.string()),
            "geometry": pa.array(zone_geoms, pa.binary()),
        }
    )
    write_geo_parquet(args.out / "zones.parquet", zones, "geometry", "Polygon")

    # ---- ground truth ----
    city_pts = [shapely_wkb.loads(g) for g in geoms]
    total = len(city_pts)

    center_box = shapely_wkt.loads("POLYGON((0 0,10 0,10 10,0 10,0 0))")
    in_center_box = sum(1 for p in city_pts if center_box.intersects(p))

    total_area = sum(zone_shapes[i][1].area for i in range(len(zone_shapes)))
    ring_area = dict((zid, poly.area) for zid, poly in zone_shapes)["z_ring"]

    per_zone = {}
    for zid, poly in zone_shapes:
        per_zone[zid] = sum(1 for p in city_pts if poly.intersects(p))

    join_pairs = sum(
        1 for p in city_pts for _, poly in zone_shapes if poly.intersects(p)
    )

    expected = {
        "cities_rows": total,
        "in_center_box": in_center_box,
        "total_zone_area": total_area,
        "ring_area": ring_area,
        "per_zone_counts": per_zone,
        "join_pairs": join_pairs,
        "seed": args.seed,
    }
    (args.out / "expected.json").write_text(json.dumps(expected, indent=2))
    print(f"wrote {total} cities and {len(zone_shapes)} zones to {args.out}")


if __name__ == "__main__":
    main()
