//! Explicit next-turn note selections. No model or filesystem side effects.
use rupu_project_notes::{FrozenNotes, NoteSelection, ProjectNotesStore};
use serde::{Deserialize, Serialize};

pub const FEATURE: &str = "session.project_notes.v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectNoteRef {
    pub note_id: String,
    pub expected_revision: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectNotesInput {
    pub project_id: String,
    pub notes: Vec<ProjectNoteRef>,
}
impl ProjectNotesInput {
    pub fn validate(&self) -> Result<(), String> {
        let valid_id = |s: &str| {
            !s.is_empty()
                && s.len() <= 80
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        };
        if !valid_id(&self.project_id)
            || self.notes.is_empty()
            || self.notes.len() > rupu_project_notes::MAX_FROZEN_NOTES
        {
            return Err(
                "Choose between 1 and 16 project notes from this session's project.".into(),
            );
        }
        let mut ids = std::collections::BTreeSet::new();
        for note in &self.notes {
            if !valid_id(&note.note_id) || note.expected_revision == 0 || !ids.insert(&note.note_id)
            {
                return Err(
                    "Project notes must have unique identities and a reviewed revision.".into(),
                );
            }
        }
        Ok(())
    }
    pub fn freeze(&self, store: &ProjectNotesStore) -> Result<FrozenNotes, String> {
        self.validate()?;
        if self.project_id != store.project_id() {
            return Err(
                "The session's project changed. Review the selected notes before sending.".into(),
            );
        }
        let selected = self
            .notes
            .iter()
            .map(|n| NoteSelection {
                note_id: n.note_id.clone(),
                expected_revision: n.expected_revision,
            })
            .collect::<Vec<_>>();
        store.freeze(&selected).map_err(|e| format!("Project notes could not be prepared: {e}. Review the selected notes before sending."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_ambiguous_or_unbounded_selection() {
        let mut v = ProjectNotesInput {
            project_id: "ws_1".into(),
            notes: vec![ProjectNoteRef {
                note_id: "note_1".into(),
                expected_revision: 1,
            }],
        };
        assert!(v.validate().is_ok());
        v.notes.push(v.notes[0].clone());
        assert!(v.validate().is_err());
        v.notes.clear();
        assert!(v.validate().is_err());
        v.project_id = "../ws_1".into();
        assert!(v.validate().is_err());
        assert!(serde_json::from_str::<ProjectNotesInput>(
            r#"{"project_id":"ws_1","notes":[],"host":"remote"}"#
        )
        .is_err());
    }
}
