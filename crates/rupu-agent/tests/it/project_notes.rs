//! Scripted provider acceptance of frozen supplied context. No accounts,
//! service processes, tools, or network are involved.
use rupu_agent::project_notes::PreparedProjectNotes;
use rupu_agent::runner::{CapturingMockProvider, ScriptedTurn};
use rupu_agent::{run_agent, AgentRunOpts, UserTurn};
use rupu_project_notes::{CreateNote, NoteSelection, ProjectNotesStore};
use rupu_providers::types::{ContentBlock, StopReason};
use rupu_transcript::{Event, JsonlReader};
use std::path::Path;

fn prepared(root: &Path) -> PreparedProjectNotes {
    let project = root.join("project");
    let global = root.join("global");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&global).unwrap();
    let store = ProjectNotesStore::new(&global, "ws_notes", &project).unwrap();
    store
        .create(CreateNote {
            note_id: "note_one".into(),
            title: "Reviewed source".into(),
            content: "SOURCE_REFERENCE_SENTINEL /src/router.rs:42".into(),
        })
        .unwrap();
    let frozen = store
        .freeze(&[NoteSelection {
            note_id: "note_one".into(),
            expected_revision: 1,
        }])
        .unwrap();
    PreparedProjectNotes::new("ses_notes", "run_notes", frozen).unwrap()
}
fn options(
    root: &Path,
    provider: CapturingMockProvider,
    notes: PreparedProjectNotes,
) -> AgentRunOpts {
    rupu_agent::grant::with_grant(
        AgentRunOpts {
            system_prompt: "Read the operator's reference data.".into(),
            prompt: UserTurn {
                message: "Review the source".into(),
                project_notes: Some(notes),
                ..Default::default()
            },
            provider: Box::new(provider),
            limits: rupu_providers::model_limits::ModelLimits::unknown(),
            recovery: Default::default(),
            permission: rupu_tools::PermissionPolicy::unattended(
                rupu_tools::PermissionMode::Readonly,
            ),
            grant: Default::default(),
            alias_scope: Default::default(),
            tool_context: rupu_tools::ToolContext {
                identity: std::sync::Arc::new(rupu_tools::RunIdentity {
                    agent: "rupu-session".into(),
                    provider: "mock".into(),
                    model: "mock-1".into(),
                    run_id: "run_notes".into(),
                    ..Default::default()
                }),
                workspace: rupu_tools::WorkspaceScope {
                    id: "ws_notes".into(),
                    path: root.join("project"),
                    ..Default::default()
                },
                ..Default::default()
            },
            pins: Default::default(),
            concerns: None,
            max_turns: 1,
            stream: rupu_agent::StreamOpts {
                no_stream: false,
                suppress_stdout: true,
                on_stream_event: None,
            },
            hooks: Default::default(),
            pause: None,
            collectors: vec![],
            transcript_path: root.join("run.jsonl"),
        },
        Some(&[]),
        &[],
    )
    .unwrap()
}
fn provider() -> CapturingMockProvider {
    CapturingMockProvider::new(vec![ScriptedTurn::AssistantText {
        text: "Read the supplied reference.".into(),
        stop: StopReason::EndTurn,
        input_tokens: 1,
        output_tokens: 1,
    }])
}
#[tokio::test]
async fn frozen_notes_reach_the_provider_once_and_keep_the_operator_prompt_separate() {
    let tmp = tempfile::tempdir().unwrap();
    let notes = prepared(tmp.path());
    let provider = provider();
    let captured = provider.captured.clone();
    run_agent(options(tmp.path(), provider, notes.clone()))
        .await
        .unwrap();
    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 1, "one scripted provider request");
    assert!(requests[0].tools.is_empty(), "the fixture has no tools");
    let input: Vec<&str> = requests[0]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(input, vec!["Review the source", notes.input.as_str()]);
    assert_eq!(
        input
            .iter()
            .filter(|text| text.contains("SOURCE_REFERENCE_SENTINEL"))
            .count(),
        1
    );
    let events: Vec<Event> = JsonlReader::iter(tmp.path().join("run.jsonl"))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let prompts: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            Event::UserMessage { content } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(prompts, vec!["Review the source"]);
    let provenance: Vec<&serde_json::Value> = events
        .iter()
        .filter_map(|event| match event {
            Event::Unknown { tag, data } if tag == "project_notes" => Some(data),
            _ => None,
        })
        .collect();
    assert_eq!(provenance.len(), 1);
    assert_eq!(
        serde_json::from_value::<PreparedProjectNotes>(provenance[0].clone()).unwrap(),
        notes
    );
    let input_events: Vec<Event> = events
        .into_iter()
        .take_while(|event| !matches!(event, Event::TurnStart { .. }))
        .collect();
    let replay = rupu_agent::replay::reconstruct_messages(&input_events).unwrap();
    assert_eq!(
        serde_json::to_value(replay).unwrap(),
        serde_json::to_value(&requests[0].messages).unwrap()
    );
}
#[tokio::test]
async fn changed_owner_or_oversize_input_never_reaches_the_provider() {
    for violation in ["run", "project", "budget"] {
        let tmp = tempfile::tempdir().unwrap();
        let mut notes = prepared(tmp.path());
        match violation {
            "run" => notes.run_id = "run_other".into(),
            "project" => {
                notes.frozen.project_id = "ws_other".into();
                for note in &mut notes.frozen.notes {
                    note.project_id = "ws_other".into();
                }
            }
            "budget" => notes.input = "x".repeat(rupu_agent::project_notes::MAX_INPUT_BYTES + 1),
            _ => unreachable!(),
        }
        let provider = provider();
        let captured = provider.captured.clone();
        assert!(
            run_agent(options(tmp.path(), provider, notes))
                .await
                .is_err(),
            "{violation}"
        );
        assert!(
            captured.lock().unwrap().is_empty(),
            "{violation}: no provider request"
        );
        let events: Vec<Event> = JsonlReader::iter(tmp.path().join("run.jsonl"))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(
            !events
                .iter()
                .any(|event| matches!(event,Event::Unknown{tag,..} if tag=="project_notes")),
            "invalid context is not recorded as prepared"
        );
    }
}
