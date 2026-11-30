//! Bounded instance-owned project notes shared by operator and agent adapters.
//!
//! Callers resolve an exact registered project before constructing a store.
//! This crate never discovers a checkout, chooses a host, creates a project,
//! sends a model request, or treats notes as instructions. All revisions and
//! the current head commit in one atomically replaced manifest.
mod disk;
mod model;
mod store;
pub use model::*;
pub use store::ProjectNotesStore;

#[derive(Debug, thiserror::Error)]
pub enum NotesError {
    #[error("Invalid project note input: {0}")]
    InvalidInput(String),
    #[error("Project note or revision was not found")]
    NotFound,
    #[error("Project note changed; current revision is {current_revision}")]
    Conflict { current_revision: u64 },
    #[error("This note ID already belongs to a different creation")]
    AlreadyExists,
    #[error("Project notes owner or project binding changed")]
    OwnerChanged,
    #[error("Project notes limit exceeded: {0}")]
    LimitExceeded(String),
    #[error("Project notes are being edited; read the current state before trying again")]
    Busy,
    #[error("Project note is archived; restore it before including it")]
    Archived,
    #[error("The selected import source changed")]
    SourceChanged,
    #[error("Project notes storage is invalid; existing data was preserved")]
    Corrupt,
    #[error("Project notes storage is unavailable: {0}")]
    Io(#[from] std::io::Error),
}
pub(crate) fn invalid(s: &str) -> NotesError {
    NotesError::InvalidInput(s.into())
}
pub(crate) fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 80
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}
pub(crate) fn hash(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}
