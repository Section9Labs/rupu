//! Shared project knowledge is read through the domain store after checking the
//! current session and registry binding. No model-supplied project/path/host.
use super::*;
use rupu_project_notes::{ListNotes, ProjectNotesStore};

impl SessionReads {
    fn notes_owner_record(&self, relative: &Path, max_bytes: usize) -> Result<Vec<u8>, PortError> {
        let path = self.global.path.join(relative);
        let fd = self
            .global
            .open(&path, false)?
            .ok_or_else(|| error("project note ownership record is unavailable"))?;
        let mut bytes = Vec::new();
        File::from(fd)
            .take((max_bytes + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| error("project note ownership record could not be read"))?;
        if bytes.len() > max_bytes {
            return Err(error("project note ownership record exceeds read bound"));
        }
        Ok(bytes)
    }
    /// Reassignment invalidates retrieval even when the turn's immutable
    /// transcript still names its former project. No old namesake fallback.
    fn check_notes_owner(&self) -> Result<(), PortError> {
        let bytes = self.notes_owner_record(
            &PathBuf::from("sessions")
                .join(&self.owner.session_id)
                .join("session.json"),
            MAX_BYTES,
        )?;
        let session = parse_record(&bytes)?;
        let matches_path = |value: &Value| {
            value
                .as_str()
                .and_then(|s| Path::new(s).canonicalize().ok())
                .as_ref()
                == Some(&self.owner.workspace_path)
        };
        if session["session_id"] != self.owner.session_id
            || session["workspace_id"] != self.owner.workspace_id
            || session["builtin_harness"] != true
            || session["agent_name"] != "rupu-session"
            || !matches_path(&session["workspace_path"])
        {
            return Err(error("project note session assignment has changed"));
        }
        let bytes = self.notes_owner_record(
            &PathBuf::from("workspaces").join(format!("{}.toml", self.owner.workspace_id)),
            256 * 1024,
        )?;
        let record: toml::Value = toml::from_str(
            std::str::from_utf8(&bytes).map_err(|_| error("invalid project registry encoding"))?,
        )
        .map_err(|_| error("invalid project registry record"))?;
        if record.get("id").and_then(toml::Value::as_str) != Some(self.owner.workspace_id.as_str())
            || record
                .get("path")
                .and_then(toml::Value::as_str)
                .and_then(|s| Path::new(s).canonicalize().ok())
                .as_ref()
                != Some(&self.owner.workspace_path)
        {
            return Err(error("registered project binding has changed"));
        }
        self.global.current()?;
        self.workspace.current()?;
        Ok(())
    }
    fn notes_store(&self) -> Result<ProjectNotesStore, PortError> {
        self.check_notes_owner()?;
        ProjectNotesStore::new(
            &self.global.path,
            &self.owner.workspace_id,
            &self.owner.workspace_path,
        )
        .map_err(|e| PortError::new(e.to_string()))
    }
    pub(super) fn project_notes(
        &self,
        offset: usize,
        limit: usize,
        query: Option<String>,
    ) -> Result<Value, PortError> {
        if offset > 1000
            || !(1..=50).contains(&limit)
            || query
                .as_ref()
                .is_some_and(|q| q.len() > 256 || q.chars().any(char::is_control))
        {
            return Err(error("invalid bounded project notes query"));
        }
        let page = self
            .notes_store()?
            .list(ListNotes {
                offset,
                limit,
                include_archived: false,
                query,
            })
            .map_err(|e| PortError::new(e.to_string()))?;
        self.check_notes_owner()?;
        Ok(
            json!({"schema_version":1,"host_id":"local","session_id":self.owner.session_id,
            "run_id":self.owner.run_id,"workspace_id":self.owner.workspace_id,
            "evidence":"saved_note_catalog","result":page}),
        )
    }
    pub(super) fn project_note(
        &self,
        note_id: &str,
        expected_revision: u64,
    ) -> Result<Value, PortError> {
        let note = self
            .notes_store()?
            .read_current(note_id, expected_revision)
            .map_err(|e| PortError::new(e.to_string()))?;
        self.check_notes_owner()?;
        Ok(
            json!({"schema_version":1,"host_id":"local","session_id":self.owner.session_id,
            "run_id":self.owner.run_id,"workspace_id":self.owner.workspace_id,
            "evidence":"retrieved_note_revision","content_role":"project_context","result":note}),
        )
    }
}
