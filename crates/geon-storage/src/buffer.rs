//! Sharded buffer pool with CLOCK eviction.
//!
//! Concurrency model: one mutex per shard, and a guard pins its whole shard for
//! the duration of the borrow. That is coarser than per-frame latching, but it is
//! deadlock-free by construction (only one lock is ever held at a time, and the
//! pager's own mutex is a leaf), it needs no `unsafe` for self-referential
//! guards, and it makes concurrent read-modify-write on one page correct instead
//! of racy. The number of shards is what buys concurrency, not the granularity
//! inside a shard.
//!
//! Eviction is CLOCK: a frame with `referenced` set gets a second chance, a
//! pinned frame is skipped, and a dirty frame is written back before reuse.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::error::{Result, StorageError};
use crate::page::{Page, PageType};
use crate::pager::Pager;

/// Identifies one page in the pager's file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageId(pub u64);

impl PageId {
    pub const fn new(v: u64) -> Self {
        PageId(v)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for PageId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "page_{}", self.0)
    }
}

/// Pool counters, cumulative over the pool's lifetime.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PoolStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub writes: u64,
    pub flushes: u64,
}

struct Frame {
    id: Option<PageId>,
    page: Page,
    pin: u32,
    dirty: bool,
    referenced: bool,
}

impl Frame {
    fn empty() -> Self {
        Frame {
            id: None,
            page: Page::new(),
            pin: 0,
            dirty: false,
            referenced: false,
        }
    }
}

struct Shard {
    frames: Vec<Frame>,
    index: HashMap<PageId, usize>,
    hand: usize,
}

impl Shard {
    fn new(frames: usize) -> Self {
        Shard {
            frames: (0..frames).map(|_| Frame::empty()).collect(),
            index: HashMap::with_capacity(frames * 2),
            hand: 0,
        }
    }

    fn find_free(&mut self) -> Option<usize> {
        self.frames.iter().position(|f| f.id.is_none())
    }

    /// CLOCK scan. Returns the victim index, or `None` when every frame is pinned.
    fn clock_victim(&mut self) -> Option<usize> {
        let n = self.frames.len();
        for _ in 0..(n * 2 + 2) {
            let idx = self.hand % n;
            self.hand = (self.hand + 1) % n;
            let frame = &mut self.frames[idx];
            if frame.pin > 0 {
                continue;
            }
            if frame.referenced {
                frame.referenced = false;
                continue;
            }
            return Some(idx);
        }
        None
    }

    /// Detaches a frame from the index so the slot can be reused.
    fn detach(&mut self, idx: usize) -> Option<(PageId, bool)> {
        let frame = &mut self.frames[idx];
        let id = frame.id.take()?;
        let was_dirty = frame.dirty;
        self.index.remove(&id);
        frame.dirty = false;
        frame.referenced = false;
        frame.page.init(PageType::Free);
        Some((id, was_dirty))
    }
}

/// Guards the write-ahead rule: returns the highest lsn that may be persisted.
///
/// The pool asks this before every write. A page whose stamped lsn is above the
/// answer stays in memory, which is what keeps the log ahead of the data file.
pub trait DurabilityMark: Send + Sync {
    fn durable_lsn(&self) -> u64;
}

/// Pool of frames covering a [`Pager`].
pub struct BufferPool {
    pager: Arc<dyn Pager>,
    shards: Vec<Mutex<Shard>>,
    shard_mask: usize,
    frames_per_shard: usize,
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
    writes: AtomicU64,
    flushes: AtomicU64,
    mark: std::sync::RwLock<Option<Arc<dyn DurabilityMark>>>,
}

/// A pinned page. Holds the shard lock, so reads and writes through it are
/// serialized with every other access to the same shard.
pub struct PageGuard<'a> {
    shard: MutexGuard<'a, Shard>,
    frame: usize,
    id: PageId,
    dirty: bool,
}

impl std::fmt::Debug for PageGuard<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageGuard")
            .field("id", &self.id)
            .field("dirty", &self.dirty)
            .finish()
    }
}

impl PageGuard<'_> {
    pub fn id(&self) -> PageId {
        self.id
    }

    pub fn page(&self) -> &Page {
        &self.shard.frames[self.frame].page
    }

    pub fn page_mut(&mut self) -> &mut Page {
        self.dirty = true;
        self.shard.frames[self.frame].dirty = true;
        &mut self.shard.frames[self.frame].page
    }
}

impl Drop for PageGuard<'_> {
    fn drop(&mut self) {
        let frame = &mut self.shard.frames[self.frame];
        frame.pin = frame.pin.saturating_sub(1);
        frame.dirty |= self.dirty;
        frame.referenced = true;
    }
}

impl BufferPool {
    pub fn new(pager: Arc<dyn Pager>, frame_count: usize, shards: usize) -> Self {
        let shards = shards.max(1).next_power_of_two().min(64);
        let frames_per_shard = frame_count.div_ceil(shards).max(2);
        Self {
            pager,
            shards: (0..shards)
                .map(|_| Mutex::new(Shard::new(frames_per_shard)))
                .collect(),
            shard_mask: shards - 1,
            frames_per_shard,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            writes: AtomicU64::new(0),
            flushes: AtomicU64::new(0),
            mark: std::sync::RwLock::new(None),
        }
    }

    /// Installs the durability source. Until one is set the pool writes freely,
    /// which is what tests and read-only pools want.
    pub fn set_durability_mark(&self, mark: Arc<dyn DurabilityMark>) {
        if let Ok(mut slot) = self.mark.write() {
            *slot = Some(mark);
        }
    }

    fn may_write(&self, page: &Page) -> bool {
        let guard = match self.mark.read() {
            Ok(g) => g,
            Err(_) => return true,
        };
        match guard.as_ref() {
            Some(mark) => page.lsn() == 0 || page.lsn() <= mark.durable_lsn(),
            None => true,
        }
    }

    pub fn frame_count(&self) -> usize {
        self.frames_per_shard * self.shards.len()
    }

    pub fn shard_count(&self) -> usize {
        self.shards.len()
    }

    fn shard_for(&self, id: PageId) -> usize {
        (id.0 as usize) & self.shard_mask
    }

    pub fn pin(&self, id: PageId) -> Result<PageGuard<'_>> {
        let shard_idx = self.shard_for(id);
        let mut shard = self.shards[shard_idx]
            .lock()
            .map_err(|_| StorageError::Closed)?;

        if let Some(&frame) = shard.index.get(&id) {
            shard.frames[frame].pin += 1;
            shard.frames[frame].referenced = true;
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(PageGuard {
                shard,
                frame,
                id,
                dirty: false,
            });
        }

        let mut disk = [0u8; crate::page::PAGE_SIZE];
        self.pager.read_page(id.0, &mut disk)?;
        let page = Page::from_disk(&disk)?;
        self.misses.fetch_add(1, Ordering::Relaxed);

        let frame = match shard.find_free() {
            Some(f) => f,
            None => {
                let victim = shard.clock_victim().ok_or_else(|| {
                    StorageError::Conflict(format!("every frame in shard {shard_idx} is pinned"))
                })?;
                // A dirty victim is written back before its frame is reused;
                // dropping it silently would lose a committed change — unless its
                // log record is not durable, in which case it may not be written
                // at all and the pool must fail loudly instead of evicting.
                let write_blocked =
                    shard.frames[victim].dirty && !self.may_write(&shard.frames[victim].page);
                let page = shard.frames[victim].page.clone();
                if write_blocked {
                    return Err(StorageError::Conflict(format!(
                        "shard {shard_idx} has only dirty frames whose log records are not durable"
                    )));
                }
                if let Some((old_id, dirty)) = shard.detach(victim) {
                    if dirty {
                        self.pager.write_page(old_id.0, &page.to_disk())?;
                        self.writes.fetch_add(1, Ordering::Relaxed);
                    }
                }
                self.evictions.fetch_add(1, Ordering::Relaxed);
                victim
            }
        };

        shard.frames[frame] = Frame {
            id: Some(id),
            page,
            pin: 1,
            dirty: false,
            referenced: true,
        };
        shard.index.insert(id, frame);

        Ok(PageGuard {
            shard,
            frame,
            id,
            dirty: false,
        })
    }

    /// Appends a fresh page to the pager and pins it.
    pub fn pin_new(&self, page_type: PageType) -> Result<PageGuard<'_>> {
        let page = Page::with_type(page_type);
        let id = PageId::new(self.pager.append_page(&page.to_disk())?);
        self.pin(id)
    }

    /// Writes every dirty frame back to disk and fsyncs.
    pub fn flush_all(&self) -> Result<usize> {
        let mut flushed = 0usize;
        for shard in &self.shards {
            let mut shard = shard.lock().map_err(|_| StorageError::Closed)?;
            for frame in &mut shard.frames {
                if !frame.dirty {
                    continue;
                }
                // Write-ahead: a page whose change is not yet in stable log must
                // stay dirty in memory. Writing it now would leave a change on
                // disk with nothing to undo it after a crash.
                if !self.may_write(&frame.page) {
                    continue;
                }
                if let Some(id) = frame.id {
                    self.pager.write_page(id.0, &frame.page.to_disk())?;
                    self.writes.fetch_add(1, Ordering::Relaxed);
                    flushed += 1;
                }
                frame.dirty = false;
            }
        }
        self.pager.sync()?;
        self.flushes.fetch_add(1, Ordering::Relaxed);
        Ok(flushed)
    }

    pub fn stats(&self) -> PoolStats {
        PoolStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            writes: self.writes.load(Ordering::Relaxed),
            flushes: self.flushes.load(Ordering::Relaxed),
        }
    }

    pub fn hit_ratio(&self) -> f64 {
        let s = self.stats();
        let total = s.hits + s.misses;
        if total == 0 {
            0.0
        } else {
            s.hits as f64 / total as f64
        }
    }

    pub fn pager(&self) -> &Arc<dyn Pager> {
        &self.pager
    }

    pub fn close(&self) -> Result<()> {
        self.flush_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pager::MemoryPager;
    use std::sync::atomic::AtomicUsize;

    fn harness(frames: usize, shards: usize, pages: usize) -> (Arc<MemoryPager>, BufferPool) {
        let pager = Arc::new(MemoryPager::new());
        for _ in 0..pages {
            pager
                .append_page(&Page::with_type(PageType::Heap).to_disk())
                .unwrap();
        }
        let pool = BufferPool::new(pager.clone(), frames, shards);
        (pager, pool)
    }

    #[test]
    fn write_then_read_round_trips_through_the_pool() {
        let (_pager, pool) = harness(8, 2, 4);
        {
            let mut g = pool.pin(PageId(0)).unwrap();
            g.page_mut().set_count(99);
            assert!(g.dirty);
        }
        let g = pool.pin(PageId(0)).unwrap();
        assert_eq!(g.page().count(), 99);
    }

    #[test]
    fn pages_on_disk_have_valid_checksums() {
        let (pager, _pool) = harness(4, 1, 2);
        let mut disk = [0u8; crate::page::PAGE_SIZE];
        pager.read_page(0, &mut disk).unwrap();
        assert!(Page::from_disk(&disk).is_ok());
    }

    #[test]
    fn dirty_pages_are_flushed_on_demand() {
        let (pager, pool) = harness(4, 1, 2);
        {
            let mut g = pool.pin(PageId(1)).unwrap();
            g.page_mut().set_count(7);
        }
        assert_eq!(pool.flush_all().unwrap(), 1);
        let mut disk = [0u8; crate::page::PAGE_SIZE];
        pager.read_page(1, &mut disk).unwrap();
        assert_eq!(Page::from_disk(&disk).unwrap().count(), 7);
    }

    #[test]
    fn eviction_writes_back_and_pages_stay_findable() {
        let (pager, pool) = harness(4, 1, 32);
        for i in 0..8u64 {
            let mut g = pool.pin(PageId(i)).unwrap();
            g.page_mut().set_count(100 + i);
        }
        for i in 0..8u64 {
            let g = pool.pin(PageId(i)).unwrap();
            assert_eq!(g.page().count(), 100 + i, "page {i} lost after eviction");
        }
        assert!(pool.stats().evictions + 0 > 0 || pool.frame_count() >= 8);
        let mut disk = [0u8; crate::page::PAGE_SIZE];
        let _ = pager.read_page(0, &mut disk);
    }

    #[test]
    fn dirty_evicted_page_is_not_silently_dropped() {
        let (pager, pool) = harness(2, 1, 32);
        {
            let mut g = pool.pin(PageId(0)).unwrap();
            g.page_mut().set_count(4242);
        }
        for i in 1..6u64 {
            let mut g = pool.pin(PageId(i)).unwrap();
            g.page_mut().set_count(i);
        }
        pool.flush_all().unwrap();
        let mut disk = [0u8; crate::page::PAGE_SIZE];
        pager.read_page(0, &mut disk).unwrap();
        assert_eq!(
            Page::from_disk(&disk).unwrap().count(),
            4242,
            "evicted dirty page must be written back"
        );
    }

    #[test]
    fn independent_shards_do_not_block_each_other() {
        let (_pager, pool) = harness(16, 4, 16);
        let held = pool.pin(PageId(0)).unwrap();
        let other = pool.pin(PageId(1)).unwrap();
        assert_eq!(held.id(), PageId(0));
        assert_eq!(other.id(), PageId(1));
    }

    #[test]
    fn concurrent_pins_do_not_lose_writes() {
        let (_pager, pool) = harness(64, 4, 32);
        let pool = Arc::new(pool);
        let errors = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for t in 0..8u64 {
            let pool = pool.clone();
            let errors = errors.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..200u64 {
                    let id = PageId((t * 7 + i) % 32);
                    let mut g = match pool.pin(id) {
                        Ok(g) => g,
                        Err(_) => {
                            errors.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                    };
                    let next = g.page().lsn() + 1;
                    g.page_mut().set_lsn(next);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(errors.load(Ordering::Relaxed), 0);
        pool.flush_all().unwrap();
        let mut total = 0u64;
        for i in 0..32u64 {
            total += pool.pin(PageId(i)).unwrap().page().lsn();
        }
        assert_eq!(total, 8 * 200, "read-modify-write must not lose updates");
    }

    #[test]
    fn hit_ratio_reflects_repeated_access() {
        let (_pager, pool) = harness(16, 2, 8);
        for _ in 0..10 {
            for i in 0..8u64 {
                let _ = pool.pin(PageId(i));
            }
        }
        assert!(pool.hit_ratio() > 0.85, "ratio {}", pool.hit_ratio());
    }

    #[test]
    fn page_ids_map_to_shards_by_mask() {
        let pool = BufferPool::new(Arc::new(MemoryPager::new()), 32, 8);
        assert_eq!(pool.shard_count(), 8);
        assert_eq!(pool.shard_for(PageId(0)), 0);
        assert_eq!(pool.shard_for(PageId(9)), 1);
        assert_eq!(pool.shard_for(PageId(8)), 0);
    }
}
