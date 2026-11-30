use serde::{Deserialize, Serialize};

pub const MAX_NOTE_BYTES: usize = 64 * 1024;
pub const MAX_NOTES: usize = 256;
pub const MAX_REVISIONS: usize = 128;
pub const MAX_PROJECT_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_PAGE: usize = 50;
pub const MAX_FROZEN_NOTES: usize = 16;
pub const MAX_FROZEN_BYTES: usize = 128 * 1024;

/// Original source, not a claim that current content still matches an import.
/// Authored records do not invent an operator identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum NoteSource {
    Authored,
    Imported { path: String, sha256: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteRecord {
    pub project_id: String,
    pub note_id: String,
    pub title: String,
    pub content: String,
    pub revision: u64,
    pub sha256: String,
    pub archived: bool,
    pub created_at: String,
    pub updated_at: String,
    pub source: NoteSource,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteSummary {
    pub project_id: String,
    pub note_id: String,
    pub title: String,
    pub revision: u64,
    pub sha256: String,
    pub archived: bool,
    pub created_at: String,
    pub updated_at: String,
    pub source: NoteSource,
    pub content_bytes: usize,
}
impl From<&NoteRecord> for NoteSummary {
    fn from(n: &NoteRecord) -> Self {
        Self {
            project_id: n.project_id.clone(),
            note_id: n.note_id.clone(),
            title: n.title.clone(),
            revision: n.revision,
            sha256: n.sha256.clone(),
            archived: n.archived,
            created_at: n.created_at.clone(),
            updated_at: n.updated_at.clone(),
            source: n.source.clone(),
            content_bytes: n.content.len(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateNote {
    pub note_id: String,
    pub title: String,
    pub content: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateNote {
    pub expected_revision: u64,
    pub title: String,
    pub content: String,
}
/// Import only an explicitly reviewed file inside the registered project's
/// `.rupu/memory` directory. The expected hash guards the operator's selection.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportNote {
    pub expected_project_binding: String,
    pub note_id: String,
    pub title: String,
    pub relative_path: String,
    pub expected_sha256: String,
}
/// Exact reviewed source bytes, never reconstructed lines. Import must echo
/// both this project binding and SHA-256 before any note can be created.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportPreview {
    pub project_id: String,
    pub project_binding: String,
    pub relative_path: String,
    pub content: String,
    pub sha256: String,
    pub content_bytes: usize,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListNotes {
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub include_archived: bool,
    #[serde(default)]
    pub query: Option<String>,
}
fn default_limit() -> usize {
    25
}
impl Default for ListNotes {
    fn default() -> Self {
        Self {
            offset: 0,
            limit: default_limit(),
            include_archived: false,
            query: None,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NotePage {
    pub project_id: String,
    pub notes: Vec<NoteSummary>,
    pub next_offset: Option<usize>,
    pub total: usize,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NoteHistoryPage {
    pub project_id: String,
    pub note_id: String,
    pub revisions: Vec<NoteSummary>,
    pub next_offset: Option<usize>,
    pub total: usize,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteSelection {
    pub note_id: String,
    pub expected_revision: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenNotes {
    pub project_id: String,
    /// SHA-256 of the canonical project path at retrieval. A path alone is not
    /// an instance identity; callers retain their endpoint/host ownership too.
    pub project_binding: String,
    pub notes: Vec<NoteRecord>,
    pub total_bytes: usize,
}
