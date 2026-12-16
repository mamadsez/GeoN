//! Transactions: begin, commit, rollback and checkpoint over the WAL.
//!
//! Commit protocol: page changes reach the WAL as `PageImage` records *before*
//! the buffer pool is allowed to write them out, then a `Commit` record is
//! appended and fsynced. That ordering is the write-ahead rule, and it is why a
//! crash mid-transaction leaves undo information rather than corruption.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use crate::buffer::{BufferPool, PageId};
use crate::error::{Result, StorageError};
use crate::heap::SlotId;
use crate::heapfile::{HeapFile, RowId};
use crate::mvcc::{CommitStamp, Snapshot, TransactionTable, TxnStatus, Xid};
use crate::page::Page;
use crate::wal::{LogKind, LogRecord, Lsn, Wal};

static NEXT_MANAGER_ID: AtomicU64 = AtomicU64::new(1);

/// What a transaction did, so it can be undone or redone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageChange {
    pub page: PageId,
    pub before: Vec<u8>,
    pub after: Vec<u8>,
}

/// A running transaction.
pub struct Transaction {
    pub xid: Xid,
    pub snapshot: Snapshot,
    pub idempotency_key: Option<String>,
    pub read_only: bool,
    changes: Vec<PageChange>,
    inserted_rows: Vec<RowId>,
    deleted_rows: Vec<RowId>,
    locked_rows: Vec<RowId>,
    manager_id: u64,
    version_seq: u64,
    start_lsn: Lsn,
    state: TxnState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnState {
    Active,
    /// A commit or abort was logged but its final outcome requires recovery.
    InDoubt,
    Committed(CommitStamp),
    Aborted,
}

impl Transaction {
    pub fn state(&self) -> TxnState {
        self.state
    }

    pub fn changes(&self) -> &[PageChange] {
        &self.changes
    }

    /// First WAL record this transaction wrote; `Lsn::INVALID` for read-only work.
    pub fn start_lsn(&self) -> Lsn {
        self.start_lsn
    }

    pub fn is_active(&self) -> bool {
        self.state == TxnState::Active
    }

    pub(crate) fn next_version_seq(&mut self) -> Result<u64> {
        self.ensure_writable()?;
        self.version_seq = self
            .version_seq
            .checked_add(1)
            .ok_or_else(|| StorageError::Invalid("version sequence exhausted".into()))?;
        Ok(self.version_seq)
    }

    pub(crate) fn ensure_writable(&self) -> Result<()> {
        if self.state != TxnState::Active {
            return Err(StorageError::Invalid(format!("{} is not active", self.xid)));
        }
        if self.read_only {
            return Err(StorageError::Invalid(
                "read-only transaction cannot write".into(),
            ));
        }
        Ok(())
    }
}

/// Owns the WAL, the transaction table and the buffer pool lifetime rules.
pub struct TransactionManager {
    id: u64,
    closed: AtomicBool,
    recovery_required: bool,
    wal: Arc<Wal>,
    table: TransactionTable,
    buffer: Arc<BufferPool>,
    row_owners: BTreeMap<RowId, Xid>,
    last_writer: BTreeMap<RowId, CommitStamp>,
}

impl TransactionManager {
    /// Opens a manager. A nonempty WAL requires `recover_heaps` before use.
    /// Only one manager may own this `Wal` handle at a time. Independently
    /// opened WAL handles and processes are not coordinated.
    pub fn new(wal: Arc<Wal>, buffer: Arc<BufferPool>) -> Result<Self> {
        wal.claim_manager()?;
        let result = (|| -> Result<Self> {
            let records = wal.read_all()?;
            let table = TransactionTable::from_log(&records)?;
            let mut last_writer: BTreeMap<RowId, CommitStamp> = BTreeMap::new();
            for record in &records {
                if !matches!(record.kind, LogKind::Insert | LogKind::Delete) {
                    continue;
                }
                if let (Some(row), Some(TxnStatus::Committed(stamp))) =
                    (row_from_record(record), table.status(Xid(record.xid)))
                {
                    last_writer
                        .entry(row)
                        .and_modify(|current| *current = (*current).max(stamp))
                        .or_insert(stamp);
                }
            }
            buffer.set_durability_mark(wal.clone());
            Ok(Self {
                id: NEXT_MANAGER_ID.fetch_add(1, Ordering::Relaxed),
                closed: AtomicBool::new(false),
                recovery_required: !records.is_empty(),
                wal: wal.clone(),
                table,
                buffer,
                row_owners: BTreeMap::new(),
                last_writer,
            })
        })();
        if result.is_err() {
            wal.release_manager();
        }
        result
    }

    /// Completes recovery before exposing snapshots or allowing new writes.
    ///
    /// Pass every heap owning a page referenced anywhere in the retained WAL.
    /// Only matching logical heap records and page images are supported; other
    /// layouts are rejected without opening the manager. A recovery I/O error
    /// closes the manager: discard it and the buffer pool before retrying.
    pub fn recover_heaps(&mut self, heaps: &[&HeapFile]) -> Result<RecoveryReport> {
        if self.closed.load(Ordering::Acquire) {
            return Err(StorageError::Closed);
        }
        if !self.recovery_required {
            return Err(StorageError::Invalid("recovery is not pending".into()));
        }
        let records = self.wal.read_all()?;
        let page_count = self.buffer.pager().page_count()?;
        let mut images = BTreeMap::<(u64, u64), usize>::new();
        let mut rows = BTreeMap::<(u64, u64), usize>::new();
        for record in &records {
            if !matches!(
                record.kind,
                LogKind::Insert | LogKind::Delete | LogKind::PageImage
            ) {
                continue;
            }
            let page = record
                .page
                .filter(|page| *page < page_count)
                .ok_or_else(|| {
                    StorageError::Corrupt("recovery references a missing page".into())
                })?;
            if self.table.status(Xid(record.xid)).is_none() {
                return Err(StorageError::Corrupt(
                    "recovery references an unknown transaction".into(),
                ));
            }
            if heaps
                .iter()
                .filter(|heap| heap.owns_page(PageId(page)))
                .count()
                != 1
            {
                return Err(StorageError::Invalid(
                    "recovery requires exactly one owning heap per logged page".into(),
                ));
            }
            let key = (record.xid, page);
            if record.kind == LogKind::PageImage {
                if record.payload.len() != crate::page::PAGE_SIZE * 2 {
                    return Err(StorageError::Corrupt("invalid recovery page image".into()));
                }
                let (before, after) = record.payload.split_at(crate::page::PAGE_SIZE);
                Page::from_disk(before)?;
                let after = Page::from_disk(after)?;
                if after.lsn() != record.lsn.0 {
                    return Err(StorageError::Corrupt("page image LSN mismatch".into()));
                }
                *images.entry(key).or_default() += 1;
            } else {
                if row_from_record(record).is_none() {
                    return Err(StorageError::Corrupt("invalid recovery row record".into()));
                }
                *rows.entry(key).or_default() += 1;
            }
        }
        if images != rows {
            return Err(StorageError::Invalid(
                "recovery requires matched logical row and page image records".into(),
            ));
        }
        let result = (|| -> Result<RecoveryReport> {
            if heaps.is_empty() {
                return recover_with_heap(&self.buffer, &self.wal, None);
            }
            let mut total = RecoveryReport::default();
            for heap in heaps {
                let report = recover_with_heap(&self.buffer, &self.wal, Some(heap))?;
                total.records_replayed += report.records_replayed;
                total.pages_redone += report.pages_redone;
                total.pages_undone += report.pages_undone;
                total.rows_undone += report.rows_undone;
                total.rows_kept += report.rows_kept;
                total.committed = report.committed;
                total.aborted = report.aborted;
                total.losers_rolled_back = report.losers_rolled_back;
                total.torn_tail_records_discarded = report.torn_tail_records_discarded;
            }
            Ok(total)
        })();
        match result {
            Ok(report) => {
                self.recovery_required = false;
                Ok(report)
            }
            Err(error) => {
                self.set_closed(true);
                Err(error)
            }
        }
    }

    fn ensure_open(&self) -> Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(StorageError::Closed);
        }
        self.wal.check_healthy()?;
        if self.recovery_required {
            return Err(StorageError::Conflict(
                "recovery required before accessing transactions".into(),
            ));
        }
        Ok(())
    }

    fn set_closed(&self, closed: bool) {
        self.closed.store(closed, Ordering::Release);
    }

    pub(crate) fn check_txn(&self, txn: &Transaction) -> Result<()> {
        self.ensure_open()?;
        if txn.manager_id != self.id {
            return Err(StorageError::Invalid(
                "transaction belongs to another manager".into(),
            ));
        }
        if !txn.is_active() {
            return Err(StorageError::Invalid(format!("{} is not active", txn.xid)));
        }
        Ok(())
    }

    pub(crate) fn check_recovery_buffer(&self, buffer: &Arc<BufferPool>) -> Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(StorageError::Closed);
        }
        if !Arc::ptr_eq(&self.buffer, buffer) {
            return Err(StorageError::Invalid(
                "buffer belongs to another manager".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn check_buffer(&self, buffer: &Arc<BufferPool>) -> Result<()> {
        self.ensure_open()?;
        if !Arc::ptr_eq(&self.buffer, buffer) {
            return Err(StorageError::Invalid(
                "buffer belongs to another manager".into(),
            ));
        }
        Ok(())
    }

    pub fn wal(&self) -> &Arc<Wal> {
        &self.wal
    }

    pub fn table(&self) -> &TransactionTable {
        &self.table
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        self.ensure_open()?;
        Ok(self.table.read_snapshot())
    }

    pub fn begin(&self) -> Result<Transaction> {
        self.ensure_open()?;
        let xid = self.table.begin();
        let start_lsn = match self
            .wal
            .append(LogRecord::new(xid.0, LogKind::Begin, None, vec![]))
        {
            Ok(lsn) => lsn,
            Err(error) => {
                self.set_closed(true);
                let _ = self.table.abort(xid);
                return Err(error);
            }
        };
        Ok(Transaction {
            xid,
            snapshot: Snapshot::new(self.snapshot()?.stamp, xid),
            idempotency_key: None,
            read_only: false,
            changes: Vec::new(),
            inserted_rows: Vec::new(),
            deleted_rows: Vec::new(),
            locked_rows: Vec::new(),
            manager_id: self.id,
            version_seq: 0,
            start_lsn,
            state: TxnState::Active,
        })
    }

    /// Begins a transaction that only reads; no WAL record is written.
    pub fn begin_read_only(&self) -> Result<Transaction> {
        self.ensure_open()?;
        Ok(Transaction {
            xid: Xid::BOOTSTRAP,
            snapshot: self.table.read_snapshot(),
            idempotency_key: None,
            read_only: true,
            changes: Vec::new(),
            inserted_rows: Vec::new(),
            deleted_rows: Vec::new(),
            locked_rows: Vec::new(),
            manager_id: self.id,
            version_seq: 0,
            start_lsn: Lsn::INVALID,
            state: TxnState::Active,
        })
    }

    /// Marks a page image as belonging to `txn` and logs it.
    ///
    /// Logging happens here rather than at commit time so that a crash half way
    /// through a transaction leaves a complete undo trail.
    /// Logs a page image and returns the lsn it was assigned.
    ///
    /// Deliberately does not touch the buffer pool. Callers hold the page guard
    /// that the image came from, and a shard lock is not re-entrant, so re-pinning
    /// here would deadlock the pool. The caller stamps `after` with the returned
    /// lsn through the guard it already owns.
    pub fn log_page_image(
        &mut self,
        txn: &mut Transaction,
        page: PageId,
        before: &Page,
        after: &Page,
    ) -> Result<Lsn> {
        self.check_txn(txn)?;
        txn.ensure_writable()?;
        let (lsn, before, after) =
            match self.wal.append_page_image(txn.xid.0, page.0, before, after) {
                Ok(result) => result,
                Err(error) => {
                    txn.state = TxnState::InDoubt;
                    self.set_closed(true);
                    return Err(error);
                }
            };
        txn.changes.push(PageChange {
            page,
            before,
            after,
        });
        Ok(lsn)
    }

    /// Logs `after` and stamps the caller's guard with the resulting lsn.
    ///
    /// Every mutation path goes through this rather than calling
    /// [`TransactionManager::log_page_image`] directly, so the page header and the
    /// log record can never disagree about which lsn changed the page.
    pub fn record_change(
        &mut self,
        txn: &mut Transaction,
        guard: &mut crate::buffer::PageGuard<'_>,
        before: &Page,
        after: &Page,
    ) -> Result<Lsn> {
        match self.log_page_image(txn, guard.id(), before, after) {
            Ok(lsn) => {
                guard.page_mut().set_lsn(lsn.0);
                Ok(lsn)
            }
            Err(error) => {
                *guard.page_mut() = before.clone();
                txn.state = TxnState::InDoubt;
                self.set_closed(true);
                Err(error)
            }
        }
    }

    pub(crate) fn invalidate_after_partial_write(&self, txn: &mut Transaction) {
        txn.state = TxnState::InDoubt;
        self.set_closed(true);
    }

    pub(crate) fn check_row_write(&self, txn: &Transaction, row: RowId) -> Result<()> {
        self.check_txn(txn)?;
        txn.ensure_writable()?;
        if self
            .row_owners
            .get(&row)
            .is_some_and(|owner| *owner != txn.xid)
        {
            return Err(StorageError::Conflict(format!(
                "row {row} has another writer"
            )));
        }
        if self
            .last_writer
            .get(&row)
            .is_some_and(|stamp| *stamp > txn.snapshot.stamp)
        {
            return Err(StorageError::Conflict(format!(
                "row {row} changed after the transaction snapshot"
            )));
        }
        Ok(())
    }

    fn lock_row(&mut self, txn: &mut Transaction, row: RowId) -> Result<()> {
        self.check_row_write(txn, row)?;
        if let std::collections::btree_map::Entry::Vacant(entry) = self.row_owners.entry(row) {
            entry.insert(txn.xid);
            txn.locked_rows.push(row);
        }
        Ok(())
    }

    fn release_rows(&mut self, txn: &Transaction, stamp: Option<CommitStamp>) {
        for row in &txn.locked_rows {
            if self.row_owners.get(row) == Some(&txn.xid) {
                self.row_owners.remove(row);
                if let Some(stamp) = stamp {
                    self.last_writer.insert(*row, stamp);
                }
            }
        }
    }

    pub(crate) fn record_insert(&mut self, txn: &mut Transaction, row: RowId) -> Result<()> {
        // The heap page has already changed when this method is called.
        let result = (|| -> Result<()> {
            self.lock_row(txn, row)?;
            self.wal.append(LogRecord::new(
                txn.xid.0,
                LogKind::Insert,
                Some(row.page.0),
                row.slot.0.to_le_bytes().to_vec(),
            ))?;
            txn.inserted_rows.push(row);
            Ok(())
        })();
        if result.is_err() {
            txn.state = TxnState::InDoubt;
            self.set_closed(true);
        }
        result
    }

    pub(crate) fn record_delete(&mut self, txn: &mut Transaction, row: RowId) -> Result<Lsn> {
        // A lock conflict happens before the page changes and remains retryable.
        self.lock_row(txn, row)?;
        let lsn = match self.wal.append(LogRecord::new(
            txn.xid.0,
            LogKind::Delete,
            Some(row.page.0),
            row.slot.0.to_le_bytes().to_vec(),
        )) {
            Ok(lsn) => lsn,
            Err(error) => {
                txn.state = TxnState::InDoubt;
                self.set_closed(true);
                return Err(error);
            }
        };
        txn.deleted_rows.push(row);
        Ok(lsn)
    }

    /// Commits a transaction and finalizes its row markers.
    ///
    /// An error after the commit is appended leaves `txn` in doubt and closes
    /// this manager. Discard the manager and buffer pool, reopen, then recover;
    /// do not retry or abort the same transaction.
    pub fn commit_in(&mut self, txn: &mut Transaction, heap: &HeapFile) -> Result<CommitStamp> {
        self.commit_impl(txn, Some(heap))
    }

    /// Commits transactions without heap row changes. Use `commit_in` for heap
    /// rows. Errors after appending the commit require reopening and recovery.
    pub fn commit(&mut self, txn: &mut Transaction) -> Result<CommitStamp> {
        self.commit_impl(txn, None)
    }

    fn commit_impl(
        &mut self,
        txn: &mut Transaction,
        heap: Option<&HeapFile>,
    ) -> Result<CommitStamp> {
        self.check_txn(txn)?;
        if txn.read_only {
            txn.state = TxnState::Committed(txn.snapshot.stamp);
            return Ok(txn.snapshot.stamp);
        }
        let has_heap_rows = !txn.inserted_rows.is_empty() || !txn.deleted_rows.is_empty();
        match heap {
            None if has_heap_rows => {
                return Err(StorageError::Invalid("heap rows require commit_in".into()));
            }
            Some(heap)
                if txn
                    .inserted_rows
                    .iter()
                    .chain(&txn.deleted_rows)
                    .any(|row| !heap.owns_page(row.page)) =>
            {
                return Err(StorageError::Invalid(
                    "transaction has rows outside the supplied heap".into(),
                ));
            }
            _ => {}
        }
        let commit_lsn =
            match self
                .wal
                .append(LogRecord::new(txn.xid.0, LogKind::Commit, None, vec![]))
            {
                Ok(lsn) => lsn,
                Err(error) => {
                    self.set_closed(true);
                    return Err(error);
                }
            };
        txn.state = TxnState::InDoubt;
        self.set_closed(true);
        // From this point an error has an uncertain outcome. Keep the manager
        // closed and the transaction in doubt until a new instance recovers.
        self.wal.flush_to(commit_lsn)?;
        self.buffer.flush_all()?;
        let stamp = self.table.commit(txn.xid)?;
        if let Some(heap) = heap {
            heap.mark_rows_committed(&self.buffer, &txn.inserted_rows)?;
            heap.finalize_deletes(&self.buffer, &txn.deleted_rows)?;
            self.buffer.flush_all()?;
        }
        txn.state = TxnState::Committed(stamp);
        self.release_rows(txn, Some(stamp));
        self.set_closed(false);
        Ok(stamp)
    }

    /// Aborts a transaction without overwriting newer changes on shared pages.
    pub fn abort(&mut self, txn: &mut Transaction) -> Result<usize> {
        self.check_txn(txn)?;
        if txn.read_only {
            txn.state = TxnState::Aborted;
            return Ok(0);
        }

        let logical = txn.changes.len() == txn.inserted_rows.len() + txn.deleted_rows.len();
        if !logical {
            let mut last = BTreeMap::new();
            for change in &txn.changes {
                let before = Page::from_bytes(&change.before)?;
                let after = Page::from_bytes(&change.after)?;
                if last
                    .insert(change.page, after.lsn())
                    .is_some_and(|previous| before.lsn() != previous)
                {
                    return Err(StorageError::Conflict(format!(
                        "cannot safely undo interleaved changes on {}",
                        change.page
                    )));
                }
            }
            for (page, lsn) in last {
                if self.buffer.pin(page)?.page().lsn() != lsn {
                    return Err(StorageError::Conflict(format!(
                        "cannot safely undo newer changes on {page}"
                    )));
                }
            }
        }

        let abort_lsn =
            match self
                .wal
                .append(LogRecord::new(txn.xid.0, LogKind::Abort, None, vec![]))
            {
                Ok(lsn) => lsn,
                Err(error) => {
                    self.set_closed(true);
                    return Err(error);
                }
            };
        txn.state = TxnState::InDoubt;
        self.set_closed(true);
        self.wal.flush_to(abort_lsn)?;
        self.table.abort(txn.xid)?;

        let mut undone = 0;
        if logical {
            for row in txn.deleted_rows.iter().rev() {
                let mut guard = self.buffer.pin(row.page)?;
                if guard.page_mut().undo_pending_delete(row.slot)? {
                    undone += 1;
                }
            }
            for row in txn.inserted_rows.iter().rev() {
                let mut guard = self.buffer.pin(row.page)?;
                if guard.page_mut().delete_record(row.slot)? {
                    undone += 1;
                }
            }
        } else {
            for change in txn.changes.iter().rev() {
                let mut guard = self.buffer.pin(change.page)?;
                let mut restored = Page::from_bytes(&change.before)?;
                restored.set_lsn(abort_lsn.0);
                *guard.page_mut() = restored;
                undone += 1;
            }
        }
        self.buffer.flush_all()?;
        self.release_rows(txn, None);
        txn.state = TxnState::Aborted;
        self.set_closed(false);
        Ok(undone)
    }

    /// Flushes the log up to `lsn`, satisfying the write-ahead rule before the
    /// buffer pool is allowed to persist pages.
    pub fn checkpoint(&mut self) -> Result<Lsn> {
        self.ensure_open()?;
        let active: Vec<u64> = self
            .table
            .oldest_in_progress()
            .map(|x| vec![x.0])
            .unwrap_or_default();
        let mut payload = Vec::new();
        payload.extend_from_slice(&(active.len() as u32).to_le_bytes());
        for x in &active {
            payload.extend_from_slice(&x.to_le_bytes());
        }
        let result = (|| -> Result<Lsn> {
            let lsn = self
                .wal
                .append(LogRecord::new(0, LogKind::Checkpoint, None, payload))?;
            self.wal.flush_to(lsn)?;
            self.buffer.flush_all()?;
            Ok(lsn)
        })();
        if result.is_err() {
            self.set_closed(true);
        }
        result
    }
}

impl Drop for TransactionManager {
    fn drop(&mut self) {
        self.wal.release_manager();
    }
}

fn row_from_record(record: &LogRecord) -> Option<RowId> {
    let page = record.page?;
    let slot = u16::from_le_bytes(record.payload.as_slice().try_into().ok()?);
    Some(RowId::new(PageId(page), SlotId(slot)))
}

/// Outcome of replaying the log against the page store.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    pub records_replayed: usize,
    pub pages_redone: usize,
    pub pages_undone: usize,
    /// Row changes undone during recovery.
    pub rows_undone: usize,
    /// Rows left in the table after recovery.
    pub rows_kept: usize,
    pub committed: usize,
    pub aborted: usize,
    pub losers_rolled_back: usize,
    pub torn_tail_records_discarded: usize,
}

/// ARIES-style recovery: analyze, redo, then undo the losers.
///
/// The key rule is the page-lsn test. Every page image carries the lsn of the
/// change that produced it, and that lsn is also stamped into the page. An image
/// may only be applied when it is *newer* than what the page already reflects.
/// Without this test, redo would replay stale images and undo would restore a
/// page to a version predating commits that landed afterwards — which is exactly
/// how a physical undo of one transaction can erase another's committed rows.
pub fn recover(buffer: &Arc<BufferPool>, wal: &Wal) -> Result<RecoveryReport> {
    recover_with_heap(buffer, wal, None)
}

/// Recovery that can also undo at row granularity.
///
/// Whole-page undo cannot remove a loser's rows when they share a page with
/// committed work: restoring the old image would erase the committed rows too.
/// Given the heap, recovery uses row records to distinguish committed changes.
pub fn recover_with_heap(
    buffer: &Arc<BufferPool>,
    wal: &Wal,
    heap: Option<&HeapFile>,
) -> Result<RecoveryReport> {
    let records = wal.read_all()?;
    let mut report = RecoveryReport::default();

    let mut committed: BTreeSet<u64> = BTreeSet::new();
    let mut aborted: BTreeSet<u64> = BTreeSet::new();
    let mut begun: BTreeSet<u64> = BTreeSet::new();
    for r in &records {
        match r.kind {
            LogKind::Begin => {
                begun.insert(r.xid);
            }
            LogKind::Commit => {
                committed.insert(r.xid);
            }
            LogKind::Abort => {
                aborted.insert(r.xid);
            }
            _ => {}
        }
    }

    let losers: BTreeSet<u64> = begun
        .iter()
        .copied()
        .filter(|x| !committed.contains(x) && !aborted.contains(x))
        .collect();

    let page_count = buffer.pager().page_count()?;
    fn split(payload: &[u8]) -> Option<(&[u8], &[u8])> {
        if payload.len() != crate::page::PAGE_SIZE * 2 {
            return None;
        }
        Some(payload.split_at(crate::page::PAGE_SIZE))
    }

    for r in &records {
        if r.kind != LogKind::PageImage {
            continue;
        }
        let page = match r.page {
            Some(p) if p < page_count => p,
            _ => continue,
        };
        let (_, after) = match split(&r.payload) {
            Some(parts) => parts,
            None => continue,
        };
        let mut guard = buffer.pin(PageId(page))?;
        // Redo only if the page has not already absorbed this change.
        if guard.page().lsn() >= r.lsn.0 && guard.page().lsn() != 0 {
            continue;
        }
        let image = Page::from_disk(after)?;
        *guard.page_mut() = image;
        report.pages_redone += 1;
        report.records_replayed += 1;
    }

    if let Some(heap) = heap {
        let committed_rows: Vec<RowId> = records
            .iter()
            .filter(|r| r.kind == LogKind::Insert && committed.contains(&r.xid))
            .filter_map(row_from_record)
            .collect();
        let committed_deletes: Vec<RowId> = records
            .iter()
            .filter(|r| r.kind == LogKind::Delete && committed.contains(&r.xid))
            .filter_map(row_from_record)
            .collect();
        let other_deletes: Vec<RowId> = records
            .iter()
            .filter(|r| r.kind == LogKind::Delete && !committed.contains(&r.xid))
            .filter_map(row_from_record)
            .collect();
        heap.mark_rows_committed(buffer, &committed_rows)?;
        heap.finalize_deletes(buffer, &committed_deletes)?;
        report.rows_undone += heap.undo_deletes(buffer, &other_deletes)?;
        report.rows_undone += heap.undo_uncommitted(buffer)?;
        report.rows_kept = heap.live_rows(buffer)?;
    } else {
        for r in records.iter().rev() {
            if r.kind != LogKind::PageImage || !losers.contains(&r.xid) {
                continue;
            }
            let page = match r.page {
                Some(p) if p < page_count => p,
                _ => continue,
            };
            let (before, _) = match split(&r.payload) {
                Some(parts) => parts,
                None => continue,
            };
            let mut guard = buffer.pin(PageId(page))?;
            // Undo only what this log record describes: the page must still be at
            // the version that change produced, or a later committed change owns
            // it and restoring an older image would destroy that work.
            if guard.page().lsn() != r.lsn.0 {
                continue;
            }
            let mut restored = Page::from_disk(before)?;
            restored.set_lsn(r.lsn.0.saturating_sub(1));
            *guard.page_mut() = restored;
            report.pages_undone += 1;
        }
    }

    report.losers_rolled_back = losers.len();
    report.committed = committed.len();
    report.aborted = aborted.len();
    report.torn_tail_records_discarded = 0;
    buffer.flush_all()?;
    Ok(report)
}

#[cfg(test)]
mod mutation_failure_tests {
    use super::*;
    use crate::pager::{MemoryPager, Pager};

    fn path(tag: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "geon-mutation-error-{}-{tag}.wal",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn failed_insert_logging_restores_page_and_closes_manager() {
        for (index, next_lsn) in [u64::MAX, u64::MAX - 1].into_iter().enumerate() {
            let path = path(&format!("insert-{index}"));
            let pager = Arc::new(MemoryPager::new());
            let buffer = Arc::new(BufferPool::new(pager.clone(), 16, 1));
            let wal = Arc::new(Wal::open(&path).unwrap());
            let mut manager = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
            let mut heap = HeapFile::new();
            let mut txn = manager.begin().unwrap();
            wal.sync().unwrap();
            wal.force_next_lsn_for_test(next_lsn);
            assert!(heap
                .insert(&mut txn, &mut manager, &buffer, b"ghost")
                .is_err());
            assert_eq!(txn.state(), TxnState::InDoubt);
            assert!(matches!(manager.begin(), Err(StorageError::Closed)));
            assert!(heap.scan(&buffer).unwrap().is_empty());
            buffer.flush_all().unwrap();
            let pages = pager.snapshot();
            drop(manager);
            drop(buffer);
            drop(wal);
            let pager = Arc::new(MemoryPager::with_pages(pages));
            let buffer = Arc::new(BufferPool::new(pager.clone(), 16, 1));
            let wal = Arc::new(Wal::open(&path).unwrap());
            let mut manager = TransactionManager::new(wal, buffer.clone()).unwrap();
            let mut heap = HeapFile::new();
            for page in 0..pager.page_count().unwrap() {
                heap.attach_recovered_page(PageId(page));
            }
            manager.recover_heaps(&[&heap]).unwrap();
            assert!(heap.scan(&buffer).unwrap().is_empty());
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn failed_delete_logging_keeps_original_and_requires_recovery() {
        let path = path("delete");
        let pager = Arc::new(MemoryPager::new());
        let buffer = Arc::new(BufferPool::new(pager.clone(), 16, 1));
        let wal = Arc::new(Wal::open(&path).unwrap());
        let mut manager = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
        let mut heap = HeapFile::new();
        let mut seed = manager.begin().unwrap();
        let row = heap
            .insert(&mut seed, &mut manager, &buffer, b"original")
            .unwrap();
        manager.commit_in(&mut seed, &heap).unwrap();
        let mut txn = manager.begin().unwrap();
        wal.sync().unwrap();
        wal.force_next_lsn_for_test(u64::MAX);
        assert!(heap.delete(&mut txn, &mut manager, &buffer, row).is_err());
        assert_eq!(txn.state(), TxnState::InDoubt);
        assert!(matches!(manager.begin(), Err(StorageError::Closed)));
        assert_eq!(heap.get(&buffer, row).unwrap(), Some(b"original".to_vec()));
        let pages = pager.snapshot();
        drop(manager);
        drop(buffer);
        drop(wal);
        let pager = Arc::new(MemoryPager::with_pages(pages));
        let buffer = Arc::new(BufferPool::new(pager, 16, 1));
        let wal = Arc::new(Wal::open(&path).unwrap());
        let mut manager = TransactionManager::new(wal, buffer.clone()).unwrap();
        let mut heap = HeapFile::new();
        heap.attach_recovered_page(row.page);
        manager.recover_heaps(&[&heap]).unwrap();
        assert_eq!(heap.get(&buffer, row).unwrap(), Some(b"original".to_vec()));
        let _ = std::fs::remove_file(path);
    }
}
