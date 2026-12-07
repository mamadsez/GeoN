//! Sharded buffer pool with CLOCK eviction.
//!
//! Guards own a copy of the page rather than borrowing the frame. That costs one
//! 8 KiB `memcpy` per pin and buys two things worth more at this stage: no
//! `unsafe`, and no self-referential guards. When profiling says the copy
//! matters, the frame can switch to an `Arc` swap without changing this API.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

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

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PoolStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub writes: u64,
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
    frames: Vec<Mutex<Frame>>,
    index: Mutex<HashMap<PageId, usize>>,
    hand: Mutex<usize>,
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
    writes: AtomicU64,
}

/// Pool of frames covering a [`Pager`].
pub struct BufferPool {
    pager: Arc<dyn Pager>,
    shards: Vec<Shard>,
    shard_mask: usize,
    frame_count: usize,
}

/// A pinned page. Mutations are copied back to the frame on drop, and the frame
/// is marked dirty.
pub struct PageGuard<'a> {
    pool: &'a BufferPool,
    shard: usize,
    frame: usize,
    id: PageId,
    page: Page,
    dirty: bool,
    released: bool,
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
        &self.page
    }

    pub fn page_mut(&mut self) -> &mut Page {
        self.dirty = true;
        &mut self.page
    }
}

impl Drop for PageGuard<'_> {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let shard = &self.pool.shards[self.shard];
        if let Ok(mut frame) = shard.frames[self.frame].lock() {
            frame.page = self.page.clone();
            frame.pin = frame.pin.saturating_sub(1);
            frame.dirty |= self.dirty;
            frame.referenced = true;
        }
    }
}

impl BufferPool {
    /// Creates a pool with `frame_count` frame slots spread across `shards`
    /// shards. Each shard is rounded up to a power of two for cheap masking.
    pub fn new(pager: Arc<dyn Pager>, frame_count: usize, shards: usize) -> Self {
        let shards = shards.max(1).next_power_of_two().min(64);
        let frames_per_shard = frame_count.div_ceil(shards).max(2);
        let shard_list = (0..shards)
            .map(|_| Shard {
                frames: (0..frames_per_shard)
                    .map(|_| Mutex::new(Frame::empty()))
                    .collect(),
                index: Mutex::new(HashMap::with_capacity(frames_per_shard * 2)),
                hand: Mutex::new(0),
                hits: AtomicU64::new(0),
                misses: AtomicU64::new(0),
                evictions: AtomicU64::new(0),
                writes: AtomicU64::new(0),
            })
            .collect();
        Self {
            pager,
            shards: shard_list,
            shard_mask: shards - 1,
            frame_count: frames_per_shard * shards,
        }
    }

    pub fn frame_count(&self) -> usize {
        self.frame_count
    }

    fn shard_for(&self, id: PageId) -> usize {
        (id.0 as usize) & self.shard_mask
    }

    pub fn pin(&self, id: PageId) -> Result<PageGuard<'_>> {
        let shard_idx = self.shard_for(id);
        let shard = &self.shards[shard_idx];

        if let Some(frame_idx) = shard
            .index
            .lock()
            .map_err(|_| StorageError::Closed)?
            .get(&id)
            .copied()
        {
            let mut frame = shard.frames[frame_idx]
                .lock()
                .map_err(|_| StorageError::Closed)?;
            frame.pin += 1;
            frame.referenced = true;
            shard.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(PageGuard {
                pool: self,
                shard: shard_idx,
                frame: frame_idx,
                id,
                page: frame.page.clone(),
                dirty: false,
                released: false,
            });
        }

        let mut disk = [0u8; crate::page::PAGE_SIZE];
        self.pager.read_page(id.0, &mut disk)?;
        let page = Page::from_disk(&disk)?;
        shard.misses.fetch_add(1, Ordering::Relaxed);

        let frame_idx = self.reserve_frame(shard_idx)?;
        let mut frame = shard.frames[frame_idx]
            .lock()
            .map_err(|_| StorageError::Closed)?;
        frame.id = Some(id);
        frame.page = page.clone();
        frame.pin = 1;
        frame.dirty = false;
        frame.referenced = true;
        drop(frame);
        shard
            .index
            .lock()
            .map_err(|_| StorageError::Closed)?
            .insert(id, frame_idx);

        Ok(PageGuard {
            pool: self,
            shard: shard_idx,
            frame: frame_idx,
            id,
            page,
            dirty: false,
            released: false,
        })
    }

    /// Appends a fresh page to the pager and pins it.
    pub fn pin_new(&self, page_type: PageType) -> Result<PageGuard<'_>> {
        let page = Page::with_type(page_type);
        let id = PageId::new(self.pager.append_page(&page.to_disk())?);
        self.pin(id)
    }

    /// Finds or evicts a frame slot. Eviction must never pick a pinned frame, and
    /// an all-pinned shard is a hard error rather than a deadlock.
    fn reserve_frame(&self, shard_idx: usize) -> Result<usize> {
        let shard = &self.shards[shard_idx];
        let n = shard.frames.len();

        for i in 0..n {
            let mut frame = shard.frames[i].lock().map_err(|_| StorageError::Closed)?;
            if frame.id.is_none() {
                return Ok(i);
            }
        }

        let mut hand = shard.hand.lock().map_err(|_| StorageError::Closed)?;
        for _ in 0..(n * 2) {
            let idx = *hand % n;
            *hand = hand.wrapping_add(1);
            let mut frame = shard.frames[idx].lock().map_err(|_| StorageError::Closed)?;
            if frame.pin > 0 {
                continue;
            }
            if frame.referenced {
                frame.referenced = false;
                continue;
            }
            if frame.dirty {
                if let Some(old) = frame.id {
                    self.pager.write_page(old.0, &frame.page.to_disk())?;
                    shard.writes.fetch_add(1, Ordering::Relaxed);
                }
                frame.dirty = false;
            }
            if let Some(old) = frame.id.take() {
                shard
                    .index
                    .lock()
                    .map_err(|_| StorageError::Closed)?
                    .remove(&old);
            }
            frame.page.init(PageType::Free);
            shard.evictions.fetch_add(1, Ordering::Relaxed);
            return Ok(idx);
        }
        Err(StorageError::Conflict(format!(
            "all {} frames in shard {shard_idx} are pinned",
            shard.frames.len()
        )))
    }

    /// Writes every dirty frame back to disk.
    pub fn flush_all(&self) -> Result<usize> {
        let mut flushed = 0usize;
        for shard in &self.shards {
            for frame in &shard.frames {
                let mut frame = frame.lock().map_err(|_| StorageError::Closed)?;
                if frame.dirty {
                    if let Some(id) = frame.id {
                        self.pager.write_page(id.0, &frame.page.to_disk())?;
                        shard.writes.fetch_add(1, Ordering::Relaxed);
                        flushed += 1;
                    }
                    frame.dirty = false;
                }
            }
        }
        self.pager.sync()?;
        Ok(flushed)
    }

    pub fn stats(&self) -> PoolStats {
        let mut s = PoolStats::default();
        for shard in &self.shards {
            s.hits += shard.hits.load(Ordering::Relaxed);
            s.misses += shard.misses.load(Ordering::Relaxed);
            s.evictions += shard.evictions.load(Ordering::Relaxed);
            s.writes += shard.writes.load(Ordering::Relaxed);
        }
        s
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
    fn zero_page_written_to_pager_has_valid_checksum() {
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
    fn eviction_keeps_pages_findable_after_write_back() {
        let (pager, pool) = harness(4, 1, 32);
        for i in 0..4 {
            let mut g = pool.pin(PageId(i)).unwrap();
            g.page_mut().set_count(100 + i);
        }
        for i in 4..8 {
            let mut g = pool.pin(PageId(i)).unwrap();
            g.page_mut().set_count(100 + i);
        }
        for i in 0..8 {
            let g = pool.pin(PageId(i)).unwrap();
            assert_eq!(g.page().count(), 100 + i, "page {i} lost after eviction");
        }
        let stats = pool.stats();
        assert!(stats.evictions > 0, "expected eviction, got {stats:?}");
        let mut disk = [0u8; crate::page::PAGE_SIZE];
        pager.read_page(0, &mut disk).unwrap();
        assert_eq!(Page::from_disk(&disk).unwrap().count(), 100);
    }

    #[test]
    fn all_pinned_is_an_error_not_a_deadlock() {
        let (_pager, pool) = harness(2, 1, 8);
        let _a = pool.pin(PageId(0)).unwrap();
        let _b = pool.pin(PageId(1)).unwrap();
        let err = pool.pin(PageId(2)).unwrap_err();
        assert!(matches!(err, StorageError::Conflict(_)), "{err}");
    }

    #[test]
    fn pinned_page_is_never_evicted() {
        let (_pager, pool) = harness(2, 1, 16);
        let held = {
            let mut g = pool.pin(PageId(3)).unwrap();
            g.page_mut().set_count(555);
            g
        };
        for i in 4..12 {
            let _ = pool.pin(PageId(i));
        }
        assert_eq!(held.page().count(), 555);
        let again = pool.pin(PageId(3)).unwrap();
        assert_eq!(again.page().count(), 555);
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
                    g.page_mut().set_lsn(g.page().lsn() + 1);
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
        assert_eq!(total, 8 * 200);
    }

    #[test]
    fn hit_ratio_reflects_repeated_access() {
        let (_pager, pool) = harness(16, 2, 8);
        for _ in 0..10 {
            for i in 0..8 {
                let _ = pool.pin(PageId(i));
            }
        }
        assert!(pool.hit_ratio() > 0.85, "ratio {}", pool.hit_ratio());
    }
}
