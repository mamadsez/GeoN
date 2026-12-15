//! Slotted-page record heap.
//!
//! Records are inserted from the tail of the payload growing downwards; the slot
//! directory grows from the head upwards. A slot entry is
//! `[offset: u16][len: u16][flags: u8][reserved: u8]`, so a deleted record keeps
//! its slot id (stable row ids) and only its bytes are reclaimed.
//!
//! ```text
//! payload:  [slot dir →                                  ← record bytes]
//! ```

use crate::error::{Result, StorageError};
use crate::page::{Page, PageType, HEADER_SIZE, PAGE_SIZE};

pub(crate) const SLOT_SIZE: usize = 6;
pub const SLOT_DELETED: u8 = 1;
/// Set while the row's writer has not committed. Recovery uses this to find the
/// rows of a loser without touching rows belonging to anyone else.
pub const SLOT_UNCOMMITTED: u8 = 1 << 1;
pub(crate) const SLOT_PENDING_DELETE: u8 = 1 << 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SlotId(pub u16);

/// Allocation state of one slotted page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageSpace {
    pub slots: usize,
    pub free_bytes: usize,
}

impl Page {
    fn slot_dir_bytes(&self) -> usize {
        self.count() as usize * SLOT_SIZE
    }

    fn free_ptr(&self) -> usize {
        let dir_end = self.slot_dir_bytes();
        let mut lowest = PAGE_SIZE;
        for i in 0..self.count() as usize {
            let off = slot_offset(self, i);
            if off > 0 && off < lowest {
                lowest = off;
            }
        }
        lowest.min(PAGE_SIZE).max(HEADER_SIZE + dir_end)
    }

    fn find_slot(&self, i: usize) -> Result<(usize, usize, u8)> {
        let n = self.count() as usize;
        if i >= n {
            return Err(StorageError::Invalid(format!(
                "slot {i} does not exist (page has {n})"
            )));
        }
        let base = HEADER_SIZE + i * SLOT_SIZE;
        let payload = self.payload();
        let rel = base - HEADER_SIZE;
        let off = u16::from_le_bytes([payload[rel], payload[rel + 1]]) as usize;
        let len = u16::from_le_bytes([payload[rel + 2], payload[rel + 3]]) as usize;
        let flags = payload[rel + 4];
        Ok((off, len, flags))
    }

    fn write_slot(&mut self, i: usize, off: usize, len: usize, flags: u8) {
        let rel = i * SLOT_SIZE;
        let p = self.payload_mut();
        p[rel..rel + 2].copy_from_slice(&(off as u16).to_le_bytes());
        p[rel + 2..rel + 4].copy_from_slice(&(len as u16).to_le_bytes());
        p[rel + 4] = flags;
        p[rel + 5] = 0;
    }

    pub fn space(&self) -> PageSpace {
        let slots = self.count() as usize;
        let dir = slots * SLOT_SIZE;
        let free = self.free_ptr().saturating_sub(HEADER_SIZE + dir);
        PageSpace {
            slots,
            free_bytes: free,
        }
    }

    /// Inserts bytes with a zero flag byte, or `None` when the page lacks room.
    ///
    /// Prefer [`Page::insert_record_with_flags`] from the heap layer: a row that
    /// carries `SLOT_UNCOMMITTED` is exactly what row-level undo keys on, and a
    /// caller that forgets it produces a row recovery cannot classify.
    pub fn insert_record(&mut self, bytes: &[u8]) -> Result<Option<SlotId>> {
        self.insert_record_with_flags(bytes, 0)
    }

    /// Inserts bytes with the slot flag byte set to `flags`.
    pub fn insert_record_with_flags(&mut self, bytes: &[u8], flags: u8) -> Result<Option<SlotId>> {
        if self.page_type() != PageType::Heap {
            return Err(StorageError::PageTypeMismatch {
                expected: PageType::Heap.code(),
                found: self.page_type().code(),
            });
        }
        let need = bytes.len() + SLOT_SIZE;
        if bytes.len() > u16::MAX as usize {
            return Err(StorageError::Invalid(format!(
                "record of {} bytes exceeds the {} byte slot limit",
                bytes.len(),
                u16::MAX
            )));
        }
        if self.space().free_bytes < need {
            return Ok(None);
        }
        let slot = self.count() as usize;
        let new_free_ptr = self.free_ptr() - bytes.len();
        let rel = new_free_ptr - HEADER_SIZE;
        self.payload_mut()[rel..rel + bytes.len()].copy_from_slice(bytes);
        self.set_count(self.count() + 1);
        self.write_slot(slot, new_free_ptr, bytes.len(), flags);
        Ok(Some(SlotId(slot as u16)))
    }

    pub fn read_record(&self, slot: SlotId) -> Result<Option<&[u8]>> {
        let (off, len, flags) = self.find_slot(slot.0 as usize)?;
        if flags & SLOT_DELETED != 0 || off == 0 {
            return Ok(None);
        }
        let rel = off - HEADER_SIZE;
        Ok(Some(&self.payload()[rel..rel + len]))
    }

    /// Marks a slot deleted. Bytes are reclaimed only by `compact`.
    pub fn delete_record(&mut self, slot: SlotId) -> Result<bool> {
        let (off, len, flags) = self.find_slot(slot.0 as usize)?;
        if off == 0 || flags & SLOT_DELETED != 0 {
            return Ok(false);
        }
        self.write_slot(slot.0 as usize, off, len, flags | SLOT_DELETED);
        Ok(true)
    }

    pub(crate) fn delete_pending(&mut self, slot: SlotId) -> Result<bool> {
        let (off, len, flags) = self.find_slot(slot.0 as usize)?;
        if off == 0 || flags & SLOT_DELETED != 0 {
            return Ok(false);
        }
        self.write_slot(
            slot.0 as usize,
            off,
            len,
            flags | SLOT_DELETED | SLOT_PENDING_DELETE,
        );
        Ok(true)
    }

    pub(crate) fn undo_pending_delete(&mut self, slot: SlotId) -> Result<bool> {
        let (off, len, flags) = self.find_slot(slot.0 as usize)?;
        if flags & SLOT_PENDING_DELETE == 0 {
            return Ok(false);
        }
        if off == 0 {
            return Err(StorageError::Corrupt(
                "pending delete lost its row bytes".into(),
            ));
        }
        self.write_slot(
            slot.0 as usize,
            off,
            len,
            flags & !(SLOT_DELETED | SLOT_PENDING_DELETE),
        );
        Ok(true)
    }

    pub(crate) fn finalize_delete(&mut self, slot: SlotId) -> Result<bool> {
        let (off, len, flags) = self.find_slot(slot.0 as usize)?;
        if flags & SLOT_PENDING_DELETE == 0 {
            return Ok(false);
        }
        self.write_slot(slot.0 as usize, off, len, flags & !SLOT_PENDING_DELETE);
        Ok(true)
    }

    pub fn is_deleted(&self, slot: SlotId) -> Result<bool> {
        let (off, _, flags) = self.find_slot(slot.0 as usize)?;
        Ok(off == 0 || flags & SLOT_DELETED != 0)
    }

    pub fn slot_flags(&self, slot: SlotId) -> Result<u8> {
        Ok(self.find_slot(slot.0 as usize)?.2)
    }

    /// Replaces the whole flag byte for one slot.
    pub fn set_slot_flags(&mut self, slot: SlotId, flags: u8) -> Result<()> {
        let (off, len, _) = self.find_slot(slot.0 as usize)?;
        self.write_slot(slot.0 as usize, off, len, flags);
        Ok(())
    }

    /// Clears one flag bit across every live slot. Returns how many changed.
    pub fn clear_flag_everywhere(&mut self, flag: u8) -> usize {
        let n = self.count() as usize;
        let mut changed = 0;
        for i in 0..n {
            if let Ok((off, len, flags)) = self.find_slot(i) {
                if off != 0 && flags & flag != 0 {
                    self.write_slot(i, off, len, flags & !flag);
                    changed += 1;
                }
            }
        }
        changed
    }

    /// Rebuilds the page with only live records, preserving slot ids by keeping
    /// deleted slots as zero-length tombstones. Slot ids are row ids, so they
    /// must not shift.
    pub fn compact(&mut self) -> Result<usize> {
        let slots = self.count() as usize;
        let mut live: Vec<(usize, Vec<u8>, u8)> = Vec::new();
        let mut tombstones = Vec::new();
        for i in 0..slots {
            let (off, len, flags) = self.find_slot(i)?;
            if off == 0 && flags & SLOT_PENDING_DELETE != 0 {
                return Err(StorageError::Corrupt(
                    "pending delete lost its row bytes".into(),
                ));
            }
            if off != 0 && (flags & SLOT_DELETED == 0 || flags & SLOT_PENDING_DELETE != 0) {
                let rel = off - HEADER_SIZE;
                live.push((i, self.payload()[rel..rel + len].to_vec(), flags));
            } else {
                tombstones.push(i);
            }
        }
        let mut high = PAGE_SIZE;
        let mut placements: Vec<(usize, usize, usize, u8)> = Vec::with_capacity(slots);
        for (slot, bytes, flags) in &live {
            high -= bytes.len();
            placements.push((*slot, high, bytes.len(), *flags));
        }
        let mut rebuilt = Page::with_type(PageType::Heap);
        rebuilt.set_lsn(self.lsn());
        rebuilt.set_count(slots as u64);
        for slot in tombstones {
            rebuilt.write_slot(slot, 0, 0, SLOT_DELETED);
        }
        for (slot, off, len, flags) in &placements {
            rebuilt.write_slot(*slot, *off, *len, *flags);
        }
        for (slot, bytes, _) in &live {
            let off = placements
                .iter()
                .find(|(s, _, _, _)| s == slot)
                .map(|(_, o, _, _)| *o)
                .expect("placement recorded for every live slot");
            let rel = off - HEADER_SIZE;
            rebuilt.payload_mut()[rel..rel + bytes.len()].copy_from_slice(bytes);
        }
        // Compaction moves the free pointer *up*: the bytes that deleted
        // records still occupied become available again.
        let reclaimed = rebuilt.free_ptr().saturating_sub(self.free_ptr());
        *self = rebuilt;
        Ok(reclaimed)
    }

    /// Iterates live slots as `(slot, bytes)`.
    pub fn live_records(&self) -> Vec<(SlotId, Vec<u8>)> {
        self.live_records_with_flags()
            .into_iter()
            .map(|(slot, bytes, _)| (slot, bytes))
            .collect()
    }

    /// Iterates live slots with their flag byte, which carries the uncommitted
    /// marker used by row-level undo.
    pub fn live_records_with_flags(&self) -> Vec<(SlotId, Vec<u8>, u8)> {
        let n = self.count() as usize;
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            if let Ok((off, len, flags)) = self.find_slot(i) {
                if flags & SLOT_DELETED == 0 && off != 0 {
                    let rel = off - HEADER_SIZE;
                    out.push((
                        SlotId(i as u16),
                        self.payload()[rel..rel + len].to_vec(),
                        flags,
                    ));
                }
            }
        }
        out
    }

    pub fn live_count(&self) -> usize {
        let n = self.count() as usize;
        let mut c = 0;
        for i in 0..n {
            if let Ok((off, _, flags)) = self.find_slot(i) {
                if flags & SLOT_DELETED == 0 && off != 0 {
                    c += 1;
                }
            }
        }
        c
    }
}

fn slot_offset(page: &Page, i: usize) -> usize {
    let rel = i * SLOT_SIZE;
    let p = page.payload();
    u16::from_le_bytes([p[rel], p[rel + 1]]) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heap() -> Page {
        Page::with_type(PageType::Heap)
    }

    #[test]
    fn inserts_and_reads_back() {
        let mut p = heap();
        let a = p.insert_record(b"alpha").unwrap().unwrap();
        let b = p.insert_record(b"beta").unwrap().unwrap();
        assert_eq!(p.read_record(a).unwrap(), Some(&b"alpha"[..]));
        assert_eq!(p.read_record(b).unwrap(), Some(&b"beta"[..]));
        assert_eq!(p.live_count(), 2);
    }

    #[test]
    fn slot_ids_are_stable_across_delete_and_compact() {
        let mut p = heap();
        let a = p.insert_record(b"one").unwrap().unwrap();
        let b = p.insert_record(b"two").unwrap().unwrap();
        let c = p.insert_record(b"three").unwrap().unwrap();
        assert!(p.delete_record(b).unwrap());
        assert_eq!(p.read_record(b).unwrap(), None);
        assert!(!p.delete_record(b).unwrap(), "double delete is a no-op");

        p.compact().unwrap();
        assert_eq!(p.read_record(a).unwrap(), Some(&b"one"[..]));
        assert_eq!(p.read_record(b).unwrap(), None);
        assert!(p.is_deleted(b).unwrap());
        assert!(!p.delete_record(b).unwrap());
        assert_eq!(p.read_record(c).unwrap(), Some(&b"three"[..]));
        assert_eq!(p.count(), 3, "slots must not shift");
    }

    #[test]
    fn reports_no_room_instead_of_corrupting() {
        let mut p = heap();
        let big = vec![7u8; 4000];
        assert!(p.insert_record(&big).unwrap().is_some());
        assert!(p.insert_record(&big).unwrap().is_some());
        assert_eq!(p.insert_record(&big).unwrap(), None);
        assert_eq!(p.live_count(), 2);
    }

    #[test]
    fn fills_a_page_then_stops_cleanly() {
        let mut p = heap();
        let rec = vec![0xABu8; 100];
        let mut n = 0;
        while p.insert_record(&rec).unwrap().is_some() {
            n += 1;
            assert!(n < 200, "page never filled");
        }
        assert!(n > 50, "only {n} records fit");
        for i in 0..n {
            assert_eq!(p.read_record(SlotId(i as u16)).unwrap().unwrap().len(), 100);
        }
    }

    #[test]
    fn compact_reclaims_space_from_deleted_records() {
        let mut p = heap();
        let rec = vec![1u8; 500];
        let mut slots = Vec::new();
        while let Some(s) = p.insert_record(&rec).unwrap() {
            slots.push(s);
        }
        let before = p.space().free_bytes;
        for s in &slots {
            p.delete_record(*s).unwrap();
        }
        assert_eq!(
            p.space().free_bytes,
            before,
            "bytes not freed until compact"
        );
        let reclaimed = p.compact().unwrap();
        assert!(reclaimed > 500 * slots.len() / 2);
        assert!(p.space().free_bytes > before + reclaimed - 64);
        assert!(p.insert_record(&rec).unwrap().is_some());
    }

    #[test]
    fn survives_disk_round_trip() {
        let mut p = heap();
        let a = p.insert_record(b"persisted").unwrap().unwrap();
        let disk = p.to_disk();
        let back = Page::from_disk(&disk).unwrap();
        assert_eq!(back.read_record(a).unwrap(), Some(&b"persisted"[..]));
    }

    #[test]
    fn rejects_writes_to_wrong_page_type() {
        let mut p = Page::with_type(PageType::BTreeLeaf);
        assert!(matches!(
            p.insert_record(b"x"),
            Err(StorageError::PageTypeMismatch { .. })
        ));
    }

    #[test]
    fn empty_page_has_full_payload_free() {
        let p = heap();
        assert!(p.space().free_bytes >= Page::payload_capacity() - 8);
    }
}
