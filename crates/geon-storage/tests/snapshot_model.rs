//! Deterministic, interleaved snapshot histories against a simple reference map.
//! This tests the dedicated versioned-table API, not SQL or all SI workloads.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use geon_storage::buffer::BufferPool;
use geon_storage::pager::MemoryPager;
use geon_storage::txn::{Transaction, TransactionManager};
use geon_storage::versioned::VersionedTable;
use geon_storage::wal::Wal;
use geon_storage::StorageError;

static TEST_ID: AtomicUsize = AtomicUsize::new(0);
type Rows = BTreeMap<Vec<u8>, Vec<u8>>;

struct ModelTransaction {
    transaction: Transaction,
    view: Rows,
    writes: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
}

fn check(table: &VersionedTable, manager: &TransactionManager, txn: &Transaction, expected: &Rows) {
    let actual: Rows = table.scan(manager, txn).unwrap().into_iter().collect();
    assert_eq!(&actual, expected);
    for key in 0..16 {
        let key = vec![b'k', key];
        assert_eq!(
            table.get(manager, txn, &key).unwrap().as_ref(),
            expected.get(&key)
        );
    }
}

fn run_history(seed_value: u64) {
    let id = TEST_ID.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("geon-si-model-{}-{id}.wal", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let pager = Arc::new(MemoryPager::new());
    let buffer = Arc::new(BufferPool::new(pager, 128, 4));
    let wal = Arc::new(Wal::open(&path).unwrap());
    let mut manager = TransactionManager::new(wal, buffer.clone()).unwrap();
    let mut table = VersionedTable::new(buffer);
    let mut global = Rows::new();
    let mut seed = manager.begin().unwrap();
    for key in 0..8u8 {
        let key = vec![b'k', key];
        let value = vec![key[1]];
        table.insert(&mut manager, &mut seed, &key, &value).unwrap();
        global.insert(key, value);
    }
    table.commit(&mut manager, &mut seed).unwrap();
    let old_reader = manager.begin_read_only().unwrap();
    let old_view = global.clone();
    let mut slots: Vec<Option<ModelTransaction>> = (0..8).map(|_| None).collect();
    let mut random = seed_value;
    let mut writes = 0usize;
    let mut conflicts = 0usize;
    let mut commits = 0usize;
    let mut aborts = 0usize;
    for step in 0..800u64 {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let slot = (random as usize) % slots.len();
        let action = ((random >> 8) % 8) as u8;
        if slots[slot].is_none() {
            slots[slot] = Some(ModelTransaction {
                transaction: manager.begin().unwrap(),
                view: global.clone(),
                writes: BTreeMap::new(),
            });
        } else if action <= 3 {
            let model = slots[slot].as_mut().unwrap();
            let key = vec![b'k', ((random >> 16) % 16) as u8];
            let value = step.to_le_bytes().to_vec();
            let delete = action == 0 && model.view.contains_key(&key);
            let result = if delete {
                table.delete(&mut manager, &mut model.transaction, &key)
            } else if model.view.contains_key(&key) {
                table.update(&mut manager, &mut model.transaction, &key, &value)
            } else {
                table.insert(&mut manager, &mut model.transaction, &key, &value)
            };
            match result {
                Ok(()) if delete => {
                    writes += 1;
                    model.view.remove(&key);
                    model.writes.insert(key, None);
                }
                Ok(()) => {
                    writes += 1;
                    model.view.insert(key.clone(), value.clone());
                    model.writes.insert(key, Some(value));
                }
                Err(StorageError::Conflict(_)) => {
                    conflicts += 1;
                }
                Err(error) => panic!("unexpected write error at step {step}: {error}"),
            }
        } else if action == 4 || action == 5 {
            let mut model = slots[slot].take().unwrap();
            table.commit(&mut manager, &mut model.transaction).unwrap();
            commits += 1;
            for (key, value) in model.writes {
                if let Some(value) = value {
                    global.insert(key, value);
                } else {
                    global.remove(&key);
                }
            }
        } else if action == 6 {
            let mut model = slots[slot].take().unwrap();
            manager.abort(&mut model.transaction).unwrap();
            aborts += 1;
        }
        if step % 17 == 0 {
            check(&table, &manager, &old_reader, &old_view);
            for model in slots.iter().flatten() {
                check(&table, &manager, &model.transaction, &model.view);
            }
        }
    }
    for mut model in slots.into_iter().flatten() {
        manager.abort(&mut model.transaction).unwrap();
    }
    let newest = manager.begin_read_only().unwrap();
    check(&table, &manager, &newest, &global);
    check(&table, &manager, &old_reader, &old_view);
    assert!(writes > 20 && conflicts > 0 && commits > 10 && aborts > 5,
        "insufficient coverage for seed {seed_value}: {writes} writes, {conflicts} conflicts, {commits} commits, {aborts} aborts");
    drop(manager);
    let _ = std::fs::remove_file(path);
}

#[test]
fn interleaved_snapshots_match_reference_history() {
    for seed in [
        0xd1b54a32d192ed03,
        0x9e3779b97f4a7c15,
        0x2545f4914f6cdd1d,
        0x123456789abcdef1,
    ] {
        run_history(seed);
    }
}
