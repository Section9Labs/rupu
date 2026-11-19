//! Real disposable note storage and the existing queue/turn contracts; no
//! provider, process, environment or production workspace is used here.
use super::tests::idle_dense_session;
use super::*;
use rupu_project_notes::{CreateNote, UpdateNote};
use rupu_runtime::session_notes::{ProjectNoteRef, ProjectNotesInput};

fn fixture() -> (
    tempfile::TempDir,
    PathBuf,
    SessionRecord,
    rupu_project_notes::ProjectNotesStore,
    ProjectNotesInput,
) {
    let tmp = tempfile::tempdir().unwrap();
    let (global, mut session) = idle_dense_session(&tmp, "ses_notes");
    let registry = rupu_workspace::WorkspaceStore {
        root: global.join("workspaces"),
    };
    let project = rupu_workspace::register(&registry, &session.workspace_path).unwrap();
    session.workspace_id = project.id.clone();
    session.workspace_path = PathBuf::from(project.path);
    let store = project_notes_store(&global, &session).unwrap();
    store
        .create(CreateNote {
            note_id: "note_one".into(),
            title: "Reviewed source".into(),
            content: "Original reviewed context".into(),
        })
        .unwrap();
    let input = ProjectNotesInput {
        project_id: session.workspace_id.clone(),
        notes: vec![ProjectNoteRef {
            note_id: "note_one".into(),
            expected_revision: 1,
        }],
    };
    (tmp, global, session, store, input)
}
#[test]
fn frozen_notes_survive_later_edits_without_changing_the_accepted_turn() {
    let (_tmp, global, session, store, input) = fixture();
    let frozen = prepare_project_notes(&global, &session, Some(&input))
        .unwrap()
        .unwrap();
    store
        .update(
            "note_one",
            UpdateNote {
                expected_revision: 1,
                title: "Revised source".into(),
                content: "New context".into(),
            },
        )
        .unwrap();
    assert!(
        prepare_project_notes(&global, &session, Some(&input)).is_err(),
        "new stale selection is rejected"
    );
    validate_frozen_project_notes(&global, &session, &frozen).unwrap();
    assert_eq!(frozen.notes[0].content, "Original reviewed context");
    let request = SessionTurnRequest {
        project_notes: Some(frozen.clone()),
        managed_ownership_recorded: false,
        managed_owner: None,
        version: 6,
        request_id: "req_notes".into(),
        run_id: "run_notes".into(),
        prompt: "Review".into(),
        transcript_path: session.transcripts_dir.join("run_notes.jsonl"),
        enqueued_at: Utc::now(),
        compact: false,
        operator_skills: vec![],
    };
    assert_eq!(request.written_version(), 6);
    let parsed = ClaimedTurn::parse(&serde_json::to_vec(&request).unwrap()).unwrap();
    let ClaimedTurn::Request(parsed) = parsed else {
        panic!("supported request")
    };
    assert_eq!(
        parsed.turn_args(&session.session_id).project_notes,
        Some(frozen)
    );
    let mut older = request.clone();
    older.version = 5;
    assert!(ClaimedTurn::parse(&serde_json::to_vec(&older).unwrap()).is_err());
    older.project_notes = None;
    assert_eq!(older.written_version(), 1);
    older.managed_ownership_recorded = true;
    assert_eq!(older.written_version(), 5);
}
#[test]
fn old_project_selection_and_binding_change_are_refused_before_admission() {
    let (tmp, global, mut session, _store, input) = fixture();
    let frozen = prepare_project_notes(&global, &session, Some(&input))
        .unwrap()
        .unwrap();
    let other = tmp.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let project = rupu_workspace::register(
        &rupu_workspace::WorkspaceStore {
            root: global.join("workspaces"),
        },
        &other,
    )
    .unwrap();
    session.workspace_id = project.id;
    session.workspace_path = PathBuf::from(project.path);
    assert!(prepare_project_notes(&global, &session, Some(&input)).is_err());
    assert!(validate_frozen_project_notes(&global, &session, &frozen).is_err());
    assert!(prepare_project_notes(&global, &session, None)
        .unwrap()
        .is_none());
    assert!(!global
        .join("sessions")
        .join(&session.session_id)
        .join("queue")
        .exists());
}
#[test]
fn selection_parser_rejects_invalid_json_and_oversize_arguments() {
    assert!(parse_project_notes("{}").is_err());
    assert!(parse_project_notes(&" ".repeat(4097)).is_err());
    assert!(parse_project_notes(
        r#"{"project_id":"ws_1","notes":[{"note_id":"note_1","expected_revision":0}]}"#
    )
    .is_err());
}
