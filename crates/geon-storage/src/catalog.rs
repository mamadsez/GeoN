//! Persistent single-process table catalog.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::checksum::crc32c;
use crate::error::{Result, StorageError};

const MAGIC: &[u8; 8] = b"GEONCAT1";
const MAX_SIZE: u64 = 16 * 1024 * 1024;
const MAX_NAME: usize = 255;
static TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// Persistent metadata for a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableMetadata {
    pub id: u64,
    pub schema: String,
    pub name: String,
    pub srid: Option<i32>,
}

#[derive(Clone)]
struct State {
    next_id: u64,
    tables: BTreeMap<(String, String), TableMetadata>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            next_id: 1,
            tables: BTreeMap::new(),
        }
    }
}

struct Inner {
    state: State,
    poisoned: bool,
}

/// Atomic catalog handle; clones serialize writes through the same lock.
///
/// Independently opened handles must not write to the same directory concurrently.
#[derive(Clone)]
pub struct Catalog {
    directory: PathBuf,
    inner: Arc<Mutex<Inner>>,
}

impl Catalog {
    /// Opens a catalog in an existing directory.
    pub fn open(directory: impl AsRef<Path>) -> Result<Self> {
        let directory = directory.as_ref().to_path_buf();
        if !directory.is_dir() {
            return Err(StorageError::Invalid(
                "catalog directory does not exist".into(),
            ));
        }
        let state = load(&directory)?;
        Ok(Self {
            directory,
            inner: Arc::new(Mutex::new(Inner {
                state,
                poisoned: false,
            })),
        })
    }

    /// Creates a table and durably publishes its metadata.
    pub fn create_table(
        &self,
        schema: &str,
        name: &str,
        srid: Option<i32>,
    ) -> Result<TableMetadata> {
        validate_name(schema)?;
        validate_name(name)?;
        let mut inner = self.inner.lock().map_err(|_| StorageError::Closed)?;
        if inner.poisoned {
            return Err(StorageError::Closed);
        }
        let key = (schema.to_owned(), name.to_owned());
        if inner.state.tables.contains_key(&key) {
            return Err(StorageError::Conflict(format!(
                "table {schema}.{name} already exists"
            )));
        }
        let mut next = inner.state.clone();
        let table = TableMetadata {
            id: next.next_id,
            schema: schema.to_owned(),
            name: name.to_owned(),
            srid,
        };
        next.next_id = next
            .next_id
            .checked_add(1)
            .ok_or_else(|| StorageError::Invalid("table ids exhausted".into()))?;
        next.tables.insert(key, table.clone());
        self.publish(&mut inner, next)?;
        Ok(table)
    }

    /// Removes a table from the catalog.
    pub fn drop_table(&self, schema: &str, name: &str) -> Result<bool> {
        let mut inner = self.inner.lock().map_err(|_| StorageError::Closed)?;
        if inner.poisoned {
            return Err(StorageError::Closed);
        }
        let mut next = inner.state.clone();
        if next
            .tables
            .remove(&(schema.to_owned(), name.to_owned()))
            .is_none()
        {
            return Ok(false);
        }
        self.publish(&mut inner, next)?;
        Ok(true)
    }

    /// Returns metadata for a named table.
    pub fn table(&self, schema: &str, name: &str) -> Result<Option<TableMetadata>> {
        let inner = self.inner.lock().map_err(|_| StorageError::Closed)?;
        if inner.poisoned {
            return Err(StorageError::Closed);
        }
        Ok(inner
            .state
            .tables
            .get(&(schema.to_owned(), name.to_owned()))
            .cloned())
    }

    /// Lists tables in schema and name order.
    pub fn tables(&self) -> Result<Vec<TableMetadata>> {
        let inner = self.inner.lock().map_err(|_| StorageError::Closed)?;
        if inner.poisoned {
            return Err(StorageError::Closed);
        }
        Ok(inner.state.tables.values().cloned().collect())
    }

    fn publish(&self, inner: &mut Inner, next: State) -> Result<()> {
        match persist(&self.directory, &next) {
            Ok(()) => {
                inner.state = next;
                Ok(())
            }
            Err(error) => {
                match load(&self.directory) {
                    Ok(state) => inner.state = state,
                    Err(_) => inner.poisoned = true,
                }
                Err(error)
            }
        }
    }
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > MAX_NAME || name.chars().any(char::is_control) {
        return Err(StorageError::Invalid("invalid catalog name".into()));
    }
    Ok(())
}

fn encode(state: &State) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&state.next_id.to_le_bytes());
    let count = u32::try_from(state.tables.len())
        .map_err(|_| StorageError::Invalid("too many catalog tables".into()))?;
    bytes.extend_from_slice(&count.to_le_bytes());
    for table in state.tables.values() {
        bytes.extend_from_slice(&table.id.to_le_bytes());
        for name in [&table.schema, &table.name] {
            validate_name(name)?;
            bytes.extend_from_slice(&(name.len() as u16).to_le_bytes());
            bytes.extend_from_slice(name.as_bytes());
        }
        match table.srid {
            Some(srid) => {
                bytes.push(1);
                bytes.extend_from_slice(&srid.to_le_bytes());
            }
            None => bytes.push(0),
        }
        if bytes.len() as u64 + 4 > MAX_SIZE {
            return Err(StorageError::Invalid("catalog exceeds size limit".into()));
        }
    }
    bytes.extend_from_slice(&crc32c(&bytes).to_le_bytes());
    Ok(bytes)
}

fn take<'a>(bytes: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = pos
        .checked_add(len)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| StorageError::Corrupt("truncated catalog".into()))?;
    let value = &bytes[*pos..end];
    *pos = end;
    Ok(value)
}

fn decode(bytes: &[u8]) -> Result<State> {
    if bytes.len() < 24 || bytes.len() as u64 > MAX_SIZE {
        return Err(StorageError::Corrupt("invalid catalog size".into()));
    }
    let (body, checksum) = bytes.split_at(bytes.len() - 4);
    let expected = u32::from_le_bytes(checksum.try_into().unwrap());
    if crc32c(body) != expected {
        return Err(StorageError::Corrupt("catalog checksum mismatch".into()));
    }
    let mut pos = 0;
    if take(body, &mut pos, 8)? != MAGIC {
        return Err(StorageError::Corrupt("invalid catalog format".into()));
    }
    let next_id = u64::from_le_bytes(take(body, &mut pos, 8)?.try_into().unwrap());
    let count = u32::from_le_bytes(take(body, &mut pos, 4)?.try_into().unwrap());
    if count as usize > body.len() / 13 {
        return Err(StorageError::Corrupt("invalid catalog table count".into()));
    }
    let mut state = State {
        next_id,
        tables: BTreeMap::new(),
    };
    let mut ids = BTreeSet::new();
    for _ in 0..count {
        let id = u64::from_le_bytes(take(body, &mut pos, 8)?.try_into().unwrap());
        let mut read_name = || -> Result<String> {
            let len = u16::from_le_bytes(take(body, &mut pos, 2)?.try_into().unwrap()) as usize;
            let value = std::str::from_utf8(take(body, &mut pos, len)?)
                .map_err(|_| StorageError::Corrupt("catalog name is not UTF-8".into()))?;
            validate_name(value)
                .map_err(|_| StorageError::Corrupt("invalid catalog name".into()))?;
            Ok(value.to_owned())
        };
        let schema = read_name()?;
        let name = read_name()?;
        let srid = match take(body, &mut pos, 1)?[0] {
            0 => None,
            1 => Some(i32::from_le_bytes(
                take(body, &mut pos, 4)?.try_into().unwrap(),
            )),
            _ => return Err(StorageError::Corrupt("invalid catalog SRID".into())),
        };
        if id == 0 || id >= next_id || !ids.insert(id) {
            return Err(StorageError::Corrupt("invalid catalog table id".into()));
        }
        let table = TableMetadata {
            id,
            schema: schema.clone(),
            name: name.clone(),
            srid,
        };
        if state.tables.insert((schema, name), table).is_some() {
            return Err(StorageError::Corrupt("duplicate catalog table".into()));
        }
    }
    if pos != body.len() || next_id == 0 {
        return Err(StorageError::Corrupt("invalid catalog contents".into()));
    }
    Ok(state)
}

fn load(directory: &Path) -> Result<State> {
    let path = directory.join("catalog.bin");
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(State::default()),
        Err(error) => return Err(StorageError::Io(format!("open catalog: {error}"))),
    };
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(MAX_SIZE + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| StorageError::Io(format!("read catalog: {error}")))?;
    decode(&bytes)
}

fn persist(directory: &Path, state: &State) -> Result<()> {
    let bytes = encode(state)?;
    let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let temp = directory.join(format!(".catalog-{}-{id}.tmp", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&temp, directory.join("catalog.bin"))?;
        File::open(directory)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(|error| StorageError::Io(format!("publish catalog: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory() -> PathBuf {
        let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("geon-catalog-{}-{id}", std::process::id()));
        fs::create_dir(&path).unwrap();
        path
    }

    #[test]
    fn metadata_survives_reopen_and_ids_are_not_reused() {
        let dir = directory();
        let catalog = Catalog::open(&dir).unwrap();
        let first = catalog.create_table("public", "roads", Some(4326)).unwrap();
        catalog.create_table("public", "places", None).unwrap();
        assert!(catalog.drop_table("public", "roads").unwrap());
        drop(catalog);
        let catalog = Catalog::open(&dir).unwrap();
        assert!(catalog.table("public", "roads").unwrap().is_none());
        assert_eq!(
            catalog.table("public", "places").unwrap().unwrap().srid,
            None
        );
        assert!(catalog.create_table("public", "roads", None).unwrap().id > first.id);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_duplicates_and_invalid_names() {
        let dir = directory();
        let catalog = Catalog::open(&dir).unwrap();
        catalog.create_table("public", "roads", Some(4326)).unwrap();
        assert!(catalog.create_table("public", "roads", None).is_err());
        assert!(catalog.create_table("public", "", None).is_err());
        assert_eq!(catalog.tables().unwrap().len(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn checksum_rejects_corruption() {
        let dir = directory();
        let catalog = Catalog::open(&dir).unwrap();
        catalog.create_table("public", "roads", None).unwrap();
        let path = dir.join("catalog.bin");
        let mut bytes = fs::read(&path).unwrap();
        bytes[10] ^= 1;
        fs::write(path, bytes).unwrap();
        assert!(matches!(Catalog::open(&dir), Err(StorageError::Corrupt(_))));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn abandoned_temporary_file_is_ignored() {
        let dir = directory();
        let catalog = Catalog::open(&dir).unwrap();
        let table = catalog.create_table("public", "roads", Some(3857)).unwrap();
        fs::write(dir.join(".catalog-abandoned.tmp"), b"partial").unwrap();
        drop(catalog);
        assert_eq!(
            Catalog::open(&dir)
                .unwrap()
                .table("public", "roads")
                .unwrap(),
            Some(table)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cloned_handles_serialize_concurrent_creates() {
        let dir = directory();
        let catalog = Catalog::open(&dir).unwrap();
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let catalog = catalog.clone();
                std::thread::spawn(move || catalog.create_table("public", &format!("t{i}"), None))
            })
            .collect();
        for thread in threads {
            thread.join().unwrap().unwrap();
        }
        drop(catalog);
        assert_eq!(Catalog::open(&dir).unwrap().tables().unwrap().len(), 8);
        fs::remove_dir_all(dir).unwrap();
    }
}
