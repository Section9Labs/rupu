use super::tests::{fixture, prologue, write_lines, Fixture};
use super::*;
use rupu_project_notes::{CreateNote, ProjectNotesStore, UpdateNote};
use std::fs;

fn bind_records(f: &Fixture) {
    let session_path = f
        .reads
        .global
        .path
        .join("sessions")
        .join(&f.reads.owner.session_id)
        .join("session.json");
    fs::create_dir_all(session_path.parent().unwrap()).unwrap();
    fs::write(session_path, serde_json::to_vec(&json!({
        "session_id":f.reads.owner.session_id,"workspace_id":f.reads.owner.workspace_id,
        "workspace_path":f.reads.owner.workspace_path,"builtin_harness":true,"agent_name":"rupu-session"
    })).unwrap()).unwrap();
    let registry = f.reads.global.path.join("workspaces");
    fs::create_dir_all(&registry).unwrap();
    fs::write(
        registry.join(format!("{}.toml", f.reads.owner.workspace_id)),
        toml::to_string(
            &json!({"id":f.reads.owner.workspace_id,"path":f.reads.owner.workspace_path}),
        )
        .unwrap(),
    )
    .unwrap();
}
fn notes_fixture() -> Fixture {
    let mut f = fixture();
    f.reads
        .snapshot
        .allowed_reads
        .extend(["project.notes.list".into(), "project.notes.read".into()]);
    bind_records(&f);
    f
}
fn store(f: &Fixture) -> ProjectNotesStore {
    ProjectNotesStore::new(
        &f.reads.global.path,
        &f.reads.owner.workspace_id,
        &f.reads.owner.workspace_path,
    )
    .unwrap()
}
fn create(f: &Fixture) {
    store(f)
        .create(CreateNote {
            note_id: "note_review".into(),
            title: "Review boundaries".into(),
            content: "Check the recorded source before relying on a conclusion.".into(),
        })
        .unwrap();
}
fn read() -> SessionReadRequest {
    SessionReadRequest::ProjectNote {
        note_id: "note_review".into(),
        expected_revision: 1,
    }
}
fn list() -> SessionReadRequest {
    SessionReadRequest::ProjectNotes {
        offset: 0,
        limit: 25,
        query: None,
    }
}

#[test]
fn two_root_sessions_retrieve_same_project_revision_with_actual_call_owner() {
    let f = notes_fixture();
    create(&f);
    let first = f.reads.read(read(), &f.ctx).unwrap();
    assert_eq!(first["evidence"], "retrieved_note_revision");
    assert_eq!(first["content_role"], "project_context");
    assert_eq!(first["result"]["revision"], 1);
    assert_eq!(first["result"]["project_id"], "ws_owner");
    assert_eq!(
        first["result"]["content"],
        "Check the recorded source before relying on a conclusion."
    );
    assert_eq!(first["result"]["sha256"].as_str().unwrap().len(), 64);
    let mut owner = f.reads.owner.clone();
    owner.session_id = "ses_second".into();
    owner.run_id = "run_second".into();
    owner.transcript_path = f.reads.global.path.join("transcripts/run_second.jsonl");
    write_lines(
        &owner.transcript_path,
        &[prologue("run_second", "ws_owner")],
    );
    let mut ctx = f.ctx.clone();
    ctx.identity_mut().run_id = "run_second".into();
    let reads =
        SessionReads::new(f.reads.global.path.clone(), owner, f.reads.snapshot.clone()).unwrap();
    let session_path = f.reads.global.path.join("sessions/ses_second/session.json");
    fs::create_dir_all(session_path.parent().unwrap()).unwrap();
    fs::write(session_path, serde_json::to_vec(&json!({"session_id":"ses_second","workspace_id":"ws_owner",
        "workspace_path":f.reads.owner.workspace_path,"builtin_harness":true,"agent_name":"rupu-session"})).unwrap()).unwrap();
    let second = reads.read(read(), &ctx).unwrap();
    assert_eq!(second["session_id"], "ses_second");
    assert_eq!(second["run_id"], "run_second");
    assert_eq!(second["result"], first["result"]);
    let catalog = reads.read(list(), &ctx).unwrap();
    assert_eq!(catalog["evidence"], "saved_note_catalog");
    assert!(catalog["result"]["notes"][0].get("content").is_none());
    assert_eq!(catalog["result"]["notes"][0]["revision"], 1);
}

#[test]
fn stale_revision_and_archived_notes_are_not_served_as_current_context() {
    let f = notes_fixture();
    create(&f);
    store(&f)
        .update(
            "note_review",
            UpdateNote {
                expected_revision: 1,
                title: "Reviewed".into(),
                content: "New conclusion".into(),
            },
        )
        .unwrap();
    assert!(f.reads.read(read(), &f.ctx).is_err());
    let latest = SessionReadRequest::ProjectNote {
        note_id: "note_review".into(),
        expected_revision: 2,
    };
    assert_eq!(
        f.reads.read(latest.clone(), &f.ctx).unwrap()["result"]["content"],
        "New conclusion"
    );
    store(&f).set_archived("note_review", 2, true).unwrap();
    assert!(f.reads.read(latest, &f.ctx).is_err());
    assert_eq!(
        f.reads.read(list(), &f.ctx).unwrap()["result"]["notes"],
        json!([])
    );
    // Deliberate domain history still exists, but is not silently returned by a
    // current-context model read that requested an older revision.
    assert_eq!(store(&f).read("note_review", Some(1)).unwrap().revision, 1);
}

#[test]
fn reassignment_registry_rebinding_and_foreign_turn_cannot_read_old_project_notes() {
    let f = notes_fixture();
    create(&f);
    let mut foreign = f.ctx.clone();
    foreign.workspace.id = "ws_other".into();
    assert!(f.reads.read(read(), &foreign).is_err());
    foreign = f.ctx.clone();
    foreign.identity_mut().parent = Some(Default::default());
    assert!(f.reads.read(read(), &foreign).is_err());
    let session_path = f.reads.global.path.join("sessions/ses_owner/session.json");
    let original = fs::read(&session_path).unwrap();
    let mut changed: Value = serde_json::from_slice(&original).unwrap();
    changed["workspace_id"] = json!("ws_other");
    fs::write(&session_path, serde_json::to_vec(&changed).unwrap()).unwrap();
    assert!(f.reads.read(list(), &f.ctx).is_err());
    fs::write(&session_path, original).unwrap();
    fs::write(
        f.reads.global.path.join("workspaces/ws_owner.toml"),
        "id='ws_other'\npath='/tmp'\n",
    )
    .unwrap();
    assert!(f.reads.read(read(), &f.ctx).is_err());
}

#[test]
fn missing_or_linked_ownership_records_fail_without_exposing_note_content() {
    use std::os::unix::fs::symlink;
    let f = notes_fixture();
    create(&f);
    let registry = f.reads.global.path.join("workspaces/ws_owner.toml");
    let bytes = fs::read(&registry).unwrap();
    fs::remove_file(&registry).unwrap();
    assert!(f.reads.read(read(), &f.ctx).is_err());
    let foreign = f._tmp.path().join("foreign.toml");
    fs::write(&foreign, bytes).unwrap();
    symlink(&foreign, &registry).unwrap();
    assert!(f.reads.read(read(), &f.ctx).is_err());
    fs::remove_file(&registry).unwrap();
    bind_records(&f);
    let path = f.reads.global.path.join("sessions/ses_owner/session.json");
    fs::write(
        path,
        b"{\"session_id\":\"ses_owner\",\"session_id\":\"ses_other\"}",
    )
    .unwrap();
    assert!(f.reads.read(list(), &f.ctx).is_err());
}

#[test]
fn maximum_note_content_remains_readable_when_json_escaping_expands_it() {
    let f = notes_fixture();
    let content = "\u{0001}".repeat(rupu_project_notes::MAX_NOTE_BYTES);
    store(&f)
        .create(CreateNote {
            note_id: "note_review".into(),
            title: "Escaped text".into(),
            content: content.clone(),
        })
        .unwrap();
    let output = f.reads.read(read(), &f.ctx).unwrap();
    assert_eq!(output["result"]["content"], content);
    let serialized = serde_json::to_vec(&output).unwrap();
    assert!(serialized.len() > MAX_OUTPUT);
    assert!(serialized.len() <= 512 * 1024);
}
