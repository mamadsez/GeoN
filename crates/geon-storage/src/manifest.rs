//! Single-process, copy-on-write manifest snapshots for immutable segment files.
//!
//! Segment files must be completely written before publication and must never be
//! changed or removed while any snapshot may refer to them. Cloned handles
//! serialize publication; independently opened handles must not publish at the
//! same time. This store is not integrated with the catalog or transaction WAL.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::checksum::{crc32c, Crc32c};
use crate::error::{Result, StorageError};

const MAGIC: &[u8; 8] = b"GEONMAN1";
const MAX_SIZE: u64 = 16 * 1024 * 1024;
const MAX_NAME: usize = 255;
static TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// Immutable segment information captured at publication time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentMetadata {
    pub name: String,
    pub size_bytes: u64,
    pub crc32c: u32,
}

/// A complete immutable set of segment references, not a delta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestSnapshot {
    pub generation: u64,
    pub segments: Vec<SegmentMetadata>,
}

struct Inner {
    history: Vec<ManifestSnapshot>,
    poisoned: bool,
}

/// Durable manifest history in an existing directory containing `segments/`.
#[derive(Clone)]
pub struct ManifestStore {
    directory: PathBuf,
    inner: Arc<Mutex<Inner>>,
}

impl ManifestStore {
    pub fn open(directory: impl AsRef<Path>) -> Result<Self> {
        let directory = directory.as_ref().to_path_buf();
        if !directory.is_dir() || !directory.join("segments").is_dir() {
            return Err(StorageError::Invalid(
                "manifest and segments directories must exist".into(),
            ));
        }
        let history = load(&directory)?;
        Ok(Self {
            directory,
            inner: Arc::new(Mutex::new(Inner {
                history,
                poisoned: false,
            })),
        })
    }

    /// Returns the current snapshot, or the empty generation zero initially.
    pub fn current(&self) -> Result<ManifestSnapshot> {
        let inner = self.inner.lock().map_err(|_| StorageError::Closed)?;
        if inner.poisoned {
            return Err(StorageError::Closed);
        }
        Ok(inner.history.last().cloned().unwrap_or(ManifestSnapshot {
            generation: 0,
            segments: Vec::new(),
        }))
    }

    /// Returns a previously published snapshot; generation zero is always empty.
    pub fn snapshot(&self, generation: u64) -> Result<Option<ManifestSnapshot>> {
        let inner = self.inner.lock().map_err(|_| StorageError::Closed)?;
        if inner.poisoned {
            return Err(StorageError::Closed);
        }
        if generation == 0 {
            return Ok(Some(ManifestSnapshot {
                generation: 0,
                segments: Vec::new(),
            }));
        }
        Ok(inner
            .history
            .iter()
            .find(|snapshot| snapshot.generation == generation)
            .cloned())
    }

    /// Checks that all files still match the metadata in a snapshot.
    ///
    /// This is a point-in-time check, not protection against external writers.
    pub fn verify(&self, snapshot: &ManifestSnapshot) -> Result<()> {
        for segment in &snapshot.segments {
            validate_name(&segment.name)?;
            if inspect_segment(&self.directory, &segment.name)? != *segment {
                return Err(StorageError::Corrupt("segment contents changed".into()));
            }
        }
        Ok(())
    }

    /// Streams a new immutable segment to staging and atomically adds it.
    ///
    /// `name` must not already exist in the segment directory. Publication
    /// requires a matching generation, including after the stream has been
    /// written. On failure or interruption, an unreferenced staging or segment
    /// file may remain; callers must not delete files referenced by any snapshot.
    /// An I/O error may have an unknown publication outcome: reopen the store
    /// and inspect its current snapshot before deciding how to proceed.
    ///
    /// This is a single-process, one-segment byte-stream primitive, not a
    /// format-aware segmentizer or a transaction with the catalog.
    pub fn ingest_segment(
        &self,
        expected: u64,
        name: &str,
        source: impl Read,
    ) -> Result<ManifestSnapshot> {
        self.ingest_segment_with(expected, name, source, |_| Ok(()))
    }

    fn ingest_segment_with(
        &self,
        expected: u64,
        name: &str,
        mut source: impl Read,
        mut after_stage: impl FnMut(u8) -> std::io::Result<()>,
    ) -> Result<ManifestSnapshot> {
        validate_name(name)?;
        let current = self.current()?;
        if expected != current.generation {
            return Err(StorageError::Conflict("manifest generation changed".into()));
        }
        let segments_dir = self.directory.join("segments");
        let (temp, mut file) = create_staging_file(&segments_dir)?;
        let result = (|| -> Result<ManifestSnapshot> {
            let stage = |e| StorageError::Io(format!("ingest segment: {e}"));
            after_stage(1).map_err(stage)?;
            std::io::copy(&mut source, &mut file).map_err(stage)?;
            file.sync_all().map_err(stage)?;
            drop(file);
            after_stage(2).map_err(stage)?;
            // hard_link fails if the final name exists; unlike rename, it never
            // replaces a file an older snapshot may reference.
            fs::hard_link(&temp, segments_dir.join(name)).map_err(stage)?;
            after_stage(3).map_err(stage)?;
            fs::remove_file(&temp).map_err(stage)?;
            after_stage(4).map_err(stage)?;
            File::open(&segments_dir)
                .and_then(|d| d.sync_all())
                .map_err(stage)?;
            after_stage(5).map_err(stage)?;
            let mut names: Vec<String> = current.segments.into_iter().map(|s| s.name).collect();
            names.push(name.to_owned());
            let snapshot = self.publish(expected, &names)?;
            after_stage(6).map_err(stage)?;
            Ok(snapshot)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }

    /// Atomically replaces the current set if its generation matches `expected`.
    ///
    /// The caller must have finished writing the segment files in `segments/`.
    /// Each file is checksummed and synced before the manifest is published.
    /// An I/O error during publication has an unknown outcome; the handle is
    /// closed and callers must reopen to discover the current generation.
    pub fn publish(&self, expected: u64, names: &[String]) -> Result<ManifestSnapshot> {
        let mut inner = self.inner.lock().map_err(|_| StorageError::Closed)?;
        if inner.poisoned {
            return Err(StorageError::Closed);
        }
        let current = inner.history.last().map_or(0, |s| s.generation);
        if expected != current {
            return Err(StorageError::Conflict("manifest generation changed".into()));
        }
        let generation = current
            .checked_add(1)
            .ok_or_else(|| StorageError::Invalid("manifest generation exhausted".into()))?;
        let mut seen = BTreeSet::new();
        let mut segments = Vec::with_capacity(names.len());
        for name in names {
            validate_name(name)?;
            if !seen.insert(name) {
                return Err(StorageError::Invalid("duplicate manifest segment".into()));
            }
            let segment = inspect_segment(&self.directory, name)?;
            if inner
                .history
                .iter()
                .flat_map(|s| &s.segments)
                .any(|old| old.name == segment.name && old != &segment)
            {
                return Err(StorageError::Conflict(
                    "published segment was modified".into(),
                ));
            }
            segments.push(segment);
        }
        let snapshot = ManifestSnapshot {
            generation,
            segments,
        };
        let mut history = inner.history.clone();
        history.push(snapshot.clone());
        let bytes = encode(&history)?;
        // Sync directory entries for all referenced segments before publishing.
        File::open(self.directory.join("segments"))
            .and_then(|dir| dir.sync_all())
            .map_err(|e| StorageError::Io(format!("sync segments directory: {e}")))?;
        if let Err(error) = persist(&self.directory, &bytes) {
            inner.poisoned = true;
            return Err(error);
        }
        inner.history = history;
        Ok(snapshot)
    }
}

fn create_staging_file(directory: &Path) -> Result<(PathBuf, File)> {
    // '#' is forbidden in published segment names, so a staging file cannot
    // accidentally be referenced by a concurrent publisher.
    for _ in 0..1024 {
        let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = directory.join(format!(".stage#{}-{id}", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(StorageError::Io(format!("create staging file: {error}"))),
        }
    }
    Err(StorageError::Conflict(
        "cannot allocate staging file".into(),
    ))
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > MAX_NAME
        || name == "."
        || name == ".."
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(StorageError::Invalid("invalid segment name".into()));
    }
    Ok(())
}

fn inspect_segment(directory: &Path, name: &str) -> Result<SegmentMetadata> {
    let path = directory.join("segments").join(name);
    let metadata =
        fs::symlink_metadata(&path).map_err(|e| StorageError::Io(format!("stat segment: {e}")))?;
    if !metadata.file_type().is_file() {
        return Err(StorageError::Invalid(
            "segment must be a regular file".into(),
        ));
    }
    let mut file = File::open(path).map_err(|e| StorageError::Io(format!("open segment: {e}")))?;
    let mut checksum = Crc32c::new();
    let mut size = 0u64;
    let mut buffer = [0u8; 65536];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|e| StorageError::Io(format!("read segment: {e}")))?;
        if count == 0 {
            break;
        }
        size = size
            .checked_add(count as u64)
            .ok_or_else(|| StorageError::Invalid("segment too large".into()))?;
        checksum.update(&buffer[..count]);
    }
    file.sync_all()
        .map_err(|e| StorageError::Io(format!("sync segment: {e}")))?;
    Ok(SegmentMetadata {
        name: name.to_owned(),
        size_bytes: size,
        crc32c: checksum.finish(),
    })
}

fn encode(history: &[ManifestSnapshot]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&(history.len() as u64).to_le_bytes());
    for snapshot in history {
        bytes.extend_from_slice(&snapshot.generation.to_le_bytes());
        let count = u32::try_from(snapshot.segments.len())
            .map_err(|_| StorageError::Invalid("too many segments".into()))?;
        bytes.extend_from_slice(&count.to_le_bytes());
        for segment in &snapshot.segments {
            validate_name(&segment.name)?;
            bytes.extend_from_slice(&(segment.name.len() as u16).to_le_bytes());
            bytes.extend_from_slice(segment.name.as_bytes());
            bytes.extend_from_slice(&segment.size_bytes.to_le_bytes());
            bytes.extend_from_slice(&segment.crc32c.to_le_bytes());
            if bytes.len() as u64 + 4 > MAX_SIZE {
                return Err(StorageError::Invalid("manifest exceeds size limit".into()));
            }
        }
        if bytes.len() as u64 + 4 > MAX_SIZE {
            return Err(StorageError::Invalid("manifest exceeds size limit".into()));
        }
    }
    bytes.extend_from_slice(&crc32c(&bytes).to_le_bytes());
    Ok(bytes)
}

fn take<'a>(bytes: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = pos
        .checked_add(len)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| StorageError::Corrupt("truncated manifest".into()))?;
    let slice = &bytes[*pos..end];
    *pos = end;
    Ok(slice)
}

fn decode(bytes: &[u8]) -> Result<Vec<ManifestSnapshot>> {
    if bytes.len() < 20 || bytes.len() as u64 > MAX_SIZE {
        return Err(StorageError::Corrupt("invalid manifest size".into()));
    }
    let (body, checksum) = bytes.split_at(bytes.len() - 4);
    if crc32c(body) != u32::from_le_bytes(checksum.try_into().unwrap()) {
        return Err(StorageError::Corrupt("manifest checksum mismatch".into()));
    }
    let mut pos = 0;
    if take(body, &mut pos, 8)? != MAGIC {
        return Err(StorageError::Corrupt("invalid manifest format".into()));
    }
    let count = u64::from_le_bytes(take(body, &mut pos, 8)?.try_into().unwrap());
    if count > (body.len() / 12) as u64 {
        return Err(StorageError::Corrupt("invalid snapshot count".into()));
    }
    let mut history = Vec::new();
    for index in 0..count {
        let generation = u64::from_le_bytes(take(body, &mut pos, 8)?.try_into().unwrap());
        if generation != index + 1 {
            return Err(StorageError::Corrupt("invalid manifest generation".into()));
        }
        let segment_count = u32::from_le_bytes(take(body, &mut pos, 4)?.try_into().unwrap());
        if segment_count as usize > body.len() / 15 {
            return Err(StorageError::Corrupt("invalid segment count".into()));
        }
        let mut segments = Vec::new();
        let mut seen = BTreeSet::new();
        for _ in 0..segment_count {
            let len = u16::from_le_bytes(take(body, &mut pos, 2)?.try_into().unwrap()) as usize;
            let name = std::str::from_utf8(take(body, &mut pos, len)?)
                .map_err(|_| StorageError::Corrupt("segment name is not UTF-8".into()))?;
            validate_name(name)
                .map_err(|_| StorageError::Corrupt("invalid segment name".into()))?;
            if !seen.insert(name.to_owned()) {
                return Err(StorageError::Corrupt("duplicate segment name".into()));
            }
            let size_bytes = u64::from_le_bytes(take(body, &mut pos, 8)?.try_into().unwrap());
            let crc32c = u32::from_le_bytes(take(body, &mut pos, 4)?.try_into().unwrap());
            segments.push(SegmentMetadata {
                name: name.to_owned(),
                size_bytes,
                crc32c,
            });
        }
        history.push(ManifestSnapshot {
            generation,
            segments,
        });
    }
    if pos != body.len() {
        return Err(StorageError::Corrupt("trailing manifest data".into()));
    }
    Ok(history)
}

fn load(directory: &Path) -> Result<Vec<ManifestSnapshot>> {
    let mut file = match File::open(directory.join("manifest.bin")) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(StorageError::Io(format!("open manifest: {e}"))),
    };
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(MAX_SIZE + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| StorageError::Io(format!("read manifest: {e}")))?;
    decode(&bytes)
}

fn persist(directory: &Path, bytes: &[u8]) -> Result<()> {
    persist_with(directory, bytes, |_| Ok(()))
}

fn persist_with(
    directory: &Path,
    bytes: &[u8],
    mut after_stage: impl FnMut(u8) -> std::io::Result<()>,
) -> Result<()> {
    let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let temp = directory.join(format!(".manifest-{}-{id}.tmp", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        after_stage(1)?;
        file.write_all(bytes)?;
        after_stage(2)?;
        file.sync_all()?;
        after_stage(3)?;
        fs::rename(&temp, directory.join("manifest.bin"))?;
        after_stage(4)?;
        File::open(directory)?.sync_all()?;
        after_stage(5)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(|e| StorageError::Io(format!("publish manifest: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("geon-manifest-{}-{id}", std::process::id()));
            fs::create_dir(&path).unwrap();
            fs::create_dir(path.join("segments")).unwrap();
            Self(path)
        }
        fn segment(&self, name: &str, content: &[u8]) {
            fs::write(self.0.join("segments").join(name), content).unwrap();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn publishes_and_reopens_older_snapshots() {
        let f = Fixture::new();
        f.segment("a.parquet", b"abc");
        f.segment("b.parquet", b"defg");
        let store = ManifestStore::open(&f.0).unwrap();
        let first = store.publish(0, &names(&["a.parquet"])).unwrap();
        assert_eq!(first.segments[0].size_bytes, 3);
        assert_eq!(first.segments[0].crc32c, crc32c(b"abc"));
        let second = store.publish(1, &names(&["b.parquet"])).unwrap();
        drop(store);
        let reopened = ManifestStore::open(&f.0).unwrap();
        assert_eq!(reopened.current().unwrap(), second);
        assert_eq!(reopened.snapshot(1).unwrap(), Some(first));
        assert!(reopened.snapshot(3).unwrap().is_none());
        assert!(reopened.snapshot(0).unwrap().unwrap().segments.is_empty());
    }

    #[test]
    fn ingest_stream_publishes_and_preserves_old_snapshots() {
        let f = Fixture::new();
        let store = ManifestStore::open(&f.0).unwrap();
        let first = store.ingest_segment(0, "a", &b"alpha"[..]).unwrap();
        let second = store.ingest_segment(1, "b", &b"beta"[..]).unwrap();
        assert_eq!(first.segments.len(), 1);
        assert_eq!(second.segments.len(), 2);
        assert_eq!(fs::read(f.0.join("segments/a")).unwrap(), b"alpha");
        assert_eq!(fs::read(f.0.join("segments/b")).unwrap(), b"beta");
        drop(store);
        let reopened = ManifestStore::open(&f.0).unwrap();
        assert_eq!(reopened.snapshot(1).unwrap(), Some(first.clone()));
        assert_eq!(reopened.current().unwrap(), second);
        reopened.verify(&first).unwrap();
        reopened.verify(&second).unwrap();
    }

    #[test]
    fn ingest_rejects_stale_names_and_cleans_failed_streams() {
        struct BrokenReader(bool);
        impl Read for BrokenReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.0 {
                    return Err(std::io::Error::other("injected read failure"));
                }
                self.0 = true;
                buf[0] = 42;
                Ok(1)
            }
        }
        let f = Fixture::new();
        let store = ManifestStore::open(&f.0).unwrap();
        assert!(store.ingest_segment(0, "bad", BrokenReader(false)).is_err());
        assert_eq!(fs::read_dir(f.0.join("segments")).unwrap().count(), 0);
        let snapshot = store.ingest_segment(0, "data", &b"old"[..]).unwrap();
        assert!(matches!(
            store.ingest_segment(0, "stale", &b"new"[..]),
            Err(StorageError::Conflict(_))
        ));
        assert!(store.ingest_segment(1, "data", &b"new"[..]).is_err());
        assert!(store.ingest_segment(1, "../bad", &b"x"[..]).is_err());
        assert!(!f.0.join("segments/stale").exists());
        assert_eq!(fs::read(f.0.join("segments/data")).unwrap(), b"old");
        assert_eq!(store.current().unwrap(), snapshot);
    }

    #[test]
    fn concurrent_ingest_never_loses_a_published_segment() {
        use std::sync::Barrier;
        struct SynchronizedReader {
            barrier: Arc<Barrier>,
            done: bool,
        }
        impl Read for SynchronizedReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.done {
                    return Ok(0);
                }
                self.barrier.wait();
                self.done = true;
                buf[0] = b'x';
                Ok(1)
            }
        }
        let f = Fixture::new();
        let store = ManifestStore::open(&f.0).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let threads: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|name| {
                let store = store.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    store.ingest_segment(
                        0,
                        name,
                        SynchronizedReader {
                            barrier,
                            done: false,
                        },
                    )
                })
            })
            .collect();
        let outcomes: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(outcomes.iter().filter(|x| x.is_ok()).count(), 1);
        assert_eq!(
            outcomes
                .iter()
                .filter(|x| matches!(x, Err(StorageError::Conflict(_))))
                .count(),
            1
        );
        let snapshot = store.current().unwrap();
        assert_eq!(snapshot.segments.len(), 1);
        store.verify(&snapshot).unwrap();
        // Both completed files may exist: an unreferenced file is intentionally retained.
        assert!(f.0.join("segments/a").exists());
        assert!(f.0.join("segments/b").exists());
    }

    #[test]
    fn ingest_child() {
        let Ok(directory) = std::env::var("GEON_INGEST_CRASH_DIR") else {
            return;
        };
        let stage: u8 = std::env::var("GEON_INGEST_CRASH_STAGE")
            .unwrap()
            .parse()
            .unwrap();
        let store = ManifestStore::open(directory).unwrap();
        store
            .ingest_segment_with(1, "new", &b"complete"[..], |current| {
                if current == stage {
                    std::process::exit(71);
                }
                Ok(())
            })
            .unwrap();
        panic!("crash stage was not reached");
    }

    #[test]
    fn interrupted_ingest_exposes_only_complete_snapshots() {
        for stage in 1..=6 {
            let f = Fixture::new();
            let store = ManifestStore::open(&f.0).unwrap();
            store.ingest_segment(0, "old", &b"original"[..]).unwrap();
            drop(store);
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "manifest::tests::ingest_child"])
                .env("GEON_INGEST_CRASH_DIR", &f.0)
                .env("GEON_INGEST_CRASH_STAGE", stage.to_string())
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(71), "stage {stage}: {output:?}");
            let reopened = ManifestStore::open(&f.0).unwrap();
            let current = reopened.current().unwrap();
            assert_eq!(current.generation, if stage < 6 { 1 } else { 2 });
            reopened.verify(&current).unwrap();
            reopened
                .verify(&reopened.snapshot(1).unwrap().unwrap())
                .unwrap();
            if stage >= 3 {
                assert_eq!(fs::read(f.0.join("segments/new")).unwrap(), b"complete");
            }
        }
    }

    #[test]
    fn concurrent_publish_uses_compare_and_swap() {
        let f = Fixture::new();
        f.segment("a", b"a");
        let store = ManifestStore::open(&f.0).unwrap();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let store = store.clone();
                std::thread::spawn(move || store.publish(0, &names(&["a"])))
            })
            .collect();
        let successes = threads
            .into_iter()
            .map(|t| t.join().unwrap())
            .filter(Result::is_ok)
            .count();
        assert_eq!(successes, 1);
        assert_eq!(store.current().unwrap().generation, 1);
    }

    #[test]
    fn invalid_or_missing_segment_cannot_publish() {
        let f = Fixture::new();
        f.segment("a", b"a");
        let store = ManifestStore::open(&f.0).unwrap();
        for list in [names(&["missing"]), names(&["../a"]), names(&["a", "a"])] {
            assert!(store.publish(0, &list).is_err());
        }
        assert_eq!(store.current().unwrap().generation, 0);
        assert!(!f.0.join("manifest.bin").exists());
    }

    #[test]
    fn detects_segment_changes_and_refuses_to_reuse_changed_name() {
        let f = Fixture::new();
        f.segment("a", b"old");
        let store = ManifestStore::open(&f.0).unwrap();
        let snapshot = store.publish(0, &names(&["a"])).unwrap();
        store.verify(&snapshot).unwrap();
        f.segment("a", b"new");
        assert!(matches!(
            store.verify(&snapshot),
            Err(StorageError::Corrupt(_))
        ));
        assert!(matches!(
            store.publish(1, &names(&["a"])),
            Err(StorageError::Conflict(_))
        ));
        assert_eq!(store.current().unwrap(), snapshot);
    }

    #[test]
    fn corrupt_manifest_is_rejected() {
        let f = Fixture::new();
        let store = ManifestStore::open(&f.0).unwrap();
        store.publish(0, &[]).unwrap();
        let path = f.0.join("manifest.bin");
        let mut bytes = fs::read(&path).unwrap();
        bytes[10] ^= 1;
        fs::write(path, bytes).unwrap();
        assert!(matches!(
            ManifestStore::open(&f.0),
            Err(StorageError::Corrupt(_))
        ));
    }

    #[test]
    fn publication_io_failure_closes_handle() {
        let f = Fixture::new();
        let store = ManifestStore::open(&f.0).unwrap();
        fs::create_dir(f.0.join("manifest.bin")).unwrap();
        assert!(matches!(store.publish(0, &[]), Err(StorageError::Io(_))));
        assert!(matches!(store.current(), Err(StorageError::Closed)));
        assert!(matches!(store.publish(0, &[]), Err(StorageError::Closed)));
    }

    // Spawn a real child that exits at the publication boundary under test.
    // This tests process crashes, not storage-device power-loss behavior.
    #[test]
    fn publication_child() {
        let Ok(directory) = std::env::var("GEON_MANIFEST_CRASH_DIR") else {
            return;
        };
        let stage: u8 = std::env::var("GEON_MANIFEST_CRASH_STAGE")
            .unwrap()
            .parse()
            .unwrap();
        let directory = Path::new(&directory);
        let mut history = load(directory).unwrap();
        history.push(ManifestSnapshot {
            generation: 2,
            segments: Vec::new(),
        });
        let bytes = encode(&history).unwrap();
        persist_with(directory, &bytes, |current| {
            if current == stage {
                std::process::exit(70);
            }
            Ok(())
        })
        .unwrap();
        panic!("crash stage was not reached");
    }

    #[test]
    fn interrupted_publication_recovers_an_entire_snapshot() {
        for stage in 1..=5 {
            let f = Fixture::new();
            let store = ManifestStore::open(&f.0).unwrap();
            store.publish(0, &[]).unwrap();
            drop(store);
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "manifest::tests::publication_child"])
                .env("GEON_MANIFEST_CRASH_DIR", &f.0)
                .env("GEON_MANIFEST_CRASH_STAGE", stage.to_string())
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(70), "stage {stage}: {output:?}");
            let reopened = ManifestStore::open(&f.0).unwrap();
            assert_eq!(
                reopened.current().unwrap().generation,
                if stage < 4 { 1 } else { 2 }
            );
            assert!(reopened.snapshot(1).unwrap().is_some());
        }
    }

    #[test]
    fn abandoned_temporary_manifest_does_not_publish() {
        let f = Fixture::new();
        let store = ManifestStore::open(&f.0).unwrap();
        let old = store.publish(0, &[]).unwrap();
        fs::write(f.0.join(".manifest-interrupted.tmp"), b"partial").unwrap();
        drop(store);
        assert_eq!(ManifestStore::open(&f.0).unwrap().current().unwrap(), old);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_segments_are_rejected() {
        let f = Fixture::new();
        f.segment("a", b"a");
        std::os::unix::fs::symlink("a", f.0.join("segments").join("link")).unwrap();
        let store = ManifestStore::open(&f.0).unwrap();
        assert!(store.publish(0, &names(&["link"])).is_err());
    }
}
