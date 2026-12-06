//! Bulk-loaded STR-tree (Sort-Tile-Recursive) spatial index.
//!
//! Rationale (`docs/ARCHITECTURE.md` §6.3): analytical data is immutable once
//! published, so an index can be built once with a bulk-loading algorithm that
//! produces a *much* better packed tree than incremental R-tree insertion. STR
//! packing is the standard choice (Leutenegger, Lopez & Edgington, 1997) and is
//! what PostGIS uses for spatial joins over static data.
//!
//! Properties:
//!
//! - Build: `O(n log n)` dominated by the two sorting passes.
//! - Query: `O(log n + k)` for range queries, with excellent cache locality
//!   because children of a node are contiguous in a flat array.
//! - Immutable after build: no rebalancing, no per-node allocation.
//! - Dependency-free by design (ADR-0009) so it is unit-testable locally.
//!
//! The tree stores *index positions* into the caller's input slice; the caller
//! keeps the actual geometries. Deletions are not supported by design: published
//! segments are immutable, and a new segment gets a new index.

use crate::bbox::BBox;

/// Number of children in an internal node, and entries in a leaf.
///
/// 16 keeps a node's bound array at 512 B (two cache lines), which measured best
/// for both build and query on x86-64 in the quick-locality analysis; it also
/// makes the fan-out high enough that trees are only 3–4 levels deep for
/// hundreds of millions of entries.
pub const NODE_CAPACITY: usize = 16;

/// One node of the flat tree.
#[derive(Debug, Clone, Copy)]
struct Node {
    bbox: BBox,
    /// Absolute offset of the first child (internal) or of the first leaf slot
    /// in `children` (leaf node).
    start: u32,
    /// Number of children/entries.
    len: u32,
    /// `true` for a leaf node (its children are entries), `false` for internal.
    is_leaf: bool,
}

/// Bulk-loaded STR-tree over a fixed set of bounding boxes.
///
/// Layout: all nodes live in one flat `Vec<Node>`. Internal nodes reference their
/// children through `links` (a single flat `Vec<u32>`), which keeps the structure
/// trivially correct under reordering at the cost of 4 bytes per child link —
/// negligible because internal nodes number about `n / NODE_CAPACITY`.
#[derive(Debug, Clone, Default)]
pub struct StrTree {
    /// All nodes; the root is always at index 0.
    nodes: Vec<Node>,
    /// Child node ids for internal nodes; entries for leaf nodes live in `entries`.
    links: Vec<u32>,
    /// Entry ids in leaf order (`entries[leaf.start + k]`).
    entries: Vec<u32>,
    /// Bounds in *input order*, indexed by entry id.
    items: Vec<BBox>,
    /// Root node id (nodes are appended level by level, so the root is last).
    root: Option<u32>,
    len: usize,
}

impl StrTree {
    /// Builds an index over `items`.
    ///
    /// Returns the tree plus `packed_order`, where `packed_order[i]` is the input
    /// index stored at leaf slot `i`. Callers use it to keep payload columns
    /// (geometry, attributes) aligned for sequential scans during joins.
    ///
    /// Empty input yields a valid empty tree.
    pub fn build(items: &[BBox]) -> (StrTree, Vec<u32>) {
        let n = items.len();
        if n == 0 {
            return (StrTree::default(), Vec::new());
        }

        // 1. STR packing of the entries -> leaf order.
        let entries = str_sort_entries(items);

        // 2. Leaves, in packed order.
        let mut nodes: Vec<Node> = Vec::with_capacity(n.div_ceil(NODE_CAPACITY) * 2);
        let mut links: Vec<u32> = Vec::with_capacity(n.div_ceil(NODE_CAPACITY));
        let mut level: Vec<u32> = Vec::with_capacity(n.div_ceil(NODE_CAPACITY));

        for (i, chunk) in entries.chunks(NODE_CAPACITY).enumerate() {
            let mut bbox = BBox::EMPTY;
            for &id in chunk {
                bbox = bbox.union(&items[id as usize]);
            }
            let id = nodes.len() as u32;
            nodes.push(Node {
                bbox,
                start: (i * NODE_CAPACITY) as u32,
                len: chunk.len() as u32,
                is_leaf: true,
            });
            level.push(id);
        }

        // 3. Upper levels: group the previous level into NODE_CAPACITY-sized
        //    parents, repeatedly, until a single root remains. Parents reference
        //    children through `links`, so no contiguity invariant is required.
        while level.len() > 1 {
            let mut parents: Vec<u32> = Vec::with_capacity(level.len().div_ceil(NODE_CAPACITY));
            let mut i = 0usize;
            while i < level.len() {
                let end = (i + NODE_CAPACITY).min(level.len());
                let chunk = &level[i..end];
                let mut bbox = BBox::EMPTY;
                for &c in chunk {
                    bbox = bbox.union(&nodes[c as usize].bbox);
                }
                let start = links.len() as u32;
                links.extend_from_slice(chunk);
                let id = nodes.len() as u32;
                nodes.push(Node {
                    bbox,
                    start,
                    len: chunk.len() as u32,
                    is_leaf: false,
                });
                parents.push(id);
                i = end;
            }
            level = parents;
        }

        let root = level[0];

        let tree = StrTree {
            nodes,
            links,
            entries: entries.clone(),
            items: items.to_vec(),
            root: Some(root),
            len: n,
        };
        (tree, entries)
    }

    /// Number of indexed entries.
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when the index holds no entries.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bounding box of the whole tree, or [`BBox::EMPTY`] when empty.
    pub fn bbox(&self) -> BBox {
        self.root
            .and_then(|r| self.nodes.get(r as usize))
            .map(|n| n.bbox)
            .unwrap_or(BBox::EMPTY)
    }

    /// Number of nodes in the tree (diagnostics/benchmarks).
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Height of the tree in levels (1 for a leaf-only tree).
    pub fn depth(&self) -> usize {
        let Some(mut ni) = self.root.map(|r| r as usize) else {
            return 0;
        };
        let mut d = 0usize;
        loop {
            let Some(node) = self.nodes.get(ni) else {
                return d;
            };
            d += 1;
            if node.is_leaf {
                return d;
            }
            ni = self.links[node.start as usize] as usize;
        }
    }

    /// Returns all entry ids whose bbox intersects `query` (order unspecified).
    pub fn query(&self, query: &BBox) -> Vec<u32> {
        let mut out = Vec::new();
        self.query_into(query, &mut out);
        out
    }

    /// Like [`StrTree::query`], appending into a caller-owned buffer so hot loops
    /// can reuse one allocation.
    pub fn query_into(&self, query: &BBox, out: &mut Vec<u32>) {
        let Some(root) = self.root else { return };
        if !self.nodes[root as usize].bbox.intersects(query) {
            return;
        }
        let mut stack: Vec<u32> = Vec::with_capacity(32);
        stack.push(root);
        while let Some(ni) = stack.pop() {
            let node = self.nodes[ni as usize];
            for k in 0..node.len {
                let slot = node.start + k;
                if node.is_leaf {
                    let id = self.entries[slot as usize];
                    if self.items[id as usize].intersects(query) {
                        out.push(id);
                    }
                } else {
                    let child = self.links[slot as usize];
                    if self.nodes[child as usize].bbox.intersects(query) {
                        stack.push(child);
                    }
                }
            }
        }
    }

    /// Count-only window query — avoids materializing the id list.
    pub fn count(&self, query: &BBox) -> usize {
        let Some(root) = self.root else { return 0 };
        if !self.nodes[root as usize].bbox.intersects(query) {
            return 0;
        }
        let mut n = 0usize;
        let mut stack: Vec<u32> = Vec::with_capacity(32);
        stack.push(root);
        while let Some(ni) = stack.pop() {
            let node = self.nodes[ni as usize];
            for k in 0..node.len {
                let slot = node.start + k;
                if node.is_leaf {
                    let id = self.entries[slot as usize];
                    if self.items[id as usize].intersects(query) {
                        n += 1;
                    }
                } else {
                    let child = self.links[slot as usize];
                    if self.nodes[child as usize].bbox.intersects(query) {
                        stack.push(child);
                    }
                }
            }
        }
        n
    }

    /// Returns the `k` nearest entries to `(x, y)` as `(id, bbox_distance)`,
    /// closest first.
    pub fn nearest(&self, x: f64, y: f64, k: usize) -> Vec<(u32, f64)> {
        if k == 0 || self.root.is_none() {
            return Vec::new();
        }
        match BBox::new(x, y, x, y) {
            Some(pt) => self.nearest_bbox(&pt, k),
            None => Vec::new(),
        }
    }

    /// Nearest entries to a query box (used by `ST_DWithin` and KNN joins).
    pub fn nearest_bbox(&self, pt: &BBox, k: usize) -> Vec<(u32, f64)> {
        let Some(root) = self.root else {
            return Vec::new();
        };
        if k == 0 {
            return Vec::new();
        }
        use std::cmp::Ordering;
        use std::collections::BinaryHeap;

        struct Cand {
            dist: f64,
            /// `None` = internal node id; `Some` = entry id.
            item: Option<u32>,
            id: u32,
        }
        impl PartialEq for Cand {
            fn eq(&self, other: &Self) -> bool {
                self.dist == other.dist && self.id == other.id
            }
        }
        impl Eq for Cand {}
        impl Ord for Cand {
            fn cmp(&self, other: &Self) -> Ordering {
                // Reverse so the max-heap yields the smallest distance first.
                other
                    .dist
                    .total_cmp(&self.dist)
                    .then_with(|| other.id.cmp(&self.id))
            }
        }
        impl PartialOrd for Cand {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }

        let mut heap: BinaryHeap<Cand> = BinaryHeap::new();
        heap.push(Cand {
            dist: self.nodes[root as usize].bbox.distance(pt),
            item: None,
            id: root,
        });

        let mut results: Vec<(u32, f64)> = Vec::with_capacity(k);
        let mut worst = f64::INFINITY;

        while let Some(c) = heap.pop() {
            if results.len() >= k && c.dist > worst {
                break;
            }
            match c.item {
                Some(id) => {
                    results.push((id, c.dist));
                    if results.len() == k {
                        worst = results
                            .iter()
                            .map(|r| r.1)
                            .fold(f64::NEG_INFINITY, f64::max);
                    }
                }
                None => {
                    let node = self.nodes[c.id as usize];
                    for j in 0..node.len {
                        let slot = node.start + j;
                        if node.is_leaf {
                            let id = self.entries[slot as usize];
                            heap.push(Cand {
                                dist: self.items[id as usize].distance(pt),
                                item: Some(id),
                                id,
                            });
                        } else {
                            let child = self.links[slot as usize];
                            heap.push(Cand {
                                dist: self.nodes[child as usize].bbox.distance(pt),
                                item: None,
                                id: child,
                            });
                        }
                    }
                }
            }
        }
        results.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        results.truncate(k);
        results
    }
}

/// STR packing: sort by center X, split into vertical strips, sort each strip by
/// center Y. Returns ids in packed (leaf) order.
fn str_sort_entries(items: &[BBox]) -> Vec<u32> {
    let n = items.len();
    let leaf_count = n.div_ceil(NODE_CAPACITY);
    let slice_count = (leaf_count as f64).sqrt().ceil().max(1.0) as usize;
    let per_slice = n.div_ceil(slice_count);

    let mut order: Vec<u32> = (0..n as u32).collect();
    order.sort_unstable_by(|&a, &b| {
        center_x(&items[a as usize])
            .total_cmp(&center_x(&items[b as usize]))
            .then_with(|| a.cmp(&b))
    });
    for chunk in order.chunks_mut(per_slice) {
        chunk.sort_unstable_by(|&a, &b| {
            center_y(&items[a as usize])
                .total_cmp(&center_y(&items[b as usize]))
                .then_with(|| a.cmp(&b))
        });
    }
    order
}

#[inline]
fn center_x(b: &BBox) -> f64 {
    if b.is_empty() {
        f64::INFINITY
    } else {
        (b.min_x + b.max_x) * 0.5
    }
}

#[inline]
fn center_y(b: &BBox) -> f64 {
    if b.is_empty() {
        f64::INFINITY
    } else {
        (b.min_y + b.max_y) * 0.5
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(n_side: usize) -> Vec<BBox> {
        let mut v = Vec::with_capacity(n_side * n_side);
        for y in 0..n_side {
            for x in 0..n_side {
                let x = x as f64;
                let y = y as f64;
                v.push(BBox::new(x, y, x + 0.5, y + 0.5).unwrap());
            }
        }
        v
    }

    fn brute_force_query(items: &[BBox], q: &BBox) -> Vec<u32> {
        items
            .iter()
            .enumerate()
            .filter(|(_, b)| b.intersects(q))
            .map(|(i, _)| i as u32)
            .collect()
    }

    #[test]
    fn empty_tree_is_valid() {
        let (t, order) = StrTree::build(&[]);
        assert!(t.is_empty());
        assert_eq!(t.len(), 0);
        assert!(order.is_empty());
        assert!(t.bbox().is_empty());
        assert!(t.query(&BBox::new(0.0, 0.0, 1.0, 1.0).unwrap()).is_empty());
        assert!(t.nearest(0.0, 0.0, 5).is_empty());
    }

    #[test]
    fn single_entry() {
        let items = vec![BBox::new(1.0, 1.0, 2.0, 2.0).unwrap()];
        let (t, order) = StrTree::build(&items);
        assert_eq!(t.len(), 1);
        assert_eq!(order, vec![0]);
        assert_eq!(t.query(&BBox::new(0.0, 0.0, 5.0, 5.0).unwrap()), vec![0]);
        assert!(t
            .query(&BBox::new(10.0, 10.0, 11.0, 11.0).unwrap())
            .is_empty());
        assert_eq!(t.depth(), 1);
    }

    #[test]
    fn query_matches_brute_force_on_grid() {
        let items = grid(20); // 400 entries, ~2 leaf levels
        let (t, order) = StrTree::build(&items);

        // `packed_order` must be a permutation.
        let mut seen = vec![false; items.len()];
        for &o in &order {
            assert!(!seen[o as usize], "duplicate in packed order");
            seen[o as usize] = true;
        }
        assert!(seen.iter().all(|&s| s), "packed order is not a permutation");

        for (qx, qy, qs) in [
            (0.0, 0.0, 1.0),
            (5.0, 5.0, 3.0),
            (-5.0, -5.0, 50.0),
            (19.0, 0.0, 2.0),
            (100.0, 100.0, 1.0),
        ] {
            let q = BBox::new(qx, qy, qx + qs, qy + qs).unwrap();
            let mut got = t.query(&q);
            got.sort_unstable();
            let mut want = brute_force_query(&items, &q);
            want.sort_unstable();
            assert_eq!(got, want, "query ({qx},{qy},{qs}) mismatch");
            assert_eq!(t.count(&q), want.len(), "count mismatch");
        }
    }

    #[test]
    fn query_matches_brute_force_on_random_data() {
        // Deterministic LCG so the test is reproducible without a rand dependency.
        let mut state: u64 = 0x9E3779B97F4A7C15;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((state >> 33) as f64) / ((1u64 << 31) as f64)
        };
        let items: Vec<BBox> = (0..2000)
            .map(|_| {
                let x = next() * 1000.0;
                let y = next() * 1000.0;
                let w = next() * 5.0;
                let h = next() * 5.0;
                BBox::new(x, y, x + w, y + h).unwrap()
            })
            .collect();
        let (t, _) = StrTree::build(&items);

        for _ in 0..50 {
            let x = next() * 1000.0;
            let y = next() * 1000.0;
            let q = BBox::new(x, y, x + next() * 100.0, y + next() * 100.0).unwrap();
            let mut got = t.query(&q);
            got.sort_unstable();
            let mut want = brute_force_query(&items, &q);
            want.sort_unstable();
            assert_eq!(got, want);
        }
    }

    #[test]
    fn zero_size_boxes_are_indexed_and_found() {
        let mut items = Vec::new();
        for i in 0..100 {
            let p = i as f64;
            items.push(BBox::new(p, p, p, p).unwrap());
        }
        let (t, _) = StrTree::build(&items);
        let q = BBox::new(10.0, 10.0, 20.0, 20.0).unwrap();
        let mut got = t.query(&q);
        got.sort_unstable();
        assert_eq!(got, (10..=20).collect::<Vec<u32>>());
    }

    #[test]
    fn overlapping_boxes_all_returned() {
        let items: Vec<BBox> = (0..50)
            .map(|i| BBox::new(0.0, 0.0, 10.0 + i as f64, 10.0).unwrap())
            .collect();
        let (t, _) = StrTree::build(&items);
        let q = BBox::new(5.0, 5.0, 6.0, 6.0).unwrap();
        assert_eq!(t.query(&q).len(), 50);
        assert_eq!(t.count(&q), 50);
    }

    #[test]
    fn depth_is_logarithmic() {
        // 100k entries: with capacity 16 -> 6250 leaves -> 391 -> 25 -> 2 -> 1
        let items = grid(317); // 100489 entries
        let (t, _) = StrTree::build(&items);
        let d = t.depth();
        assert!((3..=8).contains(&d), "unexpected depth {d}");
        assert!(t.node_count() > 0);
    }

    #[test]
    fn nearest_returns_closest_point() {
        let mut items = Vec::new();
        for i in 0..100 {
            let p = i as f64 * 10.0;
            items.push(BBox::new(p, 0.0, p, 0.0).unwrap());
        }
        let (t, _) = StrTree::build(&items);
        let got = t.nearest(48.0, 0.0, 3);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].0, 5); // point at x=50 is closest
        assert!((got[0].1 - 2.0).abs() < 1e-9);
        assert_eq!(got[1].0, 4); // x=40, distance 8
        assert_eq!(got[2].0, 6); // x=60, distance 12
    }

    #[test]
    fn nearest_k_larger_than_n_is_bounded() {
        let items = vec![
            BBox::new(0.0, 0.0, 0.0, 0.0).unwrap(),
            BBox::new(5.0, 5.0, 5.0, 5.0).unwrap(),
        ];
        let (t, _) = StrTree::build(&items);
        let got = t.nearest(0.0, 0.0, 100);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, 0);
    }

    #[test]
    fn nearest_with_nan_returns_empty() {
        let items = grid(3);
        let (t, _) = StrTree::build(&items);
        assert!(t.nearest(f64::NAN, 0.0, 2).is_empty());
    }

    #[test]
    fn nearest_matches_brute_force_distances() {
        let mut state: u64 = 12345;
        let mut next = || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((state >> 33) as f64) / ((1u64 << 31) as f64) * 100.0
        };
        let items: Vec<BBox> = (0..500)
            .map(|_| {
                let x = next();
                let y = next();
                BBox::new(x, y, x, y).unwrap()
            })
            .collect();
        let (t, _) = StrTree::build(&items);

        for _ in 0..20 {
            let qx = next();
            let qy = next();
            let mut brute: Vec<(u32, f64)> = items
                .iter()
                .enumerate()
                .map(|(i, b)| (i as u32, b.distance(&BBox::new(qx, qy, qx, qy).unwrap())))
                .collect();
            brute.sort_by(|a, b| a.1.total_cmp(&b.1));
            let got = t.nearest(qx, qy, 5);
            for (i, (id, d)) in got.iter().enumerate() {
                assert_eq!(*id, brute[i].0, "rank {i} differs");
                assert!((d - brute[i].1).abs() < 1e-9, "distance differs at {i}");
            }
        }
    }

    #[test]
    fn tree_bbox_contains_all_items() {
        let items = grid(10);
        let (t, _) = StrTree::build(&items);
        let root = t.bbox();
        for b in &items {
            assert!(root.contains(b), "root bbox must contain every item");
        }
    }

    #[test]
    fn huge_coordinates_do_not_break_packing() {
        let items = vec![
            BBox::new(-1e300, -1e300, -1e300, -1e300).unwrap(),
            BBox::new(1e300, 1e300, 1e300, 1e300).unwrap(),
            BBox::new(0.0, 0.0, 0.0, 0.0).unwrap(),
        ];
        let (t, _) = StrTree::build(&items);
        assert_eq!(t.len(), 3);
        assert_eq!(t.query(&BBox::new(-1.0, -1.0, 1.0, 1.0).unwrap()), vec![2]);
    }
}

#[cfg(test)]
mod invariants {
    use super::*;

    fn lcg_boxes(n: usize) -> Vec<BBox> {
        let mut state: u64 = 0x9E3779B97F4A7C15;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((state >> 33) as f64) / ((1u64 << 31) as f64)
        };
        (0..n)
            .map(|_| {
                let x = next() * 1000.0;
                let y = next() * 1000.0;
                BBox::new(x, y, x + next() * 5.0, y + next() * 5.0).unwrap()
            })
            .collect()
    }

    #[test]
    fn leaf_bboxes_match_their_entries() {
        let items = lcg_boxes(2000);
        let (t, order) = StrTree::build(&items);
        assert_eq!(order.len(), items.len());

        let mut checked = 0usize;
        for node in &t.nodes {
            if !node.is_leaf {
                continue;
            }
            let mut expect = BBox::EMPTY;
            for k in 0..node.len {
                let id = t.entries[(node.start + k) as usize];
                expect = expect.union(&t.items[id as usize]);
            }
            assert_eq!(
                expect.to_array(),
                node.bbox.to_array(),
                "leaf bbox mismatch at start={} len={}",
                node.start,
                node.len
            );
            checked += 1;
        }
        assert!(checked > 0);
    }

    #[test]
    fn internal_bboxes_match_their_children() {
        let items = lcg_boxes(2000);
        let (t, _) = StrTree::build(&items);
        let mut checked = 0;
        for node in &t.nodes {
            if node.is_leaf {
                continue;
            }
            let mut expect = BBox::EMPTY;
            for k in 0..node.len {
                expect = expect.union(&t.nodes[t.links[(node.start + k) as usize] as usize].bbox);
            }
            assert_eq!(
                expect.to_array(),
                node.bbox.to_array(),
                "internal bbox mismatch at start={} len={}",
                node.start,
                node.len
            );
            checked += 1;
        }
        assert!(checked > 0);
    }

    #[test]
    fn children_is_a_permutation() {
        let items = lcg_boxes(500);
        let (t, _) = StrTree::build(&items);
        let mut seen = vec![false; items.len()];
        for &id in &t.entries {
            assert!(!seen[id as usize], "duplicate entry id {id}");
            seen[id as usize] = true;
        }
        assert!(seen.iter().all(|&s| s));
    }
}
