//! Write-ahead log with opportunistic batching.
//!
//! Record format (little-endian, length-prefixed so recovery can resynchronize):
//!
//! ```text
//! [len: u32][crc32c: u32][lsn: u64][xid: u64][kind: u8][page: u64][payload: len-29]
//! ```
//!
//! `len` counts the bytes after the `len` field. `crc32c` covers `lsn..end`.
//! Every record carries its own lsn, so a torn tail is detectable without a
//! separate index. Default open rejects incomplete tails and complete corrupt
//! records without changing the file; tail repair is explicitly opt-in.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use crate::checksum::crc32c;
use crate::error::{Result, StorageError};
use crate::page::{Page, PAGE_SIZE};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Lsn(pub u64);

impl Lsn {
    pub const INVALID: Lsn = Lsn(0);
    pub fn next(self) -> Lsn {
        Lsn(self.0 + 1)
    }
}

impl std::fmt::Display for Lsn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "lsn:{}", self.0)
    }
}

const HEADER_LEN: usize = 4 + 4 + 8 + 8 + 1 + 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogKind {
    /// Marks a transaction as begun (payload empty).
    Begin,
    /// Physical page image after the change.
    PageImage,
    /// Logical insert with the target page in the header.
    Insert,
    /// Logical delete identifying the page and slot bytes in the payload.
    Delete,
    /// Commit; makes every earlier record of this xid durable.
    Commit,
    /// Abort; recovery undoes the xid.
    Abort,
    /// Checkpoint marker carrying the active transaction list.
    Checkpoint,
}

impl LogKind {
    pub fn code(self) -> u8 {
        match self {
            LogKind::Begin => 1,
            LogKind::PageImage => 2,
            LogKind::Insert => 3,
            LogKind::Delete => 4,
            LogKind::Commit => 5,
            LogKind::Abort => 6,
            LogKind::Checkpoint => 7,
        }
    }

    pub fn from_code(c: u8) -> Option<Self> {
        Some(match c {
            1 => LogKind::Begin,
            2 => LogKind::PageImage,
            3 => LogKind::Insert,
            4 => LogKind::Delete,
            5 => LogKind::Commit,
            6 => LogKind::Abort,
            7 => LogKind::Checkpoint,
            _ => return None,
        })
    }

    fn has_payload(self) -> bool {
        matches!(
            self,
            LogKind::PageImage | LogKind::Insert | LogKind::Delete | LogKind::Checkpoint
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRecord {
    pub lsn: Lsn,
    pub xid: u64,
    pub kind: LogKind,
    pub page: Option<u64>,
    pub payload: Vec<u8>,
}

impl LogRecord {
    pub fn new(xid: u64, kind: LogKind, page: Option<u64>, payload: Vec<u8>) -> Self {
        LogRecord {
            lsn: Lsn::INVALID,
            xid,
            kind,
            page,
            payload,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        if !self.kind.has_payload() && !self.payload.is_empty() {
            return Err(StorageError::Encode(format!(
                "{:?} record must not carry a payload",
                self.kind
            )));
        }
        // `len` counts everything after the len field, including the checksum
        // itself. Omitting it here wrote four bytes more than the record
        // declared, so every decode read a shifted window.
        let body_len = (HEADER_LEN - 4)
            .checked_add(self.payload.len())
            .and_then(|len| u32::try_from(len).ok())
            .ok_or_else(|| StorageError::Encode("wal record too large".into()))?;
        let mut buf = Vec::with_capacity(4 + body_len as usize);
        buf.extend_from_slice(&body_len.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&self.lsn.0.to_le_bytes());
        buf.extend_from_slice(&self.xid.to_le_bytes());
        buf.push(self.kind.code());
        buf.extend_from_slice(&self.page.unwrap_or(u64::MAX).to_le_bytes());
        buf.extend_from_slice(&self.payload);
        let crc = crc32c(&buf[8..]);
        buf[4..8].copy_from_slice(&crc.to_le_bytes());
        Ok(buf)
    }

    pub fn decode(bytes: &[u8]) -> Result<(Self, usize)> {
        if bytes.len() < HEADER_LEN {
            return Err(StorageError::Corrupt(
                "wal record shorter than header".into(),
            ));
        }
        let body_len = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
        let total = 4 + body_len;
        if body_len < HEADER_LEN - 4 || bytes.len() < total {
            return Err(StorageError::Corrupt(format!(
                "wal record declares {body_len} bytes, buffer has {}",
                bytes.len()
            )));
        }
        let stored = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        if stored != crc32c(&bytes[8..total]) {
            return Err(StorageError::Corrupt("wal record checksum mismatch".into()));
        }
        let lsn = Lsn(u64::from_le_bytes(bytes[8..16].try_into().unwrap()));
        let xid = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
        let kind = LogKind::from_code(bytes[24]).ok_or_else(|| {
            StorageError::Corrupt(format!("unknown wal record kind {}", bytes[24]))
        })?;
        let page_raw = u64::from_le_bytes(bytes[25..HEADER_LEN].try_into().unwrap());
        let decoded_payload = if body_len > HEADER_LEN - 4 {
            bytes[HEADER_LEN..total].to_vec()
        } else {
            Vec::new()
        };
        Ok((
            LogRecord {
                lsn,
                xid,
                kind,
                page: if page_raw == u64::MAX {
                    None
                } else {
                    Some(page_raw)
                },
                payload: decoded_payload,
            },
            total,
        ))
    }
}

struct WalState {
    file: File,
    path: PathBuf,
    next_lsn: u64,
    durable: u64,
    buffer: Vec<u8>,
    queue: Vec<Lsn>,
    flushing: bool,
    poisoned: bool,
}

impl WalState {
    fn append(&mut self, mut record: LogRecord) -> Result<Lsn> {
        if self.poisoned {
            return Err(StorageError::Closed);
        }
        let lsn = Lsn(self.next_lsn);
        let next_lsn = self
            .next_lsn
            .checked_add(1)
            .ok_or_else(|| StorageError::Invalid("log sequence exhausted".into()))?;
        record.lsn = lsn;
        let bytes = record.encode()?;
        self.buffer.extend_from_slice(&bytes);
        self.next_lsn = next_lsn;
        Ok(lsn)
    }
}

/// Write-ahead log.
///
/// Appends are buffered; callers wait for durability with `flush_to(lsn)`.
/// A flush writes all records buffered so far. The mutex is held during I/O, so
/// this is serialized and is not a proven group-commit latency implementation.
///
/// A write or sync failure leaves the outcome uncertain and closes this handle.
/// Drop the transaction manager and buffer pool, reopen the WAL and perform
/// recovery before using the database again. Do not retry the failed commit on
/// the same handle: a complete commit record may already be present on disk.
pub struct Wal {
    manager_claimed: AtomicBool,
    state: Mutex<WalState>,
    cond: Condvar,
}

impl Wal {
    /// Opens a WAL without modifying an incomplete or corrupt tail.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_inner(path.as_ref(), false)
    }

    /// Explicitly discards an incomplete final record before opening the WAL.
    ///
    /// A corrupt length field is indistinguishable from a torn append. This
    /// operation can therefore discard committed records; preserve a backup and
    /// use it only when the caller has decided that truncation is acceptable.
    /// A complete but corrupt record is always rejected, even in repair mode.
    pub fn open_with_tail_repair(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_inner(path.as_ref(), true)
    }

    fn open_inner(path: &Path, repair_tail: bool) -> Result<Self> {
        let path = path.to_path_buf();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| StorageError::Io(format!("open wal {}: {e}", path.display())))?;
        file.sync_all()
            .map_err(|e| StorageError::Io(format!("sync wal {}: {e}", path.display())))?;
        crate::pager::sync_parent_directory(&path)?;
        let (valid_len, next_lsn) = scan_valid_prefix(&mut file)?;
        let file_len = file
            .metadata()
            .map_err(|e| StorageError::Io(format!("stat wal: {e}")))?
            .len();
        if file_len > valid_len {
            if !repair_tail {
                return Err(StorageError::Corrupt(
                    "incomplete WAL tail; explicit repair required".into(),
                ));
            }
            file.set_len(valid_len)
                .and_then(|_| file.sync_data())
                .map_err(|e| StorageError::Io(format!("repair WAL tail: {e}")))?;
        }
        file.seek(SeekFrom::End(0))
            .map_err(|e| StorageError::Io(format!("seek wal end: {e}")))?;
        Ok(Wal {
            manager_claimed: AtomicBool::new(false),
            state: Mutex::new(WalState {
                file,
                path,
                next_lsn,
                durable: next_lsn.saturating_sub(1),
                buffer: Vec::with_capacity(64 * 1024),
                queue: Vec::new(),
                flushing: false,
                poisoned: false,
            }),
            cond: Condvar::new(),
        })
    }

    pub(crate) fn claim_manager(&self) -> Result<()> {
        if self
            .manager_claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(StorageError::Conflict(
                "WAL already has a transaction manager".into(),
            ));
        }
        let result = (|| {
            let state = self.state.lock().map_err(|_| StorageError::Closed)?;
            if state.poisoned {
                return Err(StorageError::Closed);
            }
            if !state.buffer.is_empty() {
                return Err(StorageError::Conflict(
                    "reopen WAL with buffered records before creating a manager".into(),
                ));
            }
            Ok(())
        })();
        if result.is_err() {
            self.manager_claimed.store(false, Ordering::Release);
        }
        result
    }

    pub(crate) fn check_healthy(&self) -> Result<()> {
        let state = self.state.lock().map_err(|_| StorageError::Closed)?;
        if state.poisoned {
            return Err(StorageError::Closed);
        }
        Ok(())
    }

    pub(crate) fn release_manager(&self) {
        self.manager_claimed.store(false, Ordering::Release);
    }

    pub fn path(&self) -> PathBuf {
        self.state.lock().expect("wal lock").path.clone()
    }

    /// Appends a record, returning its lsn. Not durable until `flush_to`.
    pub fn append(&self, rec: LogRecord) -> Result<Lsn> {
        let mut st = self.state.lock().map_err(|_| StorageError::Closed)?;
        st.append(rec)
    }

    pub(crate) fn append_page_image(
        &self,
        xid: u64,
        page: u64,
        before: &Page,
        after: &Page,
    ) -> Result<(Lsn, Vec<u8>, Vec<u8>)> {
        let mut st = self.state.lock().map_err(|_| StorageError::Closed)?;
        let mut stamped = after.clone();
        stamped.set_lsn(st.next_lsn);
        let before = before.to_disk();
        let after = stamped.to_disk();
        let mut payload = Vec::with_capacity(PAGE_SIZE * 2);
        payload.extend_from_slice(&before);
        payload.extend_from_slice(&after);
        let lsn = st.append(LogRecord::new(xid, LogKind::PageImage, Some(page), payload))?;
        Ok((lsn, before.to_vec(), after.to_vec()))
    }

    /// Appends and makes durable in one call.
    ///
    /// On return the record is readable by a fresh file handle: `flush_to`
    /// writes the buffer and fsyncs the file, and `sync_data` guarantees the
    /// bytes are visible to `read` on every platform this targets.
    pub fn append_durable(&self, rec: LogRecord) -> Result<Lsn> {
        let lsn = self.append(rec)?;
        self.flush_to(lsn)?;
        Ok(lsn)
    }

    /// Blocks until every record with lsn <= target is on stable storage.
    ///
    /// A flush includes all records appended before it acquired the lock. I/O
    /// holds the WAL mutex and may block both appenders and other flushers.
    pub fn flush_to(&self, target: Lsn) -> Result<()> {
        let mut st = self.state.lock().map_err(|_| StorageError::Closed)?;
        if st.poisoned {
            return Err(StorageError::Closed);
        }
        if target.0 >= st.next_lsn {
            return Err(StorageError::Invalid(
                "flush target has not been appended".into(),
            ));
        }
        if st.durable >= target.0 {
            return Ok(());
        }
        st.queue.push(target);
        loop {
            if st.poisoned {
                return Err(StorageError::Closed);
            }
            if st.durable >= target.0 {
                return Ok(());
            }
            if st.flushing {
                st = self.cond.wait(st).map_err(|_| StorageError::Closed)?;
                continue;
            }

            st.flushing = true;
            // Everything appended so far goes into this write, so the watermark
            // may advance to the highest lsn that exists — not just to the lsn
            // this caller is waiting for.
            let highest = st.next_lsn.saturating_sub(1);
            st.queue.clear();
            let bytes = std::mem::take(&mut st.buffer);

            let result = st
                .file
                .seek(SeekFrom::End(0))
                .and_then(|_| st.file.write_all(&bytes))
                .and_then(|_| st.file.sync_data());

            match result {
                Ok(()) => {
                    st.durable = st.durable.max(highest);
                    st.flushing = false;
                    self.cond.notify_all();
                }
                Err(e) => {
                    // A partial write or failed fsync may have reached disk.
                    // Retrying the whole batch could append a duplicate after a
                    // torn record, making later committed records unrecoverable.
                    st.poisoned = true;
                    st.flushing = false;
                    self.cond.notify_all();
                    return Err(StorageError::Io(format!("wal commit: {e}")));
                }
            }
        }
    }

    /// Writes and fsyncs all appended records, advancing the durability watermark.
    pub fn sync(&self) -> Result<()> {
        let mut st = self.state.lock().map_err(|_| StorageError::Closed)?;
        if st.poisoned {
            return Err(StorageError::Closed);
        }
        let bytes = std::mem::take(&mut st.buffer);
        let result = st
            .file
            .seek(SeekFrom::End(0))
            .and_then(|_| st.file.write_all(&bytes))
            .and_then(|_| st.file.sync_data());
        if let Err(error) = result {
            st.poisoned = true;
            self.cond.notify_all();
            return Err(StorageError::Io(format!("wal sync: {error}")));
        }
        st.durable = st.durable.max(st.next_lsn.saturating_sub(1));
        self.cond.notify_all();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn force_next_lsn_for_test(&self, lsn: u64) {
        self.state.lock().expect("wal lock").next_lsn = lsn;
    }

    pub fn next_lsn(&self) -> Lsn {
        Lsn(self.state.lock().expect("wal lock").next_lsn)
    }

    /// Highest lsn known to be on stable storage; `Lsn::INVALID` when nothing is.
    pub fn durable_lsn(&self) -> Lsn {
        Lsn(self.state.lock().expect("wal lock").durable)
    }

    /// Reads every intact record from the start of the log.
    ///
    /// Reads through the log's own handle rather than reopening the path: a
    /// second handle has its own file position and, on the platforms this
    /// targets, its own view of recently written bytes.
    pub fn read_all(&self) -> Result<Vec<LogRecord>> {
        let mut st = self.state.lock().map_err(|_| StorageError::Closed)?;
        if st.poisoned {
            return Err(StorageError::Closed);
        }
        let result = (|| -> Result<Vec<LogRecord>> {
            st.file
                .seek(SeekFrom::Start(0))
                .map_err(|e| StorageError::Io(format!("seek wal: {e}")))?;
            let mut buf = Vec::new();
            st.file
                .read_to_end(&mut buf)
                .map_err(|e| StorageError::Io(format!("read wal: {e}")))?;
            st.file
                .seek(SeekFrom::End(0))
                .map_err(|e| StorageError::Io(format!("seek wal end: {e}")))?;
            let (records, valid_len) = decode_prefix_checked(&buf)?;
            if valid_len != buf.len() {
                return Err(StorageError::Corrupt(
                    "incomplete WAL tail while open".into(),
                ));
            }
            Ok(records)
        })();
        if result.is_err() {
            st.poisoned = true;
            self.cond.notify_all();
        }
        result
    }

    /// Refuses to truncate a nonempty log until durable checkpoint metadata exists.
    ///
    /// Transaction identities, commit stamps, version statuses and the next
    /// LSN currently depend on retaining the WAL. The current checkpoint is
    /// only a marker and does not preserve that metadata. Buffered records are
    /// also protected, even before they reach the file.
    pub fn truncate(&self) -> Result<()> {
        let mut st = self.state.lock().map_err(|_| StorageError::Closed)?;
        if st.poisoned {
            return Err(StorageError::Closed);
        }
        let len = st
            .file
            .metadata()
            .map_err(|e| StorageError::Io(format!("stat wal: {e}")))?
            .len();
        if len != 0 || !st.buffer.is_empty() || st.next_lsn != 1 {
            return Err(StorageError::Conflict(
                "cannot truncate WAL without durable checkpoint metadata".into(),
            ));
        }
        st.file
            .set_len(0)
            .map_err(|e| StorageError::Io(format!("truncate wal: {e}")))?;
        st.file
            .seek(SeekFrom::Start(0))
            .map_err(|e| StorageError::Io(format!("seek wal: {e}")))?;
        Ok(())
    }
}

/// Decodes as many whole records as the buffer contains.
///
/// This best-effort utility stops at the first invalid record. It does not
/// distinguish corruption from a torn tail and must not be used to decide
/// whether it is safe to truncate a WAL.
pub fn decode_records(buf: &[u8]) -> Vec<(LogRecord, usize)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 4 <= buf.len() {
        let body_len = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
        let total = 4 + body_len;
        // A truncated final record is the normal crash artifact: stop before it
        // rather than treating it as corruption.
        if body_len < HEADER_LEN - 4 || pos + total > buf.len() {
            break;
        }
        match LogRecord::decode(&buf[pos..pos + total]) {
            Ok((rec, used)) => {
                out.push((rec, pos));
                pos += used;
            }
            Err(_) => break,
        }
    }
    out
}

// A short final record may be a torn append. A complete record that fails
// validation must never be silently discarded: it may precede durable commits.
fn decode_prefix_checked(buf: &[u8]) -> Result<(Vec<LogRecord>, usize)> {
    let mut records = Vec::new();
    let mut pos = 0usize;
    let mut next_lsn = 1u64;
    while pos < buf.len() {
        if buf.len() - pos < 4 {
            break;
        }
        let body_len = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
        if body_len < HEADER_LEN - 4 {
            return Err(StorageError::Corrupt(format!(
                "invalid WAL record length at byte {pos}"
            )));
        }
        let total = body_len
            .checked_add(4)
            .ok_or_else(|| StorageError::Corrupt("invalid WAL length".into()))?;
        if total > buf.len() - pos {
            break;
        }
        let (record, used) = LogRecord::decode(&buf[pos..pos + total])?;
        if record.lsn.0 != next_lsn {
            return Err(StorageError::Corrupt(format!(
                "invalid WAL sequence at byte {pos}"
            )));
        }
        if !record.kind.has_payload() && !record.payload.is_empty() {
            return Err(StorageError::Corrupt(format!(
                "invalid WAL payload at byte {pos}"
            )));
        }
        next_lsn = next_lsn
            .checked_add(1)
            .ok_or_else(|| StorageError::Corrupt("WAL sequence exhausted".into()))?;
        records.push(record);
        pos += used;
    }
    Ok((records, pos))
}

fn scan_valid_prefix(file: &mut File) -> Result<(u64, u64)> {
    let mut buf = Vec::new();
    file.seek(SeekFrom::Start(0))
        .map_err(|e| StorageError::Io(format!("seek wal: {e}")))?;
    file.read_to_end(&mut buf)
        .map_err(|e| StorageError::Io(format!("read wal: {e}")))?;
    let (records, valid_len) = decode_prefix_checked(&buf)?;
    let next_lsn = match records.last() {
        Some(record) => record
            .lsn
            .0
            .checked_add(1)
            .ok_or_else(|| StorageError::Corrupt("WAL sequence exhausted".into()))?,
        None => 1,
    };
    Ok((valid_len as u64, next_lsn))
}

/// Result of replaying a log.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WalRecovery {
    pub records: usize,
    pub committed: Vec<u64>,
    pub aborted: Vec<u64>,
    pub lost: Vec<u64>,
    pub max_lsn: Lsn,
    pub torn_bytes_discarded: usize,
}

impl WalRecovery {
    pub fn is_committed(&self, xid: u64) -> bool {
        self.committed.contains(&xid)
    }
}

impl Wal {
    /// Classifies transactions from the log: those with a commit record are
    /// winners, those with an abort are self-aborted, and the rest are losers to
    /// be undone.
    pub fn analyze(&self) -> Result<WalRecovery> {
        let records = self.read_all()?;
        let mut rec = WalRecovery::default();
        for r in &records {
            rec.records += 1;
            rec.max_lsn = rec.max_lsn.max(r.lsn);
            match r.kind {
                LogKind::Commit => rec.committed.push(r.xid),
                LogKind::Abort => rec.aborted.push(r.xid),
                _ => {}
            }
        }
        for r in &records {
            if matches!(r.kind, LogKind::Begin)
                && !rec.is_committed(r.xid)
                && !rec.aborted.contains(&r.xid)
                && !rec.lost.contains(&r.xid)
            {
                rec.lost.push(r.xid);
            }
        }
        rec.committed.sort_unstable();
        rec.committed.dedup();
        rec.aborted.sort_unstable();
        rec.aborted.dedup();
        Ok(rec)
    }
}

/// Shared handle so the WAL can be used from several threads without cloning the file.
pub type SharedWal = Arc<Wal>;

impl crate::buffer::DurabilityMark for Wal {
    fn durable_lsn(&self) -> u64 {
        Wal::durable_lsn(self).0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_wal(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("geon-wal-{}-{name}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::remove_file(dir.join("wal.log"));
        dir.join("wal.log")
    }

    #[test]
    fn record_round_trips() {
        let rec = LogRecord::new(7, LogKind::Insert, Some(3), vec![1, 2, 3, 4]);
        let mut rec = rec;
        rec.lsn = Lsn(11);
        let bytes = rec.encode().unwrap();
        let (back, used) = LogRecord::decode(&bytes).unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(back, rec);
    }

    #[test]
    fn record_without_page_encodes_none() {
        let mut rec = LogRecord::new(1, LogKind::Commit, None, Vec::new());
        rec.lsn = Lsn(2);
        let bytes = rec.encode().unwrap();
        let (back, _) = LogRecord::decode(&bytes).unwrap();
        assert_eq!(back.page, None);
    }

    #[test]
    fn corrupt_byte_is_detected() {
        let mut rec = LogRecord::new(1, LogKind::Insert, Some(0), vec![9; 10]);
        rec.lsn = Lsn(1);
        let mut bytes = rec.encode().unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0x40;
        assert!(LogRecord::decode(&bytes).is_err());
    }

    #[test]
    fn payload_on_header_only_record_is_rejected() {
        let rec = LogRecord::new(1, LogKind::Commit, None, vec![1]);
        assert!(matches!(rec.encode(), Err(StorageError::Encode(_))));
    }

    #[test]
    fn appends_are_ordered_and_durable_after_flush() {
        let path = temp_wal("order");
        let wal = Wal::open(&path).unwrap();
        let a = wal
            .append(LogRecord::new(1, LogKind::Begin, None, vec![]))
            .unwrap();
        let b = wal
            .append(LogRecord::new(1, LogKind::Insert, Some(0), vec![5; 32]))
            .unwrap();
        let c = wal
            .append(LogRecord::new(1, LogKind::Commit, None, vec![]))
            .unwrap();
        assert!(a < b && b < c);
        wal.flush_to(c).unwrap();
        assert!(wal.durable_lsn() >= c);
        let all = wal.read_all().unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[1].payload, vec![5u8; 32]);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn reopen_continues_the_sequence() {
        let path = temp_wal("reopen");
        let last = {
            let wal = Wal::open(&path).unwrap();
            wal.append_durable(LogRecord::new(1, LogKind::Begin, None, vec![]))
                .unwrap();
            wal.append_durable(LogRecord::new(1, LogKind::Commit, None, vec![]))
                .unwrap()
        };
        let wal = Wal::open(&path).unwrap();
        assert_eq!(wal.durable_lsn(), last);
        let next = wal
            .append(LogRecord::new(2, LogKind::Begin, None, vec![]))
            .unwrap();
        assert!(next > last, "lsn must keep increasing across reopen");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn complete_corrupt_record_is_not_silently_truncated() {
        for corrupt_record in [0, 1, 2] {
            let path = temp_wal(&format!("full-corrupt-{corrupt_record}"));
            let wal = Wal::open(&path).unwrap();
            for xid in 1..=3 {
                wal.append_durable(LogRecord::new(xid, LogKind::Begin, None, vec![]))
                    .unwrap();
            }
            drop(wal);
            let mut bytes = std::fs::read(&path).unwrap();
            bytes[corrupt_record * HEADER_LEN + 16] ^= 0x80;
            std::fs::write(&path, &bytes).unwrap();
            assert!(matches!(Wal::open(&path), Err(StorageError::Corrupt(_))));
            assert!(matches!(
                Wal::open_with_tail_repair(&path),
                Err(StorageError::Corrupt(_))
            ));
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            std::fs::remove_file(path).ok();
        }
    }

    #[test]
    fn suspicious_length_is_not_discarded_by_default_open() {
        let path = temp_wal("corrupt-length");
        let wal = Wal::open(&path).unwrap();
        for xid in 1..=3 {
            wal.append_durable(LogRecord::new(xid, LogKind::Begin, None, vec![]))
                .unwrap();
        }
        drop(wal);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[HEADER_LEN..HEADER_LEN + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        assert!(matches!(Wal::open(&path), Err(StorageError::Corrupt(_))));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn corruption_detected_while_open_closes_the_handle() {
        let path = temp_wal("live-corruption");
        let wal = Wal::open(&path).unwrap();
        wal.append_durable(LogRecord::new(1, LogKind::Begin, None, vec![]))
            .unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[16] ^= 0x40;
        std::fs::write(&path, &bytes).unwrap();
        assert!(matches!(wal.read_all(), Err(StorageError::Corrupt(_))));
        assert!(matches!(
            wal.append(LogRecord::new(2, LogKind::Begin, None, vec![])),
            Err(StorageError::Closed)
        ));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn rejects_valid_checksum_with_nonconsecutive_lsn() {
        let path = temp_wal("invalid-sequence");
        let mut record = LogRecord::new(1, LogKind::Begin, None, vec![]);
        record.lsn = Lsn(2);
        let bytes = record.encode().unwrap();
        std::fs::write(&path, &bytes).unwrap();
        assert!(matches!(Wal::open(&path), Err(StorageError::Corrupt(_))));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn torn_tail_is_discarded_on_reopen() {
        let path = temp_wal("torn");
        let last = {
            let wal = Wal::open(&path).unwrap();
            wal.append_durable(LogRecord::new(1, LogKind::Begin, None, vec![]))
                .unwrap();
            wal.append_durable(LogRecord::new(1, LogKind::Commit, None, vec![]))
                .unwrap()
        };
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02]).unwrap();
        }
        let before = std::fs::read(&path).unwrap();
        assert!(matches!(Wal::open(&path), Err(StorageError::Corrupt(_))));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let wal = Wal::open_with_tail_repair(&path).unwrap();
        let all = wal.read_all().unwrap();
        assert_eq!(all.len(), 2, "torn bytes must not become records");
        let next = wal
            .append(LogRecord::new(9, LogKind::Begin, None, vec![]))
            .unwrap();
        assert_eq!(next, last.next());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn analyze_classifies_winners_and_losers() {
        let path = temp_wal("analyze");
        let wal = Wal::open(&path).unwrap();
        wal.append(LogRecord::new(1, LogKind::Begin, None, vec![]))
            .unwrap();
        wal.append(LogRecord::new(1, LogKind::Insert, Some(0), vec![1; 8]))
            .unwrap();
        wal.append(LogRecord::new(1, LogKind::Commit, None, vec![]))
            .unwrap();
        wal.append(LogRecord::new(2, LogKind::Begin, None, vec![]))
            .unwrap();
        wal.append(LogRecord::new(2, LogKind::Insert, Some(0), vec![2; 8]))
            .unwrap();
        wal.sync().unwrap();

        let rec = wal.analyze().unwrap();
        assert_eq!(rec.committed, vec![1]);
        assert_eq!(rec.lost, vec![2], "xid 2 never committed");
        assert_eq!(rec.records, 5);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn page_images_keep_their_assigned_lsn_under_concurrent_appends() {
        let path = temp_wal("concurrent-page-lsn");
        let wal = Arc::new(Wal::open(&path).unwrap());
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8u64)
            .map(|id| {
                let wal = wal.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let page = Page::with_type(crate::page::PageType::Heap);
                    barrier.wait();
                    for _ in 0..30 {
                        if id % 2 == 0 {
                            wal.append_page_image(id, id, &page, &page).unwrap();
                        } else {
                            wal.append(LogRecord::new(id, LogKind::Begin, None, vec![]))
                                .unwrap();
                        }
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        wal.flush_to(Lsn(wal.next_lsn().0 - 1)).unwrap();
        let records = wal.read_all().unwrap();
        assert_eq!(records.len(), 240);
        for record in records.iter().filter(|r| r.kind == LogKind::PageImage) {
            let image = Page::from_disk(&record.payload[PAGE_SIZE..]).unwrap();
            assert_eq!(image.lsn(), record.lsn.0);
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn group_commit_flushes_once_for_concurrent_callers() {
        let path = temp_wal("group");
        let wal = Arc::new(Wal::open(&path).unwrap());
        let mut handles = Vec::new();
        for t in 0..16u64 {
            let wal = wal.clone();
            handles.push(std::thread::spawn(move || {
                let lsn = wal
                    .append(LogRecord::new(t, LogKind::Insert, Some(t), vec![0; 64]))
                    .unwrap();
                wal.flush_to(lsn).unwrap();
                assert!(wal.durable_lsn() >= lsn);
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let all = wal.read_all().unwrap();
        assert_eq!(all.len(), 16);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn sync_advances_the_durability_watermark() {
        let path = temp_wal("sync-watermark");
        let wal = Wal::open(&path).unwrap();
        let lsn = wal
            .append(LogRecord::new(1, LogKind::Begin, None, vec![]))
            .unwrap();
        assert_eq!(wal.durable_lsn(), Lsn::INVALID);
        wal.sync().unwrap();
        assert_eq!(wal.durable_lsn(), lsn);
        assert_eq!(wal.read_all().unwrap().len(), 1);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn rejects_flush_target_that_was_never_appended() {
        let path = temp_wal("future-target");
        let wal = Wal::open(&path).unwrap();
        assert!(matches!(
            wal.flush_to(Lsn(1)),
            Err(StorageError::Invalid(_))
        ));
        let lsn = wal
            .append(LogRecord::new(1, LogKind::Begin, None, vec![]))
            .unwrap();
        assert!(matches!(
            wal.flush_to(Lsn(lsn.0 + 1)),
            Err(StorageError::Invalid(_))
        ));
        wal.flush_to(lsn).unwrap();
        assert_eq!(wal.read_all().unwrap().len(), 1);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn failed_flush_closes_handle_and_reopen_discards_torn_tail() {
        let path = temp_wal("flush-failure");
        let wal = Wal::open(&path).unwrap();
        wal.append_durable(LogRecord::new(1, LogKind::Begin, None, vec![]))
            .unwrap();
        let pending = wal
            .append(LogRecord::new(2, LogKind::Begin, None, vec![]))
            .unwrap();
        {
            let mut state = wal.state.lock().unwrap();
            // Model a write that persisted only a prefix, then fails.
            let prefix = state.buffer[..10].to_vec();
            state.file.seek(SeekFrom::End(0)).unwrap();
            state.file.write_all(&prefix).unwrap();
            state.file.sync_data().unwrap();
            // Replacing the handle with a read-only one makes the next write fail.
            state.file = File::open(&path).unwrap();
        }
        assert!(matches!(wal.flush_to(pending), Err(StorageError::Io(_))));
        assert!(matches!(
            wal.append(LogRecord::new(3, LogKind::Begin, None, vec![])),
            Err(StorageError::Closed)
        ));
        assert!(matches!(wal.flush_to(pending), Err(StorageError::Closed)));
        assert!(matches!(wal.sync(), Err(StorageError::Closed)));
        assert!(matches!(wal.read_all(), Err(StorageError::Closed)));
        assert!(matches!(wal.truncate(), Err(StorageError::Closed)));
        drop(wal);
        assert!(matches!(Wal::open(&path), Err(StorageError::Corrupt(_))));
        let recovered = Wal::open_with_tail_repair(&path).unwrap();
        let records = recovered.read_all().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].xid, 1);
        assert_eq!(recovered.next_lsn(), pending);
        recovered
            .append_durable(LogRecord::new(4, LogKind::Begin, None, vec![]))
            .unwrap();
        assert_eq!(recovered.read_all().unwrap().len(), 2);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn failed_flush_can_have_a_complete_commit_on_disk() {
        let path = temp_wal("uncertain-commit");
        let wal = Wal::open(&path).unwrap();
        wal.append_durable(LogRecord::new(1, LogKind::Begin, None, vec![]))
            .unwrap();
        let commit = wal
            .append(LogRecord::new(1, LogKind::Commit, None, vec![]))
            .unwrap();
        {
            let mut state = wal.state.lock().unwrap();
            let bytes = state.buffer.clone();
            state.file.seek(SeekFrom::End(0)).unwrap();
            state.file.write_all(&bytes).unwrap();
            state.file.sync_data().unwrap();
            state.file = File::open(&path).unwrap();
        }
        assert!(matches!(wal.flush_to(commit), Err(StorageError::Io(_))));
        assert!(matches!(wal.flush_to(commit), Err(StorageError::Closed)));
        drop(wal);
        let reopened = Wal::open(&path).unwrap();
        let records = reopened.read_all().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].kind, LogKind::Commit);
        assert_eq!(records[1].lsn, commit);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn failed_sync_closes_handle_instead_of_losing_buffer_silently() {
        let path = temp_wal("sync-failure");
        let wal = Wal::open(&path).unwrap();
        let pending = wal
            .append(LogRecord::new(1, LogKind::Begin, None, vec![]))
            .unwrap();
        wal.state.lock().unwrap().file = File::open(&path).unwrap();
        assert!(matches!(wal.sync(), Err(StorageError::Io(_))));
        assert!(matches!(wal.flush_to(pending), Err(StorageError::Closed)));
        assert!(matches!(
            wal.append(LogRecord::new(2, LogKind::Begin, None, vec![])),
            Err(StorageError::Closed)
        ));
        drop(wal);
        assert!(Wal::open(&path).unwrap().read_all().unwrap().is_empty());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn truncate_refuses_buffered_and_durable_records() {
        let path = temp_wal("truncate");
        let wal = Wal::open(&path).unwrap();
        wal.truncate().unwrap();
        let lsn = wal
            .append(LogRecord::new(1, LogKind::Begin, None, vec![]))
            .unwrap();
        assert!(matches!(wal.truncate(), Err(StorageError::Conflict(_))));
        wal.flush_to(lsn).unwrap();
        assert!(matches!(wal.truncate(), Err(StorageError::Conflict(_))));
        assert_eq!(wal.read_all().unwrap().len(), 1);
        drop(wal);
        let reopened = Wal::open(&path).unwrap();
        assert_eq!(reopened.read_all().unwrap().len(), 1);
        assert_eq!(reopened.next_lsn(), Lsn(lsn.0 + 1));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn decode_records_stops_at_first_bad_record() {
        let mut buf = Vec::new();
        for i in 1..=3u64 {
            let mut r = LogRecord::new(i, LogKind::Insert, Some(0), vec![i as u8; 4]);
            r.lsn = Lsn(i);
            buf.extend_from_slice(&r.encode().unwrap());
        }
        let good_lsn2 = buf.len();
        buf.truncate(good_lsn2 / 2);
        let recs = decode_records(&buf);
        assert_eq!(recs.len(), 1);
    }

    #[test]
    fn empty_log_has_no_records() {
        let path = temp_wal("empty");
        let wal = Wal::open(&path).unwrap();
        assert!(wal.read_all().unwrap().is_empty());
        assert_eq!(wal.analyze().unwrap().records, 0);
        let lsn = wal
            .append(LogRecord::new(1, LogKind::Begin, None, vec![]))
            .unwrap();
        assert_eq!(lsn, Lsn(1));
        std::fs::remove_file(&path).ok();
    }
}
