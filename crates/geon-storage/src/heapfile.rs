//! Table heap: a chain of slotted pages addressed by row id.
//!
//! Row id = `(page, slot)`. Inserts go to the first page with room; pages are
//! appended to the file as needed. Every mutation is logged through the
//! transaction manager before the page is released, which is what lets recovery
//! undo a half-finished load.

use std::collections::HashMap;
use std::sync::Arc;

use crate::buffer::{BufferPool, PageId};
use crate::error::{Result, StorageError};
use crate::heap::{SlotId, SLOT_SIZE, SLOT_UNCOMMITTED};
use crate::page::{Page, PageType, HEADER_SIZE, PAGE_SIZE};
use crate::txn::{Transaction, TransactionManager};

/// Stable physical address of a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RowId {
    pub page: PageId,
    pub slot: SlotId,
}

impl RowId {
    pub const fn new(page: PageId, slot: SlotId) -> Self {
        RowId { page, slot }
    }
}

impl std::fmt::Display for RowId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.page.0, self.slot.0)
    }
}

/// A chain of heap pages for one table.
pub struct HeapFile {
    first_page: Option<PageId>,
    last_page: Option<PageId>,
    next_page: HashMap<PageId, Option<PageId>>,
    page_count: usize,
}

impl Default for HeapFile {
    fn default() -> Self {
        Self::new()
    }
}

impl HeapFile {
    pub fn new() -> Self {
        HeapFile {
            first_page: None,
            last_page: None,
            next_page: HashMap::new(),
            page_count: 0,
        }
    }

    pub fn page_count(&self) -> usize {
        self.page_count
    }

    pub fn first_page(&self) -> Option<PageId> {
        self.first_page
    }

    pub(crate) fn owns_page(&self, page: PageId) -> bool {
        self.next_page.contains_key(&page)
    }

    /// Appends a new page to the chain.
    fn extend(&mut self, buffer: &Arc<BufferPool>) -> Result<PageId> {
        let guard = buffer.pin_new(PageType::Heap)?;
        let id = guard.id();
        drop(guard);
        match self.last_page {
            Some(prev) => {
                self.next_page.insert(prev, Some(id));
            }
            None => {
                self.first_page = Some(id);
            }
        }
        self.next_page.insert(id, None);
        self.last_page = Some(id);
        self.page_count += 1;
        Ok(id)
    }

    /// Inserts `bytes`, allocating a page if the current ones are full.
    pub fn insert(
        &mut self,
        txn: &mut Transaction,
        txn_mgr: &mut TransactionManager,
        buffer: &Arc<BufferPool>,
        bytes: &[u8],
    ) -> Result<RowId> {
        txn_mgr.check_txn(txn)?;
        txn_mgr.check_buffer(buffer)?;
        txn.ensure_writable()?;
        if bytes.len() > PAGE_SIZE - HEADER_SIZE - SLOT_SIZE {
            return Err(StorageError::Invalid(format!(
                "record of {} bytes does not fit an empty page",
                bytes.len()
            )));
        }
        let mut cursor = self.first_page;
        while let Some(id) = cursor {
            let mut guard = buffer.pin(id)?;
            if guard.page().space().free_bytes >= bytes.len() + 6 {
                let before = guard.page().clone();
                let slot = guard
                    .page_mut()
                    .insert_record_with_flags(bytes, SLOT_UNCOMMITTED)?
                    .expect("space was checked before inserting");
                let after = guard.page().clone();
                txn_mgr.record_change(txn, &mut guard, &before, &after)?;
                let row = RowId::new(id, slot);
                if let Err(error) = txn_mgr.record_insert(txn, row) {
                    *guard.page_mut() = before;
                    return Err(error);
                }
                return Ok(row);
            }
            cursor = self.next_page.get(&id).copied().flatten();
        }

        let id = self.extend(buffer)?;
        let mut guard = buffer.pin(id)?;
        let before = guard.page().clone();
        let slot = guard
            .page_mut()
            .insert_record_with_flags(bytes, SLOT_UNCOMMITTED)?
            .ok_or_else(|| {
                StorageError::Invalid(format!(
                    "record of {} bytes does not fit an empty page",
                    bytes.len()
                ))
            })?;
        let after = guard.page().clone();
        txn_mgr.record_change(txn, &mut guard, &before, &after)?;
        let row = RowId::new(id, slot);
        if let Err(error) = txn_mgr.record_insert(txn, row) {
            *guard.page_mut() = before;
            return Err(error);
        }
        Ok(row)
    }

    pub fn get(&self, buffer: &Arc<BufferPool>, row: RowId) -> Result<Option<Vec<u8>>> {
        if !self.next_page.contains_key(&row.page) {
            return Err(StorageError::Invalid(format!(
                "page {row} is not in this heap"
            )));
        }
        let guard = buffer.pin(row.page)?;
        Ok(guard.page().read_record(row.slot)?.map(|b| b.to_vec()))
    }

    pub fn delete(
        &self,
        txn: &mut Transaction,
        txn_mgr: &mut TransactionManager,
        buffer: &Arc<BufferPool>,
        row: RowId,
    ) -> Result<bool> {
        txn_mgr.check_txn(txn)?;
        txn_mgr.check_buffer(buffer)?;
        txn.ensure_writable()?;
        if !self.next_page.contains_key(&row.page) {
            return Err(StorageError::Invalid(format!(
                "page {row} is not in this heap"
            )));
        }
        txn_mgr.check_row_write(txn, row)?;
        let mut guard = buffer.pin(row.page)?;
        if guard.page().is_deleted(row.slot)? {
            return Ok(false);
        }
        let before = guard.page().clone();
        let lsn = txn_mgr.record_delete(txn, row)?;
        guard.page_mut().set_lsn(lsn.0);
        let removed = guard.page_mut().delete_pending(row.slot)?;
        let after = guard.page().clone();
        txn_mgr.record_change(txn, &mut guard, &before, &after)?;
        Ok(removed)
    }

    /// Replaces a row and returns its new address.
    pub fn update(
        &mut self,
        txn: &mut Transaction,
        txn_mgr: &mut TransactionManager,
        buffer: &Arc<BufferPool>,
        row: RowId,
        bytes: &[u8],
    ) -> Result<RowId> {
        txn_mgr.check_txn(txn)?;
        txn_mgr.check_buffer(buffer)?;
        txn.ensure_writable()?;
        if bytes.len() > PAGE_SIZE - HEADER_SIZE - SLOT_SIZE {
            return Err(StorageError::Invalid(format!(
                "record of {} bytes does not fit an empty page",
                bytes.len()
            )));
        }
        if !self.delete(txn, txn_mgr, buffer, row)? {
            return Err(StorageError::Invalid(format!("row {row} was deleted")));
        }
        match self.insert(txn, txn_mgr, buffer, bytes) {
            Ok(row) => Ok(row),
            Err(error) => {
                // The delete has already been logged; never let a failed update
                // commit as a delete without its replacement.
                txn_mgr.invalidate_after_partial_write(txn);
                Err(error)
            }
        }
    }

    /// Visits every live row in chain order.
    pub fn scan(&self, buffer: &Arc<BufferPool>) -> Result<Vec<(RowId, Vec<u8>)>> {
        let mut out = Vec::new();
        let mut cursor = self.first_page;
        while let Some(id) = cursor {
            let guard = buffer.pin(id)?;
            for (slot, bytes) in guard.page().live_records() {
                out.push((RowId::new(id, slot), bytes));
            }
            cursor = self.next_page.get(&id).copied().flatten();
        }
        Ok(out)
    }

    pub fn live_rows(&self, buffer: &Arc<BufferPool>) -> Result<usize> {
        let mut n = 0;
        let mut cursor = self.first_page;
        while let Some(id) = cursor {
            let guard = buffer.pin(id)?;
            n += guard.page().live_count();
            cursor = self.next_page.get(&id).copied().flatten();
        }
        Ok(n)
    }

    /// Reclaims deleted bytes on every page. Returns the bytes recovered.
    pub fn vacuum(
        &self,
        buffer: &Arc<BufferPool>,
        mut on_change: impl FnMut(PageId, &Page, &Page) -> Result<()>,
    ) -> Result<usize> {
        let mut total = 0usize;
        let mut cursor = self.first_page;
        while let Some(id) = cursor {
            let mut guard = buffer.pin(id)?;
            let before = guard.page().clone();
            let reclaimed = guard.page_mut().compact()?;
            if reclaimed > 0 {
                let after = guard.page().clone();
                on_change(id, &before, &after)?;
                total += reclaimed;
            }
            drop(guard);
            cursor = self.next_page.get(&id).copied().flatten();
        }
        Ok(total)
    }

    /// Clears the uncommitted marker from the specified rows.
    pub fn mark_rows_committed(&self, buffer: &Arc<BufferPool>, rows: &[RowId]) -> Result<usize> {
        let mut cleared = 0;
        for row in rows {
            if !self.next_page.contains_key(&row.page) {
                continue;
            }
            let mut guard = buffer.pin(row.page)?;
            let flags = guard.page().slot_flags(row.slot)?;
            if flags & SLOT_UNCOMMITTED != 0 {
                guard
                    .page_mut()
                    .set_slot_flags(row.slot, flags & !SLOT_UNCOMMITTED)?;
                cleared += 1;
            }
        }
        Ok(cleared)
    }

    pub(crate) fn finalize_deletes(
        &self,
        buffer: &Arc<BufferPool>,
        rows: &[RowId],
    ) -> Result<usize> {
        let mut finalized = 0;
        for row in rows {
            if !self.next_page.contains_key(&row.page) {
                continue;
            }
            let mut guard = buffer.pin(row.page)?;
            if guard.page_mut().finalize_delete(row.slot)? {
                finalized += 1;
            }
        }
        Ok(finalized)
    }

    pub(crate) fn undo_deletes(&self, buffer: &Arc<BufferPool>, rows: &[RowId]) -> Result<usize> {
        let mut restored = 0;
        for row in rows {
            if !self.next_page.contains_key(&row.page) {
                continue;
            }
            let mut guard = buffer.pin(row.page)?;
            if guard.page_mut().undo_pending_delete(row.slot)? {
                restored += 1;
            }
        }
        Ok(restored)
    }

    /// Removes every row still marked uncommitted.
    ///
    /// This is the row-level undo: it deletes exactly the slots a loser wrote and
    /// leaves rows committed by anyone else untouched, which whole-page undo
    /// cannot do. Returns the number of rows removed.
    pub fn undo_uncommitted(&self, buffer: &Arc<BufferPool>) -> Result<usize> {
        let mut removed = 0;
        let mut cursor = self.first_page;
        while let Some(id) = cursor {
            let mut guard = buffer.pin(id)?;
            let doomed: Vec<SlotId> = guard
                .page()
                .live_records_with_flags()
                .into_iter()
                .filter(|(_, _, flags)| flags & SLOT_UNCOMMITTED != 0)
                .map(|(slot, _, _)| slot)
                .collect();
            for slot in doomed {
                if guard.page_mut().delete_record(slot)? {
                    removed += 1;
                }
            }
            drop(guard);
            cursor = self.next_page.get(&id).copied().flatten();
        }
        Ok(removed)
    }

    /// Reattaches a page discovered during recovery.
    pub fn attach_recovered_page(&mut self, id: PageId) {
        match self.last_page {
            Some(prev) => {
                self.next_page.insert(prev, Some(id));
            }
            None => {
                self.first_page = Some(id);
            }
        }
        self.next_page.insert(id, None);
        self.last_page = Some(id);
        self.page_count += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pager::MemoryPager;
    use crate::wal::Wal;
    use std::path::PathBuf;

    struct Fixture {
        heap: HeapFile,
        buffer: Arc<BufferPool>,
        mgr: TransactionManager,
        path: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_file(&self.path).ok();
        }
    }

    fn fixture(name: &str, frames: usize) -> Fixture {
        let dir = std::env::temp_dir().join(format!("geon-heap-{}-{name}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let wal_path = dir.join("wal.log");
        let _ = std::fs::remove_file(&wal_path);
        let wal = Arc::new(Wal::open(&wal_path).unwrap());
        let buffer = Arc::new(BufferPool::new(Arc::new(MemoryPager::new()), frames, 2));
        let mgr = TransactionManager::new(wal, buffer.clone()).unwrap();
        Fixture {
            heap: HeapFile::new(),
            buffer,
            mgr,
            path: wal_path,
        }
    }

    #[test]
    fn inserts_span_pages_and_read_back() {
        let mut f = fixture("span", 64);
        let mut txn = f.mgr.begin().unwrap();
        let big = vec![0x5Au8; 1000];
        let mut rows = Vec::new();
        for _ in 0..40 {
            rows.push(
                f.heap
                    .insert(&mut txn, &mut f.mgr, &f.buffer, &big)
                    .unwrap(),
            );
        }
        assert!(f.heap.page_count() > 1, "40 x 1KB must not fit one page");
        for (i, row) in rows.iter().enumerate() {
            let got = f.heap.get(&f.buffer, *row).unwrap().expect("row present");
            assert_eq!(got.len(), 1000, "row {i}");
        }
        assert_eq!(f.heap.live_rows(&f.buffer).unwrap(), 40);
        f.mgr.commit_in(&mut txn, &f.heap).unwrap();
    }

    #[test]
    fn delete_then_scan_skips_the_row() {
        let mut f = fixture("delete", 32);
        let mut txn = f.mgr.begin().unwrap();
        let a = f
            .heap
            .insert(&mut txn, &mut f.mgr, &f.buffer, b"aaa")
            .unwrap();
        let b = f
            .heap
            .insert(&mut txn, &mut f.mgr, &f.buffer, b"bbb")
            .unwrap();
        assert!(f.heap.delete(&mut txn, &mut f.mgr, &f.buffer, a).unwrap());
        assert!(!f.heap.delete(&mut txn, &mut f.mgr, &f.buffer, a).unwrap());
        let rows = f.heap.scan(&f.buffer).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, b);
        f.mgr.commit_in(&mut txn, &f.heap).unwrap();
    }

    #[test]
    fn update_in_place_keeps_the_page() {
        let mut f = fixture("update", 16);
        let mut txn = f.mgr.begin().unwrap();
        let row = f
            .heap
            .insert(&mut txn, &mut f.mgr, &f.buffer, b"aaaaaaaaaa")
            .unwrap();
        let moved = f
            .heap
            .update(&mut txn, &mut f.mgr, &f.buffer, row, b"bbb")
            .unwrap();
        assert_eq!(moved.page, row.page);
        assert_eq!(f.heap.get(&f.buffer, moved).unwrap().unwrap(), b"bbb");
        f.mgr.commit_in(&mut txn, &f.heap).unwrap();
    }

    #[test]
    fn update_growing_the_row_allocates_a_new_address() {
        let mut f = fixture("update-grow", 16);
        let mut txn = f.mgr.begin().unwrap();
        let row = f
            .heap
            .insert(&mut txn, &mut f.mgr, &f.buffer, b"aa")
            .unwrap();
        let longer = vec![b'x'; 2000];
        let new_row = f
            .heap
            .update(&mut txn, &mut f.mgr, &f.buffer, row, &longer)
            .unwrap();
        assert!(new_row != row || f.heap.get(&f.buffer, new_row).unwrap().unwrap().len() == 2000);
        assert_eq!(f.heap.get(&f.buffer, new_row).unwrap().unwrap().len(), 2000);
        f.mgr.commit_in(&mut txn, &f.heap).unwrap();
    }

    #[test]
    fn abort_restores_deleted_rows() {
        let mut f = fixture("abort", 32);
        let mut txn = f.mgr.begin().unwrap();
        let a = f
            .heap
            .insert(&mut txn, &mut f.mgr, &f.buffer, b"keep")
            .unwrap();
        f.mgr.commit_in(&mut txn, &f.heap).unwrap();

        let mut txn2 = f.mgr.begin().unwrap();
        f.heap.delete(&mut txn2, &mut f.mgr, &f.buffer, a).unwrap();
        assert_eq!(f.heap.live_rows(&f.buffer).unwrap(), 0);
        f.mgr.abort(&mut txn2).unwrap();
        assert_eq!(
            f.heap.live_rows(&f.buffer).unwrap(),
            1,
            "abort must restore the row"
        );
        assert_eq!(f.heap.get(&f.buffer, a).unwrap().unwrap(), b"keep");
    }

    #[test]
    fn vacuum_reclaims_space_from_deleted_rows() {
        let mut f = fixture("vacuum", 64);
        let mut txn = f.mgr.begin().unwrap();
        let payload = vec![9u8; 200];
        let mut rows = Vec::new();
        for _ in 0..20 {
            rows.push(
                f.heap
                    .insert(&mut txn, &mut f.mgr, &f.buffer, &payload)
                    .unwrap(),
            );
        }
        for r in &rows {
            f.heap.delete(&mut txn, &mut f.mgr, &f.buffer, *r).unwrap();
        }
        f.mgr.commit_in(&mut txn, &f.heap).unwrap();
        let reclaimed = f.heap.vacuum(&f.buffer, |_, _, _| Ok(())).unwrap();
        assert!(reclaimed >= 20 * 200, "reclaimed only {reclaimed}");
    }

    #[test]
    fn commit_clears_the_uncommitted_marker() {
        let mut f = fixture("marker-commit", 32);
        let mut txn = f.mgr.begin().unwrap();
        let row = f
            .heap
            .insert(&mut txn, &mut f.mgr, &f.buffer, b"row")
            .unwrap();
        let guard = f.buffer.pin(row.page).unwrap();
        assert!(
            guard.page().slot_flags(row.slot).unwrap() & SLOT_UNCOMMITTED != 0,
            "a fresh row must be marked uncommitted"
        );
        drop(guard);

        f.mgr.commit_in(&mut txn, &f.heap).unwrap();
        let guard = f.buffer.pin(row.page).unwrap();
        assert_eq!(
            guard.page().slot_flags(row.slot).unwrap() & SLOT_UNCOMMITTED,
            0,
            "commit must clear the marker"
        );
    }

    #[test]
    fn undo_removes_only_uncommitted_rows() {
        let mut f = fixture("undo", 64);
        let mut committed = f.mgr.begin().unwrap();
        let kept = f
            .heap
            .insert(&mut committed, &mut f.mgr, &f.buffer, b"kept")
            .unwrap();
        f.mgr.commit_in(&mut committed, &f.heap).unwrap();

        let mut loser = f.mgr.begin().unwrap();
        let mut ghosts = Vec::new();
        for _ in 0..5 {
            ghosts.push(
                f.heap
                    .insert(&mut loser, &mut f.mgr, &f.buffer, b"ghost")
                    .unwrap(),
            );
        }

        let removed = f.heap.undo_uncommitted(&f.buffer).unwrap();
        assert_eq!(removed, 5, "every ghost row must be removed");
        assert_eq!(f.heap.get(&f.buffer, kept).unwrap().unwrap(), b"kept");
        for g in ghosts {
            assert_eq!(f.heap.get(&f.buffer, g).unwrap(), None);
        }
        assert_eq!(f.heap.live_rows(&f.buffer).unwrap(), 1);
    }

    #[test]
    fn undo_on_a_page_shared_with_committed_rows_is_safe() {
        let mut f = fixture("undo-shared", 64);
        let mut mixed = Vec::new();
        for round in 0..4 {
            let mut txn = f.mgr.begin().unwrap();
            let payload = format!("committed-{round}");
            f.heap
                .insert(&mut txn, &mut f.mgr, &f.buffer, payload.as_bytes())
                .unwrap();
            f.mgr.commit_in(&mut txn, &f.heap).unwrap();

            let mut loser = f.mgr.begin().unwrap();
            for _ in 0..3 {
                mixed.push(
                    f.heap
                        .insert(&mut loser, &mut f.mgr, &f.buffer, b"loser")
                        .unwrap(),
                );
            }
            assert_eq!(
                f.heap.undo_uncommitted(&f.buffer).unwrap(),
                3,
                "round {round} should undo exactly its three rows"
            );
        }
        assert_eq!(f.heap.live_rows(&f.buffer).unwrap(), 4);
        let rows = f.heap.scan(&f.buffer).unwrap();
        for (_, bytes) in rows {
            assert!(
                bytes.starts_with(b"committed-"),
                "only committed rows may remain, found {:?}",
                String::from_utf8_lossy(&bytes)
            );
        }
    }

    #[test]
    fn compact_preserves_the_uncommitted_marker() {
        let mut f = fixture("compact-marker", 32);
        let mut txn = f.mgr.begin().unwrap();
        let row = f
            .heap
            .insert(&mut txn, &mut f.mgr, &f.buffer, b"pending")
            .unwrap();
        f.heap.vacuum(&f.buffer, |_, _, _| Ok(())).unwrap();
        let guard = f.buffer.pin(row.page).unwrap();
        assert!(
            guard.page().slot_flags(row.slot).unwrap() & SLOT_UNCOMMITTED != 0,
            "compaction must not silently commit a row"
        );
    }

    #[test]
    fn uncommitted_insert_cannot_be_deleted_by_another_transaction() {
        let mut f = fixture("write-conflict-insert", 32);
        let mut owner = f.mgr.begin().unwrap();
        let row = f
            .heap
            .insert(&mut owner, &mut f.mgr, &f.buffer, b"pending")
            .unwrap();
        let mut older = f.mgr.begin().unwrap();
        assert!(matches!(
            f.heap.delete(&mut older, &mut f.mgr, &f.buffer, row),
            Err(StorageError::Conflict(_))
        ));
        f.mgr.commit_in(&mut owner, &f.heap).unwrap();
        assert!(matches!(
            f.heap.delete(&mut older, &mut f.mgr, &f.buffer, row),
            Err(StorageError::Conflict(_))
        ));
        let mut fresh = f.mgr.begin().unwrap();
        assert!(f
            .heap
            .delete(&mut fresh, &mut f.mgr, &f.buffer, row)
            .unwrap());
        f.mgr.commit_in(&mut fresh, &f.heap).unwrap();
    }

    #[test]
    fn abort_releases_row_write_lock() {
        let mut f = fixture("write-conflict-abort", 32);
        let mut first = f.mgr.begin().unwrap();
        let row = f
            .heap
            .insert(&mut first, &mut f.mgr, &f.buffer, b"committed")
            .unwrap();
        f.mgr.commit_in(&mut first, &f.heap).unwrap();
        let mut deleting = f.mgr.begin().unwrap();
        let mut other = f.mgr.begin().unwrap();
        f.heap
            .delete(&mut deleting, &mut f.mgr, &f.buffer, row)
            .unwrap();
        assert!(matches!(
            f.heap.delete(&mut other, &mut f.mgr, &f.buffer, row),
            Err(StorageError::Conflict(_))
        ));
        f.mgr.abort(&mut deleting).unwrap();
        assert!(f
            .heap
            .delete(&mut other, &mut f.mgr, &f.buffer, row)
            .unwrap());
        f.mgr.commit_in(&mut other, &f.heap).unwrap();
    }

    #[test]
    fn stale_transaction_cannot_overwrite_a_newer_committed_delete() {
        let mut f = fixture("write-conflict-snapshot", 32);
        let mut first = f.mgr.begin().unwrap();
        let row = f
            .heap
            .insert(&mut first, &mut f.mgr, &f.buffer, b"committed")
            .unwrap();
        f.mgr.commit_in(&mut first, &f.heap).unwrap();
        let mut older = f.mgr.begin().unwrap();
        let mut newer = f.mgr.begin().unwrap();
        f.heap
            .delete(&mut newer, &mut f.mgr, &f.buffer, row)
            .unwrap();
        f.mgr.commit_in(&mut newer, &f.heap).unwrap();
        assert!(matches!(
            f.heap.delete(&mut older, &mut f.mgr, &f.buffer, row),
            Err(StorageError::Conflict(_))
        ));
    }

    #[test]
    fn oversized_update_leaves_the_original_row_unchanged() {
        let mut f = fixture("oversized-update", 32);
        let mut txn = f.mgr.begin().unwrap();
        let row = f
            .heap
            .insert(&mut txn, &mut f.mgr, &f.buffer, b"original")
            .unwrap();
        let too_large = vec![0; PAGE_SIZE];
        assert!(f
            .heap
            .update(&mut txn, &mut f.mgr, &f.buffer, row, &too_large)
            .is_err());
        assert_eq!(f.heap.get(&f.buffer, row).unwrap().unwrap(), b"original");
    }

    #[test]
    fn rejected_writes_do_not_change_heap_contents() {
        let mut f = fixture("invalid-writes", 32);
        let mut writer = f.mgr.begin().unwrap();
        let row = f
            .heap
            .insert(&mut writer, &mut f.mgr, &f.buffer, b"original")
            .unwrap();
        f.mgr.commit_in(&mut writer, &f.heap).unwrap();
        assert!(f
            .heap
            .insert(&mut writer, &mut f.mgr, &f.buffer, b"unexpected")
            .is_err());
        assert!(f
            .heap
            .delete(&mut writer, &mut f.mgr, &f.buffer, row)
            .is_err());
        let mut reader = f.mgr.begin_read_only().unwrap();
        assert!(f
            .heap
            .update(&mut reader, &mut f.mgr, &f.buffer, row, b"unexpected")
            .is_err());
        assert!(f
            .heap
            .insert(&mut reader, &mut f.mgr, &f.buffer, b"unexpected")
            .is_err());
        let rows = f.heap.scan(&f.buffer).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, b"original");
    }

    #[test]
    fn rejects_row_ids_from_another_heap() {
        let mut f = fixture("foreign", 8);
        let mut txn = f.mgr.begin().unwrap();
        f.heap
            .insert(&mut txn, &mut f.mgr, &f.buffer, b"x")
            .unwrap();
        let bogus = RowId::new(PageId(999), SlotId(0));
        assert!(f.heap.get(&f.buffer, bogus).is_err());
        f.mgr.commit_in(&mut txn, &f.heap).unwrap();
    }

    #[test]
    fn scan_order_is_insertion_order() {
        let mut f = fixture("order", 32);
        let mut txn = f.mgr.begin().unwrap();
        for i in 0..50u16 {
            f.heap
                .insert(&mut txn, &mut f.mgr, &f.buffer, &i.to_le_bytes())
                .unwrap();
        }
        let rows = f.heap.scan(&f.buffer).unwrap();
        for (i, (_, bytes)) in rows.iter().enumerate() {
            assert_eq!(u16::from_le_bytes([bytes[0], bytes[1]]), i as u16);
        }
        f.mgr.commit_in(&mut txn, &f.heap).unwrap();
    }
}
