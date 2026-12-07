//! Errors raised by the storage engine.

use std::fmt;

pub type Result<T> = std::result::Result<T, StorageError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageError {
    /// The on-disk structure is inconsistent with itself.
    Corrupt(String),
    /// A read or write touched a page id outside the file.
    PageOutOfRange {
        page: u64,
        page_count: u64,
    },
    /// A record or header field failed validation.
    Invalid(String),
    /// The requested page type does not match the slot content.
    PageTypeMismatch {
        expected: u8,
        found: u8,
    },
    /// A transaction was aborted or is not visible to this snapshot.
    NotVisible(String),
    /// A duplicate key was inserted into a unique index.
    DuplicateKey(Vec<u8>),
    /// A write attempted to modify a page pinned read-only.
    NotWritable,
    /// Operations on a closed handle.
    Closed,
    /// The operation would violate a caller-visible invariant.
    Conflict(String),
    /// Filesystem failure, stringified to keep the error type `Clone`.
    Io(String),
    /// Serialization of a structure failed.
    Encode(String),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StorageError::Corrupt(m) => write!(f, "corrupt storage: {m}"),
            StorageError::PageOutOfRange { page, page_count } => {
                write!(f, "page {page} is outside the file ({page_count} pages)")
            }
            StorageError::Invalid(m) => write!(f, "invalid: {m}"),
            StorageError::PageTypeMismatch { expected, found } => {
                write!(f, "page type mismatch: expected {expected}, found {found}")
            }
            StorageError::NotVisible(m) => write!(f, "not visible to snapshot: {m}"),
            StorageError::DuplicateKey(k) => write!(f, "duplicate key: {:?}", String::from_utf8_lossy(k)),
            StorageError::NotWritable => write!(f, "page is pinned read-only"),
            StorageError::Closed => write!(f, "handle is closed"),
            StorageError::Conflict(m) => write!(f, "write conflict: {m}"),
            StorageError::Io(m) => write!(f, "io error: {m}"),
            StorageError::Encode(m) => write!(f, "encode error: {m}"),
        }
    }
}

impl std::error::Error for StorageError {}

impl From<geon_core::GeoNError> for StorageError {
    fn from(e: geon_core::GeoNError) -> Self {
        StorageError::Invalid(e.to_string())
    }
}
