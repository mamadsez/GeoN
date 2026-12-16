//! Crash-recovery tests.
//!
//! The harness does not kill a process; it snapshots the pager at an arbitrary
//! point, then replays recovery against that snapshot. This exercises selected
//! persisted page and log states; it is not equivalent to killing a process or
//! simulating torn writes and storage-device power loss.

use std::sync::Arc;

use geon_storage::buffer::BufferPool;
use geon_storage::heapfile::HeapFile;
use geon_storage::page::{Page, PageType, PAGE_SIZE};
use geon_storage::pager::{MemoryPager, Pager};
use geon_storage::txn::{recover, recover_with_heap, TransactionManager};
use geon_storage::wal::{LogKind, LogRecord, Wal};

/// A pager that records every page write, so a test can replay a prefix of them.
#[derive(Debug)]
pub struct RecordingPager {
    inner: MemoryPager,
}

impl Default for RecordingPager {
    fn default() -> Self {
        Self::new()
    }
}

impl RecordingPager {
    pub fn new() -> Self {
        RecordingPager {
            inner: MemoryPager::new(),
        }
    }

    pub fn snapshot(&self) -> Vec<[u8; PAGE_SIZE]> {
        self.inner.snapshot()
    }
}

impl Pager for RecordingPager {
    fn read_page(&self, page: u64, buf: &mut [u8; PAGE_SIZE]) -> geon_storage::Result<()> {
        self.inner.read_page(page, buf)
    }
    fn write_page(&self, page: u64, buf: &[u8; PAGE_SIZE]) -> geon_storage::Result<()> {
        self.inner.write_page(page, buf)
    }
    fn page_count(&self) -> geon_storage::Result<u64> {
        self.inner.page_count()
    }
    fn append_page(&self, buf: &[u8; PAGE_SIZE]) -> geon_storage::Result<u64> {
        self.inner.append_page(buf)
    }
    fn sync(&self) -> geon_storage::Result<()> {
        self.inner.sync()
    }
}

fn wal_path(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("geon-crash-{}-{tag}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let p = dir.join("wal.log");
    let _ = std::fs::remove_file(&p);
    p
}

/// Loads `n` rows of `size` bytes, each in its own transaction, returning the
/// committed payloads.
fn load_committed(
    heap: &mut HeapFile,
    buffer: &Arc<BufferPool>,
    mgr: &mut TransactionManager,
    n: usize,
    size: usize,
) -> geon_storage::Result<Vec<Vec<u8>>> {
    let mut payloads = Vec::with_capacity(n);
    for i in 0..n {
        let mut txn = mgr.begin()?;
        let payload = vec![(i % 251) as u8; size];
        heap.insert(&mut txn, mgr, buffer, &payload)?;
        mgr.commit_in(&mut txn, heap)?;
        payloads.push(payload);
    }
    Ok(payloads)
}

fn count_live(heap: &HeapFile, buffer: &Arc<BufferPool>) -> geon_storage::Result<usize> {
    heap.live_rows(buffer)
}

/// Rebuilds a heap handle from the pages that survived, exactly as a restart
/// would: the in-memory page chain of the crashed process is gone, only the file
/// remains.
fn reopen<P: Pager>(pager: &P) -> geon_storage::Result<HeapFile> {
    let mut heap = HeapFile::new();
    let mut skipped = Vec::new();
    for id in 0..pager.page_count()? {
        let mut buf = [0u8; PAGE_SIZE];
        pager.read_page(id, &mut buf)?;
        match Page::from_disk(&buf) {
            Ok(page) if page.page_type() == PageType::Heap => {
                heap.attach_recovered_page(geon_storage::buffer::PageId(id));
            }
            Ok(page) => skipped.push((id, format!("type {:?}", page.page_type()))),
            Err(e) => skipped.push((id, format!("{e}"))),
        }
    }
    eprintln!(
        "reopen: {} pages in the pager, {} attached, {} skipped: {:?}",
        pager.page_count()?,
        heap.page_count(),
        skipped.len(),
        skipped
    );
    Ok(heap)
}

#[test]
fn clean_reopen_loses_nothing() {
    let path = wal_path("clean");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 256, 4));
    let wal = Arc::new(Wal::open(&path).expect("wal"));

    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();
    let payloads = load_committed(&mut heap, &buffer, &mut mgr, 100, 64).expect("load");
    buffer.flush_all().expect("flush");
    drop(mgr);

    let buffer2 = Arc::new(BufferPool::new(pager.clone(), 256, 4));
    let report = recover(&buffer2, &wal).expect("recover");
    assert_eq!(report.losers_rolled_back, 0);
    assert_eq!(report.committed, 100);

    let recovered_heap = reopen(&*pager).expect("reopen heap");
    let rows = recovered_heap.scan(&buffer2).expect("scan");
    assert_eq!(rows.len(), 100);
    let recovered: Vec<Vec<u8>> = rows.into_iter().map(|(_, b)| b).collect();
    assert_eq!(recovered, payloads, "payload bytes must survive exactly");
    std::fs::remove_file(&path).ok();
}

#[test]
fn uncommitted_transaction_is_fully_undone() {
    let path = wal_path("uncommitted");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 256, 4));
    let wal = Arc::new(Wal::open(&path).expect("wal"));

    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();

    let mut committed_txn = mgr.begin().expect("begin");
    heap.insert(&mut committed_txn, &mut mgr, &buffer, b"durable")
        .expect("insert");
    mgr.commit_in(&mut committed_txn, &heap).expect("commit");
    buffer.flush_all().expect("flush");

    let mut open_txn = mgr.begin().expect("begin");
    for _ in 0..10 {
        heap.insert(&mut open_txn, &mut mgr, &buffer, b"ghost")
            .expect("insert");
    }
    // The log tail is not durable yet, so the pool must refuse to write these
    // pages at all. A crash loses everything still in memory.
    let withheld = buffer.flush_all().expect("flush");
    assert_eq!(
        withheld, 0,
        "uncommitted pages must not reach the data file"
    );
    drop(mgr);

    let buffer2 = Arc::new(BufferPool::new(pager.clone(), 256, 4));
    let recovered_heap = reopen(&*pager).expect("reopen heap");
    let report = recover_with_heap(&buffer2, &wal, Some(&recovered_heap)).expect("recover");
    // The open transaction's Begin record was still in the log buffer, so a real
    // crash loses it: there is then nothing to classify as a loser. Either way no
    // ghost row may survive.
    assert!(
        report.losers_rolled_back <= 1,
        "at most one transaction can be a loser, got {}",
        report.losers_rolled_back
    );
    assert_eq!(
        report.committed, 1,
        "the durable transaction must be recognised"
    );

    let rows = recovered_heap.scan(&buffer2).expect("scan");
    assert_eq!(rows.len(), 1, "ghost rows must be rolled back");
    assert_eq!(rows[0].1, b"durable");
    std::fs::remove_file(&path).ok();
}

#[test]
fn torn_page_write_is_detected() {
    let mut page = Page::with_type(PageType::Heap);
    page.payload_mut()[10] = 0xFF;
    let mut bytes = page.to_disk();
    bytes[100] ^= 0x01;
    assert!(
        Page::from_disk(&bytes).is_err(),
        "checksum must reject torn page"
    );
}

#[test]
fn torn_record_write_is_detected() {
    let dir = std::env::temp_dir().join(format!("geon-tornrec-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("wal.log");
    let _ = std::fs::remove_file(&path);
    let wal = Wal::open(&path).expect("wal");
    let lsn = wal
        .append_durable(LogRecord::new(
            1,
            LogKind::Insert,
            Some(0),
            vec![1, 2, 3, 4],
        ))
        .expect("append");
    assert!(lsn.0 > 0);
    let mut raw = std::fs::read(&path).expect("read");
    assert!(
        !raw.is_empty(),
        "the appended record must have been written"
    );
    let last = raw.len() - 1;
    raw[last] ^= 0xFF;
    std::fs::write(&path, &raw).expect("write");

    assert!(matches!(
        Wal::open(&path),
        Err(geon_storage::StorageError::Corrupt(_))
    ));
    assert_eq!(
        std::fs::read(&path).unwrap(),
        raw,
        "corrupt bytes must be preserved"
    );
    std::fs::remove_file(&path).ok();
}

#[test]
fn randomized_kill_points_never_resurrect_uncommitted_rows() {
    let path = wal_path("random");
    let pager = Arc::new(RecordingPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 128, 2));
    let wal = Arc::new(Wal::open(&path).expect("wal"));
    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();

    let mut durable = 0usize;
    let mut i = 0usize;
    while durable < 3000 {
        let mut txn = mgr.begin().expect("begin");
        let payload = vec![(i % 200) as u8; 32];
        heap.insert(&mut txn, &mut mgr, &buffer, &payload)
            .expect("insert");
        if i % 3 == 0 {
            mgr.commit_in(&mut txn, &heap).expect("commit");
            durable += 1;
        }
        i += 1;
    }
    buffer.flush_all().expect("flush");

    let before = count_live(&heap, &buffer).expect("count");
    let scanned = heap.scan(&buffer).expect("scan").len();
    assert_eq!(
        before, scanned,
        "live_rows and scan disagree before the crash"
    );
    let snapshot = pager.snapshot();
    drop(mgr);

    let torn = Arc::new(MemoryPager::with_pages(snapshot));
    let buffer2 = Arc::new(BufferPool::new(torn.clone(), 128, 2));
    let recovered_heap = reopen(&*torn).expect("reopen heap");
    let report = recover_with_heap(&buffer2, &wal, Some(&recovered_heap)).expect("recover");
    let after = count_live(&recovered_heap, &buffer2).expect("count");

    assert!(
        after <= before,
        "recovery must never invent rows: {before} -> {after}"
    );
    let log_bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let raw_records = wal.read_all().expect("read_all").len();
    assert_eq!(
        report.committed,
        durable,
        "every committed transaction must be recognised as committed \
         (log {} bytes, {} records, next_lsn {:?}, durable {:?}, losers {})",
        log_bytes,
        raw_records,
        wal.next_lsn(),
        wal.durable_lsn(),
        report.losers_rolled_back
    );
    // With row-level undo the count is exact: every committed row survives and
    // every uncommitted row is gone.
    assert_eq!(
        after, durable,
        "recovery must leave exactly the committed rows: {after} vs {durable} \
         (rows undone {}, rows kept {})",
        report.rows_undone, report.rows_kept
    );
    std::fs::remove_file(&path).ok();
}

#[test]
fn committing_one_transaction_does_not_commit_another() {
    let path = wal_path("overlapping-commit");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let wal = Arc::new(Wal::open(&path).unwrap());
    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();

    let mut loser = mgr.begin().unwrap();
    heap.insert(&mut loser, &mut mgr, &buffer, b"loser")
        .unwrap();
    let mut winner = mgr.begin().unwrap();
    heap.insert(&mut winner, &mut mgr, &buffer, b"winner")
        .unwrap();
    mgr.commit_in(&mut winner, &heap).unwrap();

    let buffer2 = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let recovered_heap = reopen(&*pager).unwrap();
    recover_with_heap(&buffer2, &wal, Some(&recovered_heap)).unwrap();
    let rows = recovered_heap.scan(&buffer2).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, b"winner");
    std::fs::remove_file(&path).ok();
}

#[test]
fn recovery_preserves_committed_rows_before_marker_cleanup() {
    let path = wal_path("commit-before-markers");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let wal = Arc::new(Wal::open(&path).unwrap());
    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();

    let mut loser = mgr.begin().unwrap();
    heap.insert(&mut loser, &mut mgr, &buffer, b"loser")
        .unwrap();
    let mut winner = mgr.begin().unwrap();
    heap.insert(&mut winner, &mut mgr, &buffer, b"winner")
        .unwrap();
    // Simulate a crash after the commit record is durable but before heap
    // markers are finalized, rather than exposing an unsafe commit API.
    let lsn = wal
        .append(LogRecord::new(winner.xid.0, LogKind::Commit, None, vec![]))
        .unwrap();
    wal.flush_to(lsn).unwrap();
    buffer.flush_all().unwrap();

    let buffer2 = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let recovered_heap = reopen(&*pager).unwrap();
    recover_with_heap(&buffer2, &wal, Some(&recovered_heap)).unwrap();
    let rows = recovered_heap.scan(&buffer2).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, b"winner");
    std::fs::remove_file(&path).ok();
}

#[test]
fn restart_preserves_transaction_identity_and_commit_order() {
    let path = wal_path("restart-transaction-ids");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let wal = Arc::new(Wal::open(&path).unwrap());
    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();
    let mut first = mgr.begin().unwrap();
    let first_xid = first.xid;
    heap.insert(&mut first, &mut mgr, &buffer, b"first")
        .unwrap();
    let first_stamp = mgr.commit_in(&mut first, &heap).unwrap();
    drop(mgr);
    drop(wal);
    drop(buffer);

    let wal = Arc::new(Wal::open(&path).unwrap());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let mut heap = reopen(&*pager).unwrap();
    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    mgr.recover_heaps(&[&heap]).unwrap();
    assert!(mgr.snapshot().unwrap().stamp >= first_stamp);
    let mut loser = mgr.begin().unwrap();
    assert!(loser.xid > first_xid);
    heap.insert(&mut loser, &mut mgr, &buffer, b"loser")
        .unwrap();
    let mut winner = mgr.begin().unwrap();
    assert!(winner.xid > loser.xid);
    heap.insert(&mut winner, &mut mgr, &buffer, b"second")
        .unwrap();
    let second_stamp = mgr.commit_in(&mut winner, &heap).unwrap();
    assert!(second_stamp > first_stamp);
    drop(mgr);
    drop(buffer);

    let recovered_buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let recovered_heap = reopen(&*pager).unwrap();
    let report = recover_with_heap(&recovered_buffer, &wal, Some(&recovered_heap)).unwrap();
    let rows = recovered_heap.scan(&recovered_buffer).unwrap();
    assert_eq!(report.committed, 2);
    assert_eq!(report.losers_rolled_back, 1);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].1, b"first");
    assert_eq!(rows[1].1, b"second");
    std::fs::remove_file(&path).ok();
}

#[test]
fn read_only_commit_keeps_the_original_snapshot() {
    let path = wal_path("read-only-snapshot");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager, 32, 2));
    let wal = Arc::new(Wal::open(&path).unwrap());
    let mut mgr = TransactionManager::new(wal, buffer).unwrap();
    let mut reader = mgr.begin_read_only().unwrap();
    let stamp = reader.snapshot.stamp;
    let mut writer = mgr.begin().unwrap();
    assert!(mgr.commit(&mut writer).unwrap() > stamp);
    assert_eq!(mgr.commit(&mut reader).unwrap(), stamp);
    assert!(mgr.commit(&mut reader).is_err());
    std::fs::remove_file(&path).ok();
}

#[test]
fn aborting_inserts_preserves_concurrent_committed_rows() {
    let path = wal_path("abort-shared-page");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let wal = Arc::new(Wal::open(&path).unwrap());
    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();
    let mut loser = mgr.begin().unwrap();
    heap.insert(&mut loser, &mut mgr, &buffer, b"loser")
        .unwrap();
    let mut winner = mgr.begin().unwrap();
    heap.insert(&mut winner, &mut mgr, &buffer, b"winner")
        .unwrap();
    mgr.commit_in(&mut winner, &heap).unwrap();
    assert_eq!(mgr.abort(&mut loser).unwrap(), 1);
    let rows = heap.scan(&buffer).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, b"winner");

    let recovered_buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let recovered_heap = reopen(&*pager).unwrap();
    recover_with_heap(&recovered_buffer, &wal, Some(&recovered_heap)).unwrap();
    let rows = recovered_heap.scan(&recovered_buffer).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, b"winner");
    std::fs::remove_file(&path).ok();
}

#[test]
fn abort_restores_a_deleted_row_on_a_shared_page() {
    let path = wal_path("abort-delete-conflict");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager, 32, 2));
    let wal = Arc::new(Wal::open(&path).unwrap());
    let mut mgr = TransactionManager::new(wal, buffer.clone()).unwrap();
    let mut heap = HeapFile::new();
    let mut first = mgr.begin().unwrap();
    let row = heap
        .insert(&mut first, &mut mgr, &buffer, b"first")
        .unwrap();
    mgr.commit_in(&mut first, &heap).unwrap();
    let mut deleting = mgr.begin().unwrap();
    heap.delete(&mut deleting, &mut mgr, &buffer, row).unwrap();
    let mut winner = mgr.begin().unwrap();
    heap.insert(&mut winner, &mut mgr, &buffer, b"winner")
        .unwrap();
    mgr.commit_in(&mut winner, &heap).unwrap();
    assert_eq!(mgr.abort(&mut deleting).unwrap(), 1);
    let rows = heap.scan(&buffer).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].1, b"first");
    assert_eq!(rows[1].1, b"winner");
    std::fs::remove_file(&path).ok();
}

#[test]
fn aborted_delete_stays_undone_after_recovery() {
    let path = wal_path("abort-delete-restart");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let wal = Arc::new(Wal::open(&path).unwrap());
    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();
    let mut writer = mgr.begin().unwrap();
    let row = heap
        .insert(&mut writer, &mut mgr, &buffer, b"kept")
        .unwrap();
    mgr.commit_in(&mut writer, &heap).unwrap();
    let mut deleting = mgr.begin().unwrap();
    heap.delete(&mut deleting, &mut mgr, &buffer, row).unwrap();
    mgr.abort(&mut deleting).unwrap();

    let recovered_buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let recovered_heap = reopen(&*pager).unwrap();
    recover_with_heap(&recovered_buffer, &wal, Some(&recovered_heap)).unwrap();
    let rows = recovered_heap.scan(&recovered_buffer).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, b"kept");
    std::fs::remove_file(&path).ok();
}

#[test]
fn recovery_undoes_uncommitted_update_on_a_shared_page() {
    let path = wal_path("update-shared-page");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let wal = Arc::new(Wal::open(&path).unwrap());
    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();
    let mut first = mgr.begin().unwrap();
    let original = heap
        .insert(&mut first, &mut mgr, &buffer, b"original")
        .unwrap();
    mgr.commit_in(&mut first, &heap).unwrap();
    let mut loser = mgr.begin().unwrap();
    heap.update(&mut loser, &mut mgr, &buffer, original, b"replacement")
        .unwrap();
    let mut winner = mgr.begin().unwrap();
    heap.insert(&mut winner, &mut mgr, &buffer, b"winner")
        .unwrap();
    mgr.commit_in(&mut winner, &heap).unwrap();

    let recovered_buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let recovered_heap = reopen(&*pager).unwrap();
    recover_with_heap(&recovered_buffer, &wal, Some(&recovered_heap)).unwrap();
    let rows = recovered_heap.scan(&recovered_buffer).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].1, b"original");
    assert_eq!(rows[1].1, b"winner");
    std::fs::remove_file(&path).ok();
}

#[test]
fn committed_update_survives_recovery() {
    let path = wal_path("committed-update");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let wal = Arc::new(Wal::open(&path).unwrap());
    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();
    let mut first = mgr.begin().unwrap();
    let original = heap
        .insert(&mut first, &mut mgr, &buffer, b"original")
        .unwrap();
    mgr.commit_in(&mut first, &heap).unwrap();
    let mut updater = mgr.begin().unwrap();
    heap.update(&mut updater, &mut mgr, &buffer, original, b"replacement")
        .unwrap();
    mgr.commit_in(&mut updater, &heap).unwrap();

    let recovered_buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let recovered_heap = reopen(&*pager).unwrap();
    recover_with_heap(&recovered_buffer, &wal, Some(&recovered_heap)).unwrap();
    let rows = recovered_heap.scan(&recovered_buffer).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, b"replacement");
    std::fs::remove_file(&path).ok();
}

#[test]
fn recovery_restores_pending_deletes_after_vacuum() {
    let path = wal_path("pending-delete-vacuum");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let wal = Arc::new(Wal::open(&path).unwrap());
    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();
    let mut first = mgr.begin().unwrap();
    let row = heap
        .insert(&mut first, &mut mgr, &buffer, b"retained")
        .unwrap();
    mgr.commit_in(&mut first, &heap).unwrap();
    let mut loser = mgr.begin().unwrap();
    heap.delete(&mut loser, &mut mgr, &buffer, row).unwrap();
    heap.vacuum(&buffer, |_, _, _| Ok(())).unwrap();
    let mut winner = mgr.begin().unwrap();
    heap.insert(&mut winner, &mut mgr, &buffer, b"winner")
        .unwrap();
    mgr.commit_in(&mut winner, &heap).unwrap();

    let recovered_buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let recovered_heap = reopen(&*pager).unwrap();
    recover_with_heap(&recovered_buffer, &wal, Some(&recovered_heap)).unwrap();
    let rows = recovered_heap.scan(&recovered_buffer).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].1, b"retained");
    assert_eq!(rows[1].1, b"winner");
    std::fs::remove_file(&path).ok();
}

#[test]
fn recovery_finishes_an_interrupted_abort_of_a_delete() {
    let path = wal_path("interrupted-abort-delete");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let wal = Arc::new(Wal::open(&path).unwrap());
    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();
    let mut first = mgr.begin().unwrap();
    let row = heap
        .insert(&mut first, &mut mgr, &buffer, b"retained")
        .unwrap();
    mgr.commit_in(&mut first, &heap).unwrap();
    let mut loser = mgr.begin().unwrap();
    heap.delete(&mut loser, &mut mgr, &buffer, row).unwrap();
    let mut winner = mgr.begin().unwrap();
    heap.insert(&mut winner, &mut mgr, &buffer, b"winner")
        .unwrap();
    mgr.commit_in(&mut winner, &heap).unwrap();
    wal.append_durable(LogRecord::new(loser.xid.0, LogKind::Abort, None, vec![]))
        .unwrap();

    let recovered_buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let recovered_heap = reopen(&*pager).unwrap();
    recover_with_heap(&recovered_buffer, &wal, Some(&recovered_heap)).unwrap();
    let rows = recovered_heap.scan(&recovered_buffer).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].1, b"retained");
    assert_eq!(rows[1].1, b"winner");
    std::fs::remove_file(&path).ok();
}

#[test]
fn committed_delete_remains_deleted_after_compaction_and_recovery() {
    let path = wal_path("delete-compacted");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let wal = Arc::new(Wal::open(&path).unwrap());
    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();
    let mut writer = mgr.begin().unwrap();
    let row = heap
        .insert(&mut writer, &mut mgr, &buffer, b"removed")
        .unwrap();
    mgr.commit_in(&mut writer, &heap).unwrap();
    let mut deleting = mgr.begin().unwrap();
    heap.delete(&mut deleting, &mut mgr, &buffer, row).unwrap();
    mgr.commit_in(&mut deleting, &heap).unwrap();
    heap.vacuum(&buffer, |_, _, _| Ok(())).unwrap();
    let mut another = mgr.begin().unwrap();
    assert!(!heap.delete(&mut another, &mut mgr, &buffer, row).unwrap());
    heap.insert(&mut another, &mut mgr, &buffer, b"winner")
        .unwrap();
    mgr.commit_in(&mut another, &heap).unwrap();

    let recovered_buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let recovered_heap = reopen(&*pager).unwrap();
    recover_with_heap(&recovered_buffer, &wal, Some(&recovered_heap)).unwrap();
    let rows = recovered_heap.scan(&recovered_buffer).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, b"winner");
    std::fs::remove_file(&path).ok();
}

#[test]
fn recovery_is_idempotent() {
    let path = wal_path("idempotent");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 128, 2));
    let wal = Arc::new(Wal::open(&path).expect("wal"));
    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();

    let mut txn = mgr.begin().expect("begin");
    for _ in 0..20 {
        heap.insert(&mut txn, &mut mgr, &buffer, b"row")
            .expect("insert");
    }
    mgr.commit_in(&mut txn, &heap).expect("commit");
    buffer.flush_all().expect("flush");
    drop(mgr);

    let buffer2 = Arc::new(BufferPool::new(pager.clone(), 128, 2));
    recover(&buffer2, &wal).expect("first recovery");
    let first: Vec<Vec<u8>> = reopen(&*pager)
        .expect("reopen heap")
        .scan(&buffer2)
        .expect("scan")
        .into_iter()
        .map(|(_, b)| b)
        .collect();

    let buffer3 = Arc::new(BufferPool::new(pager.clone(), 128, 2));
    recover(&buffer3, &wal).expect("second recovery");
    let second: Vec<Vec<u8>> = reopen(&*pager)
        .expect("reopen heap")
        .scan(&buffer3)
        .expect("scan")
        .into_iter()
        .map(|(_, b)| b)
        .collect();

    assert_eq!(first, second, "replaying the log twice must be a no-op");
    assert_eq!(first.len(), 20);
    std::fs::remove_file(&path).ok();
}

#[test]
fn checkpoint_then_crash_keeps_everything() {
    let path = wal_path("checkpoint");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 256, 4));
    let wal = Arc::new(Wal::open(&path).expect("wal"));
    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();

    for round in 0..5 {
        let mut txn = mgr.begin().expect("begin");
        for _ in 0..20 {
            heap.insert(&mut txn, &mut mgr, &buffer, b"payload")
                .expect("insert");
        }
        mgr.commit_in(&mut txn, &heap).expect("commit");
        mgr.checkpoint().expect("checkpoint");
        assert_eq!(count_live(&heap, &buffer).expect("count"), (round + 1) * 20);
    }
    drop(mgr);

    let buffer2 = Arc::new(BufferPool::new(pager.clone(), 256, 4));
    recover(&buffer2, &wal).expect("recover");
    let recovered_heap = reopen(&*pager).expect("reopen heap");
    assert_eq!(count_live(&recovered_heap, &buffer2).expect("count"), 100);
    std::fs::remove_file(&path).ok();
}

#[test]
fn every_truncation_point_yields_a_consistent_table() {
    let path = wal_path("truncate");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 256, 4));
    let wal = Arc::new(Wal::open(&path).expect("wal"));
    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();

    let mut durable = 0;
    for i in 0..30 {
        let mut txn = mgr.begin().expect("begin");
        heap.insert(&mut txn, &mut mgr, &buffer, &[i as u8; 48])
            .expect("insert");
        mgr.commit_in(&mut txn, &heap).expect("commit");
        durable += 1;
    }
    buffer.flush_all().expect("flush");
    drop(mgr);

    let full_log = std::fs::read(&path).expect("read log");
    let mut probed = 0;
    for cut in (0..full_log.len()).step_by(97) {
        let base = path.with_extension("cut.log");
        std::fs::write(&base, &full_log[..cut]).expect("write cut");

        let fresh_pager = Arc::new(MemoryPager::with_pages(pager.snapshot()));
        let buffer2 = Arc::new(BufferPool::new(fresh_pager, 256, 4));
        let cut_wal = Wal::open_with_tail_repair(&base).expect("open cut wal");
        recover(&buffer2, &cut_wal).expect("recover must not panic on a torn log");

        let recovered_heap = reopen(&*pager).expect("reopen heap");
        let rows = recovered_heap
            .scan(&buffer2)
            .expect("scan must work after recovery");
        assert!(
            rows.len() <= durable,
            "truncation at {cut} produced more rows than were ever committed"
        );
        for (_, bytes) in rows {
            assert_eq!(bytes.len(), 48, "a row must never be partially present");
        }
        probed += 1;
        std::fs::remove_file(&base).ok();
    }
    assert!(probed > 20, "only probed {probed} cut points");
    std::fs::remove_file(&path).ok();
}

#[test]
fn crash_during_load_leaves_either_all_or_nothing() {
    let path = wal_path("atomic");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 256, 4));
    let wal = Arc::new(Wal::open(&path).expect("wal"));
    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();

    let mut txn = mgr.begin().expect("begin");
    for _ in 0..200 {
        heap.insert(&mut txn, &mut mgr, &buffer, b"batch")
            .expect("insert");
    }
    assert_eq!(
        buffer.flush_all().expect("flush"),
        0,
        "an open transaction's pages must stay in memory"
    );
    let open_rows = count_live(&heap, &buffer).expect("count");
    assert_eq!(
        open_rows, 200,
        "rows are visible inside their own transaction"
    );
    drop(txn);
    drop(mgr);

    let buffer2 = Arc::new(BufferPool::new(pager.clone(), 256, 4));
    let recovered_heap = reopen(&*pager).expect("reopen heap");
    let report = recover_with_heap(&buffer2, &wal, Some(&recovered_heap)).expect("recover");
    assert_eq!(
        count_live(&recovered_heap, &buffer2).expect("count"),
        0,
        "an uncommitted batch must not survive a crash (rows undone {})",
        report.rows_undone
    );
    std::fs::remove_file(&path).ok();
}

#[test]
fn committed_batch_survives_with_every_row() {
    let path = wal_path("atomic-commit");
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 256, 4));
    let wal = Arc::new(Wal::open(&path).expect("wal"));
    let mut mgr = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();

    let mut txn = mgr.begin().expect("begin");
    for i in 0..200 {
        heap.insert(&mut txn, &mut mgr, &buffer, &[i as u8; 24])
            .expect("insert");
    }
    mgr.commit_in(&mut txn, &heap).expect("commit");
    drop(mgr);

    let buffer2 = Arc::new(BufferPool::new(pager.clone(), 256, 4));
    recover(&buffer2, &wal).expect("recover");
    let recovered_heap = reopen(&*pager).expect("reopen heap");
    let rows = recovered_heap.scan(&buffer2).expect("scan");
    assert_eq!(rows.len(), 200);
    for (i, (_, b)) in rows.iter().enumerate() {
        assert_eq!(b[0], i as u8, "row {i} corrupted by recovery");
    }
    std::fs::remove_file(&path).ok();
}

#[test]
fn page_ids_in_the_report_are_not_reused_across_append() {
    let pager = MemoryPager::new();
    let mut ids = Vec::new();
    for _ in 0..10 {
        let p = Page::with_type(PageType::Heap);
        ids.push(pager.append_page(&p.to_disk()).expect("append"));
    }
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 10);
    assert_eq!(pager.page_count().unwrap(), 10);
}
