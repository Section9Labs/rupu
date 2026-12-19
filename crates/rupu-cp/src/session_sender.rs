/// A request to send a message (prompt) to a live session.
#[derive(Debug, Clone)]
pub struct SendMessageRequest {
    pub project_notes: Option<rupu_runtime::session_notes::ProjectNotesInput>,
    pub session_id: String,
    /// `None` only when the turn invokes `skills`.
    pub prompt: Option<String>,
    /// `rupu session send --skill`, one flag per entry: skills the operator
    /// invokes in this turn. Each names one skill (no wildcard); the
    /// sending `rupu` resolves it against the session's layers.
    pub skills: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum SendError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Spawn(String),
}

/// Port: sends a message to a live session. rupu-cp defines it; rupu-cli's
/// `cp serve` provides the subprocess-spawning adapter. Returns the new run id.
#[async_trait::async_trait]
pub trait SessionSender: Send + Sync {
    fn supports_project_notes(&self) -> bool {
        false
    }

    /// Explicit contract for managed-local drain: every work-producing path
    /// durably admits before acceptance and preserves ownership in descendants.
    /// Merely installing an adapter does not establish this guarantee.
    fn supports_managed_admission(&self) -> bool {
        false
    }

    async fn send(&self, req: SendMessageRequest) -> Result<String, SendError>;
}
