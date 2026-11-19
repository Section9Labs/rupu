use rupu_project_notes::*;
use std::{fs, path::PathBuf};
use tempfile::TempDir;

struct Fixture {
    _root: TempDir,
    home: PathBuf,
    project: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let project = root.path().join("project");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&project).unwrap();
        Self {
            _root: root,
            home,
            project,
        }
    }
    fn store(&self) -> ProjectNotesStore {
        ProjectNotesStore::new(&self.home, "ws_one", &self.project).unwrap()
    }
    fn manifest(&self) -> PathBuf {
        self.home.join("project-notes/ws_one/notes.json")
    }
}
fn create(id: &str, content: &str) -> CreateNote {
    CreateNote {
        note_id: id.into(),
        title: "Architecture".into(),
        content: content.into(),
    }
}
fn select(id: &str, revision: u64) -> NoteSelection {
    NoteSelection {
        note_id: id.into(),
        expected_revision: revision,
    }
}
fn sha(content: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(content.as_bytes()))
}

#[test]
fn read_only_empty_store_has_no_files() {
    let f = Fixture::new();
    let s = f.store();
    assert!(s.list(ListNotes::default()).unwrap().notes.is_empty());
    assert!(matches!(s.read("n1", None), Err(NotesError::NotFound)));
    assert!(s.freeze(&[]).unwrap().notes.is_empty());
    assert_eq!(fs::read_dir(&f.home).unwrap().count(), 0);
}
#[test]
fn create_replay_is_durable_and_does_not_resurrect() {
    let f = Fixture::new();
    let s = f.store();
    let first = s.create(create("n1", "original")).unwrap();
    let second = s
        .update(
            "n1",
            UpdateNote {
                expected_revision: 1,
                title: "Revised".into(),
                content: "new".into(),
            },
        )
        .unwrap();
    let archived = s.set_archived("n1", 2, true).unwrap();
    assert_eq!(archived.revision, 3);
    drop(s);
    let s = f.store();
    assert_eq!(s.create(create("n1", "original")).unwrap(), first);
    assert_eq!(s.read("n1", None).unwrap(), archived);
    assert_eq!(s.read("n1", Some(2)).unwrap(), second);
    assert!(matches!(
        s.create(create("n1", "different")),
        Err(NotesError::AlreadyExists)
    ));
    assert_eq!(s.history("n1", 0, 50).unwrap().total, 3);
}
#[test]
fn mutations_are_revision_checked_idempotent_and_reversible() {
    let f = Fixture::new();
    let s = f.store();
    s.create(create("n1", "a")).unwrap();
    let update = UpdateNote {
        expected_revision: 1,
        title: "Second".into(),
        content: "b".into(),
    };
    let second = s.update("n1", update.clone()).unwrap();
    assert_eq!(s.update("n1", update).unwrap(), second);
    assert!(matches!(
        s.update(
            "n1",
            UpdateNote {
                expected_revision: 1,
                title: "Conflict".into(),
                content: "c".into()
            }
        ),
        Err(NotesError::Conflict {
            current_revision: 2
        })
    ));
    let third = s.set_archived("n1", 2, true).unwrap();
    assert_eq!(s.set_archived("n1", 2, true).unwrap(), third);
    assert!(s.list(ListNotes::default()).unwrap().notes.is_empty());
    assert!(matches!(s.read_current("n1", 3), Err(NotesError::Archived)));
    assert!(matches!(
        s.update(
            "n1",
            UpdateNote {
                expected_revision: 3,
                title: "No".into(),
                content: "no".into()
            }
        ),
        Err(NotesError::Archived)
    ));
    let restored = s.set_archived("n1", 3, false).unwrap();
    assert_eq!(restored.revision, 4);
    assert!(!restored.archived);
    assert!(!s.read("n1", Some(2)).unwrap().archived);
    assert!(s.read("n1", Some(3)).unwrap().archived);
}
#[test]
fn notes_are_isolated_by_instance_project_and_binding() {
    let f = Fixture::new();
    f.store().create(create("n1", "owned")).unwrap();
    let other = f.home.join("other-instance");
    fs::create_dir(&other).unwrap();
    assert!(ProjectNotesStore::new(&other, "ws_one", &f.project)
        .unwrap()
        .list(ListNotes::default())
        .unwrap()
        .notes
        .is_empty());
    assert!(ProjectNotesStore::new(&f.home, "ws_two", &f.project)
        .unwrap()
        .list(ListNotes::default())
        .unwrap()
        .notes
        .is_empty());
    let rebound = f.home.join("other-project");
    fs::create_dir(&rebound).unwrap();
    let wrong = ProjectNotesStore::new(&f.home, "ws_one", &rebound).unwrap();
    assert!(matches!(
        wrong.list(ListNotes::default()),
        Err(NotesError::OwnerChanged)
    ));
    assert!(matches!(
        wrong.create(create("n2", "no")),
        Err(NotesError::OwnerChanged)
    ));
    assert_eq!(f.store().read("n1", None).unwrap().content, "owned");
}
#[test]
fn freeze_is_exact_bounded_and_retains_immutable_content() {
    let f = Fixture::new();
    let s = f.store();
    s.create(create("a", "one")).unwrap();
    s.create(create("b", "two")).unwrap();
    let frozen = s.freeze(&[select("a", 1), select("b", 1)]).unwrap();
    assert_eq!(frozen.total_bytes, 6);
    frozen.validate().unwrap();
    s.update(
        "a",
        UpdateNote {
            expected_revision: 1,
            title: "Changed".into(),
            content: "three".into(),
        },
    )
    .unwrap();
    assert_eq!(frozen.notes[0].content, "one");
    assert!(matches!(
        s.freeze(&[select("a", 1), select("b", 1)]),
        Err(NotesError::Conflict {
            current_revision: 2
        })
    ));
    assert!(matches!(
        s.freeze(&[select("b", 1), select("b", 1)]),
        Err(NotesError::InvalidInput(_))
    ));
    s.set_archived("b", 1, true).unwrap();
    assert!(matches!(
        s.freeze(&[select("b", 2)]),
        Err(NotesError::Archived)
    ));
    let mut altered = frozen;
    altered.notes[0].content = "unrecorded".into();
    assert!(altered.validate().is_err());
}
#[test]
fn frozen_aggregate_budget_rejects_valid_individual_notes() {
    let f = Fixture::new();
    let s = f.store();
    for id in ["a", "b", "c"] {
        s.create(create(id, &"a".repeat(50 * 1024))).unwrap();
    }
    assert!(matches!(
        s.freeze(&[select("a", 1), select("b", 1), select("c", 1)]),
        Err(NotesError::LimitExceeded(_))
    ));
    assert_eq!(
        s.freeze(&[select("a", 1), select("b", 1)])
            .unwrap()
            .notes
            .len(),
        2
    );
}
#[test]
fn pages_search_and_history_are_bounded_and_explicit() {
    let f = Fixture::new();
    let s = f.store();
    for id in ["a", "b", "c"] {
        s.create(create(id, id)).unwrap();
    }
    let page = s
        .list(ListNotes {
            limit: 2,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(page.total, 3);
    assert_eq!(page.next_offset, Some(2));
    let tail = s
        .list(ListNotes {
            offset: 2,
            limit: 2,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(tail.notes.len(), 1);
    assert_eq!(tail.next_offset, None);
    let hits = s
        .list(ListNotes {
            query: Some("ARCHITECTURE".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits.total, 3);
    let no = s
        .list(ListNotes {
            query: Some("not here".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(no.total, 0);
    assert!(s
        .list(ListNotes {
            limit: 51,
            ..Default::default()
        })
        .is_err());
    s.update(
        "a",
        UpdateNote {
            expected_revision: 1,
            title: "Next".into(),
            content: "next".into(),
        },
    )
    .unwrap();
    let history = s.history("a", 0, 1).unwrap();
    assert_eq!(history.revisions[0].revision, 2);
    assert_eq!(history.next_offset, Some(1));
}
#[test]
fn limits_preserve_existing_state() {
    let f = Fixture::new();
    let s = f.store();
    s.create(create("n1", "start")).unwrap();
    let before = fs::read(f.manifest()).unwrap();
    assert!(matches!(
        s.create(create("too_big", &"x".repeat(MAX_NOTE_BYTES + 1))),
        Err(NotesError::LimitExceeded(_))
    ));
    assert!(s
        .create(CreateNote {
            note_id: "../escape".into(),
            title: "Wrong".into(),
            content: "x".into()
        })
        .is_err());
    assert!(s
        .create(CreateNote {
            note_id: "n2".into(),
            title: " Bad ".into(),
            content: "x".into()
        })
        .is_err());
    assert_eq!(before, fs::read(f.manifest()).unwrap());
    for r in 1..MAX_REVISIONS as u64 {
        s.update(
            "n1",
            UpdateNote {
                expected_revision: r,
                title: "Architecture".into(),
                content: format!("revision {r}"),
            },
        )
        .unwrap();
    }
    assert!(matches!(
        s.update(
            "n1",
            UpdateNote {
                expected_revision: 128,
                title: "Too many".into(),
                content: "no".into()
            }
        ),
        Err(NotesError::LimitExceeded(_))
    ));
    assert_eq!(s.history("n1", 0, 1).unwrap().total, 128);
}
#[test]
fn aggregate_project_budget_cannot_be_bypassed_by_valid_notes() {
    let f = Fixture::new();
    let s = f.store();
    let content = "x".repeat(MAX_NOTE_BYTES);
    for i in 0..MAX_PROJECT_BYTES / MAX_NOTE_BYTES {
        s.create(create(&format!("n{i}"), &content)).unwrap();
    }
    let before = fs::read(f.manifest()).unwrap();
    assert!(matches!(
        s.create(create("overflow", "one")),
        Err(NotesError::LimitExceeded(_))
    ));
    assert_eq!(before, fs::read(f.manifest()).unwrap());
}
#[test]
fn corrupt_manifest_is_not_overwritten_or_hidden() {
    let f = Fixture::new();
    f.store().create(create("n1", "ok")).unwrap();
    fs::write(f.manifest(), b"{invalid").unwrap();
    assert!(matches!(
        f.store().list(ListNotes::default()),
        Err(NotesError::Corrupt)
    ));
    assert!(matches!(
        f.store().create(create("n2", "no")),
        Err(NotesError::Corrupt)
    ));
    assert_eq!(fs::read(f.manifest()).unwrap(), b"{invalid");
}
#[test]
fn tampered_revision_hash_and_duplicate_note_keys_fail_closed() {
    let f = Fixture::new();
    f.store().create(create("n1", "original")).unwrap();
    let original = fs::read_to_string(f.manifest()).unwrap();
    let tampered = original.replace("original", "tampered");
    fs::write(f.manifest(), tampered).unwrap();
    assert!(matches!(
        f.store().read("n1", None),
        Err(NotesError::Corrupt)
    ));
    let mut value: serde_json::Value = serde_json::from_str(&original).unwrap();
    let note = value["notes"]["n1"].clone();
    value["notes"] = serde_json::json!({});
    let empty = serde_json::to_string(&value).unwrap();
    let duplicate = empty.replace(
        "\"notes\":{}",
        &format!("\"notes\":{{\"n1\":{note},\"n1\":{note}}}"),
    );
    fs::write(f.manifest(), duplicate).unwrap();
    assert!(matches!(
        f.store().read("n1", None),
        Err(NotesError::Corrupt)
    ));
}
#[test]
fn explicit_import_verifies_source_and_preserves_provenance() {
    let f = Fixture::new();
    let folder = f.project.join(".rupu/memory");
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join("architecture.md");
    fs::write(&path, "source text").unwrap();
    let s = f.store();
    let request = ImportNote {
        note_id: "imported".into(),
        title: "Imported".into(),
        relative_path: ".rupu/memory/architecture.md".into(),
        expected_sha256: sha("source text"),
    };
    let imported = s.import(request.clone()).unwrap();
    assert_eq!(imported.content, "source text");
    assert!(matches!(imported.source, NoteSource::Imported { .. }));
    s.update(
        "imported",
        UpdateNote {
            expected_revision: 1,
            title: "Edited".into(),
            content: "operator changes".into(),
        },
    )
    .unwrap();
    fs::remove_file(&path).unwrap();
    assert_eq!(s.import(request).unwrap(), imported);
    assert_eq!(
        s.read("imported", None).unwrap().content,
        "operator changes"
    );
    assert!(matches!(
        s.import(ImportNote {
            note_id: "different".into(),
            title: "No".into(),
            relative_path: ".rupu/memory/../../secret".into(),
            expected_sha256: sha("x")
        }),
        Err(NotesError::InvalidInput(_))
    ));
}
#[cfg(unix)]
#[test]
fn symlink_and_hardlink_inputs_are_refused_without_touching_targets() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    let external = f.home.join("external");
    fs::write(&external, "untouched").unwrap();
    let dir = f.home.join("project-notes/ws_one");
    fs::create_dir_all(&dir).unwrap();
    symlink(&external, dir.join("notes.json")).unwrap();
    assert!(f.store().create(create("n1", "bad")).is_err());
    assert_eq!(fs::read_to_string(&external).unwrap(), "untouched");
    fs::remove_file(dir.join("notes.json")).unwrap();
    fs::remove_file(dir.join(".lock")).unwrap();
    symlink(&external, dir.join(".lock")).unwrap();
    assert!(f.store().create(create("n1", "bad")).is_err());
    fs::remove_file(dir.join(".lock")).unwrap();
    fs::hard_link(&external, dir.join("notes.json")).unwrap();
    assert!(f.store().read("n1", None).is_err());
    let notes = f.project.join(".rupu/memory");
    fs::create_dir_all(&notes).unwrap();
    symlink(&external, notes.join("link")).unwrap();
    assert!(f
        .store()
        .import(ImportNote {
            note_id: "bad".into(),
            title: "No".into(),
            relative_path: ".rupu/memory/link".into(),
            expected_sha256: sha("untouched")
        })
        .is_err());
    assert_eq!(fs::read_to_string(&external).unwrap(), "untouched");
}
#[test]
fn busy_writer_is_explicit_and_does_not_mutate() {
    let f = Fixture::new();
    let s = f.store();
    s.create(create("n1", "a")).unwrap();
    let lock = fs::File::open(f.home.join("project-notes/ws_one/.lock")).unwrap();
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
    let before = fs::read(f.manifest()).unwrap();
    assert!(matches!(s.create(create("n2", "b")), Err(NotesError::Busy)));
    assert_eq!(before, fs::read(f.manifest()).unwrap());
    drop(lock);
    assert!(s.create(create("n2", "b")).is_ok());
}
#[test]
fn concurrent_writers_do_not_lose_an_accepted_revision() {
    let f = Fixture::new();
    f.store().create(create("n1", "a")).unwrap();
    let gate = std::sync::Arc::new(std::sync::Barrier::new(3));
    let mut handles = Vec::new();
    for text in ["first", "second"] {
        let home = f.home.clone();
        let project = f.project.clone();
        let gate = gate.clone();
        handles.push(std::thread::spawn(move || {
            let s = ProjectNotesStore::new(&home, "ws_one", &project).unwrap();
            gate.wait();
            s.update(
                "n1",
                UpdateNote {
                    expected_revision: 1,
                    title: "Architecture".into(),
                    content: text.into(),
                },
            )
        }));
    }
    gate.wait();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert!(results.iter().any(|r| matches!(
        r,
        Err(NotesError::Busy)
            | Err(NotesError::Conflict {
                current_revision: 2
            })
    )));
    assert_eq!(f.store().history("n1", 0, 50).unwrap().total, 2);
}
#[test]
fn replaced_owner_root_cannot_be_adopted_by_existing_store() {
    let f = Fixture::new();
    let s = f.store();
    s.create(create("n1", "a")).unwrap();
    fs::rename(&f.project, f.project.with_extension("old")).unwrap();
    fs::create_dir(&f.project).unwrap();
    assert!(matches!(s.read("n1", None), Err(NotesError::OwnerChanged)));
    assert!(matches!(
        s.create(create("n2", "no")),
        Err(NotesError::OwnerChanged)
    ));
}
