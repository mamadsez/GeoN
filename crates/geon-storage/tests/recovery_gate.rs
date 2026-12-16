//! Recovery admission tests for the transaction manager.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use geon_storage::buffer::{BufferPool, PageId};
use geon_storage::heapfile::HeapFile;
use geon_storage::page::{Page, PageType};
use geon_storage::pager::{MemoryPager, Pager};
use geon_storage::txn::TransactionManager;
use geon_storage::wal::{LogKind, LogRecord, Lsn, Wal};
use geon_storage::StorageError;

static TEST_ID: AtomicUsize = AtomicUsize::new(0);
struct WalFile(std::path::PathBuf);
impl WalFile {
    fn new() -> Self {
        let n = TEST_ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("geon-recovery-gate-{}-{n}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        Self(path)
    }
}
impl Drop for WalFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn restart_requires_all_heaps_before_reads_or_writes() {
    let path = WalFile::new();
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let wal = Arc::new(Wal::open(&path.0).unwrap());
    let mut manager = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut a = HeapFile::new();
    let mut b = HeapFile::new();
    let mut first = manager.begin().unwrap();
    a.insert(&mut first, &mut manager, &buffer, b"a").unwrap();
    manager.commit_in(&mut first, &a).unwrap();
    let mut second = manager.begin().unwrap();
    b.insert(&mut second, &mut manager, &buffer, b"b").unwrap();
    manager.commit_in(&mut second, &b).unwrap();
    let mut loser = manager.begin().unwrap();
    a.insert(&mut loser, &mut manager, &buffer, b"loser")
        .unwrap();
    wal.flush_to(Lsn(wal.next_lsn().0 - 1)).unwrap();
    buffer.flush_all().unwrap();
    let first_id = first.xid;
    let a_page = a.first_page().unwrap();
    let b_page = b.first_page().unwrap();
    drop(manager);
    drop(buffer);
    drop(wal);

    let wal = Arc::new(Wal::open(&path.0).unwrap());
    let buffer = Arc::new(BufferPool::new(pager, 32, 2));
    let mut manager = TransactionManager::new(wal, buffer.clone()).unwrap();
    assert!(matches!(manager.begin(), Err(StorageError::Conflict(_))));
    assert!(matches!(
        manager.begin_read_only(),
        Err(StorageError::Conflict(_))
    ));
    assert!(matches!(manager.snapshot(), Err(StorageError::Conflict(_))));
    assert!(matches!(
        manager.checkpoint(),
        Err(StorageError::Conflict(_))
    ));
    let mut a = HeapFile::new();
    let mut b = HeapFile::new();
    a.attach_recovered_page(a_page);
    b.attach_recovered_page(b_page);
    assert!(matches!(
        manager.recover_heaps(&[&a]),
        Err(StorageError::Invalid(_))
    ));
    assert!(matches!(manager.begin(), Err(StorageError::Conflict(_))));
    let report = manager.recover_heaps(&[&a, &b]).unwrap();
    assert_eq!(report.committed, 2);
    assert_eq!(report.losers_rolled_back, 1);
    assert_eq!(
        a.scan(&buffer)
            .unwrap()
            .into_iter()
            .map(|(_, v)| v)
            .collect::<Vec<_>>(),
        vec![b"a".to_vec()]
    );
    assert_eq!(
        b.scan(&buffer)
            .unwrap()
            .into_iter()
            .map(|(_, v)| v)
            .collect::<Vec<_>>(),
        vec![b"b".to_vec()]
    );
    assert!(matches!(
        manager.recover_heaps(&[&a, &b]),
        Err(StorageError::Invalid(_))
    ));
    let next = manager.begin().unwrap();
    assert!(next.xid > first_id);
}

#[test]
fn rejects_multiple_managers_on_one_handle_and_pending_wal_buffer() {
    let path = WalFile::new();
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 16, 1));
    let wal = Arc::new(Wal::open(&path.0).unwrap());
    let manager = TransactionManager::new(wal.clone(), buffer).unwrap();
    let buffer2 = Arc::new(BufferPool::new(pager, 16, 1));
    assert!(matches!(
        TransactionManager::new(wal.clone(), buffer2.clone()),
        Err(StorageError::Conflict(_))
    ));
    let _unfinished = manager.begin().unwrap();
    drop(manager);
    assert!(matches!(
        TransactionManager::new(wal.clone(), buffer2.clone()),
        Err(StorageError::Conflict(_))
    ));
    // Failed claims do not prevent a subsequent legitimate manager.
    wal.sync().unwrap();
    let mut manager = TransactionManager::new(wal, buffer2).unwrap();
    assert!(matches!(manager.begin(), Err(StorageError::Conflict(_))));
    manager.recover_heaps(&[]).unwrap();
    assert!(manager.begin().is_ok());
}

#[test]
fn rejects_unmatched_row_records_without_opening_the_manager() {
    let path = WalFile::new();
    let pager = Arc::new(MemoryPager::new());
    pager
        .append_page(&Page::with_type(PageType::Heap).to_disk())
        .unwrap();
    let buffer = Arc::new(BufferPool::new(pager, 16, 1));
    let wal = Arc::new(Wal::open(&path.0).unwrap());
    wal.append_durable(LogRecord::new(1, LogKind::Begin, None, vec![]))
        .unwrap();
    wal.append_durable(LogRecord::new(
        1,
        LogKind::Insert,
        Some(0),
        0u16.to_le_bytes().to_vec(),
    ))
    .unwrap();
    let mut manager = TransactionManager::new(wal, buffer).unwrap();
    let mut heap = HeapFile::new();
    heap.attach_recovered_page(PageId(0));
    assert!(matches!(
        manager.recover_heaps(&[&heap]),
        Err(StorageError::Invalid(_))
    ));
    assert!(matches!(manager.begin(), Err(StorageError::Conflict(_))));
}
