//! GeoN storage engine.
//!
//! Dependency-free apart from `geon-core` (ADR-0009), so the durability and
//! concurrency machinery can be reasoned about without any SQL or Arrow layers
//! in the way. Higher crates translate SQL into these operations; nothing here
//! knows about DataFusion.

#![forbid(unsafe_code)]

pub mod buffer;
pub mod catalog;
pub mod checksum;
pub mod error;
pub mod heap;
pub mod heapfile;
pub mod manifest;
pub mod mvcc;
pub mod page;
pub mod pager;
pub mod rtree;
pub mod txn;
pub mod versioned;
pub mod wal;

pub use buffer::{BufferPool, PageId};
pub use catalog::{Catalog, TableMetadata};
pub use error::{Result, StorageError};
pub use heapfile::{HeapFile, RowId};
pub use manifest::{ManifestSnapshot, ManifestStore, SegmentMetadata};
pub use mvcc::{CommitStamp, Snapshot, TxnStatus, Xid};
pub use page::{Page, PageType, PAGE_SIZE};
pub use pager::{FilePager, Pager};
pub use rtree::RTree;
pub use txn::{recover, PageChange, RecoveryReport, Transaction, TransactionManager, TxnState};
pub use versioned::{VersionedRow, VersionedTable};
pub use wal::{LogRecord, Lsn, Wal, WalRecovery};
