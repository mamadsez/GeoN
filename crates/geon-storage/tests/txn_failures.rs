//! Fault injection for transaction outcome windows. These tests exercise pager
//! errors and restart recovery, not device power-loss or every ARIES scenario.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use geon_storage::buffer::{BufferPool, PageId};
use geon_storage::heapfile::HeapFile;
use geon_storage::page::PAGE_SIZE;
use geon_storage::pager::{MemoryPager, Pager};
use geon_storage::txn::{TransactionManager, TxnState};
use geon_storage::wal::{LogKind, Lsn, Wal};
use geon_storage::{Result, StorageError};

static TEST_ID: AtomicUsize = AtomicUsize::new(0);

#[derive(Default)]
struct FaultPager {
    inner: MemoryPager,
    fail_write: AtomicBool,
    fail_append: AtomicBool,
    fail_sync_at: AtomicUsize,
    sync_count: AtomicUsize,
}

impl Pager for FaultPager {
    fn read_page(&self, page: u64, buf: &mut [u8; PAGE_SIZE]) -> Result<()> {
        self.inner.read_page(page, buf)
    }
    fn write_page(&self, page: u64, buf: &[u8; PAGE_SIZE]) -> Result<()> {
        if self.fail_write.swap(false, Ordering::SeqCst) {
            return Err(StorageError::Io("injected page write failure".into()));
        }
        self.inner.write_page(page, buf)
    }
    fn page_count(&self) -> Result<u64> {
        self.inner.page_count()
    }
    fn append_page(&self, buf: &[u8; PAGE_SIZE]) -> Result<u64> {
        if self.fail_append.swap(false, Ordering::SeqCst) {
            return Err(StorageError::Io("injected page append failure".into()));
        }
        self.inner.append_page(buf)
    }
    fn sync(&self) -> Result<()> {
        let count = self.sync_count.fetch_add(1, Ordering::SeqCst) + 1;
        if count == self.fail_sync_at.load(Ordering::SeqCst) {
            return Err(StorageError::Io("injected page sync failure".into()));
        }
        self.inner.sync()
    }
}

struct Fixture {
    path: std::path::PathBuf,
    pager: Arc<FaultPager>,
    buffer: Arc<BufferPool>,
    wal: Arc<Wal>,
    manager: TransactionManager,
    heap: HeapFile,
}

impl Fixture {
    fn new() -> Self {
        let id = TEST_ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("geon-txn-errors-{}-{id}.wal", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let pager = Arc::new(FaultPager::default());
        let buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
        let wal = Arc::new(Wal::open(&path).unwrap());
        let manager = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
        Self {
            path,
            pager,
            buffer,
            wal,
            manager,
            heap: HeapFile::new(),
        }
    }
}

fn recover_rows(path: &std::path::Path, pages: Vec<[u8; PAGE_SIZE]>) -> Vec<Vec<u8>> {
    let pager = Arc::new(MemoryPager::with_pages(pages));
    let buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let wal = Arc::new(Wal::open(path).unwrap());
    let mut manager = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();
    for page in 0..pager.page_count().unwrap() {
        heap.attach_recovered_page(PageId(page));
    }
    manager.recover_heaps(&[&heap]).unwrap();
    let rows = heap
        .scan(&buffer)
        .unwrap()
        .into_iter()
        .map(|(_, row)| row)
        .collect();
    drop(manager);
    rows
}

#[test]
fn failed_commit_closes_manager_and_recovers_committed_rows() {
    // Fail the page write, the first sync, then the post-finalization sync.
    for failure in 0..3 {
        let mut f = Fixture::new();
        let mut txn = f.manager.begin().unwrap();
        let mut old_reader = f.manager.begin_read_only().unwrap();
        f.heap
            .insert(&mut txn, &mut f.manager, &f.buffer, b"committed")
            .unwrap();
        if failure == 0 {
            f.pager.fail_write.store(true, Ordering::SeqCst);
        } else {
            f.pager.fail_sync_at.store(failure, Ordering::SeqCst);
        }
        assert!(matches!(
            f.manager.commit_in(&mut txn, &f.heap),
            Err(StorageError::Io(_))
        ));
        assert_eq!(txn.state(), TxnState::InDoubt);
        assert!(matches!(f.manager.begin(), Err(StorageError::Closed)));
        assert!(matches!(
            f.manager.begin_read_only(),
            Err(StorageError::Closed)
        ));
        assert!(matches!(
            f.manager.commit(&mut old_reader),
            Err(StorageError::Closed)
        ));
        assert!(matches!(
            f.manager.commit_in(&mut txn, &f.heap),
            Err(StorageError::Closed)
        ));
        assert!(matches!(
            f.manager.abort(&mut txn),
            Err(StorageError::Closed)
        ));
        assert!(matches!(f.manager.checkpoint(), Err(StorageError::Closed)));
        let records = f.wal.read_all().unwrap();
        assert_eq!(
            records.iter().filter(|r| r.kind == LogKind::Commit).count(),
            1
        );
        assert_eq!(
            records.iter().filter(|r| r.kind == LogKind::Abort).count(),
            0
        );
        assert!(matches!(f.manager.snapshot(), Err(StorageError::Closed)));
        let pages = f.pager.inner.snapshot();
        let path = f.path.clone();
        drop(f);
        assert_eq!(
            recover_rows(&path, pages),
            vec![b"committed".to_vec()],
            "failure stage {failure}"
        );
        let _ = std::fs::remove_file(path);
    }
}

#[test]
fn failed_abort_closes_manager_and_recovers_rolled_back_rows() {
    let mut f = Fixture::new();
    let mut txn = f.manager.begin().unwrap();
    f.heap
        .insert(&mut txn, &mut f.manager, &f.buffer, b"rolled-back")
        .unwrap();
    f.pager.fail_sync_at.store(1, Ordering::SeqCst);
    assert!(matches!(
        f.manager.abort(&mut txn),
        Err(StorageError::Io(_))
    ));
    assert_eq!(txn.state(), TxnState::InDoubt);
    assert!(matches!(f.manager.begin(), Err(StorageError::Closed)));
    assert!(matches!(
        f.manager.begin_read_only(),
        Err(StorageError::Closed)
    ));
    assert!(matches!(
        f.manager.commit_in(&mut txn, &f.heap),
        Err(StorageError::Closed)
    ));
    assert!(matches!(
        f.manager.abort(&mut txn),
        Err(StorageError::Closed)
    ));
    let records = f.wal.read_all().unwrap();
    assert_eq!(
        records.iter().filter(|r| r.kind == LogKind::Commit).count(),
        0
    );
    assert_eq!(
        records.iter().filter(|r| r.kind == LogKind::Abort).count(),
        1
    );
    assert!(matches!(f.manager.snapshot(), Err(StorageError::Closed)));
    let pages = f.pager.inner.snapshot();
    let path = f.path.clone();
    drop(f);
    assert!(recover_rows(&path, pages).is_empty());
    let _ = std::fs::remove_file(path);
}

#[test]
fn checkpoint_io_failure_closes_manager() {
    let mut f = Fixture::new();
    let mut txn = f.manager.begin().unwrap();
    f.heap
        .insert(&mut txn, &mut f.manager, &f.buffer, b"uncommitted")
        .unwrap();
    f.pager.fail_sync_at.store(1, Ordering::SeqCst);
    assert!(matches!(f.manager.checkpoint(), Err(StorageError::Io(_))));
    assert!(matches!(f.manager.begin(), Err(StorageError::Closed)));
    assert!(matches!(
        f.manager.commit_in(&mut txn, &f.heap),
        Err(StorageError::Closed)
    ));
    let pages = f.pager.inner.snapshot();
    let path = f.path.clone();
    drop(f);
    assert!(recover_rows(&path, pages).is_empty());
    let _ = std::fs::remove_file(path);
}

#[test]
fn failed_delete_commit_and_abort_recover_opposite_outcomes() {
    for commit in [false, true] {
        let mut f = Fixture::new();
        let mut seed = f.manager.begin().unwrap();
        let row = f
            .heap
            .insert(&mut seed, &mut f.manager, &f.buffer, b"original")
            .unwrap();
        f.manager.commit_in(&mut seed, &f.heap).unwrap();
        let mut txn = f.manager.begin().unwrap();
        assert!(f
            .heap
            .delete(&mut txn, &mut f.manager, &f.buffer, row)
            .unwrap());
        // Fail the final flush after the commit or abort record is durable.
        let next_sync = f.pager.sync_count.load(Ordering::SeqCst) + if commit { 2 } else { 1 };
        f.pager.fail_sync_at.store(next_sync, Ordering::SeqCst);
        let result = if commit {
            f.manager.commit_in(&mut txn, &f.heap).map(|_| ())
        } else {
            f.manager.abort(&mut txn).map(|_| ())
        };
        assert!(matches!(result, Err(StorageError::Io(_))));
        assert_eq!(txn.state(), TxnState::InDoubt);
        assert!(matches!(f.manager.begin(), Err(StorageError::Closed)));
        let pages = f.pager.inner.snapshot();
        let path = f.path.clone();
        drop(f);
        let rows = recover_rows(&path, pages);
        if commit {
            assert!(rows.is_empty());
        } else {
            assert_eq!(rows, vec![b"original".to_vec()]);
        }
        let _ = std::fs::remove_file(path);
    }
}

#[test]
fn commit_rejects_missing_or_wrong_heap_before_logging() {
    let mut f = Fixture::new();
    let mut txn = f.manager.begin().unwrap();
    f.heap
        .insert(&mut txn, &mut f.manager, &f.buffer, b"kept")
        .unwrap();
    let wrong_heap = HeapFile::new();
    assert!(matches!(
        f.manager.commit(&mut txn),
        Err(StorageError::Invalid(_))
    ));
    assert!(matches!(
        f.manager.commit_in(&mut txn, &wrong_heap),
        Err(StorageError::Invalid(_))
    ));
    assert_eq!(txn.state(), TxnState::Active);
    f.manager.commit_in(&mut txn, &f.heap).unwrap();
    assert_eq!(f.heap.scan(&f.buffer).unwrap().len(), 1);
    let records = f.wal.read_all().unwrap();
    assert_eq!(
        records.iter().filter(|r| r.kind == LogKind::Commit).count(),
        1
    );
    let path = f.path.clone();
    drop(f);
    let _ = std::fs::remove_file(path);
}

#[test]
fn multi_heap_commit_is_rejected_and_can_be_aborted() {
    let mut f = Fixture::new();
    let mut other = HeapFile::new();
    let mut txn = f.manager.begin().unwrap();
    f.heap
        .insert(&mut txn, &mut f.manager, &f.buffer, b"first")
        .unwrap();
    other
        .insert(&mut txn, &mut f.manager, &f.buffer, b"second")
        .unwrap();
    assert!(matches!(
        f.manager.commit_in(&mut txn, &f.heap),
        Err(StorageError::Invalid(_))
    ));
    assert!(matches!(
        f.manager.commit_in(&mut txn, &other),
        Err(StorageError::Invalid(_))
    ));
    assert_eq!(txn.state(), TxnState::Active);
    f.manager.abort(&mut txn).unwrap();
    assert!(f.heap.scan(&f.buffer).unwrap().is_empty());
    assert!(other.scan(&f.buffer).unwrap().is_empty());
    let records = f.wal.read_all().unwrap();
    assert_eq!(
        records.iter().filter(|r| r.kind == LogKind::Commit).count(),
        0
    );
    let path = f.path.clone();
    drop(f);
    let _ = std::fs::remove_file(path);
}

#[test]
fn failed_recovery_closes_manager_until_reopened() {
    let mut f = Fixture::new();
    let mut txn = f.manager.begin().unwrap();
    f.heap
        .insert(&mut txn, &mut f.manager, &f.buffer, b"durable")
        .unwrap();
    f.manager.commit_in(&mut txn, &f.heap).unwrap();
    let pages = f.pager.inner.snapshot();
    let path = f.path.clone();
    drop(f);

    let pager = Arc::new(FaultPager {
        inner: MemoryPager::with_pages(pages),
        ..FaultPager::default()
    });
    pager.fail_sync_at.store(1, Ordering::SeqCst);
    let buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let wal = Arc::new(Wal::open(&path).unwrap());
    let mut manager = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();
    for page in 0..pager.page_count().unwrap() {
        heap.attach_recovered_page(PageId(page));
    }
    assert!(matches!(
        manager.recover_heaps(&[&heap]),
        Err(StorageError::Io(_))
    ));
    assert!(matches!(manager.begin(), Err(StorageError::Closed)));
    assert!(matches!(
        manager.recover_heaps(&[&heap]),
        Err(StorageError::Closed)
    ));
    let pages = pager.inner.snapshot();
    drop(manager);
    drop(wal);
    drop(buffer);
    assert_eq!(recover_rows(&path, pages), vec![b"durable".to_vec()]);
    let _ = std::fs::remove_file(path);
}

#[test]
fn detected_wal_corruption_blocks_reads_and_writes_on_manager() {
    let mut f = Fixture::new();
    let mut txn = f.manager.begin().unwrap();
    f.heap
        .insert(&mut txn, &mut f.manager, &f.buffer, b"safe")
        .unwrap();
    f.manager.commit_in(&mut txn, &f.heap).unwrap();
    let reader = f.manager.begin_read_only().unwrap();
    let mut bytes = std::fs::read(&f.path).unwrap();
    bytes[16] ^= 0x40;
    std::fs::write(&f.path, &bytes).unwrap();
    assert!(matches!(f.wal.read_all(), Err(StorageError::Corrupt(_))));
    assert!(matches!(f.manager.begin(), Err(StorageError::Closed)));
    assert!(matches!(
        f.manager.begin_read_only(),
        Err(StorageError::Closed)
    ));
    assert!(matches!(f.manager.snapshot(), Err(StorageError::Closed)));
    let mut reader = reader;
    assert!(matches!(
        f.manager.commit(&mut reader),
        Err(StorageError::Closed)
    ));
    assert_eq!(std::fs::read(&f.path).unwrap(), bytes);
    let path = f.path.clone();
    drop(f);
    let _ = std::fs::remove_file(path);
}

#[test]
fn failed_update_after_delete_cannot_commit_partial_change() {
    for persist_loser in [false, true] {
        let mut f = Fixture::new();
        let original = vec![7u8; 6000];
        let mut seed = f.manager.begin().unwrap();
        let row = f
            .heap
            .insert(&mut seed, &mut f.manager, &f.buffer, &original)
            .unwrap();
        f.manager.commit_in(&mut seed, &f.heap).unwrap();
        let mut txn = f.manager.begin().unwrap();
        f.pager.fail_append.store(true, Ordering::SeqCst);
        assert!(matches!(
            f.heap
                .update(&mut txn, &mut f.manager, &f.buffer, row, &[8u8; 6000]),
            Err(StorageError::Io(_))
        ));
        assert_eq!(txn.state(), TxnState::InDoubt);
        assert!(matches!(
            f.manager.commit_in(&mut txn, &f.heap),
            Err(StorageError::Closed)
        ));
        assert!(matches!(
            f.manager.abort(&mut txn),
            Err(StorageError::Closed)
        ));
        if persist_loser {
            // Model a crash after WAL and pending-delete page reached disk.
            // Production callers must discard a closed manager and buffer.
            f.wal.flush_to(Lsn(f.wal.next_lsn().0 - 1)).unwrap();
            f.buffer.flush_all().unwrap();
        }
        let pages = f.pager.inner.snapshot();
        let path = f.path.clone();
        drop(f);
        assert_eq!(recover_rows(&path, pages), vec![original]);
        let _ = std::fs::remove_file(path);
    }
}
