//! Fixed-size page format.
//!
//! Every page is exactly [`PAGE_SIZE`] bytes: a 24-byte header, then a payload.
//! The checksum covers the header with its own checksum field zeroed, plus the
//! payload, so a page torn mid-write is always detectable.
//!
//! Layout:
//!
//! ```text
//! offset  size  field
//!      0     4  crc32c of bytes 4..PAGE_SIZE (this field treated as zero)
//!      4     1  page type
//!      5     1  flags
//!      6     2  reserved
//!      8     8  page lsn (last WAL record that touched this page)
//!     16     8  item count
//!     24     …  payload
//! ```

use crate::checksum::Crc32c;
use crate::error::{Result, StorageError};

pub const PAGE_SIZE: usize = 8192;
pub const HEADER_SIZE: usize = 24;

const OFF_CRC: usize = 0;
const OFF_TYPE: usize = 4;
const OFF_FLAGS: usize = 5;
const OFF_LSN: usize = 8;
const OFF_COUNT: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PageType {
    /// Unused page, all zeroes.
    Free,
    /// Slotted record heap (rows or index entries).
    Heap,
    /// B-Tree internal node.
    BTreeInternal,
    /// B-Tree leaf node.
    BTreeLeaf,
    /// R-Tree node.
    RTree,
    /// Overflow / continuation payload.
    Overflow,
}

impl PageType {
    pub const fn code(self) -> u8 {
        match self {
            PageType::Free => 0,
            PageType::Heap => 1,
            PageType::BTreeInternal => 2,
            PageType::BTreeLeaf => 3,
            PageType::RTree => 4,
            PageType::Overflow => 5,
        }
    }

    pub const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => PageType::Free,
            1 => PageType::Heap,
            2 => PageType::BTreeInternal,
            3 => PageType::BTreeLeaf,
            4 => PageType::RTree,
            5 => PageType::Overflow,
            _ => return None,
        })
    }
}

pub const FLAG_DIRTY: u8 = 1 << 0;

/// A fixed-size page held in memory.
///
/// `Clone` is a full 8 KiB copy, which is what the buffer pool hands out when a
/// caller needs a stable view without holding a latch.
#[derive(Clone)]
pub struct Page {
    bytes: Box<[u8; PAGE_SIZE]>,
}

impl std::fmt::Debug for Page {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Page")
            .field("page_type", &self.page_type())
            .field("count", &self.count())
            .field("lsn", &self.lsn())
            .finish()
    }
}

impl PartialEq for Page {
    fn eq(&self, other: &Self) -> bool {
        self.bytes.as_slice() == other.bytes.as_slice()
    }
}

impl Default for Page {
    fn default() -> Self {
        Self::new()
    }
}

impl Page {
    pub fn new() -> Self {
        Page {
            bytes: Box::new([0u8; PAGE_SIZE]),
        }
    }

    /// Creates a page of `page_type` with an empty dynamic area.
    pub fn with_type(page_type: PageType) -> Self {
        let mut p = Self::new();
        p.init(page_type);
        p
    }

    /// Resets the page to an empty page of `page_type`.
    pub fn init(&mut self, page_type: PageType) {
        self.bytes.fill(0);
        self.set_page_type(page_type);
        self.set_count(0);
        self.set_lsn(0);
        self.set_flags(0);
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != PAGE_SIZE {
            return Err(StorageError::Invalid(format!(
                "page must be {PAGE_SIZE} bytes, got {}",
                bytes.len()
            )));
        }
        let mut page = Page::new();
        page.bytes.copy_from_slice(bytes);
        Ok(page)
    }

    /// Parses a page read from disk, rejecting it unless the checksum matches.
    pub fn from_disk(bytes: &[u8]) -> Result<Self> {
        let page = Self::from_bytes(bytes)?;
        if !page.verify_checksum() {
            return Err(StorageError::Corrupt(format!(
                "page checksum mismatch (stored {:#010x}, computed {:#010x})",
                page.stored_checksum(),
                page.compute_checksum()
            )));
        }
        Ok(page)
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.as_slice()
    }

    /// Serializes the page for disk, computing the checksum first.
    pub fn to_disk(&self) -> [u8; PAGE_SIZE] {
        let mut out = *self.bytes;
        let crc = {
            let mut c = Crc32c::new();
            c.update(&out[OFF_CRC + 4..]);
            c.finish()
        };
        out[OFF_CRC..OFF_CRC + 4].copy_from_slice(&crc.to_le_bytes());
        out
    }

    fn stored_checksum(&self) -> u32 {
        u32::from_le_bytes(self.bytes[OFF_CRC..OFF_CRC + 4].try_into().unwrap())
    }

    fn compute_checksum(&self) -> u32 {
        let mut c = Crc32c::new();
        c.update(&self.bytes[OFF_CRC + 4..]);
        c.finish()
    }

    pub fn verify_checksum(&self) -> bool {
        self.stored_checksum() == self.compute_checksum()
    }

    pub fn page_type(&self) -> PageType {
        PageType::from_code(self.bytes[OFF_TYPE]).unwrap_or(PageType::Free)
    }

    pub fn set_page_type(&mut self, t: PageType) {
        self.bytes[OFF_TYPE] = t.code();
    }

    pub fn flags(&self) -> u8 {
        self.bytes[OFF_FLAGS]
    }

    pub fn set_flags(&mut self, f: u8) {
        self.bytes[OFF_FLAGS] = f;
    }

    pub fn is_dirty(&self) -> bool {
        self.flags() & FLAG_DIRTY != 0
    }

    pub fn set_dirty(&mut self, dirty: bool) {
        let mut f = self.flags();
        if dirty {
            f |= FLAG_DIRTY;
        } else {
            f &= !FLAG_DIRTY;
        }
        self.set_flags(f);
    }

    pub fn lsn(&self) -> u64 {
        u64::from_le_bytes(self.bytes[OFF_LSN..OFF_LSN + 8].try_into().unwrap())
    }

    pub fn set_lsn(&mut self, lsn: u64) {
        self.bytes[OFF_LSN..OFF_LSN + 8].copy_from_slice(&lsn.to_le_bytes());
    }

    pub fn count(&self) -> u64 {
        u64::from_le_bytes(self.bytes[OFF_COUNT..OFF_COUNT + 8].try_into().unwrap())
    }

    pub fn set_count(&mut self, n: u64) {
        self.bytes[OFF_COUNT..OFF_COUNT + 8].copy_from_slice(&n.to_le_bytes());
    }

    /// Payload bytes after the header.
    pub fn payload(&self) -> &[u8] {
        &self.bytes[HEADER_SIZE..]
    }

    pub fn payload_mut(&mut self) -> &mut [u8] {
        &mut self.bytes[HEADER_SIZE..]
    }

    pub fn payload_capacity() -> usize {
        PAGE_SIZE - HEADER_SIZE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_disk_encoding() {
        let mut p = Page::with_type(PageType::Heap);
        p.set_lsn(42);
        p.set_count(3);
        p.payload_mut()[0..4].copy_from_slice(&[1, 2, 3, 4]);

        let disk = p.to_disk();
        let back = Page::from_disk(&disk).expect("checksum must validate");
        assert_eq!(back.page_type(), PageType::Heap);
        assert_eq!(back.lsn(), 42);
        assert_eq!(back.count(), 3);
        assert_eq!(&back.payload()[0..4], &[1, 2, 3, 4]);
    }

    #[test]
    fn rejects_torn_write() {
        let mut p = Page::with_type(PageType::Heap);
        p.payload_mut()[500] = 0xAA;
        let mut disk = p.to_disk();
        disk[100] ^= 0xFF;
        assert!(matches!(
            Page::from_disk(&disk),
            Err(StorageError::Corrupt(_))
        ));
    }

    #[test]
    fn rejects_wrong_length() {
        assert!(Page::from_bytes(&[0u8; 100]).is_err());
    }

    #[test]
    fn page_type_codes_are_stable() {
        for t in [
            PageType::Free,
            PageType::Heap,
            PageType::BTreeInternal,
            PageType::BTreeLeaf,
            PageType::RTree,
            PageType::Overflow,
        ] {
            assert_eq!(PageType::from_code(t.code()), Some(t));
        }
        assert_eq!(PageType::from_code(200), None);
    }
}
