//! End-to-end process-exit and reopen tests using actual files.
//!
//! Exiting without destructors exercises process interruption and file ordering;
//! it does not simulate power loss, filesystem bugs, or torn device writes.
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use geon_storage::buffer::{BufferPool, PageId};
use geon_storage::heapfile::HeapFile;
use geon_storage::pager::{FilePager, Pager};
use geon_storage::txn::TransactionManager;
use geon_storage::wal::{LogKind, LogRecord, Lsn, Wal};
use geon_storage::StorageError;

static TEST_ID: AtomicUsize = AtomicUsize::new(0);

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let id = TEST_ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("geon-process-recovery-{}-{id}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// This test is launched by the parent with a scenario; in the ordinary test
// run it is a no-op. Each crash calls process::exit so destructors do not run.
#[test]
fn interrupted_writer_child() {
    let Ok(directory) = std::env::var("GEON_PROCESS_RECOVERY_DIR") else {
        return;
    };
    let scenario = std::env::var("GEON_PROCESS_RECOVERY_SCENARIO").unwrap();
    let directory = PathBuf::from(directory);
    let pager = Arc::new(FilePager::open(directory.join("pages.bin")).unwrap());
    let buffer = Arc::new(BufferPool::new(pager, 32, 2));
    let wal = Arc::new(Wal::open(directory.join("wal.bin")).unwrap());
    let mut manager = TransactionManager::new(wal.clone(), buffer.clone()).unwrap();
    let mut heap = HeapFile::new();
    let mut seed = manager.begin().unwrap();
    let seed_row = heap
        .insert(&mut seed, &mut manager, &buffer, b"seed")
        .unwrap();
    manager.commit_in(&mut seed, &heap).unwrap();

    match scenario.as_str() {
        "loser" | "overlap" => {
            let mut loser = manager.begin().unwrap();
            heap.insert(&mut loser, &mut manager, &buffer, b"loser")
                .unwrap();
            if scenario == "overlap" {
                let mut winner = manager.begin().unwrap();
                heap.insert(&mut winner, &mut manager, &buffer, b"winner")
                    .unwrap();
                manager.commit_in(&mut winner, &heap).unwrap();
            } else {
                wal.flush_to(Lsn(wal.next_lsn().0 - 1)).unwrap();
                buffer.flush_all().unwrap();
            }
        }
        "killed" => {
            let mut loser = manager.begin().unwrap();
            heap.insert(&mut loser, &mut manager, &buffer, b"loser")
                .unwrap();
            wal.flush_to(Lsn(wal.next_lsn().0 - 1)).unwrap();
            buffer.flush_all().unwrap();
            fs::write(directory.join("ready"), b"ready").unwrap();
            loop {
                std::thread::park();
            }
        }
        "winner" => {
            let mut winner = manager.begin().unwrap();
            heap.insert(&mut winner, &mut manager, &buffer, b"winner")
                .unwrap();
            manager.commit_in(&mut winner, &heap).unwrap();
        }
        "pre_marker" => {
            let mut winner = manager.begin().unwrap();
            heap.insert(&mut winner, &mut manager, &buffer, b"winner")
                .unwrap();
            // Deliberately stop after the durable commit and page flush, before
            // commit_in's row-marker finalization.
            let lsn = wal
                .append(LogRecord::new(winner.xid.0, LogKind::Commit, None, vec![]))
                .unwrap();
            wal.flush_to(lsn).unwrap();
            buffer.flush_all().unwrap();
        }
        "delete_loser" | "delete_winner" => {
            let mut txn = manager.begin().unwrap();
            heap.delete(&mut txn, &mut manager, &buffer, seed_row)
                .unwrap();
            if scenario == "delete_winner" {
                manager.commit_in(&mut txn, &heap).unwrap();
            } else {
                wal.flush_to(Lsn(wal.next_lsn().0 - 1)).unwrap();
                buffer.flush_all().unwrap();
            }
        }
        "update_loser" | "update_winner" => {
            let mut txn = manager.begin().unwrap();
            heap.update(&mut txn, &mut manager, &buffer, seed_row, b"updated")
                .unwrap();
            if scenario == "update_winner" {
                manager.commit_in(&mut txn, &heap).unwrap();
            } else {
                wal.flush_to(Lsn(wal.next_lsn().0 - 1)).unwrap();
                buffer.flush_all().unwrap();
            }
        }
        "aborted" => {
            let mut txn = manager.begin().unwrap();
            heap.insert(&mut txn, &mut manager, &buffer, b"aborted")
                .unwrap();
            manager.abort(&mut txn).unwrap();
        }
        "torn" => {
            let mut file = OpenOptions::new()
                .append(true)
                .open(directory.join("wal.bin"))
                .unwrap();
            file.write_all(&[0x21, 0, 0]).unwrap();
            file.sync_all().unwrap();
        }
        _ => panic!("unknown scenario"),
    }
    std::process::exit(77);
}

#[test]
fn process_exit_recovers_commits_and_removes_losers() {
    for scenario in [
        "loser",
        "winner",
        "overlap",
        "pre_marker",
        "aborted",
        "delete_loser",
        "delete_winner",
        "update_loser",
        "update_winner",
        "torn",
    ] {
        let directory = Directory::new();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "interrupted_writer_child"])
            .env("GEON_PROCESS_RECOVERY_DIR", &directory.0)
            .env("GEON_PROCESS_RECOVERY_SCENARIO", scenario)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(77), "{scenario}: {output:?}");
        let path = directory.0.join("wal.bin");
        let wal = if scenario == "torn" {
            let bytes = fs::read(&path).unwrap();
            assert!(matches!(Wal::open(&path), Err(StorageError::Corrupt(_))));
            assert_eq!(fs::read(&path).unwrap(), bytes);
            // This controlled test knows the three bytes are a torn suffix;
            // in production an operator must assess the data-loss risk.
            Arc::new(Wal::open_with_tail_repair(&path).unwrap())
        } else {
            Arc::new(Wal::open(&path).unwrap())
        };
        let pager = Arc::new(FilePager::open(directory.0.join("pages.bin")).unwrap());
        let buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
        let mut manager = TransactionManager::new(wal, buffer.clone()).unwrap();
        assert!(matches!(manager.begin(), Err(StorageError::Conflict(_))));
        let mut heap = HeapFile::new();
        for page in 0..pager.page_count().unwrap() {
            heap.attach_recovered_page(PageId(page));
        }
        manager.recover_heaps(&[&heap]).unwrap();
        let mut rows: Vec<Vec<u8>> = heap
            .scan(&buffer)
            .unwrap()
            .into_iter()
            .map(|(_, row)| row)
            .collect();
        rows.sort();
        let expected = if ["winner", "overlap", "pre_marker"].contains(&scenario) {
            vec![b"seed".to_vec(), b"winner".to_vec()]
        } else if scenario == "delete_winner" {
            vec![]
        } else if scenario == "update_winner" {
            vec![b"updated".to_vec()]
        } else {
            vec![b"seed".to_vec()]
        };
        assert_eq!(rows, expected, "scenario {scenario}");
        assert!(manager.begin_read_only().is_ok());
    }
}

#[test]
fn killed_process_recovers_flushed_uncommitted_row() {
    let directory = Directory::new();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "interrupted_writer_child"])
        .env("GEON_PROCESS_RECOVERY_DIR", &directory.0)
        .env("GEON_PROCESS_RECOVERY_SCENARIO", "killed")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !directory.0.join("ready").exists() {
        if child.try_wait().unwrap().is_some() {
            panic!(
                "child exited before reaching the kill point: {:?}",
                child.wait_with_output().unwrap()
            );
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!("child did not reach the kill point: {output:?}");
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    child.kill().unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    let wal = Arc::new(Wal::open(directory.0.join("wal.bin")).unwrap());
    let pager = Arc::new(FilePager::open(directory.0.join("pages.bin")).unwrap());
    let buffer = Arc::new(BufferPool::new(pager.clone(), 32, 2));
    let mut manager = TransactionManager::new(wal, buffer.clone()).unwrap();
    let mut heap = HeapFile::new();
    for page in 0..pager.page_count().unwrap() {
        heap.attach_recovered_page(PageId(page));
    }
    let report = manager.recover_heaps(&[&heap]).unwrap();
    assert_eq!(report.losers_rolled_back, 1);
    let rows: Vec<Vec<u8>> = heap
        .scan(&buffer)
        .unwrap()
        .into_iter()
        .map(|(_, row)| row)
        .collect();
    assert_eq!(rows, vec![b"seed".to_vec()]);
}
