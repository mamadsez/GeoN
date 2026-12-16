//! Pager abstraction and file-backed implementation.
//!
//! The pager owns *where bytes live*. It has no concurrency policy and no
//! caching: those belong to the buffer pool and the WAL. Keeping the boundary
//! this narrow is what makes crash testing possible, because a test can swap in
//! a pager that fails after N writes.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::error::{Result, StorageError};
use crate::page::PAGE_SIZE;

pub trait Pager: Send + Sync {
    /// Reads exactly one page. Implementations must return `PageOutOfRange` for
    /// ids past the end rather than a short read.
    fn read_page(&self, page: u64, buf: &mut [u8; PAGE_SIZE]) -> Result<()>;
    fn write_page(&self, page: u64, buf: &[u8; PAGE_SIZE]) -> Result<()>;
    fn page_count(&self) -> Result<u64>;
    /// Appends a page, returning its id.
    fn append_page(&self, buf: &[u8; PAGE_SIZE]) -> Result<u64>;
    fn sync(&self) -> Result<()>;
}

/// Persists the directory entry of a newly created or reopened storage file.
/// The caller must ensure that the directory itself was durably created.
pub(crate) fn sync_parent_directory(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|e| StorageError::Io(format!("sync parent directory {}: {e}", parent.display())))
}

/// Pager over a single file of fixed-size pages.
///
/// Writes go straight through to the OS. Durability is `sync`'s job and the WAL's
/// responsibility to call it at the right moment; buffering here would move the
/// crash window without shrinking it.
pub struct FilePager {
    file: Mutex<File>,
    path: PathBuf,
}

impl FilePager {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| StorageError::Io(format!("open {}: {e}", path.display())))?;
        file.sync_all()
            .map_err(|e| StorageError::Io(format!("sync file {}: {e}", path.display())))?;
        sync_parent_directory(&path)?;
        Ok(Self {
            file: Mutex::new(file),
            path,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Pager for FilePager {
    fn read_page(&self, page: u64, buf: &mut [u8; PAGE_SIZE]) -> Result<()> {
        let mut f = self.file.lock().map_err(|_| StorageError::Closed)?;
        let count = self.page_count_unlocked(&mut f)?;
        if page >= count {
            return Err(StorageError::PageOutOfRange {
                page,
                page_count: count,
            });
        }
        f.seek(SeekFrom::Start(page * PAGE_SIZE as u64))
            .map_err(|e| StorageError::Io(format!("seek page {page}: {e}")))?;
        f.read_exact(buf)
            .map_err(|e| StorageError::Io(format!("read page {page}: {e}")))
    }

    fn write_page(&self, page: u64, buf: &[u8; PAGE_SIZE]) -> Result<()> {
        let mut f = self.file.lock().map_err(|_| StorageError::Closed)?;
        let count = self.page_count_unlocked(&mut f)?;
        if page >= count {
            return Err(StorageError::PageOutOfRange {
                page,
                page_count: count,
            });
        }
        f.seek(SeekFrom::Start(page * PAGE_SIZE as u64))
            .map_err(|e| StorageError::Io(format!("seek page {page}: {e}")))?;
        f.write_all(buf)
            .map_err(|e| StorageError::Io(format!("write page {page}: {e}")))
    }

    fn page_count(&self) -> Result<u64> {
        let mut f = self.file.lock().map_err(|_| StorageError::Closed)?;
        self.page_count_unlocked(&mut f)
    }

    fn append_page(&self, buf: &[u8; PAGE_SIZE]) -> Result<u64> {
        let mut f = self.file.lock().map_err(|_| StorageError::Closed)?;
        let count = self.page_count_unlocked(&mut f)?;
        f.seek(SeekFrom::Start(count * PAGE_SIZE as u64))
            .map_err(|e| StorageError::Io(format!("seek end: {e}")))?;
        f.write_all(buf)
            .map_err(|e| StorageError::Io(format!("append page {count}: {e}")))?;
        Ok(count)
    }

    fn sync(&self) -> Result<()> {
        let f = self.file.lock().map_err(|_| StorageError::Closed)?;
        f.sync_data()
            .map_err(|e| StorageError::Io(format!("sync: {e}")))
    }
}

impl FilePager {
    fn page_count_unlocked(&self, f: &mut File) -> Result<u64> {
        let len = f
            .metadata()
            .map_err(|e| StorageError::Io(format!("stat: {e}")))?
            .len();
        if len % PAGE_SIZE as u64 != 0 {
            return Err(StorageError::Corrupt(format!(
                "file is {len} bytes, not a multiple of {PAGE_SIZE} — torn header"
            )));
        }
        Ok(len / PAGE_SIZE as u64)
    }
}

/// In-memory pager used by tests and by the crash harness' shadow copies.
#[derive(Debug, Default)]
pub struct MemoryPager {
    pages: Mutex<Vec<[u8; PAGE_SIZE]>>,
}

impl MemoryPager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_pages(pages: Vec<[u8; PAGE_SIZE]>) -> Self {
        Self {
            pages: Mutex::new(pages),
        }
    }

    pub fn snapshot(&self) -> Vec<[u8; PAGE_SIZE]> {
        self.pages.lock().expect("pager lock").clone()
    }
}

impl Pager for MemoryPager {
    fn read_page(&self, page: u64, buf: &mut [u8; PAGE_SIZE]) -> Result<()> {
        let pages = self.pages.lock().map_err(|_| StorageError::Closed)?;
        let src = pages
            .get(page as usize)
            .ok_or(StorageError::PageOutOfRange {
                page,
                page_count: pages.len() as u64,
            })?;
        buf.copy_from_slice(src);
        Ok(())
    }

    fn write_page(&self, page: u64, buf: &[u8; PAGE_SIZE]) -> Result<()> {
        let mut pages = self.pages.lock().map_err(|_| StorageError::Closed)?;
        let n = pages.len() as u64;
        let slot = pages
            .get_mut(page as usize)
            .ok_or(StorageError::PageOutOfRange {
                page,
                page_count: n,
            })?;
        slot.copy_from_slice(buf);
        Ok(())
    }

    fn page_count(&self) -> Result<u64> {
        Ok(self.pages.lock().map_err(|_| StorageError::Closed)?.len() as u64)
    }

    fn append_page(&self, buf: &[u8; PAGE_SIZE]) -> Result<u64> {
        let mut pages = self.pages.lock().map_err(|_| StorageError::Closed)?;
        pages.push(*buf);
        Ok(pages.len() as u64 - 1)
    }

    fn sync(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("geon-pager-{}-{name}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir.join("data.pages")
    }

    fn filled(v: u8) -> [u8; PAGE_SIZE] {
        [v; PAGE_SIZE]
    }

    #[test]
    fn parent_sync_handles_bare_paths_and_reports_missing_directories() {
        sync_parent_directory(Path::new("data.pages")).unwrap();
        let missing = temp_path("missing-parent")
            .join("absent")
            .join("data.pages");
        assert!(matches!(
            sync_parent_directory(&missing),
            Err(StorageError::Io(_))
        ));
    }

    #[test]
    fn file_pager_appends_and_reads_back() {
        let path = temp_path("append");
        let _ = std::fs::remove_file(&path);
        let pager = FilePager::open(&path).expect("open");
        assert_eq!(pager.page_count().unwrap(), 0);

        assert_eq!(pager.append_page(&filled(1)).unwrap(), 0);
        assert_eq!(pager.append_page(&filled(2)).unwrap(), 1);
        assert_eq!(pager.page_count().unwrap(), 2);

        let mut buf = [0u8; PAGE_SIZE];
        pager.read_page(1, &mut buf).unwrap();
        assert_eq!(buf[0], 2);
        assert_eq!(buf[PAGE_SIZE - 1], 2);
    }

    #[test]
    fn file_pager_survives_reopen() {
        let path = temp_path("reopen");
        let _ = std::fs::remove_file(&path);
        {
            let pager = FilePager::open(&path).expect("open");
            pager.append_page(&filled(7)).unwrap();
            pager.sync().unwrap();
        }
        let pager = FilePager::open(&path).expect("reopen");
        assert_eq!(pager.page_count().unwrap(), 1);
        let mut buf = [0u8; PAGE_SIZE];
        pager.read_page(0, &mut buf).unwrap();
        assert_eq!(buf[3], 7);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn reading_past_the_end_is_an_error_not_a_short_read() {
        let path = temp_path("oob");
        let _ = std::fs::remove_file(&path);
        let pager = FilePager::open(&path).expect("open");
        pager.append_page(&filled(0)).unwrap();
        let mut buf = [0u8; PAGE_SIZE];
        assert!(matches!(
            pager.read_page(5, &mut buf),
            Err(StorageError::PageOutOfRange { .. })
        ));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn truncated_file_is_reported_as_corrupt() {
        let path = temp_path("truncated");
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, [0u8; 100]).unwrap();
        let pager = FilePager::open(&path).expect("open");
        assert!(matches!(pager.page_count(), Err(StorageError::Corrupt(_))));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn memory_pager_matches_file_semantics() {
        let pager = MemoryPager::new();
        pager.append_page(&filled(9)).unwrap();
        pager.write_page(0, &filled(10)).unwrap();
        let mut buf = [0u8; PAGE_SIZE];
        pager.read_page(0, &mut buf).unwrap();
        assert_eq!(buf[0], 10);
        assert_eq!(pager.snapshot().len(), 1);
    }
}
