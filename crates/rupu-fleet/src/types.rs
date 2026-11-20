use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// RAII guard for a held claim. Dropping it releases the claim by removing the
/// lock file (same pattern as `rupu-workspace`'s `ClaimLockGuard`), but only if
/// the file still holds THIS grant's token.
#[derive(Debug)]
pub struct ClaimGuard {
    pub(crate) keep_on_drop: bool,
    pub(crate) path: PathBuf,
    /// The board root and the raw key/owner, for the claim journal's `released`.
    pub(crate) board_root: PathBuf,
    pub(crate) key: String,
    pub(crate) owner: String,
    /// Per-key `.reaplock`; serializes this guard's delete against reaps.
    pub(crate) lock_path: PathBuf,
    /// Unique per grant; matches the `token` in the claim file we wrote.
    pub(crate) token: String,
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        if self.keep_on_drop {
            return;
        }
        // Compare-and-delete under the per-key reap lock: remove the file only
        // if it still holds OUR grant's token. A successor's re-grant has a
        // different token, so a stale guard can never delete a live claim.
        // Blocking lock (retried on EINTR): Drop is best-effort but must be
        // correct. The OS drops the lock when `_lock` closes, so this can only
        // wait on a live reaper.
        let Ok(_lock) = crate::bus::lock_exclusive(&self.lock_path) else {
            return;
        };
        if let Ok(bytes) = std::fs::read(&self.path) {
            if let Ok(rec) = serde_json::from_slice::<ClaimRecord>(&bytes) {
                if rec.token == self.token && std::fs::remove_file(&self.path).is_ok() {
                    crate::board::Board::new(&self.board_root).journal_claim(
                        &crate::board::JournalLine::Released {
                            key: self.key.clone(),
                            owner: self.owner.clone(),
                            token: Some(self.token.clone()),
                            at: chrono::Utc::now().to_rfc3339(),
                        },
                    );
                }
            }
        }
    }
}

/// Result of attempting to claim a work unit.
#[derive(Debug)]
pub enum ClaimOutcome {
    Granted(ClaimGuard),
    Denied { holder: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimState {
    Held,
    Released,
    Expired,
}

/// One acquisition of a claim, as the claim journal tells it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimView {
    pub key: String,
    pub owner: String,
    pub acquired_at: chrono::DateTime<chrono::Utc>,
    pub lease_expires_at: Option<chrono::DateTime<chrono::Utc>>,
    pub ended_at: Option<chrono::DateTime<chrono::Utc>>,
    pub state: ClaimState,
    /// False when only the claim file's stem is known (a claim written before
    /// the journal): `key` then holds that stem, kept so it stays unique.
    #[serde(default)]
    pub key_known: bool,
}

/// The record persisted inside a claim lock file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ClaimRecord {
    pub owner: String,
    pub acquired_at: String,
    pub lease_expires_at: String,
    /// Unique per grant; lets a guard delete only its OWN claim file.
    #[serde(default)]
    pub token: String,
    /// The raw key; absent in a claim file written before the journal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostKind {
    Observation,
    Question,
    Answer,
    Vote,
    Note,
}

impl PostKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PostKind::Observation => "observation",
            PostKind::Question => "question",
            PostKind::Answer => "answer",
            PostKind::Vote => "vote",
            PostKind::Note => "note",
        }
    }
}

/// An append-only board post.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardPost {
    /// The post's message-log id; absent on a post written before the log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub author: String,
    pub ts: String,
    pub kind: PostKind,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addressed_to: Option<String>,
}

/// A lead→fleet standing instruction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Directive {
    /// Stable identity, minted by `Board::put_directive` when left empty; what
    /// `Board::retract_directive` names. Empty on a directive written before
    /// directives had ids, which therefore can never be retracted.
    #[serde(default)]
    pub id: String,
    pub author: String,
    pub ts: String,
    pub body: String,
    /// Participant id or role this directive targets; `None` = all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addressed_to: Option<String>,
}

/// One line of the board's append-only `directives.jsonl`: a directive put, or
/// the retraction of an earlier one. The live set is the file folded in order
/// (`Board::read_directives`); nothing is ever rewritten.
///
/// Untagged, with `Retract` listed first so each shape is unambiguous and a
/// legacy line still reads:
///
/// - `{"retract": "<id>"}` is a retraction. A put line has no `retract` key, so
///   it cannot match here;
/// - anything else is tried as a bare [`Directive`]: its `author`, `ts` and
///   `body` are required, so a `{"retract": ..}` line (or any half-formed line)
///   is never mistaken for a put, while a directive written before ids existed
///   (no `id`, no wrapper) parses as a put with an empty id.
///
/// A put therefore serializes as the bare directive, exactly the shape older
/// builds wrote and read.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DirectiveEvent {
    /// Lift the directive with this id from the live set.
    Retract {
        retract: String,
        /// When it was retracted; absent on a retraction written before the
        /// board view.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<String>,
    },
    /// Add (or, for a live id, replace) a directive.
    Put(Directive),
}

/// A directed message delivered to a participant's inbox (or appended to
/// the broadcast log).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FleetMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_recipient: Option<crate::MessageActor>,
    /// The message-log id; absent on a message written before the log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_codename: Option<String>,
    /// The address it was sent to (`role:recon`, `lynx#1`, `broadcast`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    pub ts: String,
    pub body: String,
    /// An operator message the operator marked urgent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub urgent: bool,
    /// Set when this is an addressed board post delivered to its addressee:
    /// the post's kind. `None` for a direct message or a broadcast.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_kind: Option<PostKind>,
}
