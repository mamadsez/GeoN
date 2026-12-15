//! Multi-version concurrency control: transaction ids, commit stamps, snapshots.
//!
//! Versions carry a `[begin, end)` commit interval. A row version is visible to a
//! snapshot when `begin <= snapshot.stamp` and (`end` is unset or `end > stamp`).
//! Uncommitted work never enters a stamp: readers see the last committed value,
//! which is snapshot isolation without reader locks.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use crate::error::{Result, StorageError};
use crate::wal::{LogKind, LogRecord};

/// Transaction id. `0` is reserved for the bootstrap system transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Xid(pub u64);

impl Xid {
    pub const BOOTSTRAP: Xid = Xid(0);

    pub const fn new(v: u64) -> Self {
        Xid(v)
    }

    /// Returns `true` for the bootstrap xid, whose writes are always visible.
    pub const fn is_bootstrap(self) -> bool {
        self.0 == 0
    }
}

impl std::fmt::Display for Xid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "xid:{}", self.0)
    }
}

/// Monotonic commit stamp. Assigned once per committed transaction, in commit
/// order, so comparing stamps compares commit order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct CommitStamp(pub u64);

impl CommitStamp {
    pub const INVALID: CommitStamp = CommitStamp(0);
    pub const BOOTSTRAP: CommitStamp = CommitStamp(1);

    pub const fn new(v: u64) -> Self {
        CommitStamp(v)
    }
}

impl std::fmt::Display for CommitStamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "stamp:{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnStatus {
    InProgress,
    Committed(CommitStamp),
    Aborted,
}

/// The interval a stored version lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionRange {
    pub begin: CommitStamp,
    pub end: Option<CommitStamp>,
}

impl VersionRange {
    pub fn new(begin: CommitStamp, end: Option<CommitStamp>) -> Self {
        VersionRange { begin, end }
    }

    /// Returns `true` when this version is visible at `snapshot`.
    ///
    /// The end stamp is the stamp of the *deleting* transaction, so a version is
    /// visible while `snapshot < end`; the deleter's own snapshot sees it gone.
    pub fn visible(&self, snapshot: CommitStamp) -> bool {
        if self.begin == CommitStamp::INVALID || self.begin > snapshot {
            return false;
        }
        match self.end {
            Some(end) => end > snapshot,
            None => true,
        }
    }

    pub fn delete_at(&self, stamp: CommitStamp) -> VersionRange {
        VersionRange {
            begin: self.begin,
            end: Some(stamp),
        }
    }
}

/// A point-in-time view of committed state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    pub stamp: CommitStamp,
    pub xid: Xid,
}

impl Snapshot {
    pub const fn new(stamp: CommitStamp, xid: Xid) -> Self {
        Snapshot { stamp, xid }
    }

    pub const fn bootstrap() -> Self {
        Snapshot {
            stamp: CommitStamp::BOOTSTRAP,
            xid: Xid::BOOTSTRAP,
        }
    }
}

/// Assigns xids and commit stamps, and remembers which xids committed at which
/// stamp. Stamps are assigned under one lock so commit ordering is total.
#[derive(Debug)]
pub struct TransactionTable {
    next_xid: AtomicU64,
    next_stamp: AtomicU64,
    state: Mutex<BTreeMap<Xid, TxnStatus>>,
}

impl Default for TransactionTable {
    fn default() -> Self {
        Self::new()
    }
}

impl TransactionTable {
    pub fn new() -> Self {
        let mut state = BTreeMap::new();
        state.insert(Xid::BOOTSTRAP, TxnStatus::Committed(CommitStamp::BOOTSTRAP));
        Self {
            next_xid: AtomicU64::new(1),
            next_stamp: AtomicU64::new(2),
            state: Mutex::new(state),
        }
    }

    pub(crate) fn from_log(records: &[LogRecord]) -> Result<Self> {
        let mut state = BTreeMap::new();
        state.insert(Xid::BOOTSTRAP, TxnStatus::Committed(CommitStamp::BOOTSTRAP));
        let mut max_xid = 0u64;
        let mut next_stamp = 2u64;
        for record in records {
            max_xid = max_xid.max(record.xid);
            let xid = Xid(record.xid);
            match record.kind {
                LogKind::Begin => {
                    if xid.is_bootstrap() || state.insert(xid, TxnStatus::InProgress).is_some() {
                        return Err(StorageError::Invalid(format!("duplicate or invalid {xid}")));
                    }
                }
                LogKind::Commit => {
                    if state.get(&xid) != Some(&TxnStatus::InProgress) {
                        return Err(StorageError::Invalid(format!("invalid commit for {xid}")));
                    }
                    state.insert(xid, TxnStatus::Committed(CommitStamp(next_stamp)));
                    next_stamp = next_stamp
                        .checked_add(1)
                        .ok_or_else(|| StorageError::Invalid("commit stamps exhausted".into()))?;
                }
                LogKind::Abort => {
                    if state.get(&xid) != Some(&TxnStatus::InProgress) {
                        return Err(StorageError::Invalid(format!("invalid abort for {xid}")));
                    }
                    state.insert(xid, TxnStatus::Aborted);
                }
                _ => {}
            }
        }
        for status in state.values_mut() {
            if *status == TxnStatus::InProgress {
                *status = TxnStatus::Aborted;
            }
        }
        let next_xid = max_xid
            .checked_add(1)
            .ok_or_else(|| StorageError::Invalid("transaction ids exhausted".into()))?;
        Ok(Self {
            next_xid: AtomicU64::new(next_xid),
            next_stamp: AtomicU64::new(next_stamp),
            state: Mutex::new(state),
        })
    }

    /// Reserves a fresh xid for a writing transaction.
    pub fn begin(&self) -> Xid {
        let xid = Xid(self.next_xid.fetch_add(1, Ordering::SeqCst));
        self.state
            .lock()
            .expect("txn table lock")
            .insert(xid, TxnStatus::InProgress);
        xid
    }

    /// A snapshot for a read-only transaction: the highest assigned stamp.
    pub fn read_snapshot(&self) -> Snapshot {
        let stamp = self.next_stamp.load(Ordering::SeqCst).saturating_sub(1);
        Snapshot::new(CommitStamp(stamp.max(1)), Xid::BOOTSTRAP)
    }

    pub fn commit(&self, xid: Xid) -> Result<CommitStamp> {
        let mut state = self.state.lock().map_err(|_| StorageError::Closed)?;
        match state.get(&xid) {
            Some(TxnStatus::InProgress) => {}
            Some(TxnStatus::Committed(_)) => {
                return Err(StorageError::Invalid(format!("{xid} already committed")))
            }
            Some(TxnStatus::Aborted) => {
                return Err(StorageError::Invalid(format!("{xid} was aborted")))
            }
            None => return Err(StorageError::Invalid(format!("{xid} was never begun"))),
        }
        let stamp = CommitStamp(self.next_stamp.fetch_add(1, Ordering::SeqCst));
        state.insert(xid, TxnStatus::Committed(stamp));
        Ok(stamp)
    }

    pub fn abort(&self, xid: Xid) -> Result<()> {
        let mut state = self.state.lock().map_err(|_| StorageError::Closed)?;
        match state.get(&xid) {
            Some(TxnStatus::InProgress) => {
                state.insert(xid, TxnStatus::Aborted);
                Ok(())
            }
            Some(TxnStatus::Committed(_)) => {
                Err(StorageError::Invalid(format!("{xid} already committed")))
            }
            Some(TxnStatus::Aborted) => Ok(()),
            None => Err(StorageError::Invalid(format!("{xid} was never begun"))),
        }
    }

    pub fn status(&self, xid: Xid) -> Option<TxnStatus> {
        self.state.lock().ok().and_then(|s| s.get(&xid).copied())
    }

    /// Oldest stamp still needed to answer a live snapshot.
    pub fn oldest_active_stamp(&self) -> CommitStamp {
        let state = match self.state.lock() {
            Ok(s) => s,
            Err(_) => return CommitStamp::BOOTSTRAP,
        };
        state
            .values()
            .filter_map(|s| match s {
                TxnStatus::Committed(c) => Some(c.0),
                TxnStatus::InProgress => Some(0),
                TxnStatus::Aborted => None,
            })
            .min()
            .map(CommitStamp)
            .unwrap_or(CommitStamp::BOOTSTRAP)
    }

    /// Oldest xid still in progress; `None` when the system is quiescent.
    pub fn oldest_in_progress(&self) -> Option<Xid> {
        let state = self.state.lock().ok()?;
        state
            .iter()
            .find(|(_, s)| matches!(s, TxnStatus::InProgress))
            .map(|(x, _)| *x)
    }

    /// Forgets completed transactions below the vacuum horizon.
    ///
    /// The caller must first ensure that no persisted version or live snapshot
    /// still needs these statuses. In particular, `VersionedTable` cannot use
    /// this operation until its referencing versions have been reclaimed.
    pub fn vacuum_below(&self, horizon: Xid) -> usize {
        let mut state = match self.state.lock() {
            Ok(s) => s,
            Err(_) => return 0,
        };
        // The bootstrap xid is the identity of "wrote before any transaction
        // existed" and must survive any horizon: forgetting it would make
        // committed-at-bootstrap rows look invisible.
        let dead: Vec<Xid> = state
            .keys()
            .copied()
            .filter(|x| {
                !x.is_bootstrap() && *x < horizon && !matches!(state[x], TxnStatus::InProgress)
            })
            .collect();
        for x in &dead {
            state.remove(x);
        }
        dead.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_rejects_reused_transaction_ids() {
        let records = vec![
            LogRecord::new(1, LogKind::Begin, None, vec![]),
            LogRecord::new(1, LogKind::Commit, None, vec![]),
            LogRecord::new(1, LogKind::Begin, None, vec![]),
        ];
        assert!(TransactionTable::from_log(&records).is_err());
    }

    #[test]
    fn version_visibility_respects_both_bounds() {
        let v = VersionRange::new(CommitStamp(5), None);
        assert!(!v.visible(CommitStamp(4)), "not yet visible");
        assert!(v.visible(CommitStamp(5)), "visible at begin");
        assert!(v.visible(CommitStamp(9)));

        let deleted = v.delete_at(CommitStamp(8));
        assert!(deleted.visible(CommitStamp(7)));
        assert!(!deleted.visible(CommitStamp(8)), "invisible to the deleter");
        assert!(!deleted.visible(CommitStamp(9)));
    }

    #[test]
    fn uncommitted_version_is_never_visible() {
        let v = VersionRange::new(CommitStamp::INVALID, None);
        assert!(!v.visible(CommitStamp(1_000_000)));
    }

    #[test]
    fn xids_are_unique_and_increasing() {
        let t = TransactionTable::new();
        let a = t.begin();
        let b = t.begin();
        assert!(b > a);
        assert_eq!(t.status(a), Some(TxnStatus::InProgress));
    }

    #[test]
    fn commit_stamps_follow_commit_order_not_begin_order() {
        let t = TransactionTable::new();
        let a = t.begin();
        let b = t.begin();
        let sa = t.commit(b).unwrap();
        let sb = t.commit(a).unwrap();
        assert!(sa < sb, "b committed first so it gets the earlier stamp");
        assert_eq!(t.status(b), Some(TxnStatus::Committed(sa)));
    }

    #[test]
    fn abort_is_terminal() {
        let t = TransactionTable::new();
        let a = t.begin();
        t.abort(a).unwrap();
        assert_eq!(t.status(a), Some(TxnStatus::Aborted));
        assert!(t.commit(a).is_err());
        assert!(t.abort(a).is_ok(), "abort is idempotent");
    }

    #[test]
    fn double_commit_is_rejected() {
        let t = TransactionTable::new();
        let a = t.begin();
        t.commit(a).unwrap();
        assert!(t.commit(a).is_err());
    }

    #[test]
    fn committing_an_unknown_xid_is_rejected() {
        let t = TransactionTable::new();
        assert!(t.commit(Xid(999)).is_err());
    }

    #[test]
    fn read_snapshot_sees_everything_committed_so_far() {
        let t = TransactionTable::new();
        let a = t.begin();
        let stamp = t.commit(a).unwrap();
        let snap = t.read_snapshot();
        assert!(snap.stamp >= stamp);
    }

    #[test]
    fn bootstrap_writes_are_always_visible() {
        let v = VersionRange::new(CommitStamp::BOOTSTRAP, None);
        assert!(v.visible(CommitStamp::BOOTSTRAP));
        assert!(v.visible(CommitStamp(100)));
    }

    #[test]
    fn oldest_in_progress_tracks_open_transactions() {
        let t = TransactionTable::new();
        assert_eq!(t.oldest_in_progress(), None);
        let a = t.begin();
        let _b = t.begin();
        assert_eq!(t.oldest_in_progress(), Some(a));
        t.commit(a).unwrap();
        assert!(t.oldest_in_progress().unwrap() > a);
    }

    #[test]
    fn vacuum_keeps_in_progress_transactions() {
        let t = TransactionTable::new();
        let a = t.begin();
        let b = t.begin();
        t.commit(b).unwrap();
        let removed = t.vacuum_below(Xid(100));
        assert_eq!(removed, 1, "only the committed one is reclaimable");
        assert_eq!(t.status(a), Some(TxnStatus::InProgress));
    }
}
