//! Project notes are instance-owned knowledge, not a provider invocation.
//! Native, operator MCP and CLI use the same revisioned domain store.
use crate::state::AppState;
use axum::{
    extract::{
        rejection::{JsonRejection, QueryRejection},
        DefaultBodyLimit, Path, Query, State,
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rupu_project_notes::{
    CreateNote, ImportNote, ImportPreview, ListNotes, NoteHistoryPage, NotePage, NoteRecord,
    NotesError, ProjectNotesStore, UpdateNote,
};
use serde::{Deserialize, Serialize};

pub const READ_FEATURE: &str = "project.notes.v1";
pub const WRITE_FEATURE: &str = "project.notes.write.v1";
pub const IMPORT_PREVIEW_FEATURE: &str = "project.notes.import_preview.v1";

#[derive(Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct HostQuery {
    pub host: Option<String>,
}
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ImportPreviewQuery {
    pub host: Option<String>,
    pub path: String,
}
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListQuery {
    pub host: Option<String>,
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "page_limit")]
    pub limit: usize,
    #[serde(default)]
    pub include_archived: bool,
    pub query: Option<String>,
}
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadQuery {
    pub host: Option<String>,
    pub revision: Option<u64>,
    pub expected_project_binding: Option<String>,
}
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoryQuery {
    pub host: Option<String>,
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "page_limit")]
    pub limit: usize,
}
fn page_limit() -> usize {
    25
}
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateBody {
    pub note_id: String,
    pub title: String,
    pub content: String,
}
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ImportBody {
    pub title: String,
    pub relative_path: String,
    pub expected_sha256: String,
    pub expected_project_binding: String,
}
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateBody {
    pub expected_revision: u64,
    pub title: String,
    pub content: String,
}
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArchiveBody {
    pub expected_revision: u64,
    pub archived: bool,
}

#[derive(Debug, Serialize)]
struct ErrorBody {
    error: String,
    code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_revision: Option<u64>,
}
#[derive(Debug)]
struct NotesApiError(StatusCode, ErrorBody);
impl NotesApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self(
            status,
            ErrorBody {
                error: message.into(),
                code,
                current_revision: None,
            },
        )
    }
}
impl IntoResponse for NotesApiError {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}
impl From<NotesError> for NotesApiError {
    fn from(error: NotesError) -> Self {
        match error {
            NotesError::InvalidInput(message) => Self::new(StatusCode::BAD_REQUEST, "invalid_input", message),
            NotesError::NotFound => Self::new(StatusCode::NOT_FOUND, "not_found", "Project note or revision was not found."),
            NotesError::Conflict { current_revision } => Self(StatusCode::CONFLICT, ErrorBody {
                error: "The project note changed. Read its current revision before saving again.".into(),
                code: "revision_conflict", current_revision: Some(current_revision),
            }),
            NotesError::AlreadyExists => Self::new(StatusCode::CONFLICT, "already_exists", "This note ID belongs to a different creation request. Read it before choosing another ID."),
            NotesError::OwnerChanged => Self::new(StatusCode::CONFLICT, "owner_changed", "The registered project binding changed. Reload the project before continuing."),
            NotesError::LimitExceeded(message) => Self::new(StatusCode::PAYLOAD_TOO_LARGE, "limit_exceeded", message),
            NotesError::Corrupt => Self::new(StatusCode::INTERNAL_SERVER_ERROR, "corrupt_store", "Project notes could not be verified. No stored content was replaced."),
            NotesError::Busy => Self::new(StatusCode::LOCKED, "busy", "Another project note change is in progress. Read back your pending change before trying again."),
            NotesError::Archived => Self::new(StatusCode::CONFLICT, "archived", "The project note is archived. Restore it before including it in new work."),
            NotesError::SourceChanged => Self::new(StatusCode::CONFLICT, "source_changed", "The import source changed. Review the current source before importing it."),
            NotesError::Io(_) => Self::new(StatusCode::SERVICE_UNAVAILABLE, "store_unavailable", "Project notes are unavailable. Read back a pending change before trying it again."),
        }
    }
}
type Result<T> = std::result::Result<T, NotesApiError>;
fn query<T>(value: std::result::Result<Query<T>, QueryRejection>) -> Result<T> {
    value.map(|Query(v)| v).map_err(|_| {
        NotesApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_query",
            "Invalid project notes query.",
        )
    })
}
fn body<T>(value: std::result::Result<Json<T>, JsonRejection>) -> Result<T> {
    value.map(|Json(v)| v).map_err(|e| {
        NotesApiError::new(
            e.status(),
            "invalid_body",
            "Invalid project note request body.",
        )
    })
}
fn local(host: Option<&str>) -> Result<()> {
    if host.is_none_or(|h| h == "local") {
        Ok(())
    } else {
        Err(NotesApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "unsupported_host",
            "Project notes are available only on the directly connected local instance.",
        ))
    }
}
fn writable(s: &AppState) -> Result<()> {
    if s.launcher.is_some() {
        Ok(())
    } else {
        Err(NotesApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "read_only",
            "This deployment exposes project notes for reading only.",
        ))
    }
}
async fn with_store<T: Send + 'static>(
    s: AppState,
    id: String,
    action: impl FnOnce(ProjectNotesStore) -> std::result::Result<T, NotesError> + Send + 'static,
) -> Result<Json<T>> {
    tokio::task::spawn_blocking(move || {
        let workspace = super::projects::load_workspace(&s, &id).map_err(|e| {
            let code = if e.0 == StatusCode::NOT_FOUND { "not_found" } else { "store_unavailable" };
            NotesApiError::new(e.0, code, "The registered project could not be loaded.")
        })?;
        if workspace.id != id {
            return Err(NotesApiError::new(StatusCode::CONFLICT, "owner_changed", "The registered project identity changed."));
        }
        let store = ProjectNotesStore::new(&s.global_dir, &id, std::path::Path::new(&workspace.path))?;
        let result = action(store);
        let current = super::projects::load_workspace(&s, &id)
            .map_err(|_| NotesApiError::new(StatusCode::CONFLICT, "owner_changed", "The registered project could not be rechecked. Read back a pending change before trying again."))?;
        if current.id != workspace.id || current.path != workspace.path {
            return Err(NotesApiError::new(StatusCode::CONFLICT, "owner_changed", "The registered project changed during this operation. A submitted change may have been saved to its original owner; do not replay it automatically."));
        }
        result.map(Json).map_err(Into::into)
    }).await.map_err(|_| NotesApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "store_unavailable", "Project notes operation could not finish. Read back a pending change before trying it again."))?
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/projects/:ws_id/note-import-preview",
            get(import_preview),
        )
        .route("/api/projects/:ws_id/notes", get(list).post(create))
        .route("/api/projects/:ws_id/notes/:note_id/import", post(import))
        .route("/api/projects/:ws_id/notes/:note_id", get(read).put(update))
        .route("/api/projects/:ws_id/notes/:note_id/history", get(history))
        .route("/api/projects/:ws_id/notes/:note_id/archive", post(archive))
        // Permit JSON escaping of a valid 64 KiB note; the domain enforces actual content bytes.
        .layer(DefaultBodyLimit::max(512 * 1024))
}
async fn import_preview(
    State(s): State<AppState>,
    Path(id): Path<String>,
    q: std::result::Result<Query<ImportPreviewQuery>, QueryRejection>,
) -> Result<Json<ImportPreview>> {
    let q = query(q)?;
    local(q.host.as_deref())?;
    with_store(s, id, move |store| store.preview_import(&q.path)).await
}
async fn list(
    State(s): State<AppState>,
    Path(id): Path<String>,
    q: std::result::Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<NotePage>> {
    let q = query(q)?;
    local(q.host.as_deref())?;
    with_store(s, id, move |store| {
        store.list(ListNotes {
            offset: q.offset,
            limit: q.limit,
            include_archived: q.include_archived,
            query: q.query,
        })
    })
    .await
}
async fn read(
    State(s): State<AppState>,
    Path((id, note)): Path<(String, String)>,
    q: std::result::Result<Query<ReadQuery>, QueryRejection>,
) -> Result<Json<NoteRecord>> {
    let q = query(q)?;
    local(q.host.as_deref())?;
    with_store(s, id, move |store| {
        if q.expected_project_binding
            .as_deref()
            .is_some_and(|b| b != store.project_binding())
        {
            return Err(NotesError::OwnerChanged);
        }
        store.read(&note, q.revision)
    })
    .await
}
async fn history(
    State(s): State<AppState>,
    Path((id, note)): Path<(String, String)>,
    q: std::result::Result<Query<HistoryQuery>, QueryRejection>,
) -> Result<Json<NoteHistoryPage>> {
    let q = query(q)?;
    local(q.host.as_deref())?;
    with_store(s, id, move |store| store.history(&note, q.offset, q.limit)).await
}
async fn create(
    State(s): State<AppState>,
    Path(id): Path<String>,
    q: std::result::Result<Query<HostQuery>, QueryRejection>,
    b: std::result::Result<Json<CreateBody>, JsonRejection>,
) -> Result<Json<NoteRecord>> {
    let q = query(q)?;
    local(q.host.as_deref())?;
    writable(&s)?;
    let b = body(b)?;
    with_store(s, id, move |store| {
        store.create(CreateNote {
            note_id: b.note_id,
            title: b.title,
            content: b.content,
        })
    })
    .await
}
async fn import(
    State(s): State<AppState>,
    Path((id, note_id)): Path<(String, String)>,
    q: std::result::Result<Query<HostQuery>, QueryRejection>,
    b: std::result::Result<Json<ImportBody>, JsonRejection>,
) -> Result<Json<NoteRecord>> {
    let q = query(q)?;
    local(q.host.as_deref())?;
    writable(&s)?;
    let b = body(b)?;
    with_store(s, id, move |store| {
        store.import(ImportNote {
            note_id,
            title: b.title,
            relative_path: b.relative_path,
            expected_sha256: b.expected_sha256,
            expected_project_binding: b.expected_project_binding,
        })
    })
    .await
}
async fn update(
    State(s): State<AppState>,
    Path((id, note)): Path<(String, String)>,
    q: std::result::Result<Query<HostQuery>, QueryRejection>,
    b: std::result::Result<Json<UpdateBody>, JsonRejection>,
) -> Result<Json<NoteRecord>> {
    let q = query(q)?;
    local(q.host.as_deref())?;
    writable(&s)?;
    let b = body(b)?;
    with_store(s, id, move |store| {
        store.update(
            &note,
            UpdateNote {
                expected_revision: b.expected_revision,
                title: b.title,
                content: b.content,
            },
        )
    })
    .await
}
async fn archive(
    State(s): State<AppState>,
    Path((id, note)): Path<(String, String)>,
    q: std::result::Result<Query<HostQuery>, QueryRejection>,
    b: std::result::Result<Json<ArchiveBody>, JsonRejection>,
) -> Result<Json<NoteRecord>> {
    let q = query(q)?;
    local(q.host.as_deref())?;
    writable(&s)?;
    let b = body(b)?;
    with_store(s, id, move |store| {
        store.set_archived(&note, b.expected_revision, b.archived)
    })
    .await
}

#[cfg(test)]
#[path = "project_notes_tests.rs"]
mod tests;
