//! Dynamic R-tree with quadratic splits.
//!
//! The STR-tree in `geon-core` is bulk-loaded: perfect for immutable segments,
//! useless for a table that keeps taking inserts. This one grows in place and
//! supports deletes, which is what a transactional spatial index needs.
//!
//! The tree stores entry ids (`u64`), not rows. Mapping an id back to a row is the
//! caller's job, which keeps the index independent of the row format.

use std::collections::HashMap;

use geon_core::BBox;

use crate::error::{Result, StorageError};

pub const MAX_ENTRIES: usize = 16;
pub const MIN_ENTRIES: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeKind {
    Leaf,
    Internal,
}

#[derive(Debug, Clone)]
struct RNode {
    bbox: BBox,
    kind: NodeKind,
    entries: Vec<(BBox, u64)>,
    children: Vec<usize>,
    parent: Option<usize>,
    alive: bool,
}

impl RNode {
    fn new(kind: NodeKind) -> Self {
        RNode {
            bbox: BBox::EMPTY,
            kind,
            entries: Vec::new(),
            children: Vec::new(),
            parent: None,
            alive: true,
        }
    }

    fn size(&self) -> usize {
        match self.kind {
            NodeKind::Leaf => self.entries.len(),
            NodeKind::Internal => self.children.len(),
        }
    }
}

/// Recomputes a node's bbox from its own contents.
///
/// Free function rather than a method so that `&mut self.nodes[i]` and
/// `&self.nodes` are not borrowed at the same time.
fn recalc_bbox(nodes: &mut [RNode], id: usize) {
    let (entries, children, kind) = {
        let node = &nodes[id];
        (
            node.entries.iter().map(|(b, _)| *b).collect::<Vec<_>>(),
            node.children.clone(),
            node.kind,
        )
    };
    let mut bbox = BBox::EMPTY;
    match kind {
        NodeKind::Leaf => {
            for b in &entries {
                bbox = bbox.union(b);
            }
        }
        NodeKind::Internal => {
            for c in &children {
                bbox = bbox.union(&nodes[*c].bbox);
            }
        }
    }
    nodes[id].bbox = bbox;
}

/// Growable spatial index over caller-owned entry ids.
#[derive(Debug)]
pub struct RTree {
    nodes: Vec<RNode>,
    root: Option<usize>,
    free_nodes: Vec<usize>,
    locator: HashMap<u64, usize>,
    len: usize,
    height: usize,
}

impl Default for RTree {
    fn default() -> Self {
        Self::new()
    }
}

impl RTree {
    pub fn new() -> Self {
        RTree {
            nodes: Vec::new(),
            root: None,
            free_nodes: Vec::new(),
            locator: HashMap::new(),
            len: 0,
            height: 1,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn height(&self) -> usize {
        self.height
    }

    pub fn root_bbox(&self) -> Option<BBox> {
        self.root.map(|r| self.nodes[r].bbox)
    }

    fn alloc(&mut self, kind: NodeKind) -> usize {
        if let Some(id) = self.free_nodes.pop() {
            self.nodes[id] = RNode::new(kind);
            id
        } else {
            self.nodes.push(RNode::new(kind));
            self.nodes.len() - 1
        }
    }

    pub fn insert(&mut self, bbox: BBox, id: u64) {
        match self.root {
            None => {
                let root = self.alloc(NodeKind::Leaf);
                self.nodes[root].entries.push((bbox, id));
                self.nodes[root].bbox = bbox;
                self.locator.insert(id, root);
                self.root = Some(root);
                self.len = 1;
                return;
            }
            Some(_) => {}
        }
        let leaf = self.choose_leaf(bbox);
        self.nodes[leaf].entries.push((bbox, id));
        self.nodes[leaf].bbox = self.nodes[leaf].bbox.union(&bbox);
        self.locator.insert(id, leaf);
        self.len += 1;
        self.adjust_upwards(leaf);
        if self.nodes[leaf].entries.len() > MAX_ENTRIES {
            let (a, b) = self.split_node(leaf);
            self.finish_split(leaf, a, b);
        }
    }

    fn choose_leaf(&self, bbox: BBox) -> usize {
        let mut cur = self.root.expect("root exists");
        while self.nodes[cur].kind == NodeKind::Internal {
            let mut best: Option<(usize, f64, f64)> = None;
            for c in &self.nodes[cur].children {
                let child = &self.nodes[*c];
                let enlargement = child.bbox.enlargement(&bbox);
                let area = child.bbox.area();
                let better = match best {
                    None => true,
                    Some((_, be, ba)) => enlargement < be || (enlargement == be && area < ba),
                };
                if better {
                    best = Some((*c, enlargement, area));
                }
            }
            cur = best.expect("internal node has children").0;
        }
        cur
    }

    fn adjust_upwards(&mut self, node: usize) {
        let mut cur = Some(node);
        while let Some(n) = cur {
            recalc_bbox(&mut self.nodes, n);
            cur = self.nodes[n].parent;
        }
    }

    fn pick_seeds<T>(&self, entries: &[(BBox, T)]) -> (usize, usize) {
        let mut worst = (0usize, 1usize);
        let mut worst_waste = f64::NEG_INFINITY;
        for i in 0..entries.len() {
            for j in (i + 1)..entries.len() {
                let combined = entries[i].0.union(&entries[j].0);
                let waste = combined.area() - entries[i].0.area() - entries[j].0.area();
                if waste > worst_waste {
                    worst_waste = waste;
                    worst = (i, j);
                }
            }
        }
        worst
    }

    fn quadratic_split<T: Clone>(&self, items: &[(BBox, T)]) -> (Vec<(BBox, T)>, Vec<(BBox, T)>) {
        let mut remaining: Vec<(usize, (BBox, T))> = items.iter().cloned().enumerate().collect();
        let (si, sj) = self.pick_seeds(items);
        let mut left = vec![items[si].clone()];
        let mut right = vec![items[sj].clone()];
        let mut lbox = items[si].0;
        let mut rbox = items[sj].0;
        remaining.retain(|(i, _)| *i != si && *i != sj);

        while !remaining.is_empty() {
            if left.len() + remaining.len() <= MIN_ENTRIES {
                for (_, it) in remaining.drain(..) {
                    lbox = lbox.union(&it.0);
                    left.push(it);
                }
                break;
            }
            if right.len() + remaining.len() <= MIN_ENTRIES {
                for (_, it) in remaining.drain(..) {
                    rbox = rbox.union(&it.0);
                    right.push(it);
                }
                break;
            }
            let mut best_i = 0usize;
            let mut best_diff = f64::NEG_INFINITY;
            for (k, (_, it)) in remaining.iter().enumerate() {
                let dl = lbox.enlargement(&it.0);
                let dr = rbox.enlargement(&it.0);
                let diff = (dl - dr).abs();
                if diff > best_diff {
                    best_diff = diff;
                    best_i = k;
                }
            }
            let (_, it) = remaining.remove(best_i);
            let dl = lbox.enlargement(&it.0);
            let dr = rbox.enlargement(&it.0);
            if dl < dr || (dl == dr && left.len() <= right.len()) {
                lbox = lbox.union(&it.0);
                left.push(it);
            } else {
                rbox = rbox.union(&it.0);
                right.push(it);
            }
        }
        (left, right)
    }

    fn split_node(&mut self, node_id: usize) -> (usize, usize) {
        let node = self.nodes[node_id].clone();
        match node.kind {
            NodeKind::Leaf => {
                let (left, right) = self.quadratic_split(&node.entries);
                self.nodes[node_id].entries = left;
                recalc_bbox(&mut self.nodes, node_id);
                for (_, id) in &self.nodes[node_id].entries {
                    self.locator.insert(*id, node_id);
                }
                let new_id = self.alloc(NodeKind::Leaf);
                self.nodes[new_id].entries = right;
                self.nodes[new_id].parent = node.parent;
                recalc_bbox(&mut self.nodes, new_id);
                for (_, id) in &self.nodes[new_id].entries {
                    self.locator.insert(*id, new_id);
                }
                (node_id, new_id)
            }
            NodeKind::Internal => {
                let children: Vec<(BBox, usize)> = node
                    .children
                    .iter()
                    .map(|c| (self.nodes[*c].bbox, *c))
                    .collect();
                let (left, right) = self.quadratic_split(&children);
                self.nodes[node_id].children = left.iter().map(|(_, c)| *c).collect();
                for (_, c) in &left {
                    self.nodes[*c].parent = Some(node_id);
                }
                let new_id = self.alloc(NodeKind::Internal);
                self.nodes[new_id].children = right.iter().map(|(_, c)| *c).collect();
                self.nodes[new_id].parent = node.parent;
                for (_, c) in &right {
                    self.nodes[*c].parent = Some(new_id);
                }
                recalc_bbox(&mut self.nodes, node_id);
                recalc_bbox(&mut self.nodes, new_id);
                (node_id, new_id)
            }
        }
    }

    fn finish_split(&mut self, original: usize, left: usize, right: usize) {
        let parent = self.nodes[original].parent;
        match parent {
            None => {
                let new_root = self.alloc(NodeKind::Internal);
                self.nodes[new_root].children = vec![left, right];
                self.nodes[left].parent = Some(new_root);
                self.nodes[right].parent = Some(new_root);
                self.nodes[new_root].parent = None;
                recalc_bbox(&mut self.nodes, new_root);
                self.root = Some(new_root);
                self.height += 1;
            }
            Some(p) => {
                if let Some(pos) = self.nodes[p].children.iter().position(|c| *c == original) {
                    self.nodes[p].children[pos] = left;
                    self.nodes[p].children.insert(pos + 1, right);
                }
                self.nodes[right].parent = Some(p);
                recalc_bbox(&mut self.nodes, p);
                if self.nodes[p].size() > MAX_ENTRIES {
                    let (a, b) = self.split_node(p);
                    self.finish_split(p, a, b);
                }
            }
        }
    }

    /// Removes one entry by id, returns whether it existed.
    ///
    /// The locator map takes the search straight to the owning leaf, so removal
    /// costs the height of the tree rather than a full traversal.
    pub fn remove(&mut self, id: u64) -> bool {
        let leaf = match self.locator.remove(&id) {
            Some(n) => n,
            None => return false,
        };
        let pos = match self.nodes[leaf].entries.iter().position(|(_, e)| *e == id) {
            Some(p) => p,
            None => {
                self.locator.insert(id, leaf);
                return false;
            }
        };
        self.nodes[leaf].entries.remove(pos);
        self.len -= 1;
        self.shrink_upwards(leaf);
        true
    }

    /// Recomputes bboxes on the path to the root and reclaims nodes that became
    /// empty. A node is only ever detached when it holds no entries, so removing
    /// one row can never drop another.
    fn shrink_upwards(&mut self, mut node: usize) {
        loop {
            if self.nodes[node].alive {
                recalc_bbox(&mut self.nodes, node);
            }
            let parent = match self.nodes[node].parent {
                Some(p) => p,
                None => break,
            };
            if self.nodes[node].size() == 0 {
                self.nodes[parent].children.retain(|c| *c != node);
                self.nodes[node].alive = false;
                self.free_nodes.push(node);
            }
            node = parent;
        }
        self.collapse_root();
    }

    fn collapse_root(&mut self) {
        while let Some(root) = self.root {
            if self.nodes[root].kind == NodeKind::Internal && self.nodes[root].children.len() == 1 {
                let child = self.nodes[root].children[0];
                self.nodes[child].parent = None;
                self.nodes[root].alive = false;
                self.free_nodes.push(root);
                self.root = Some(child);
                self.height = self.height.saturating_sub(1);
            } else {
                break;
            }
        }
        if let Some(root) = self.root {
            if self.nodes[root].size() == 0 {
                self.nodes[root].alive = false;
                self.free_nodes.push(root);
                self.root = None;
                self.height = 1;
            }
        }
    }

    /// Rebuilds the locator from the tree itself; used after deserialization and
    /// by tests that mutate entry ids directly.
    pub fn rebuild_locator(&mut self) {
        self.locator.clear();
        let all_nodes: Vec<usize> = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.alive && n.kind == NodeKind::Leaf)
            .map(|(i, _)| i)
            .collect();
        for n in all_nodes {
            let entries: Vec<u64> = self.nodes[n].entries.iter().map(|(_, id)| *id).collect();
            for id in entries {
                self.locator.insert(id, n);
            }
        }
    }

    /// Returns ids whose bbox intersects `query`.
    pub fn search(&self, query: &BBox) -> Vec<u64> {
        let mut out = Vec::new();
        self.search_into(query, &mut out);
        out
    }

    pub fn search_into(&self, query: &BBox, out: &mut Vec<u64>) {
        let Some(root) = self.root else { return };
        if !self.nodes[root].bbox.intersects(query) {
            return;
        }
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            let node = &self.nodes[n];
            if !node.bbox.intersects(query) {
                continue;
            }
            match node.kind {
                NodeKind::Leaf => {
                    for (b, id) in &node.entries {
                        if b.intersects(query) {
                            out.push(*id);
                        }
                    }
                }
                NodeKind::Internal => {
                    for c in &node.children {
                        stack.push(*c);
                    }
                }
            }
        }
    }

    pub fn search_all(&self) -> Vec<u64> {
        let mut out = Vec::with_capacity(self.len);
        let Some(root) = self.root else { return out };
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            let node = &self.nodes[n];
            match node.kind {
                NodeKind::Leaf => out.extend(node.entries.iter().map(|(_, id)| *id)),
                NodeKind::Internal => stack.extend(node.children.iter().copied()),
            }
        }
        out
    }

    /// Structural invariants used by tests and by a `check()` debug command.
    pub fn validate(&self) -> Result<()> {
        let Some(root) = self.root else {
            if self.len != 0 {
                return Err(StorageError::Corrupt("empty tree claims entries".into()));
            }
            return Ok(());
        };
        let mut counted = 0usize;
        let mut stack = vec![(root, 0usize)];
        while let Some((n, depth)) = stack.pop() {
            let node = &self.nodes[n];
            if !node.alive {
                return Err(StorageError::Corrupt(format!("reachable node {n} is dead")));
            }
            if node.size() > MAX_ENTRIES {
                return Err(StorageError::Corrupt(format!(
                    "node {n} overflows: {} > {}",
                    node.size(),
                    MAX_ENTRIES
                )));
            }
            match node.kind {
                NodeKind::Leaf => {
                    counted += node.entries.len();
                    for (b, _) in &node.entries {
                        if !node.bbox.contains(b) {
                            return Err(StorageError::Corrupt(format!(
                                "leaf {n} bbox does not contain an entry"
                            )));
                        }
                    }
                }
                NodeKind::Internal => {
                    if node.children.is_empty() {
                        return Err(StorageError::Corrupt(format!(
                            "internal {n} has no children"
                        )));
                    }
                    for c in &node.children {
                        if self.nodes[*c].parent != Some(n) {
                            return Err(StorageError::Corrupt(format!(
                                "node {c} parent pointer is stale"
                            )));
                        }
                        if !node.bbox.contains(&self.nodes[*c].bbox) {
                            return Err(StorageError::Corrupt(format!(
                                "internal {n} bbox does not contain child {c}"
                            )));
                        }
                        stack.push((*c, depth + 1));
                    }
                }
            }
        }
        if counted != self.len {
            return Err(StorageError::Corrupt(format!(
                "tree claims {} entries, found {counted}",
                self.len
            )));
        }
        if self.locator.len() != self.len {
            return Err(StorageError::Corrupt(format!(
                "locator has {} ids, tree has {}",
                self.locator.len(),
                self.len
            )));
        }
        Ok(())
    }

    /// Brute-force check used by tests: every inserted id must be found by a
    /// query covering its own bbox.
    pub fn verify_against(&self, entries: &[(BBox, u64)]) -> Result<()> {
        for (b, id) in entries {
            let hits = self.search(b);
            if !hits.contains(id) {
                return Err(StorageError::Corrupt(format!(
                    "entry {id} not found by its own bbox"
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bbox(x: f64, y: f64, s: f64) -> BBox {
        BBox::new(x, y, x + s, y + s).unwrap()
    }

    #[test]
    fn empty_tree_answers_nothing() {
        let t = RTree::new();
        assert!(t.is_empty());
        assert!(t.search(&bbox(0.0, 0.0, 1.0)).is_empty());
        assert_eq!(t.root_bbox(), None);
        t.validate().unwrap();
    }

    #[test]
    fn single_insert_and_search() {
        let mut t = RTree::new();
        t.insert(bbox(10.0, 10.0, 2.0), 7);
        assert_eq!(t.len(), 1);
        assert_eq!(t.search(&bbox(10.5, 10.5, 0.1)), vec![7]);
        assert!(t.search(&bbox(0.0, 0.0, 1.0)).is_empty());
        t.validate().unwrap();
    }

    #[test]
    fn many_inserts_keep_invariants() {
        let mut t = RTree::new();
        let mut entries = Vec::new();
        for i in 0..1000u64 {
            let x = (i % 100) as f64;
            let y = (i / 100) as f64;
            let b = bbox(x, y, 0.5);
            t.insert(b, i);
            entries.push((b, i));
        }
        assert_eq!(t.len(), 1000);
        t.validate().unwrap();
        t.verify_against(&entries).unwrap();
        assert!(t.height() >= 2, "1000 entries must have split");
    }

    #[test]
    fn search_matches_brute_force() {
        let mut t = RTree::new();
        let mut entries = Vec::new();
        for i in 0..500u64 {
            let x = ((i * 37) % 100) as f64;
            let y = ((i * 61) % 100) as f64;
            let b = bbox(x, y, 1.0);
            t.insert(b, i);
            entries.push((b, i));
        }
        for (qx, qy) in [(0.0, 0.0), (50.0, 50.0), (99.0, 1.0)] {
            let q = bbox(qx, qy, 5.0);
            let mut got = t.search(&q);
            got.sort_unstable();
            let mut want: Vec<u64> = entries
                .iter()
                .filter(|(b, _)| b.intersects(&q))
                .map(|(_, id)| *id)
                .collect();
            want.sort_unstable();
            assert_eq!(got, want, "query at ({qx},{qy})");
        }
    }

    #[test]
    fn removal_keeps_invariants() {
        let mut t = RTree::new();
        let mut entries = Vec::new();
        for i in 0..300u64 {
            let b = bbox((i % 20) as f64, (i / 20) as f64, 0.25);
            t.insert(b, i);
            entries.push((b, i));
        }
        for i in (0..300u64).step_by(3) {
            assert!(t.remove(i), "entry {i} should exist");
            assert!(!t.remove(i), "second remove must report absent");
        }
        assert_eq!(t.len(), 200);
        t.validate().unwrap();
        let remaining: Vec<(BBox, u64)> = entries.into_iter().filter(|(_, i)| i % 3 != 0).collect();
        t.verify_against(&remaining).unwrap();
        for (b, id) in &remaining {
            assert!(t.search(b).contains(id));
        }
    }

    #[test]
    fn removal_of_absent_id_is_false() {
        let mut t = RTree::new();
        t.insert(bbox(0.0, 0.0, 1.0), 1);
        assert!(!t.remove(999));
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn emptying_the_tree_restores_empty_state() {
        let mut t = RTree::new();
        for i in 0..50u64 {
            t.insert(bbox(i as f64, 0.0, 1.0), i);
        }
        for i in 0..50u64 {
            t.remove(i);
        }
        assert!(t.is_empty());
        assert_eq!(t.root_bbox(), None);
        assert!(t.search_all().is_empty());
        t.validate().unwrap();
    }

    #[test]
    fn updated_location_is_found_after_reinsert() {
        let mut t = RTree::new();
        t.insert(bbox(0.0, 0.0, 1.0), 5);
        t.remove(5);
        t.insert(bbox(100.0, 100.0, 1.0), 5);
        assert!(t.search(&bbox(0.0, 0.0, 1.0)).is_empty());
        assert_eq!(t.search(&bbox(100.0, 100.0, 1.0)), vec![5]);
    }

    #[test]
    fn duplicate_bboxes_are_all_found() {
        let mut t = RTree::new();
        for i in 0..80u64 {
            t.insert(bbox(5.0, 5.0, 1.0), i);
        }
        let mut hits = t.search(&bbox(5.0, 5.0, 1.0));
        hits.sort_unstable();
        assert_eq!(hits.len(), 80);
        assert_eq!(hits, (0..80u64).collect::<Vec<_>>());
    }

    #[test]
    fn point_entries_at_identical_coordinates() {
        let mut t = RTree::new();
        let p = BBox::new(1.0, 1.0, 1.0, 1.0).unwrap();
        for i in 0..40u64 {
            t.insert(p, i);
        }
        assert_eq!(t.search(&p).len(), 40);
        t.validate().unwrap();
    }

    #[test]
    fn search_all_returns_every_entry() {
        let mut t = RTree::new();
        for i in 0..200u64 {
            t.insert(bbox((i % 13) as f64, (i % 7) as f64, 0.1), i);
        }
        let mut all = t.search_all();
        all.sort_unstable();
        assert_eq!(all, (0..200u64).collect::<Vec<_>>());
    }

    #[test]
    fn scaled_up_shared_index_shape() {
        let mut t = RTree::new();
        for i in 0..5000u64 {
            t.insert(bbox((i % 71) as f64, (i % 97) as f64, 0.05), i);
        }
        t.validate().unwrap();
        assert_eq!(t.len(), 5000);
        assert!(
            t.height() <= 4,
            "height {} too deep for 5000 entries",
            t.height()
        );
    }
}
