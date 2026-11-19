use crate::{
    disk::{self, Anchor},
    hash, invalid, valid_id, *,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    project_id: String,
    project_binding: String,
    #[serde(deserialize_with = "unique_notes")]
    notes: BTreeMap<String, Vec<Revision>>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    operation: Operation,
    record: NoteRecord,
}
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Create,
    Update,
    Archive,
    Restore,
}
fn unique_notes<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, Vec<Revision>>, D::Error> {
    struct V;
    impl<'de> serde::de::Visitor<'de> for V {
        type Value = BTreeMap<String, Vec<Revision>>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("unique note IDs")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = BTreeMap::new();
            while let Some((key, value)) = map.next_entry()? {
                if out.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate note ID"));
                }
            }
            Ok(out)
        }
    }
    d.deserialize_map(V)
}

/// Instance-local store. The caller must first resolve the project ID and path
/// from its own registered workspace catalog, never directly from a model.
/// Construction/read do not create files. A write uses one project lock and
/// replaces one manifest containing both immutable history and current heads.
pub struct ProjectNotesStore {
    global: Anchor,
    project: Anchor,
    project_id: String,
    binding: String,
}
impl ProjectNotesStore {
    pub fn new(
        global_dir: &Path,
        project_id: &str,
        project_path: &Path,
    ) -> Result<Self, NotesError> {
        if !valid_id(project_id) {
            return Err(invalid("invalid project ID"));
        }
        let global = Anchor::new(global_dir)?;
        let project = Anchor::new(project_path)?;
        let binding = hash(
            project
                .path
                .to_str()
                .ok_or_else(|| invalid("project path is not UTF-8"))?
                .as_bytes(),
        );
        Ok(Self {
            global,
            project,
            project_id: project_id.into(),
            binding,
        })
    }
    pub fn project_id(&self) -> &str {
        &self.project_id
    }
    pub fn project_binding(&self) -> &str {
        &self.binding
    }
    pub fn list(&self, request: ListNotes) -> Result<NotePage, NotesError> {
        page(request.offset, request.limit)?;
        let query = request.query.as_deref().unwrap_or("").trim();
        if query.len() > 256 || query.chars().any(char::is_control) {
            return Err(invalid(
                "search must be at most 256 bytes without control characters",
            ));
        }
        let query = query.to_lowercase();
        let state = self.load()?;
        let all: Vec<_> = state
            .notes
            .values()
            .filter_map(|h| h.last())
            .map(|r| &r.record)
            .filter(|r| request.include_archived || !r.archived)
            .filter(|r| {
                query.is_empty()
                    || r.title.to_lowercase().contains(&query)
                    || r.content.to_lowercase().contains(&query)
            })
            .map(NoteSummary::from)
            .collect();
        let total = all.len();
        let notes: Vec<_> = all
            .into_iter()
            .skip(request.offset)
            .take(request.limit)
            .collect();
        let next_offset = next(request.offset, notes.len(), total);
        Ok(NotePage {
            project_id: self.project_id.clone(),
            notes,
            next_offset,
            total,
        })
    }
    /// Historical reads preserve that revision's original title/archive state.
    /// Use read_current or freeze for content intended for a new model turn.
    pub fn read(&self, note_id: &str, revision: Option<u64>) -> Result<NoteRecord, NotesError> {
        id(note_id)?;
        let state = self.load()?;
        let h = state.notes.get(note_id).ok_or(NotesError::NotFound)?;
        let entry = match revision {
            Some(r) => h.iter().find(|n| n.record.revision == r),
            None => h.last(),
        };
        entry.map(|r| r.record.clone()).ok_or(NotesError::NotFound)
    }
    pub fn read_current(
        &self,
        note_id: &str,
        expected_revision: u64,
    ) -> Result<NoteRecord, NotesError> {
        let n = self.read(note_id, None)?;
        current(&n, expected_revision)?;
        Ok(n)
    }
    pub fn history(
        &self,
        note_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<NoteHistoryPage, NotesError> {
        id(note_id)?;
        page(offset, limit)?;
        let state = self.load()?;
        let h = state.notes.get(note_id).ok_or(NotesError::NotFound)?;
        let revisions: Vec<_> = h
            .iter()
            .rev()
            .skip(offset)
            .take(limit)
            .map(|r| NoteSummary::from(&r.record))
            .collect();
        let next_offset = next(offset, revisions.len(), h.len());
        Ok(NoteHistoryPage {
            project_id: self.project_id.clone(),
            note_id: note_id.into(),
            revisions,
            next_offset,
            total: h.len(),
        })
    }
    pub fn create(&self, request: CreateNote) -> Result<NoteRecord, NotesError> {
        self.create_with_source(request, NoteSource::Authored)
    }
    pub fn preview_import(&self, relative_path: &str) -> Result<ImportPreview, NotesError> {
        // Reuse source validation and the exact no-follow import reader. Loading
        // only validates the existing note owner's manifest; it writes nothing.
        source_valid(&NoteSource::Imported {
            path: relative_path.into(),
            sha256: "0".repeat(64),
        })?;
        self.load()?;
        let bytes = self
            .project
            .read_import(Path::new(relative_path), MAX_NOTE_BYTES)?;
        let sha256 = hash(&bytes);
        let text =
            String::from_utf8(bytes).map_err(|_| invalid("imported note must be UTF-8 text"))?;
        content(&text)?;
        self.project.current()?;
        self.global.current()?;
        Ok(ImportPreview {
            project_id: self.project_id.clone(),
            project_binding: self.binding.clone(),
            relative_path: relative_path.into(),
            content_bytes: text.len(),
            content: text,
            sha256,
        })
    }
    pub fn import(&self, request: ImportNote) -> Result<NoteRecord, NotesError> {
        if !digest(&request.expected_project_binding)
            || request.expected_project_binding != self.binding
        {
            return Err(NotesError::OwnerChanged);
        }

        id(&request.note_id)?;
        title(&request.title)?;
        if !digest(&request.expected_sha256) {
            return Err(invalid(
                "expected import SHA-256 must be lowercase hexadecimal",
            ));
        }
        let source = NoteSource::Imported {
            path: request.relative_path.clone(),
            sha256: request.expected_sha256.clone(),
        };
        source_valid(&source)?;
        // Same accepted import remains recoverable even if its source was later
        // changed/deleted. A replay cannot resurrect or reset its current head.
        match self.read(&request.note_id, Some(1)) {
            Ok(original) if original.source == source && original.title == request.title => {
                return Ok(original)
            }
            Ok(_) => return Err(NotesError::AlreadyExists),
            Err(NotesError::NotFound) => {}
            Err(error) => return Err(error),
        }
        let bytes = self
            .project
            .read_import(Path::new(&request.relative_path), MAX_NOTE_BYTES)?;
        if hash(&bytes) != request.expected_sha256 {
            return Err(NotesError::SourceChanged);
        }
        let content =
            String::from_utf8(bytes).map_err(|_| invalid("imported note must be UTF-8 text"))?;
        self.create_with_source(
            CreateNote {
                note_id: request.note_id,
                title: request.title,
                content,
            },
            source,
        )
    }
    fn create_with_source(
        &self,
        request: CreateNote,
        source: NoteSource,
    ) -> Result<NoteRecord, NotesError> {
        id(&request.note_id)?;
        title(&request.title)?;
        content(&request.content)?;
        self.mutate(|state| {
            if let Some(h) = state.notes.get(&request.note_id) {
                let original = &h[0].record;
                return if original.title == request.title
                    && original.content == request.content
                    && original.source == source
                {
                    Ok((original.clone(), false))
                } else {
                    Err(NotesError::AlreadyExists)
                };
            }
            if state.notes.len() >= MAX_NOTES {
                return Err(NotesError::LimitExceeded(
                    "256 notes per project, including archived notes".into(),
                ));
            }
            let now = Utc::now().to_rfc3339();
            let n = NoteRecord {
                project_id: self.project_id.clone(),
                note_id: request.note_id.clone(),
                title: request.title,
                sha256: hash(request.content.as_bytes()),
                content: request.content,
                revision: 1,
                archived: false,
                created_at: now.clone(),
                updated_at: now,
                source,
            };
            state.notes.insert(
                request.note_id,
                vec![Revision {
                    operation: Operation::Create,
                    record: n.clone(),
                }],
            );
            Ok((n, true))
        })
    }
    pub fn update(&self, note_id: &str, request: UpdateNote) -> Result<NoteRecord, NotesError> {
        id(note_id)?;
        title(&request.title)?;
        content(&request.content)?;
        self.mutate(|state| {
            let h = state.notes.get_mut(note_id).ok_or(NotesError::NotFound)?;
            let last = h.last().ok_or(NotesError::Corrupt)?;
            let same = last.record.title == request.title && last.record.content == request.content;
            if last.operation == Operation::Update
                && last.record.revision == request.expected_revision.saturating_add(1)
                && same
            {
                return Ok((last.record.clone(), false));
            }
            current(&last.record, request.expected_revision)?;
            if same {
                return Ok((last.record.clone(), false));
            }
            let mut n = last.record.clone();
            n.title = request.title;
            n.content = request.content;
            n.sha256 = hash(n.content.as_bytes());
            append(h, n, Operation::Update)
        })
    }
    pub fn set_archived(
        &self,
        note_id: &str,
        expected_revision: u64,
        archived: bool,
    ) -> Result<NoteRecord, NotesError> {
        id(note_id)?;
        self.mutate(|state| {
            let h = state.notes.get_mut(note_id).ok_or(NotesError::NotFound)?;
            let last = h.last().ok_or(NotesError::Corrupt)?;
            let op = if archived {
                Operation::Archive
            } else {
                Operation::Restore
            };
            if last.operation == op && last.record.revision == expected_revision.saturating_add(1) {
                return Ok((last.record.clone(), false));
            }
            if expected_revision == 0 || last.record.revision != expected_revision {
                return Err(NotesError::Conflict {
                    current_revision: last.record.revision,
                });
            }
            if last.record.archived == archived {
                return Ok((last.record.clone(), false));
            }
            let mut n = last.record.clone();
            n.archived = archived;
            append(h, n, op)
        })
    }
    /// One committed manifest snapshot: no partial attachment set and no live
    /// references which could silently resolve to different text later.
    pub fn freeze(&self, selected: &[NoteSelection]) -> Result<FrozenNotes, NotesError> {
        if selected.len() > MAX_FROZEN_NOTES {
            return Err(NotesError::LimitExceeded("16 notes per turn".into()));
        }
        let state = self.load()?;
        let mut notes = Vec::new();
        let mut seen = BTreeSet::new();
        for s in selected {
            id(&s.note_id)?;
            if !seen.insert(&s.note_id) {
                return Err(invalid("duplicate selected note"));
            }
            let n = &state
                .notes
                .get(&s.note_id)
                .and_then(|h| h.last())
                .ok_or(NotesError::NotFound)?
                .record;
            current(n, s.expected_revision)?;
            notes.push(n.clone());
        }
        let frozen = FrozenNotes {
            project_id: self.project_id.clone(),
            project_binding: self.binding.clone(),
            total_bytes: notes.iter().map(|n| n.content.len()).sum(),
            notes,
        };
        frozen.validate()?;
        Ok(frozen)
    }
    fn empty(&self) -> Manifest {
        Manifest {
            version: 1,
            project_id: self.project_id.clone(),
            project_binding: self.binding.clone(),
            notes: BTreeMap::new(),
        }
    }
    fn load(&self) -> Result<Manifest, NotesError> {
        self.project.current()?;
        let Some(dir) = self.global.project_dir(&self.project_id, false)? else {
            return Ok(self.empty());
        };
        let state = self.decode(disk::read(&dir)?)?;
        self.project.current()?;
        self.global.verify_project_dir(&self.project_id, &dir)?;
        Ok(state)
    }
    fn decode(&self, bytes: Option<Vec<u8>>) -> Result<Manifest, NotesError> {
        let Some(bytes) = bytes else {
            return Ok(self.empty());
        };
        let state: Manifest = serde_json::from_slice(&bytes).map_err(|_| NotesError::Corrupt)?;
        if state.version != 1 {
            return Err(NotesError::Corrupt);
        }
        if state.project_id != self.project_id || state.project_binding != self.binding {
            return Err(NotesError::OwnerChanged);
        }
        validate_manifest(&state).map_err(|_| NotesError::Corrupt)?;
        Ok(state)
    }
    fn mutate(
        &self,
        apply: impl FnOnce(&mut Manifest) -> Result<(NoteRecord, bool), NotesError>,
    ) -> Result<NoteRecord, NotesError> {
        self.project.current()?;
        let dir = self
            .global
            .project_dir(&self.project_id, true)?
            .ok_or(NotesError::Corrupt)?;
        let guard = disk::lock(&dir)?;
        self.global.verify_project_dir(&self.project_id, &dir)?;
        guard.current(&dir)?;
        let mut state = self.decode(disk::read(&dir)?)?;
        let (record, changed) = apply(&mut state)?;
        if changed {
            validate_manifest(&state)?;
            let bytes = serde_json::to_vec(&state).map_err(|_| NotesError::Corrupt)?;
            self.project.current()?;
            self.global.verify_project_dir(&self.project_id, &dir)?;
            guard.current(&dir)?;
            disk::write(&dir, &bytes)?;
        }
        self.project.current()?;
        self.global.verify_project_dir(&self.project_id, &dir)?;
        guard.current(&dir)?;
        Ok(record)
    }
}
impl FrozenNotes {
    pub fn validate(&self) -> Result<(), NotesError> {
        if !valid_id(&self.project_id) || !digest(&self.project_binding) {
            return Err(invalid("invalid frozen project owner"));
        }
        if self.notes.len() > MAX_FROZEN_NOTES {
            return Err(NotesError::LimitExceeded("16 notes per turn".into()));
        }
        let mut total = 0usize;
        let mut seen = BTreeSet::new();
        for n in &self.notes {
            validate_note(n)?;
            if n.project_id != self.project_id || !seen.insert(&n.note_id) {
                return Err(invalid("duplicate or foreign frozen note"));
            }
            if n.archived {
                return Err(NotesError::Archived);
            }
            total = total
                .checked_add(n.content.len())
                .ok_or_else(|| invalid("invalid frozen size"))?;
        }
        if total != self.total_bytes {
            return Err(invalid("frozen note byte count mismatch"));
        }
        if total > MAX_FROZEN_BYTES {
            return Err(NotesError::LimitExceeded(
                "128 KiB of notes per turn".into(),
            ));
        }
        Ok(())
    }
}
fn append(
    h: &mut Vec<Revision>,
    mut n: NoteRecord,
    operation: Operation,
) -> Result<(NoteRecord, bool), NotesError> {
    if h.len() >= MAX_REVISIONS {
        return Err(NotesError::LimitExceeded(
            "128 retained revisions per note; no history was removed".into(),
        ));
    }
    n.revision += 1;
    n.updated_at = Utc::now().to_rfc3339();
    h.push(Revision {
        operation,
        record: n.clone(),
    });
    Ok((n, true))
}
fn current(n: &NoteRecord, expected: u64) -> Result<(), NotesError> {
    if expected == 0 || n.revision != expected {
        return Err(NotesError::Conflict {
            current_revision: n.revision,
        });
    }
    if n.archived {
        return Err(NotesError::Archived);
    }
    Ok(())
}
fn id(s: &str) -> Result<(), NotesError> {
    if valid_id(s) {
        Ok(())
    } else {
        Err(invalid("invalid note ID"))
    }
}
fn title(s: &str) -> Result<(), NotesError> {
    if s.trim().is_empty() || s.trim() != s || s.len() > 200 || s.chars().any(char::is_control) {
        return Err(invalid("title must contain 1–200 UTF-8 bytes without surrounding whitespace or control characters"));
    }
    Ok(())
}
fn content(s: &str) -> Result<(), NotesError> {
    if s.len() > MAX_NOTE_BYTES {
        return Err(NotesError::LimitExceeded("64 KiB per note".into()));
    }
    if s.contains('\0') {
        return Err(invalid("note text cannot contain NUL"));
    }
    Ok(())
}
fn digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn source_valid(s: &NoteSource) -> Result<(), NotesError> {
    if let NoteSource::Imported { path, sha256 } = s {
        let p = Path::new(path);
        let c: Vec<_> = p.components().collect();
        if path.len() > 1024
            || path.contains('\\')
            || path.chars().any(char::is_control)
            || !digest(sha256)
            || c.len() < 3
            || c[0].as_os_str() != ".rupu"
            || c[1].as_os_str() != "memory"
            || c.iter()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(invalid("invalid imported note source"));
        }
    }
    Ok(())
}
fn validate_note(n: &NoteRecord) -> Result<(), NotesError> {
    id(&n.note_id)?;
    id(&n.project_id)?;
    title(&n.title)?;
    content(&n.content)?;
    source_valid(&n.source)?;
    if n.revision == 0
        || n.revision > MAX_REVISIONS as u64
        || hash(n.content.as_bytes()) != n.sha256
        || chrono::DateTime::parse_from_rfc3339(&n.created_at).is_err()
        || chrono::DateTime::parse_from_rfc3339(&n.updated_at).is_err()
    {
        return Err(NotesError::Corrupt);
    }
    Ok(())
}
fn validate_manifest(state: &Manifest) -> Result<(), NotesError> {
    if state.notes.len() > MAX_NOTES {
        return Err(NotesError::LimitExceeded("256 notes per project".into()));
    }
    let mut total = 0usize;
    for (id, h) in &state.notes {
        if h.is_empty() || h.len() > MAX_REVISIONS {
            return Err(NotesError::Corrupt);
        }
        let first = &h[0].record;
        // Admission reserves one revision and its retained bytes for every
        // archived note. Other writes cannot consume the capacity to restore.
        if let Some(last) = h.last().filter(|r| r.record.archived) {
            if h.len() >= MAX_REVISIONS {
                return Err(NotesError::LimitExceeded(
                    "archiving must retain one revision for Restore".into(),
                ));
            }
            total = total
                .checked_add(last.record.content.len())
                .ok_or(NotesError::Corrupt)?;
        }
        for (i, rev) in h.iter().enumerate() {
            let n = &rev.record;
            validate_note(n)?;
            if n.note_id != *id
                || n.project_id != state.project_id
                || n.revision != i as u64 + 1
                || n.created_at != first.created_at
                || n.source != first.source
                || (i == 0 && (rev.operation != Operation::Create || n.archived))
            {
                return Err(NotesError::Corrupt);
            }
            if i > 0 {
                let prior = &h[i - 1].record;
                match rev.operation {
                    Operation::Create => return Err(NotesError::Corrupt),
                    Operation::Update if prior.archived || n.archived => {
                        return Err(NotesError::Corrupt)
                    }
                    Operation::Archive
                        if prior.archived
                            || !n.archived
                            || prior.title != n.title
                            || prior.content != n.content =>
                    {
                        return Err(NotesError::Corrupt)
                    }
                    Operation::Restore
                        if !prior.archived
                            || n.archived
                            || prior.title != n.title
                            || prior.content != n.content =>
                    {
                        return Err(NotesError::Corrupt)
                    }
                    _ => {}
                }
            }
            total = total
                .checked_add(n.content.len())
                .ok_or(NotesError::Corrupt)?;
        }
    }
    if total > MAX_PROJECT_BYTES {
        return Err(NotesError::LimitExceeded(
            "8 MiB of retained project-note content; no history was removed".into(),
        ));
    }
    Ok(())
}
fn page(offset: usize, limit: usize) -> Result<(), NotesError> {
    if offset > MAX_NOTES.max(MAX_REVISIONS) || !(1..=MAX_PAGE).contains(&limit) {
        return Err(invalid("page limit must be 1–50 and offset at most 256"));
    }
    Ok(())
}
fn next(offset: usize, count: usize, total: usize) -> Option<usize> {
    if offset + count < total {
        Some(offset + count)
    } else {
        None
    }
}

#[cfg(test)]
mod ownership_race_tests {
    use super::*;
    use std::fs;

    // A deterministic replacement during the actual mutation's apply phase,
    // without adding any production I/O hooks or timing-dependent sleeps.
    #[test]
    fn replaced_child_directory_cannot_report_saved_success() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let project = root.path().join("project");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&project).unwrap();
        let store = ProjectNotesStore::new(&home, "ws_one", &project).unwrap();
        let original = store
            .create(CreateNote {
                note_id: "n1".into(),
                title: "One".into(),
                content: "before".into(),
            })
            .unwrap();
        let directory = home.join("project-notes/ws_one");
        let previous = home.join("project-notes/previous");
        let result = store.mutate(|state| {
            let n = &mut state.notes.get_mut("n1").unwrap()[0].record;
            n.content = "after".into();
            n.sha256 = hash(n.content.as_bytes());
            fs::rename(&directory, &previous).unwrap();
            fs::create_dir(&directory).unwrap();
            Ok((n.clone(), true))
        });
        assert!(matches!(result, Err(NotesError::OwnerChanged)));
        let retained: Manifest =
            serde_json::from_slice(&fs::read(previous.join("notes.json")).unwrap()).unwrap();
        assert_eq!(retained.notes["n1"][0].record, original);
        assert!(!directory.join("notes.json").exists());
    }
    #[test]
    fn replaced_lock_cannot_report_saved_success() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let project = root.path().join("project");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&project).unwrap();
        let store = ProjectNotesStore::new(&home, "ws_one", &project).unwrap();
        let original = store
            .create(CreateNote {
                note_id: "n1".into(),
                title: "One".into(),
                content: "before".into(),
            })
            .unwrap();
        let lock = home.join("project-notes/ws_one/.lock");
        let result = store.mutate(|state| {
            let n = &mut state.notes.get_mut("n1").unwrap()[0].record;
            n.content = "after".into();
            n.sha256 = hash(n.content.as_bytes());
            fs::rename(&lock, lock.with_extension("old")).unwrap();
            fs::File::create(&lock).unwrap();
            Ok((n.clone(), true))
        });
        assert!(matches!(result, Err(NotesError::OwnerChanged)));
        assert_eq!(store.read("n1", None).unwrap(), original);
    }
}
