//! Append-only key-value versions with snapshot reads.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::buffer::BufferPool;
use crate::error::{Result, StorageError};
use crate::heap::SLOT_SIZE;
use crate::heapfile::HeapFile;
use crate::mvcc::{CommitStamp, TxnStatus, Xid};
use crate::page::{HEADER_SIZE, PAGE_SIZE};
use crate::txn::{RecoveryReport, Transaction, TransactionManager};

const MAGIC: &[u8; 4] = b"GV01";
const VERSION_HEADER: usize = 29;

/// A visible key-value pair.
pub type VersionedRow = (Vec<u8>, Vec<u8>);

struct Version {
    xid: Xid,
    sequence: u64,
    key: Vec<u8>,
    value: Option<Vec<u8>>,
}

impl Version {
    fn encode(&self) -> Result<Vec<u8>> {
        let value = self.value.as_deref().unwrap_or_default();
        let length = validate_size(self.key.len(), value.len())?;
        let mut bytes = Vec::with_capacity(length);
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&self.xid.0.to_le_bytes());
        bytes.extend_from_slice(&self.sequence.to_le_bytes());
        bytes.extend_from_slice(&(self.key.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&(value.len() as u32).to_le_bytes());
        bytes.push(u8::from(self.value.is_some()));
        bytes.extend_from_slice(&self.key);
        bytes.extend_from_slice(value);
        Ok(bytes)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < VERSION_HEADER || &bytes[..4] != MAGIC {
            return Err(StorageError::Corrupt("invalid version header".into()));
        }
        let xid = Xid(u64::from_le_bytes(bytes[4..12].try_into().unwrap()));
        let sequence = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
        let key_len = u32::from_le_bytes(bytes[20..24].try_into().unwrap()) as usize;
        let value_len = u32::from_le_bytes(bytes[24..28].try_into().unwrap()) as usize;
        let tag = bytes[28];
        let expected = VERSION_HEADER
            .checked_add(key_len)
            .and_then(|n| n.checked_add(value_len))
            .ok_or_else(|| StorageError::Corrupt("invalid version length".into()))?;
        if xid.is_bootstrap()
            || sequence == 0
            || key_len == 0
            || expected != bytes.len()
            || tag > 1
            || (tag == 0 && value_len != 0)
        {
            return Err(StorageError::Corrupt("invalid version contents".into()));
        }
        let value_start = VERSION_HEADER + key_len;
        Ok(Self {
            xid,
            sequence,
            key: bytes[VERSION_HEADER..value_start].to_vec(),
            value: (tag == 1).then(|| bytes[value_start..].to_vec()),
        })
    }
}

fn validate_size(key_len: usize, value_len: usize) -> Result<usize> {
    let length = VERSION_HEADER
        .checked_add(key_len)
        .and_then(|n| n.checked_add(value_len))
        .ok_or_else(|| StorageError::Invalid("version is too large".into()))?;
    if key_len == 0 || length > PAGE_SIZE - HEADER_SIZE - SLOT_SIZE {
        return Err(StorageError::Invalid("invalid key or version size".into()));
    }
    Ok(length)
}

struct Candidate {
    rank: (u8, u64, u64),
    value: Option<Vec<u8>>,
}

/// A single-manager versioned table backed by a dedicated heap.
pub struct VersionedTable {
    heap: HeapFile,
    buffer: Arc<BufferPool>,
}

impl VersionedTable {
    /// Creates an empty versioned table.
    pub fn new(buffer: Arc<BufferPool>) -> Self {
        Self {
            heap: HeapFile::new(),
            buffer,
        }
    }

    /// Attaches a dedicated heap reconstructed after a restart.
    pub fn from_heap(heap: HeapFile, buffer: Arc<BufferPool>) -> Self {
        Self { heap, buffer }
    }

    /// Recovers the dedicated heap before accepting new transactions.
    pub fn recover(&self, manager: &mut TransactionManager) -> Result<RecoveryReport> {
        Self::recover_all(manager, &[self])
    }

    /// Recovers all versioned tables sharing a manager and its retained WAL.
    pub fn recover_all(
        manager: &mut TransactionManager,
        tables: &[&Self],
    ) -> Result<RecoveryReport> {
        for table in tables {
            manager.check_recovery_buffer(&table.buffer)?;
        }
        let heaps: Vec<&HeapFile> = tables.iter().map(|table| &table.heap).collect();
        manager.recover_heaps(&heaps)
    }

    /// Returns the value visible to a transaction's snapshot.
    pub fn get(
        &self,
        manager: &TransactionManager,
        txn: &Transaction,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        Ok(self
            .visible(manager, txn)?
            .remove(key)
            .and_then(|c| c.value))
    }

    /// Returns all visible key-value pairs in key order.
    pub fn scan(
        &self,
        manager: &TransactionManager,
        txn: &Transaction,
    ) -> Result<Vec<VersionedRow>> {
        Ok(self
            .visible(manager, txn)?
            .into_iter()
            .filter_map(|(key, candidate)| candidate.value.map(|value| (key, value)))
            .collect())
    }

    /// Inserts a key that is absent from the transaction's snapshot.
    pub fn insert(
        &mut self,
        manager: &mut TransactionManager,
        txn: &mut Transaction,
        key: &[u8],
        value: &[u8],
    ) -> Result<()> {
        self.write(manager, txn, key, Some(value), false)
    }

    /// Replaces a value visible to the transaction.
    pub fn update(
        &mut self,
        manager: &mut TransactionManager,
        txn: &mut Transaction,
        key: &[u8],
        value: &[u8],
    ) -> Result<()> {
        self.write(manager, txn, key, Some(value), true)
    }

    /// Deletes a key visible to the transaction.
    pub fn delete(
        &mut self,
        manager: &mut TransactionManager,
        txn: &mut Transaction,
        key: &[u8],
    ) -> Result<()> {
        self.write(manager, txn, key, None, true)
    }

    /// Commits changes made through this table.
    pub fn commit(
        &self,
        manager: &mut TransactionManager,
        txn: &mut Transaction,
    ) -> Result<CommitStamp> {
        manager.check_buffer(&self.buffer)?;
        manager.commit_in(txn, &self.heap)
    }

    fn versions(&self) -> Result<Vec<Version>> {
        self.heap
            .scan(&self.buffer)?
            .into_iter()
            .map(|(_, bytes)| Version::decode(&bytes))
            .collect()
    }

    fn visible(
        &self,
        manager: &TransactionManager,
        txn: &Transaction,
    ) -> Result<BTreeMap<Vec<u8>, Candidate>> {
        manager.check_txn(txn)?;
        manager.check_buffer(&self.buffer)?;
        let mut visible: BTreeMap<Vec<u8>, Candidate> = BTreeMap::new();
        for version in self.versions()? {
            let status = manager.table().status(version.xid).ok_or_else(|| {
                StorageError::Corrupt(format!("missing status for {}", version.xid))
            })?;
            let rank = match status {
                TxnStatus::InProgress if version.xid == txn.xid && !txn.read_only => {
                    (1, 0, version.sequence)
                }
                TxnStatus::Committed(stamp) if stamp <= txn.snapshot.stamp => {
                    (0, stamp.0, version.sequence)
                }
                _ => continue,
            };
            if visible
                .get(&version.key)
                .is_none_or(|candidate| rank > candidate.rank)
            {
                visible.insert(
                    version.key,
                    Candidate {
                        rank,
                        value: version.value,
                    },
                );
            }
        }
        Ok(visible)
    }

    fn write(
        &mut self,
        manager: &mut TransactionManager,
        txn: &mut Transaction,
        key: &[u8],
        value: Option<&[u8]>,
        must_exist: bool,
    ) -> Result<()> {
        manager.check_txn(txn)?;
        manager.check_buffer(&self.buffer)?;
        txn.ensure_writable()?;
        validate_size(key.len(), value.map_or(0, <[u8]>::len))?;
        for version in self.versions()? {
            if version.key != key {
                continue;
            }
            match manager.table().status(version.xid) {
                Some(TxnStatus::InProgress) if version.xid != txn.xid => {
                    return Err(StorageError::Conflict("key has another writer".into()));
                }
                Some(TxnStatus::Committed(stamp)) if stamp > txn.snapshot.stamp => {
                    return Err(StorageError::Conflict(
                        "key changed after the snapshot".into(),
                    ));
                }
                None => return Err(StorageError::Corrupt("missing writer status".into())),
                _ => {}
            }
        }
        let exists = self.get(manager, txn, key)?.is_some();
        if must_exist && !exists {
            return Err(StorageError::NotVisible("key does not exist".into()));
        }
        if !must_exist && exists {
            return Err(StorageError::DuplicateKey(key.to_vec()));
        }
        let version = Version {
            xid: txn.xid,
            sequence: txn.next_version_seq()?,
            key: key.to_vec(),
            value: value.map(<[u8]>::to_vec),
        };
        let bytes = version.encode()?;
        self.heap.insert(txn, manager, &self.buffer, &bytes)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::{Page, PageType};
    use crate::pager::{MemoryPager, Pager};
    use crate::wal::Wal;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_ID: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        path: PathBuf,
        pager: Arc<MemoryPager>,
        buffer: Arc<BufferPool>,
        manager: TransactionManager,
        table: VersionedTable,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn fixture() -> Fixture {
        let id = TEST_ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("geon-versions-{}-{id}.wal", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let pager = Arc::new(MemoryPager::new());
        let buffer = Arc::new(BufferPool::new(pager.clone(), 64, 2));
        let wal = Arc::new(Wal::open(&path).unwrap());
        let manager = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
        let table = VersionedTable::new(buffer.clone());
        Fixture {
            path,
            pager,
            buffer,
            manager,
            table,
        }
    }

    #[test]
    fn readers_keep_their_snapshot_across_update_and_delete() {
        let mut f = fixture();
        let mut seed = f.manager.begin().unwrap();
        f.table
            .insert(&mut f.manager, &mut seed, b"key", b"old")
            .unwrap();
        f.table.commit(&mut f.manager, &mut seed).unwrap();
        let reader = f.manager.begin_read_only().unwrap();

        let mut writer = f.manager.begin().unwrap();
        f.table
            .update(&mut f.manager, &mut writer, b"key", b"new")
            .unwrap();
        assert_eq!(
            f.table.get(&f.manager, &writer, b"key").unwrap(),
            Some(b"new".to_vec())
        );
        assert_eq!(
            f.table.get(&f.manager, &reader, b"key").unwrap(),
            Some(b"old".to_vec())
        );
        f.table.commit(&mut f.manager, &mut writer).unwrap();
        let middle = f.manager.begin_read_only().unwrap();
        assert_eq!(
            f.table.get(&f.manager, &reader, b"key").unwrap(),
            Some(b"old".to_vec())
        );
        assert_eq!(
            f.table.get(&f.manager, &middle, b"key").unwrap(),
            Some(b"new".to_vec())
        );

        let mut deleting = f.manager.begin().unwrap();
        f.table
            .delete(&mut f.manager, &mut deleting, b"key")
            .unwrap();
        f.table.commit(&mut f.manager, &mut deleting).unwrap();
        let newest = f.manager.begin_read_only().unwrap();
        assert_eq!(
            f.table.get(&f.manager, &reader, b"key").unwrap(),
            Some(b"old".to_vec())
        );
        assert_eq!(
            f.table.get(&f.manager, &middle, b"key").unwrap(),
            Some(b"new".to_vec())
        );
        assert_eq!(f.table.get(&f.manager, &newest, b"key").unwrap(), None);
    }

    #[test]
    fn rejects_concurrent_and_stale_writers() {
        let mut f = fixture();
        let mut seed = f.manager.begin().unwrap();
        f.table
            .insert(&mut f.manager, &mut seed, b"key", b"old")
            .unwrap();
        f.table.commit(&mut f.manager, &mut seed).unwrap();
        let mut first = f.manager.begin().unwrap();
        let mut second = f.manager.begin().unwrap();
        f.table
            .update(&mut f.manager, &mut first, b"key", b"first")
            .unwrap();
        assert!(matches!(
            f.table
                .update(&mut f.manager, &mut second, b"key", b"second"),
            Err(StorageError::Conflict(_))
        ));
        f.table.commit(&mut f.manager, &mut first).unwrap();
        assert!(matches!(
            f.table
                .update(&mut f.manager, &mut second, b"key", b"second"),
            Err(StorageError::Conflict(_))
        ));
        assert_eq!(
            f.table.get(&f.manager, &second, b"key").unwrap(),
            Some(b"old".to_vec())
        );
        f.manager.abort(&mut second).unwrap();
    }

    #[test]
    fn own_write_order_and_abort_are_respected() {
        let mut f = fixture();
        let mut txn = f.manager.begin().unwrap();
        f.table
            .insert(&mut f.manager, &mut txn, b"key", b"one")
            .unwrap();
        f.table
            .update(&mut f.manager, &mut txn, b"key", b"two")
            .unwrap();
        f.table.delete(&mut f.manager, &mut txn, b"key").unwrap();
        f.table
            .insert(&mut f.manager, &mut txn, b"key", b"three")
            .unwrap();
        assert_eq!(
            f.table.get(&f.manager, &txn, b"key").unwrap(),
            Some(b"three".to_vec())
        );
        f.manager.abort(&mut txn).unwrap();
        let reader = f.manager.begin_read_only().unwrap();
        assert_eq!(f.table.get(&f.manager, &reader, b"key").unwrap(), None);
    }

    #[test]
    fn transaction_sequence_is_independent_of_heap_page_order() {
        let mut f = fixture();
        let mut filler = f.manager.begin().unwrap();
        f.table
            .insert(&mut f.manager, &mut filler, b"filler", &[1; 6000])
            .unwrap();
        f.manager.abort(&mut filler).unwrap();
        let mut txn = f.manager.begin().unwrap();
        f.table
            .insert(&mut f.manager, &mut txn, b"key", &[2; 3000])
            .unwrap();
        f.table.heap.vacuum(&f.buffer, |_, _, _| Ok(())).unwrap();
        f.table
            .update(&mut f.manager, &mut txn, b"key", b"latest")
            .unwrap();
        assert_eq!(
            f.table.get(&f.manager, &txn, b"key").unwrap(),
            Some(b"latest".to_vec())
        );
        f.table.commit(&mut f.manager, &mut txn).unwrap();
        let reader = f.manager.begin_read_only().unwrap();
        assert_eq!(
            f.table.get(&f.manager, &reader, b"key").unwrap(),
            Some(b"latest".to_vec())
        );
    }

    #[test]
    fn recovery_preserves_commits_and_discards_losing_versions() {
        let mut f = fixture();
        let mut seed = f.manager.begin().unwrap();
        f.table
            .insert(&mut f.manager, &mut seed, b"key", b"old")
            .unwrap();
        f.table.commit(&mut f.manager, &mut seed).unwrap();
        let mut loser = f.manager.begin().unwrap();
        f.table
            .update(&mut f.manager, &mut loser, b"key", b"ghost")
            .unwrap();
        let mut winner = f.manager.begin().unwrap();
        f.table
            .insert(&mut f.manager, &mut winner, b"other", b"kept")
            .unwrap();
        f.table.commit(&mut f.manager, &mut winner).unwrap();
        assert!(matches!(
            f.manager.wal().truncate(),
            Err(StorageError::Conflict(_))
        ));

        let snapshot = f.pager.snapshot();
        let pager = Arc::new(MemoryPager::with_pages(snapshot));
        let buffer = Arc::new(BufferPool::new(pager.clone(), 64, 2));
        let wal = Arc::new(Wal::open(&f.path).unwrap());
        let mut manager = TransactionManager::new(wal, buffer.clone()).unwrap();
        let mut heap = HeapFile::new();
        for id in 0..pager.page_count().unwrap() {
            let mut bytes = [0; PAGE_SIZE];
            pager.read_page(id, &mut bytes).unwrap();
            assert_eq!(Page::from_disk(&bytes).unwrap().page_type(), PageType::Heap);
            heap.attach_recovered_page(crate::buffer::PageId(id));
        }
        let table = VersionedTable::from_heap(heap, buffer);
        table.recover(&mut manager).unwrap();
        let reader = manager.begin_read_only().unwrap();
        assert_eq!(
            table.get(&manager, &reader, b"key").unwrap(),
            Some(b"old".to_vec())
        );
        assert_eq!(
            table.get(&manager, &reader, b"other").unwrap(),
            Some(b"kept".to_vec())
        );
    }

    #[test]
    fn scan_sorts_keys_and_rejects_invalid_writes() {
        let mut f = fixture();
        let mut txn = f.manager.begin().unwrap();
        f.table
            .insert(&mut f.manager, &mut txn, b"z", b"last")
            .unwrap();
        f.table
            .insert(&mut f.manager, &mut txn, b"a", b"first")
            .unwrap();
        assert!(matches!(
            f.table.insert(&mut f.manager, &mut txn, b"a", b"duplicate"),
            Err(StorageError::DuplicateKey(_))
        ));
        assert!(f
            .table
            .insert(&mut f.manager, &mut txn, b"", b"value")
            .is_err());
        assert!(f
            .table
            .update(&mut f.manager, &mut txn, b"a", &[0; PAGE_SIZE])
            .is_err());
        assert_eq!(
            f.table.scan(&f.manager, &txn).unwrap(),
            vec![
                (b"a".to_vec(), b"first".to_vec()),
                (b"z".to_vec(), b"last".to_vec()),
            ]
        );
    }

    #[test]
    fn missing_writer_status_is_reported_instead_of_guessing() {
        let mut f = fixture();
        let mut txn = f.manager.begin().unwrap();
        f.table
            .insert(&mut f.manager, &mut txn, b"key", b"value")
            .unwrap();
        f.table.commit(&mut f.manager, &mut txn).unwrap();
        assert_eq!(f.manager.table().vacuum_below(Xid(txn.xid.0 + 1)), 1);
        let reader = f.manager.begin_read_only().unwrap();
        assert!(matches!(
            f.table.get(&f.manager, &reader, b"key"),
            Err(StorageError::Corrupt(_))
        ));
    }

    #[test]
    fn rejects_foreign_transactions_and_malformed_versions() {
        let mut a = fixture();
        let mut b = fixture();
        let mut txn = a.manager.begin().unwrap();
        assert!(a
            .table
            .insert(&mut b.manager, &mut txn, b"key", b"x")
            .is_err());
        assert!(b.manager.commit(&mut txn).is_err());
        assert!(Version::decode(b"bad").is_err());
        assert!(a.table.scan(&a.manager, &txn).unwrap().is_empty());
    }
}
