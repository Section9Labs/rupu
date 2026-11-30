//! Shared project-note operations use the HTTP handlers and one domain store.
use super::{op, OpSpec};
use crate::api::project_notes;
use http::Method;

pub(super) fn ops() -> Vec<OpSpec> {
    vec![
        op("projects.notes.preview_import", Method::GET, "/api/projects/:ws_id/note-import-preview",
            "Review exact bytes and ownership before explicitly importing a project memory file.\n\nLocal instance only. path must be a regular UTF-8 file under .rupu/memory, at most 64 KiB. Returns project_id, project_binding, relative_path, content, sha256 and content_bytes. Keep the exact hash and binding for a separate import request. Reading performs no import, note creation or model call.")
            .query::<project_notes::ImportPreviewQuery>(),
        op("projects.notes.list", Method::GET, "/api/projects/:ws_id/notes",
            "List a bounded page of shared notes in one registered project.\n\nLocal instance only. offset defaults to 0, limit to 25 (maximum 50); query filters titles/content and include_archived includes reversible archives. Returns project_id, notes, next_offset and total. Notes existing in storage does not imply a model read them.")
            .query::<project_notes::ListQuery>(),
        op("projects.notes.get", Method::GET, "/api/projects/:ws_id/notes/:note_id",
            "Read a shared project note or one retained revision.\n\nLocal instance only. Omit revision for the current head. Optional expected_project_binding guards import-recovery readback against project reassignment. Returns exact project/note identity, title, content, revision, content sha256, archived state and authored/imported provenance. Read old revisions explicitly; do not treat them as current.")
            .query::<project_notes::ReadQuery>(),
        op("projects.notes.history", Method::GET, "/api/projects/:ws_id/notes/:note_id/history",
            "Read a bounded page of a project note's retained revision summaries.\n\nLocal instance only. offset defaults to 0, limit to 25 (maximum 50). Returns project_id, note_id, revisions, next_offset and total. Exact revision contents are available through projects.notes.get; browsing never starts work.")
            .query::<project_notes::HistoryQuery>(),
        op("projects.notes.create", Method::POST, "/api/projects/:ws_id/notes",
            "Create a shared project note with a caller-retained creation identity.\n\nSupply note_id, title and content. Keep the ID and exact initial payload for uncertain outcomes: an identical create returns its original revision even if later edited. A different payload using that ID conflicts. No session, workflow or provider turn is started.")
            .query::<project_notes::HostQuery>().body::<project_notes::CreateBody>().idempotent(),
        op("projects.notes.import", Method::POST, "/api/projects/:ws_id/notes/:note_id/import",
            "Import an explicitly reviewed project memory file into shared notes.\n\nSupply note_id, title, relative_path under .rupu/memory, expected_sha256 of its exact UTF-8 bytes and expected_project_binding from the reviewed preview. Changed or unsafe sources fail; original files are not modified. Keep the creation identity for readback after uncertain delivery. No automatic import or model invocation occurs.")
            .query::<project_notes::HostQuery>().body::<project_notes::ImportBody>(),
        op("projects.notes.update", Method::PUT, "/api/projects/:ws_id/notes/:note_id",
            "Save a new project-note revision without overwriting concurrent edits.\n\nSupply expected_revision, title and content. A changed head returns HTTP409 revision_conflict with current_revision; preserve your draft and read back before another deliberate attempt. Prior revisions and original import provenance remain retained.")
            .query::<project_notes::HostQuery>().body::<project_notes::UpdateBody>(),
        op("projects.notes.archive", Method::POST, "/api/projects/:ws_id/notes/:note_id/archive",
            "Archive or restore a project note with a checked head revision.\n\nSupply expected_revision and archived:true to archive, false to restore. This reversible change preserves identity and history. A conflict requires current readback, never automatic replay. Existing recorded turns remain unchanged.")
            .query::<project_notes::HostQuery>().body::<project_notes::ArchiveBody>(),
    ]
}
