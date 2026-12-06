//! Spatial index benchmarks.
//!
//! Run with `cargo bench -p geon-core`. Results are written as JSON to
//! `benchmarks/results/` by `benchmarks/scripts/run_micro.sh` so the numbers in
//! `benchmarks/BASELINE.md` are reproducible from this file.
//!
//! Deliberately hand-rolled (no `criterion`) so the crate stays dependency-free
//! (ADR-0009) and the benchmark runs in any environment.

use std::time::Instant;

use geon_core::{BBox, StrTree};

fn lcg() -> impl FnMut() -> f64 {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    move || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((state >> 33) as f64) / ((1u64 << 31) as f64)
    }
}

fn make_boxes(n: usize, span: f64, size: f64) -> Vec<BBox> {
    let mut r = lcg();
    (0..n)
        .map(|_| {
            let x = r() * span;
            let y = r() * span;
            BBox::new(x, y, x + r() * size, y + r() * size).expect("finite")
        })
        .collect()
}

fn main() {
    println!("geon-core spatial index benchmarks");
    println!("{:-<78}", "");

    for n in [10_000usize, 100_000, 1_000_000] {
        let items = make_boxes(n, 10_000.0, 10.0);

        let t0 = Instant::now();
        let (tree, _order) = StrTree::build(&items);
        let build = t0.elapsed();
        let build_rate = n as f64 / build.as_secs_f64();

        // Point-sized query (~0.01% of the space) — the typical window query.
        let q = BBox::new(1000.0, 1000.0, 1100.0, 1100.0).expect("finite");

        let iters = 1000;
        let t0 = Instant::now();
        let mut hits = 0usize;
        for _ in 0..iters {
            hits += tree.count(&q);
        }
        let q_index = t0.elapsed().as_secs_f64() / iters as f64;

        // Brute-force reference, fewer iterations because it is slow at 1M.
        let brute_iters = if n >= 1_000_000 { 5 } else { 50 };
        let t0 = Instant::now();
        for _ in 0..brute_iters {
            std::hint::black_box(items.iter().filter(|b| b.intersects(&q)).count());
        }
        let q_brute = t0.elapsed().as_secs_f64() / brute_iters as f64;

        // k-nearest-neighbour.
        let knn_iters = 1000;
        let t0 = Instant::now();
        let mut found = 0usize;
        for i in 0..knn_iters {
            found += tree.nearest((i * 7) as f64, 5000.0, 10).len();
        }
        let knn = t0.elapsed().as_secs_f64() / knn_iters as f64;

        println!(
            "n={:>9}  build={:>9.1?} ({:>9.0}/s)  depth={}  query={:>8.2}µs  brute={:>10.2}µs  speedup={:>7.0}x  knn10={:>8.2}µs",
            n,
            build,
            build_rate,
            tree.depth(),
            q_index * 1e6,
            q_brute * 1e6,
            q_brute / q_index,
            knn * 1e6
        );
        assert_eq!(hits, tree.count(&q) * iters);
        assert_eq!(found, 10 * knn_iters);
    }

    // Build scaling at the "segment" sizes GeoN actually writes.
    println!("\nTarget segment sizes:");
    for n in [65_536usize, 1_048_576] {
        let items = make_boxes(n, 1_000.0, 1.0);
        let t0 = Instant::now();
        let (tree, _) = StrTree::build(&items);
        let build = t0.elapsed();
        let bytes = tree.node_count() * 40 + n * 4 + n * 32;
        println!(
            "  n={:>9}  build={:>8.1?}  index_bytes={:>10} ({:.1} B/entry)",
            n,
            build,
            bytes,
            bytes as f64 / n as f64
        );
    }
}
