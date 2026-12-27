use thiserror::Error;

pub type StoreResult<T> = Result<T, StoreError>;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("domain error: {0}")]
    Core(#[from] pigeon_core::PimCoreError),

    #[error(transparent)]
    Series(#[from] pigeon_core::recurrence::SeriesError),

    #[error("unsupported schema version {found}; max supported is {supported}")]
    UnsupportedSchemaVersion { found: i32, supported: i32 },

    #[error("writer thread disconnected")]
    WriterDisconnected,

    #[error("invalid blob path: {0}")]
    InvalidBlobPath(String),

    #[error("blob checksum mismatch: expected {expected}, actual {actual}")]
    BlobChecksumMismatch { expected: String, actual: String },

    #[error("credential vault error: {0}")]
    Keychain(String),

    #[error("entity not found: {kind} {id}")]
    NotFound { kind: &'static str, id: String },

    #[error("You can view this calendar, but not change it")]
    ReadOnlyCalendar,

    #[error("invalid state transition: {0}")]
    InvalidState(String),

    #[error("corrupt stored data: {0}")]
    CorruptData(String),
}
